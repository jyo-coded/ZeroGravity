//! The peer mesh: discovery, encrypted links, and message routing.
//!
//! This module moves messages; it does not touch the workspace. File contents
//! are the sync engine's job (`crate::sync`), which receives its own messages
//! over these links. Keeping the two apart is what lets the engine be tested on
//! its own and lets other transports carry the same links later.
//!
//! Link lifecycle (any byte stream: a TCP socket today):
//!   1. Both ends send a sealed `Handshake` carrying the workspace hash and the
//!      protocol version. Wrong passphrase → the first frame fails to decrypt.
//!   2. A link is registered under the remote peer id. If one already exists,
//!      both ends keep the SAME one by a deterministic rule (see `prefer`), so
//!      simultaneous dials and reconnects can no longer leave each side holding
//!      a different, half-dead link.
//!   3. While idle, `Ping` every 15 s; no frame for 45 s means the link is dead
//!      (a sleeping laptop, a dropped Wi-Fi) and it is torn down, so the peer
//!      can reconnect instead of being stuck behind a zombie.

use chacha20poly1305::{
    aead::{Aead, KeyInit},
    XChaCha20Poly1305, XNonce,
};
use log::{info, warn};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::PathBuf;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::{mpsc, watch, Mutex, RwLock};

use crate::sync::{SyncHandle, SyncMessage};
use crate::types::{ChangelogEntry, UserIdentity};

const DISCOVERY_PORT: u16 = 47000;
const MAX_MESSAGE_SIZE: usize = 16 * 1024 * 1024;
/// Bumped whenever peers on different builds could misread each other. Version
/// 1 was the event-only sync (FileUpdate/SyncFile); mixing it with the index
/// sync would let an old peer write files without the new safety checks.
pub const PROTOCOL_VERSION: u32 = 2;
#[cfg(not(test))]
const PING_EVERY: Duration = Duration::from_secs(15);
#[cfg(not(test))]
const DEAD_AFTER: Duration = Duration::from_secs(45);
// Same mechanism, observable within a test run.
#[cfg(test)]
const PING_EVERY: Duration = Duration::from_secs(1);
#[cfg(test)]
const DEAD_AFTER: Duration = Duration::from_secs(3);
const DIAL_TIMEOUT: Duration = Duration::from_secs(5);
/// A peer whose channel stays full this long is not draining: drop the link.
const SEND_TIMEOUT: Duration = Duration::from_secs(5);
const REJECT_BACKOFF: Duration = Duration::from_secs(60);

/// What the mesh needs from its host application.
pub trait NetHost: Send + Sync + 'static {
    fn emit(&self, event: &str, payload: serde_json::Value);
    /// A teammate's ledger entry (attribution metadata only; content arrives
    /// through the sync engine).
    fn ledger_entry(&self, entry: ChangelogEntry);
}

