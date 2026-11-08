//! Links between peers on different networks, carried over iroh.
//!
//! iroh dials a peer by its public key and tries, in order: a direct QUIC path,
//! UDP hole punching, and finally an encrypted relay. Each established iroh
//! connection carries one bidirectional stream that `NetworkNode::handle_link`
//! runs exactly like a TCP socket — same handshake, same passphrase-derived
//! frame cipher, same sync. iroh authenticates *devices*; the passphrase still
//! decides *workspace membership*.
//!
//! Infrastructure this depends on (see docs/SYNC.md §7): by default n0's public
//! relays and n0's DNS/pkarr address lookup. Relays forward end-to-end encrypted
//! traffic they cannot read. `ZEROGRAVITY_RELAY_URL` points at a self-hosted
//! `iroh-relay` instead; `ZEROGRAVITY_IROH=0` turns cross-network links off.

use base64::Engine as _;
use iroh::endpoint::presets;
use iroh::{Endpoint, EndpointAddr, EndpointId, RelayMap, RelayMode, RelayUrl, SecretKey};
use std::sync::Arc;
use std::time::Duration;

use crate::network::NetworkNode;

pub const ALPN: &[u8] = b"0g/mesh/2";
pub const TICKET_PREFIX: &str = "0g1-";
const DIAL_TIMEOUT: Duration = Duration::from_secs(25);
const RECONNECT_EVERY: Duration = Duration::from_secs(20);

pub struct IrohOptions {
    pub secret: [u8; 32],
    pub relay_url: Option<String>,
}

/// Bind this device's endpoint and start accepting and reconnecting.
pub async fn start(node: Arc<NetworkNode>, opts: IrohOptions) -> anyhow::Result<Endpoint> {
    if let Some(ep) = node.iroh.read().await.clone() {
        return Ok(ep);
    }
    let mut b = Endpoint::builder(presets::N0)
        .secret_key(SecretKey::from_bytes(&opts.secret))
        .alpns(vec![ALPN.to_vec()]);
    if let Some(url) = opts.relay_url.as_deref().filter(|u| !u.trim().is_empty()) {
        let url: RelayUrl = url.parse().map_err(|e| anyhow::anyhow!("bad relay url {url}: {e}"))?;
        b = b.relay_mode(RelayMode::Custom(RelayMap::from(url)));
    }
    let ep = b.bind().await?;
    log::info!("iroh endpoint {} bound", ep.id().fmt_short());
    *node.iroh.write().await = Some(ep.clone());

    // Accept loop.
    let (n, e) = (node.clone(), ep.clone());
    tokio::spawn(async move {
        while let Some(incoming) = e.accept().await {
            let n = n.clone();
            tokio::spawn(async move {
                let Ok(conn) = incoming.await else { return };
                if conn.alpn() != ALPN {
                    return;
                }
                let label = format!("iroh:{}", conn.remote_id().fmt_short());
                let Ok((send, recv)) = conn.accept_bi().await else { return };
                NetworkNode::handle_link(n, recv, send, false, label);
                // The connection must outlive its stream.
                conn.closed().await;
            });
        }
    });

    // Reconnect loop: teammates met before (on the LAN or via a ticket) are
    // re-dialed by key, wherever they are now. This is what survives IP
    // changes, network switches and laptops waking up.
    let n = node.clone();
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(RECONNECT_EVERY).await;
            for id in n.known_iroh_peers().await {
                if n.has_iroh_link(&id).await {
                    continue;
                }
                let n2 = n.clone();
                tokio::spawn(async move {
                    if let Err(e) = dial_id(n2, &id).await {
                        log::debug!("re-dial {id}: {e}");
                    }
                });
            }
        }
    });
    Ok(ep)
}

pub fn encode_ticket(addr: &EndpointAddr) -> String {
    let json = serde_json::to_vec(addr).unwrap_or_default();
    format!("{TICKET_PREFIX}{}", base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(json))
}

pub fn decode_ticket(ticket: &str) -> anyhow::Result<EndpointAddr> {
    let body = ticket
        .trim()
        .strip_prefix(TICKET_PREFIX)
        .ok_or_else(|| anyhow::anyhow!("not a 0G connection ticket"))?;
    let json = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(body)?;
    Ok(serde_json::from_slice(&json)?)
}

/// This device's connection ticket: its key plus how to reach it right now
/// (relay URL and direct addresses), and whether it includes a relay yet.
/// Without a relay the ticket only works where a direct path exists; on some
/// networks reaching the first relay takes ~25 s after startup (measured on a
/// campus network without IPv6), so callers should refresh until it does.
pub async fn my_ticket_status(node: &NetworkNode) -> Option<(String, bool)> {
    let ep = node.iroh.read().await.clone()?;
    let _ = tokio::time::timeout(Duration::from_secs(5), ep.online()).await;
    let addr = ep.addr();
    let has_relay = addr.relay_urls().next().is_some();
    Some((encode_ticket(&addr), has_relay))
}

#[cfg_attr(not(test), allow(dead_code))]
pub async fn my_ticket(node: &NetworkNode) -> Option<String> {
    my_ticket_status(node).await.map(|(t, _)| t)
}

pub async fn my_id(node: &NetworkNode) -> Option<String> {
    node.iroh.read().await.as_ref().map(|e| e.id().to_string())
}

pub async fn dial_ticket(node: Arc<NetworkNode>, ticket: &str) -> anyhow::Result<()> {
    dial(node, decode_ticket(ticket)?).await
}

/// Dial by key alone; the address is looked up (n0 DNS by default).
pub async fn dial_id(node: Arc<NetworkNode>, id: &str) -> anyhow::Result<()> {
    let id: EndpointId = id.parse().map_err(|e| anyhow::anyhow!("bad endpoint id: {e}"))?;
    dial(node, EndpointAddr::from(id)).await
}

async fn dial(node: Arc<NetworkNode>, addr: EndpointAddr) -> anyhow::Result<()> {
    let ep = node
        .iroh
        .read()
        .await
        .clone()
        .ok_or_else(|| anyhow::anyhow!("cross-network links are not running"))?;
    if addr.id == ep.id() {
        anyhow::bail!("that is this device's own ticket");
    }
    let conn = tokio::time::timeout(DIAL_TIMEOUT, ep.connect(addr, ALPN))
        .await
        .map_err(|_| anyhow::anyhow!("no route to the peer within {}s", DIAL_TIMEOUT.as_secs()))??;
    let (send, recv) = conn.open_bi().await?;
    let label = format!("iroh:{}", conn.remote_id().fmt_short());
    NetworkNode::handle_link(node, recv, send, true, label);
    tokio::spawn(async move {
        conn.closed().await;
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ticket_round_trip() {
        let id = SecretKey::from_bytes(&[7u8; 32]).public();
        let addr = EndpointAddr::from(id)
            .with_relay_url("https://relay.example.org./".parse().unwrap())
            .with_ip_addr("192.168.1.20:4433".parse().unwrap());
        let t = encode_ticket(&addr);
        assert!(t.starts_with(TICKET_PREFIX));
        assert_eq!(decode_ticket(&t).unwrap(), addr);
        assert!(decode_ticket("192.168.1.2:4000").is_err());
        assert!(decode_ticket("0g1-!!!").is_err());
    }
}