/// The workspace id peers must share: SHA-256 of the invite code.
pub fn workspace_id(invite_code: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(invite_code.as_bytes());
    format!("{:x}", hasher.finalize())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PeerInfo {
    pub id: String,
    pub username: String,
    pub avatar_color: String,
    pub status: String,
    #[serde(default)]
    pub is_self: bool,
}

#[derive(Serialize, Deserialize, Debug)]
pub struct DiscoveryPacket {
    pub invite_hash: String,
    pub tcp_port: u16,
    pub username: String,
    pub id: String,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(tag = "type", content = "payload")]
pub enum NetworkMessage {
    Handshake {
        id: String,
        username: String,
        avatar_color: String,
        invite_hash: String,
        /// Absent (0) from builds before protocol 2.
        #[serde(default)]
        proto: u32,
        /// Chosen by the dialing side, increasing over time: identifies this
        /// link so both ends agree which of two duplicate links to keep.
        #[serde(default)]
        link: u64,
        /// This device's iroh key, so the peer can find it again from any
        /// network later. Absent when cross-network links are off.
        #[serde(default)]
        iroh: Option<String>,
    },
    PeerStatus {
        id: String,
        status: String, // "idle" | "writing" | "reviewing"
        current_file: Option<String>,
    },
    /// A teammate's changelog entry: who changed what, with which model. The
    /// file content itself travels through `Sync`.
    Ledger { entry: ChangelogEntry },
    /// Workspace sync protocol (see `crate::sync::protocol`).
    Sync { msg: SyncMessage },
    /// Opaque CRDT relay. `doc` = file path, `kind` = update|request|state|cursor,
    /// `data` = base64 payload. Never interpreted here.
    Crdt { doc: String, kind: String, data: String },
    Chat {
        username: String,
        color: String,
        text: String,
        ts: String,
    },
    Ping,
}

#[derive(Clone)]
pub struct Conn {
    pub id: u64,
    pub tx: mpsc::Sender<NetworkMessage>,
    /// True if we dialed this link.
    pub outbound: bool,
    pub link: u64,
    /// The peer's iroh key, if it has one.
    pub iroh_id: Option<String>,
    shutdown: watch::Sender<bool>,
}

impl Conn {
    fn close(&self) {
        let _ = self.shutdown.send(true);
    }
}

pub struct NetworkNode {
    pub peer_id: String,
    pub invite_hash: RwLock<String>,
    pub identity: RwLock<Option<UserIdentity>>,
    /// The active link per remote peer id.
    pub connections: RwLock<HashMap<String, Conn>>,
    pub peer_info: RwLock<HashMap<String, PeerInfo>>,
    /// Every frame is XChaCha20-Poly1305 sealed with this cipher, keyed by
    /// Argon2id(passphrase, salt = H(invite code)).
    pub frame_cipher: RwLock<Option<XChaCha20Poly1305>>,
    pub tcp_port: RwLock<u16>,
    /// Sockets are bound once per process; `start` runs again on every project
    /// switch (and twice per mount under React StrictMode).
    pub sockets_bound: RwLock<bool>,
    host: RwLock<Option<Arc<dyn NetHost>>>,
    sync: RwLock<Option<SyncHandle>>,
    next_conn: AtomicU64,
    dialing: Mutex<HashSet<String>>,
    rejected: Mutex<HashMap<String, Instant>>,
    /// Cross-network endpoint (crate::iroh_link), when running.
    pub iroh: RwLock<Option<iroh::Endpoint>>,
    /// Peers' iroh keys per workspace, persisted so they can be re-dialed.
    known: Mutex<KnownPeers>,
    /// LAN broadcast discovery on/off (tests turn it off to isolate a transport).
    pub lan_discovery: AtomicBool,
}

#[derive(Default)]
struct KnownPeers {
    path: Option<PathBuf>,
    by_workspace: HashMap<String, BTreeSet<String>>,
}

fn derive_frame_cipher(invite_code: &str, passphrase: &str) -> Option<XChaCha20Poly1305> {
    let mut hasher = Sha256::new();
    hasher.update(b"0g-net-v1:");
    hasher.update(invite_code.as_bytes());
    let salt = hasher.finalize();
    let mut key = [0u8; 32];
    argon2::Argon2::default()
        .hash_password_into(passphrase.as_bytes(), &salt, &mut key)
        .ok()?;
    Some(XChaCha20Poly1305::new((&key).into()))
}

/// Frame layout on the wire: [random 24-byte nonce][ciphertext+tag].
fn seal(cipher: &Option<XChaCha20Poly1305>, plain: &[u8]) -> Vec<u8> {
    match cipher {
        Some(c) => {
            let nonce: [u8; 24] = rand::random();
            match c.encrypt(XNonce::from_slice(&nonce), plain) {
                Ok(ct) => {
                    let mut out = Vec::with_capacity(24 + ct.len());
                    out.extend_from_slice(&nonce);
                    out.extend_from_slice(&ct);
                    out
                }
                Err(_) => Vec::new(),
            }
        }
        None => plain.to_vec(),
    }
}

fn open(cipher: &Option<XChaCha20Poly1305>, framed: &[u8]) -> Option<Vec<u8>> {
    match cipher {
        Some(c) => {
            if framed.len() < 25 {
                return None;
            }
            let (nonce, ct) = framed.split_at(24);
            c.decrypt(XNonce::from_slice(nonce), ct).ok()
        }
        None => Some(framed.to_vec()),
    }
}

async fn write_frame<W: AsyncWrite + Unpin>(
    w: &mut W,
    cipher: &Option<XChaCha20Poly1305>,
    msg: &NetworkMessage,
) -> std::io::Result<()> {
    let data = serde_json::to_vec(msg).map_err(std::io::Error::other)?;
    let payload = seal(cipher, &data);
    w.write_all(&(payload.len() as u32).to_be_bytes()).await?;
    w.write_all(&payload).await
}

enum Frame {
    Msg(NetworkMessage),
    /// Decrypted but not understood (newer/older message type): skipped.
    Unknown,
    BadCrypto,
}

async fn read_frame<R: AsyncRead + Unpin>(
    r: &mut R,
    cipher: &Option<XChaCha20Poly1305>,
) -> std::io::Result<Frame> {
    let mut len = [0u8; 4];
    r.read_exact(&mut len).await?;
    let len = u32::from_be_bytes(len) as usize;
    if len > MAX_MESSAGE_SIZE {
        return Err(std::io::Error::other("oversized frame"));
    }
    let mut buf = vec![0u8; len];
    r.read_exact(&mut buf).await?;
    let Some(plain) = open(cipher, &buf) else { return Ok(Frame::BadCrypto) };
    Ok(match serde_json::from_slice(&plain) {
        Ok(m) => Frame::Msg(m),
        Err(_) => Frame::Unknown,
    })
}

/// Which of two links to the same peer survives. Both ends evaluate this on
/// the same two links and reach the same answer:
///   * links dialed by different sides → keep the one dialed by the smaller id;
///   * both dialed by the same side (a reconnect) → keep the newer one, whose
///     `link` stamp is larger (the old one is most likely a zombie).
fn prefer(self_id: &str, peer_id: &str, new: &Conn, existing: &Conn) -> bool {
    let dialer = |c: &Conn| if c.outbound { self_id } else { peer_id };
    let (dn, de) = (dialer(new), dialer(existing));
    if dn != de {
        return dn < de;
    }
    new.link > existing.link
}

impl Default for NetworkNode {
    fn default() -> Self {
        Self::new()
    }
}

impl NetworkNode {
    pub fn new() -> Self {
        Self {
            peer_id: format!("peer_{}", uuid::Uuid::new_v4()),
            invite_hash: RwLock::new(String::new()),
            identity: RwLock::new(None),
            connections: RwLock::new(HashMap::new()),
            peer_info: RwLock::new(HashMap::new()),
            frame_cipher: RwLock::new(None),
            tcp_port: RwLock::new(0),
            sockets_bound: RwLock::new(false),
            host: RwLock::new(None),
            sync: RwLock::new(None),
            next_conn: AtomicU64::new(1),
            dialing: Mutex::new(HashSet::new()),
            rejected: Mutex::new(HashMap::new()),
            iroh: RwLock::new(None),
            known: Mutex::new(KnownPeers::default()),
            lan_discovery: AtomicBool::new(true),
        }
    }

    /// Load (and from now on persist) the known-peers file.
    pub async fn set_known_peers_file(&self, path: PathBuf) {
        let mut k = self.known.lock().await;
        if let Ok(data) = std::fs::read_to_string(&path) {
            if let Ok(map) = serde_json::from_str(&data) {
                k.by_workspace = map;
            }
        }
        k.path = Some(path);
    }

    async fn remember_iroh(&self, workspace: &str, id: &str) {
        let mut k = self.known.lock().await;
        if k.by_workspace.entry(workspace.to_string()).or_default().insert(id.to_string()) {
            if let Some(p) = k.path.clone() {
                if let Ok(json) = serde_json::to_string_pretty(&k.by_workspace) {
                    let _ = std::fs::write(p, json);
                }
            }
        }
    }

    /// iroh keys of teammates in the current workspace.
    pub async fn known_iroh_peers(&self) -> Vec<String> {
        let ws = self.invite_hash.read().await.clone();
        let own = self.iroh.read().await.as_ref().map(|e| e.id().to_string());
        self.known
            .lock()
            .await
            .by_workspace
            .get(&ws)
            .map(|s| s.iter().filter(|id| Some(*id) != own.as_ref()).cloned().collect())
            .unwrap_or_default()
    }

    pub async fn has_iroh_link(&self, id: &str) -> bool {
        self.connections.read().await.values().any(|c| c.iroh_id.as_deref() == Some(id))
    }

    async fn emit(&self, event: &str, payload: serde_json::Value) {
        if let Some(h) = self.host.read().await.as_ref() {
            h.emit(event, payload);
        }
    }

    /// Join (or switch to) a workspace and make sure the sockets are up.
    pub async fn start(
        node: Arc<NetworkNode>,
        host: Arc<dyn NetHost>,
        invite_code: &str,
        passphrase: &str,
        identity: UserIdentity,
    ) -> anyhow::Result<()> {
        let hash = workspace_id(invite_code);
        *node.host.write().await = Some(host);

        // A different workspace: every existing link belongs to the old one.
        // Leaving them up would route the old team's traffic into the new
        // project (links keep the key they were opened with).
        let previous = node.invite_hash.read().await.clone();
        if !previous.is_empty() && previous != hash {
            node.disconnect_all().await;
        }
        *node.invite_hash.write().await = hash;
        *node.identity.write().await = Some(identity);
        *node.frame_cipher.write().await = derive_frame_cipher(invite_code, passphrase);

        {
            let mut bound = node.sockets_bound.write().await;
            if *bound {
                info!("P2P network already running — refreshed session keys only");
                return Ok(());
            }
            *bound = true;
        }

        let listener = TcpListener::bind("0.0.0.0:0").await?;
        let tcp_port = listener.local_addr()?.port();
        *node.tcp_port.write().await = tcp_port;
        info!("P2P network started. TCP bound to {}", tcp_port);

        let n = node.clone();
        tokio::spawn(async move {
            loop {
                if let Ok((stream, addr)) = listener.accept().await {
                    let _ = stream.set_nodelay(true);
                    let (r, w) = stream.into_split();
                    NetworkNode::handle_link(n.clone(), r, w, false, addr.to_string());
                }
            }
        });

        if !node.lan_discovery.load(Ordering::SeqCst) {
            return Ok(());
        }
        // Discovery broadcast (LAN only — see docs/SYNC.md for its limits).
        let udp = UdpSocket::bind("0.0.0.0:0").await?;
        udp.set_broadcast(true)?;
        let bcast = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(255, 255, 255, 255), DISCOVERY_PORT));
        let n = node.clone();
        tokio::spawn(async move {
            loop {
                let hash = n.invite_hash.read().await.clone();
                if !hash.is_empty() {
                    let username = n
                        .identity
                        .read()
                        .await
                        .as_ref()
                        .map(|i| i.username.clone())
                        .unwrap_or_else(|| "Unknown".into());
                    let packet = DiscoveryPacket { invite_hash: hash, tcp_port, username, id: n.peer_id.clone() };
                    if let Ok(data) = serde_json::to_vec(&packet) {
                        let _ = udp.send_to(&data, &bcast).await;
                    }
                }
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
        });

        match UdpSocket::bind(SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, DISCOVERY_PORT))).await {
            Ok(listen) => {
                let n = node.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    loop {
                        let Ok((len, addr)) = listen.recv_from(&mut buf).await else { continue };
                        let Ok(p) = serde_json::from_slice::<DiscoveryPacket>(&buf[..len]) else { continue };
                        if p.id == n.peer_id || p.invite_hash != *n.invite_hash.read().await {
                            continue;
                        }
                        let ip = addr.ip().to_string();
                        // Both sides dial; `prefer` keeps exactly one link. The old
                        // "only the smaller id dials" rule deadlocked whenever only
                        // the larger id could hear the other's broadcast.
                        if n.connections.read().await.contains_key(&p.id) {
                            continue;
                        }
                        {
                            let r = n.rejected.lock().await;
                            let recent = |k: &str| r.get(k).is_some_and(|t| t.elapsed() < REJECT_BACKOFF);
                            if recent(&p.id) || recent(&ip) {
                                continue;
                            }
                        }
                        if !n.dialing.lock().await.insert(p.id.clone()) {
                            continue;
                        }
                        let target = SocketAddr::new(addr.ip(), p.tcp_port);
                        let n2 = n.clone();
                        tokio::spawn(async move {
                            if let Ok(Ok(stream)) = tokio::time::timeout(DIAL_TIMEOUT, TcpStream::connect(target)).await {
                                let _ = stream.set_nodelay(true);
                                let (r, w) = stream.into_split();
                                NetworkNode::handle_link(n2.clone(), r, w, true, target.to_string());
                            }
                            // Allow a retry later (registration, or the next broadcast).
                            tokio::time::sleep(Duration::from_secs(3)).await;
                            n2.dialing.lock().await.remove(&p.id);
                        });
                    }
                });
            }
            Err(e) => {
                // Another 0G instance on this machine holds the port. Inbound
                // links and manual connect still work; tell the user why
                // automatic discovery won't.
                warn!("Could not bind UDP discovery port {}: {}", DISCOVERY_PORT, e);
                node.emit(
                    "peer_rejected",
                    serde_json::json!({ "reason": format!(
                        "LAN discovery unavailable (UDP {DISCOVERY_PORT} in use). Connect manually from the Team panel."
                    ) }),
                )
                .await;
            }
        }
        Ok(())
    }

    /// Dial a peer by address (manual connect across subnets or networks).
    pub async fn connect_to(node: Arc<NetworkNode>, addr: &str) -> anyhow::Result<()> {
        let stream = tokio::time::timeout(DIAL_TIMEOUT, TcpStream::connect(addr))
            .await
            .map_err(|_| anyhow::anyhow!("timed out after {}s (unreachable, or blocked by a firewall)", DIAL_TIMEOUT.as_secs()))??;
        let _ = stream.set_nodelay(true);
        let (r, w) = stream.into_split();
        NetworkNode::handle_link(node, r, w, true, addr.to_string());
        Ok(())
    }

    /// Run one link over any byte stream until it dies.
    pub fn handle_link<R, W>(node: Arc<NetworkNode>, mut read: R, mut write: W, outbound: bool, label: String)
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        tokio::spawn(async move {
            let conn_id = node.next_conn.fetch_add(1, Ordering::SeqCst);
            let cipher = node.frame_cipher.read().await.clone();
            let workspace = node.invite_hash.read().await.clone();
            let ident = node.identity.read().await.clone().unwrap_or(UserIdentity {
                username: "Guest".into(),
                avatar_color: "#eee".into(),
            });
            let link = if outbound {
                chrono::Utc::now().timestamp_nanos_opt().unwrap_or(1).max(1) as u64
            } else {
                0
            };
            let my_iroh = node.iroh.read().await.as_ref().map(|e| e.id().to_string());
            let hs = NetworkMessage::Handshake {
                id: node.peer_id.clone(),
                username: ident.username.clone(),
                avatar_color: ident.avatar_color.clone(),
                invite_hash: workspace.clone(),
                proto: PROTOCOL_VERSION,
                link,
                iroh: my_iroh,
            };
            if write_frame(&mut write, &cipher, &hs).await.is_err() {
                return;
            }

            let (tx, mut rx) = mpsc::channel::<NetworkMessage>(256);
            let (shutdown, mut stop_w) = watch::channel(false);
            let mut stop_r = shutdown.subscribe();

            // Writer: drains the queue, pings when idle.
            let cipher_w = cipher.clone();
            let writer = tokio::spawn(async move {
                loop {
                    tokio::select! {
                        _ = stop_w.changed() => break,
                        next = tokio::time::timeout(PING_EVERY, rx.recv()) => {
                            let msg = match next {
                                Ok(Some(m)) => m,
                                Ok(None) => break,
                                Err(_) => NetworkMessage::Ping,
                            };
                            if write_frame(&mut write, &cipher_w, &msg).await.is_err() {
                                break;
                            }
                        }
                    }
                }
                let _ = write.shutdown().await;
            });

            // Reader: the link's state machine.
            let mut peer: Option<String> = None;
            let mut first = true;
            loop {
                let frame = tokio::select! {
                    _ = stop_r.changed() => break,
                    f = tokio::time::timeout(DEAD_AFTER, read_frame(&mut read, &cipher)) => f,
                };
                let msg = match frame {
                    Err(_) => {
                        info!("Link {label} silent for {}s — closing", DEAD_AFTER.as_secs());
                        break;
                    }
                    Ok(Err(_)) => break,
                    Ok(Ok(Frame::BadCrypto)) => {
                        if first {
                            // Keyed by IP: an inbound redial arrives from a new port each time.
                            let ip = label.rsplit_once(':').map(|(ip, _)| ip).unwrap_or(&label);
                            node.reject(ip, "Could not decrypt this peer: the passphrase differs, or it belongs to another workspace.").await;
                        }
                        break;
                    }
                    Ok(Ok(Frame::Unknown)) => continue,
                    Ok(Ok(Frame::Msg(m))) => m,
                };
                first = false;

                match msg {
                    NetworkMessage::Handshake { id, username, avatar_color, invite_hash, proto, link: their_link, iroh: their_iroh } => {
                        if peer.is_some() {
                            continue;
                        }
                        if invite_hash != workspace || invite_hash != *node.invite_hash.read().await {
                            node.reject(&id, "Peer is in a different workspace.").await;
                            break;
                        }
                        if proto != PROTOCOL_VERSION {
                            node.reject(
                                &id,
                                &format!("{username} runs an incompatible 0G build (protocol {proto}, this build {PROTOCOL_VERSION}). Both of you need the same version."),
                            )
                            .await;
                            break;
                        }
                        if id == node.peer_id {
                            break; // our own broadcast looped back
                        }
                        let conn = Conn {
                            id: conn_id,
                            tx: tx.clone(),
                            outbound,
                            link: if outbound { link } else { their_link },
                            iroh_id: their_iroh.clone(),
                            shutdown: shutdown.clone(),
                        };
                        let info = PeerInfo {
                            id: id.clone(),
                            username,
                            avatar_color,
                            status: "idle".into(),
                            is_self: false,
                        };
                        if !node.register(id.clone(), conn, info).await {
                            break; // the other link to this peer was preferred
                        }
                        if let Some(key) = their_iroh.as_deref().filter(|k| k.len() <= 128) {
                            node.remember_iroh(&workspace, key).await;
                        }
                        peer = Some(id);
                    }
                    // Nothing else is accepted before the handshake.
                    _ if peer.is_none() => {}
                    NetworkMessage::Sync { msg } => {
                        if let Some(s) = node.sync.read().await.as_ref() {
                            s.message(conn_id, msg);
                        }
                    }
                    NetworkMessage::Ledger { entry } => {
                        if let Some(h) = node.host.read().await.as_ref() {
                            h.ledger_entry(entry);
                        }
                    }
                    NetworkMessage::PeerStatus { id, status, current_file } => {
                        if let Some(p) = node.peer_info.write().await.get_mut(&id) {
                            p.status = status.clone();
                        }
                        node.emit(
                            "peer_status",
                            serde_json::json!({ "id": id, "status": status, "current_file": current_file }),
                        )
                        .await;
                    }
                    NetworkMessage::Crdt { doc, kind, data } => {
                        node.emit(
                            "crdt_message",
                            serde_json::json!({ "doc": doc, "kind": kind, "data": data, "from": peer }),
                        )
                        .await;
                    }
                    NetworkMessage::Chat { username, color, text, ts } => {
                        node.emit(
                            "chat_message",
                            serde_json::json!({ "username": username, "color": color, "text": text, "ts": ts, "from": peer }),
                        )
                        .await;
                    }
                    NetworkMessage::Ping => {}
                }
            }

            let _ = shutdown.send(true);
            let _ = writer.await;
            if let Some(id) = peer {
                node.unregister(&id, conn_id).await;
            }
        });
    }

    /// Record a refusal (shown to the user) and back off re-dialing that peer.
    async fn reject(&self, who: &str, reason: &str) {
        let mut r = self.rejected.lock().await;
        let fresh = r.get(who).map_or(true, |t| t.elapsed() >= REJECT_BACKOFF);
        r.insert(who.to_string(), Instant::now());
        drop(r);
        warn!("Rejected link {who}: {reason}");
        if fresh {
            self.emit("peer_rejected", serde_json::json!({ "reason": reason })).await;
        }
    }

    /// Make `conn` the link for `peer_id`, unless an existing link is preferred.
    async fn register(&self, peer_id: String, conn: Conn, info: PeerInfo) -> bool {
        let replaced = {
            let mut conns = self.connections.write().await;
            let replaced = match conns.get(&peer_id) {
                Some(existing) if existing.id != conn.id => {
                    if !prefer(&self.peer_id, &peer_id, &conn, existing) {
                        return false;
                    }
                    Some(existing.clone())
                }
                _ => None,
            };
            conns.insert(peer_id.clone(), conn.clone());
            replaced
        };
        let sync = self.sync.read().await.clone();
        if let Some(old) = replaced {
            info!("Replacing link to {peer_id} (conn {} → {})", old.id, conn.id);
            old.close();
            if let Some(s) = &sync {
                s.peer_down(old.id);
            }
        }
        self.peer_info.write().await.insert(peer_id.clone(), info.clone());
        self.emit("peer_joined", serde_json::to_value(&info).unwrap_or_default()).await;
        if let Some(s) = &sync {
            attach_sync(s, &conn);
        }
        true
    }

    /// Remove a link — but only if it is still the registered one. A link that
    /// lost to a newer one must not take the newer one down with it.
    async fn unregister(&self, peer_id: &str, conn_id: u64) {
        let removed = {
            let mut conns = self.connections.write().await;
            match conns.get(peer_id) {
                Some(c) if c.id == conn_id => conns.remove(peer_id),
                _ => None,
            }
        };
        if removed.is_some() {
            self.peer_info.write().await.remove(peer_id);
            if let Some(s) = self.sync.read().await.as_ref() {
                s.peer_down(conn_id);
            }
            self.emit("peer_left", serde_json::json!({ "id": peer_id })).await;
        }
    }

    async fn disconnect_all(&self) {
        let conns: Vec<(String, Conn)> = self.connections.write().await.drain().collect();
        self.peer_info.write().await.clear();
        let sync = self.sync.read().await.clone();
        for (id, c) in conns {
            c.close();
            if let Some(s) = &sync {
                s.peer_down(c.id);
            }
            self.emit("peer_left", serde_json::json!({ "id": id })).await;
        }
    }

    /// Attach (or detach) the workspace sync engine. Existing links are handed
    /// to the new engine so a workspace opened after peers connected still syncs.
    pub async fn set_sync(&self, handle: Option<SyncHandle>) {
        *self.sync.write().await = handle.clone();
        if let Some(h) = handle {
            for c in self.connections.read().await.values() {
                attach_sync(&h, c);
            }
        }
    }

    /// Ask the sync engine to look at paths now (instead of waiting for the
    /// file watcher). Called after every write the app itself makes.
    async fn hint_sync(&self, paths: Vec<String>) {
        if let Some(s) = self.sync.read().await.as_ref() {
            s.local_changed(paths, true);
        }
    }

    /// Send to every peer without holding the registry lock while waiting, and
    /// drop any peer that has stopped draining its queue.
    async fn broadcast(&self, msg: NetworkMessage) {
        let targets: Vec<Conn> = self.connections.read().await.values().cloned().collect();
        for c in targets {
            match tokio::time::timeout(SEND_TIMEOUT, c.tx.send(msg.clone())).await {
                Ok(Ok(())) => {}
                Ok(Err(_)) => {}
                Err(_) => {
                    warn!("Peer link {} not draining — closing it", c.id);
                    c.close();
                }
            }
        }
    }

    /// A local write was committed: tell peers who made it (ledger) and let
    /// the sync engine pick up the content.
    pub async fn broadcast_update(&self, entry: ChangelogEntry, _new_content: String) {
        let file = entry.file.clone();
        self.broadcast(NetworkMessage::Ledger { entry }).await;
        self.hint_sync(vec![file]).await;
    }

    pub async fn broadcast_delete(&self, entry: ChangelogEntry) {
        let file = entry.file.clone();
        self.broadcast(NetworkMessage::Ledger { entry }).await;
        self.hint_sync(vec![file]).await;
    }

    pub async fn broadcast_rename(&self, entry: ChangelogEntry, from: String, to: String) {
        self.broadcast(NetworkMessage::Ledger { entry }).await;
        self.hint_sync(vec![from, to]).await;
    }

    pub async fn broadcast_crdt(&self, doc: String, kind: String, data: String) {
        self.broadcast(NetworkMessage::Crdt { doc, kind, data }).await;
    }

    pub async fn broadcast_chat(&self, username: String, color: String, text: String, ts: String) {
        self.broadcast(NetworkMessage::Chat { username, color, text, ts }).await;
    }

    pub async fn broadcast_status(&self, self_id: &str, status: &str, current_file: Option<String>) {
        self.broadcast(NetworkMessage::PeerStatus {
            id: self_id.to_string(),
            status: status.to_string(),
            current_file,
        })
        .await;
    }
}

/// Give the engine a way to talk on this link. The forwarder ends by itself
/// when either the link or the engine goes away.
fn attach_sync(sync: &SyncHandle, conn: &Conn) {
    let (out_tx, mut out_rx) = tokio::sync::mpsc::unbounded_channel::<SyncMessage>();
    let link = conn.tx.clone();
    tokio::spawn(async move {
        while let Some(msg) = out_rx.recv().await {
            if link.send(NetworkMessage::Sync { msg }).await.is_err() {
                break;
            }
        }
    });
    sync.peer_up(conn.id, out_tx);
}

#[cfg(test)]
#[path = "network_tests.rs"]
mod network_tests;
