//! Mesh + sync end to end: real NetworkNodes over real loopback TCP, with the
//! real handshake and frame cipher, each driving a real sync engine on its own
//! folder. These are the baseline-reproduction scenarios re-run on the new
//! design, plus the connection failure modes.

use super::*;
use crate::sync::{self, SyncConfig};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex as StdMutex;

#[derive(Default)]
struct TestHost {
    events: StdMutex<Vec<(String, serde_json::Value)>>,
    ledger: StdMutex<Vec<ChangelogEntry>>,
}

impl NetHost for TestHost {
    fn emit(&self, event: &str, payload: serde_json::Value) {
        self.events.lock().unwrap().push((event.to_string(), payload));
    }
    fn ledger_entry(&self, entry: ChangelogEntry) {
        self.ledger.lock().unwrap().push(entry);
    }
}

impl TestHost {
    fn has(&self, event: &str, needle: &str) -> bool {
        self.events
            .lock()
            .unwrap()
            .iter()
            .any(|(e, p)| e == event && p.to_string().contains(needle))
    }
}

struct Peer {
    node: Arc<NetworkNode>,
    host: Arc<TestHost>,
    root: PathBuf,
    sync: SyncHandle,
}

impl Drop for Peer {
    fn drop(&mut self) {
        self.sync.shutdown();
    }
}

fn scratch(tag: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!("0g-net-{tag}-{}", uuid::Uuid::new_v4().simple()));
    fs::create_dir_all(&p).unwrap();
    p
}

fn put(root: &Path, rel: &str, body: &[u8]) {
    let f = root.join(rel);
    fs::create_dir_all(f.parent().unwrap()).unwrap();
    fs::write(f, body).unwrap();
}

fn read(root: &Path, rel: &str) -> Option<Vec<u8>> {
    fs::read(root.join(rel)).ok()
}

fn tree(root: &Path) -> BTreeMap<String, Option<Vec<u8>>> {
    let mut out = BTreeMap::new();
    for e in walkdir::WalkDir::new(root).min_depth(1).into_iter().flatten() {
        let rel = e.path().strip_prefix(root).unwrap().to_string_lossy().replace('\\', "/");
        if rel == ".0g" || rel.starts_with(".0g/") {
            continue;
        }
        let body = if e.file_type().is_file() { fs::read(e.path()).ok() } else { None };
        out.insert(rel, body);
    }
    out
}

async fn peer(invite: &str, pass: &str, name: &str, device: &str, root: PathBuf) -> Peer {
    let node = Arc::new(NetworkNode::new());
    let host = Arc::new(TestHost::default());
    NetworkNode::start(
        node.clone(),
        host.clone(),
        invite,
        pass,
        UserIdentity { username: name.into(), avatar_color: "#0cf".into() },
    )
    .await
    .unwrap();
    let handle = sync::start(
        SyncConfig {
            root: root.clone(),
            device: device.into(),
            device_name: name.into(),
            workspace: workspace_id(invite),
            watch: false,
            rescan_every: Duration::from_secs(3600),
        },
        {
            let h = host.clone();
            Arc::new(move |e| h.emit("sync", serde_json::json!(format!("{e:?}"))))
        },
    )
    .unwrap();
    node.set_sync(Some(handle.clone())).await;
    Peer { node, host, root, sync: handle }
}

async fn connect(from: &Peer, to: &Peer) {
    let port = *to.node.tcp_port.read().await;
    NetworkNode::connect_to(from.node.clone(), &format!("127.0.0.1:{port}")).await.unwrap();
}

async fn links(p: &Peer) -> usize {
    p.node.connections.read().await.len()
}

async fn wait_until<F, Fut>(what: &str, secs: u64, mut ok: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let deadline = Instant::now() + Duration::from_secs(secs);
    while !ok().await {
        assert!(Instant::now() < deadline, "timed out waiting for: {what}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn settled(p: &Peer) -> bool {
    p.sync.snapshot(Duration::from_secs(5)).map(|s| s.pending == 0 && s.inflight == 0).unwrap_or(false)
}

async fn converge(a: &Peer, b: &Peer) {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if settled(a) && settled(b) && tree(&a.root) == tree(&b.root) {
            return;
        }
        if Instant::now() > deadline {
            for (n, p) in [("A", a), ("B", b)] {
                eprintln!("--- {n}: links={} tree={:?}", links(p).await, tree(&p.root).keys().collect::<Vec<_>>());
                eprintln!("    snapshot={:?}", p.sync.snapshot(Duration::from_secs(5)));
                eprintln!("    events={:?}", p.host.events.lock().unwrap());
            }
            panic!("timed out waiting for: folders identical");
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn invite() -> String {
    // Unique per test: all test nodes broadcast on the same LAN port.
    format!("T{}", &uuid::Uuid::new_v4().simple().to_string()[..7]).to_uppercase()
}

// ── Baseline scenario R1: two different pre-existing trees ──────────────────

#[tokio::test(flavor = "multi_thread")]
async fn r1_preexisting_trees_now_merge_over_the_mesh() {
    let inv = invite();
    let ra = scratch("r1a");
    put(&ra, "src/a.rs", b"fn a() {}");
    put(&ra, "docs/guide/intro.md", b"# intro");
    let rb = scratch("r1b");
    put(&rb, "src/b.rs", b"fn b() {}");
    put(&rb, "notes/todo.txt", b"todo");
    let a = peer(&inv, "correct horse", "A", "aaaa000000000001", ra).await;
    let b = peer(&inv, "correct horse", "B", "bbbb000000000002", rb).await;
    connect(&b, &a).await;
    converge(&a, &b).await;
    for p in ["src/a.rs", "docs/guide/intro.md", "src/b.rs", "notes/todo.txt"] {
        assert!(read(&a.root, p).is_some() && read(&b.root, p).is_some(), "{p}");
    }
}

// ── R2: empty joiner receives the WHOLE project, dotfiles and binaries ──────

#[tokio::test(flavor = "multi_thread")]
async fn r2_empty_joiner_gets_dotfiles_lockfiles_and_binaries() {
    let inv = invite();
    let ra = scratch("r2a");
    put(&ra, "src/main.rs", b"fn main() {}");
    put(&ra, "src/deep/a/b/c.rs", b"// deep");
    put(&ra, ".gitignore", b"target/\n");
    put(&ra, ".github/workflows/ci.yml", b"on: push");
    put(&ra, "Cargo.lock", b"# lock");
    put(&ra, "assets/logo.png", &[0x89, b'P', b'N', b'G', 0, 0, 0xff]);
    put(&ra, "assets/font.woff2", &[0x77, 0x4f, 0x46, 0x32, 0x00, 0xff, 0xfe]);
    let a = peer(&inv, "pw-r2-xyz", "A", "aaaa000000000001", ra).await;
    let b = peer(&inv, "pw-r2-xyz", "B", "bbbb000000000002", scratch("r2b")).await;
    connect(&b, &a).await;
    converge(&a, &b).await;
    assert_eq!(tree(&b.root).values().filter(|v| v.is_some()).count(), 7, "all 7 files");
    assert_eq!(links(&a).await, 1, "exactly one link each side");
    assert_eq!(links(&b).await, 1);
}

// ── R3: changes made while a peer was offline are recovered ─────────────────

#[tokio::test(flavor = "multi_thread")]
async fn r3_offline_changes_are_recovered_on_connect() {
    let inv = invite();
    let (ra, rb) = (scratch("r3a"), scratch("r3b"));
    let a = peer(&inv, "pw-r3-xyz", "A", "aaaa000000000001", ra).await;
    let b = peer(&inv, "pw-r3-xyz", "B", "bbbb000000000002", rb).await;
    put(&a.root, "src/shared.rs", b"v1");
    a.sync.rescan();
    connect(&b, &a).await;
    converge(&a, &b).await;

    // b goes offline (its node stops talking), a keeps working.
    b.node.disconnect_all().await;
    wait_until("link down", 10, || async { links(&a).await == 0 }).await;
    put(&a.root, "src/shared.rs", b"v2 edited while B offline");
    put(&a.root, "src/new_while_offline.rs", b"new");
    a.sync.local_changed(vec!["src/shared.rs".into(), "src/new_while_offline.rs".into()], true);
    tokio::time::sleep(Duration::from_millis(300)).await;

    connect(&b, &a).await;
    converge(&a, &b).await;
    assert_eq!(read(&b.root, "src/shared.rs").unwrap(), b"v2 edited while B offline");
}

// ── R4: a save while connected arrives, with its ledger attribution ─────────

#[tokio::test(flavor = "multi_thread")]
async fn r4_live_save_arrives_with_ledger_entry() {
    let inv = invite();
    let a = peer(&inv, "pw-r4-xyz", "A", "aaaa000000000001", scratch("r4a")).await;
    let b = peer(&inv, "pw-r4-xyz", "B", "bbbb000000000002", scratch("r4b")).await;
    connect(&b, &a).await;
    wait_until("linked", 10, || async { links(&a).await == 1 && links(&b).await == 1 }).await;

    // What commit_write does: write the file, then broadcast_update.
    put(&a.root, "live.rs", b"saved in the editor");
    let entry = ChangelogEntry {
        id: "e-live".into(),
        file: "live.rs".into(),
        changed_by: "A".into(),
        model: "human".into(),
        timestamp: chrono::Utc::now(),
        summary: "Manual save".into(),
        affected_lines: vec![],
        affected_functions: vec![],
        previous_content: None,
        status: crate::types::EntryStatus::Committed,
        conflict_flag: false,
        session_id: None,
    };
    a.node.broadcast_update(entry, String::new()).await;
    wait_until("content", 10, || async { read(&b.root, "live.rs").is_some() }).await;
    assert!(b.host.ledger.lock().unwrap().iter().any(|e| e.id == "e-live"), "ledger entry relayed");
}

// ── Wrong passphrase: refused, reported, no files move ──────────────────────

#[tokio::test(flavor = "multi_thread")]
async fn wrong_passphrase_is_refused_and_reported() {
    let inv = invite();
    let ra = scratch("pwa");
    put(&ra, "secret.rs", b"not for you");
    let a = peer(&inv, "the right one", "A", "aaaa000000000001", ra).await;
    let b = peer(&inv, "the WRONG one", "B", "bbbb000000000002", scratch("pwb")).await;
    connect(&b, &a).await;
    wait_until("rejection reported", 10, || async {
        a.host.has("peer_rejected", "passphrase") || b.host.has("peer_rejected", "passphrase")
    })
    .await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(links(&a).await + links(&b).await, 0);
    assert!(read(&b.root, "secret.rs").is_none());
}

// ── An old build (protocol 1) is refused instead of half-working ────────────

#[tokio::test(flavor = "multi_thread")]
async fn incompatible_protocol_is_refused() {
    let inv = invite();
    let a = peer(&inv, "pw-proto-xyz", "A", "aaaa000000000001", scratch("pr")).await;
    let port = *a.node.tcp_port.read().await;
    let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let cipher = derive_frame_cipher(&inv, "pw-proto-xyz");
    let old = NetworkMessage::Handshake {
        id: "peer_old".into(),
        username: "Old build".into(),
        avatar_color: "#fff".into(),
        invite_hash: workspace_id(&inv),
        proto: 0, // what a pre-v2 build's handshake deserializes to
        link: 0,
        iroh: None,
    };
    write_frame(&mut s, &cipher, &old).await.unwrap();
    wait_until("refusal", 10, || async { a.host.has("peer_rejected", "incompatible") }).await;
    assert_eq!(links(&a).await, 0);
}

// ── Both sides dial at once: exactly one link survives, on both ends ────────

#[tokio::test(flavor = "multi_thread")]
async fn simultaneous_dials_settle_on_one_shared_link() {
    let inv = invite();
    let ra = scratch("dda");
    put(&ra, "a.txt", b"a");
    let a = peer(&inv, "pw-dd-xyz", "A", "aaaa000000000001", ra).await;
    let b = peer(&inv, "pw-dd-xyz", "B", "bbbb000000000002", scratch("ddb")).await;
    for _ in 0..3 {
        let (x, y) = tokio::join!(connect(&a, &b), connect(&b, &a));
        let _ = (x, y);
    }
    wait_until("one link each", 15, || async { links(&a).await == 1 && links(&b).await == 1 }).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    let ida = a.node.connections.read().await.values().next().map(|c| c.link);
    let idb = b.node.connections.read().await.values().next().map(|c| c.link);
    assert_eq!(ida, idb, "both ends kept the same physical link");
    converge(&a, &b).await;
}

// ── A link that goes silent is detected and dropped; the peer can return ────

#[tokio::test(flavor = "multi_thread")]
async fn silent_link_is_dropped_and_peer_can_reconnect() {
    let inv = invite();
    let a = peer(&inv, "pw-ka-xyz", "A", "aaaa000000000001", scratch("ka")).await;
    // A raw peer that completes a valid handshake, then never speaks again —
    // what a laptop that went to sleep looks like from the other side.
    let port = *a.node.tcp_port.read().await;
    let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let cipher = derive_frame_cipher(&inv, "pw-ka-xyz");
    let hs = NetworkMessage::Handshake {
        id: "peer_sleepy".into(),
        username: "Sleepy".into(),
        avatar_color: "#fff".into(),
        invite_hash: workspace_id(&inv),
        proto: PROTOCOL_VERSION,
        link: 1,
        iroh: None,
    };
    write_frame(&mut s, &cipher, &hs).await.unwrap();
    wait_until("registered", 5, || async { links(&a).await == 1 }).await;
    wait_until("dropped after silence", 10, || async { links(&a).await == 0 }).await;
    assert!(a.host.has("peer_left", "peer_sleepy"));

    // The real peer comes back and syncs normally.
    let b = peer(&inv, "pw-ka-xyz", "B", "bbbb000000000002", scratch("kb")).await;
    put(&b.root, "back.txt", b"I'm back");
    b.sync.rescan();
    connect(&b, &a).await;
    converge(&a, &b).await;
    drop(s);
}

// ── Switching workspace drops the old team's links ──────────────────────────

#[tokio::test(flavor = "multi_thread")]
async fn switching_workspace_disconnects_old_peers() {
    let inv = invite();
    let a = peer(&inv, "pw-sw-xyz", "A", "aaaa000000000001", scratch("swa")).await;
    let b = peer(&inv, "pw-sw-xyz", "B", "bbbb000000000002", scratch("swb")).await;
    connect(&b, &a).await;
    wait_until("linked", 10, || async { links(&a).await == 1 }).await;
    NetworkNode::start(
        a.node.clone(),
        a.host.clone(),
        &invite(),
        "another project",
        UserIdentity { username: "A".into(), avatar_color: "#0cf".into() },
    )
    .await
    .unwrap();
    wait_until("old links gone", 10, || async { links(&a).await == 0 && links(&b).await == 0 }).await;
}

// ── Throughput over the real transport (printed) ────────────────────────────

#[tokio::test(flavor = "multi_thread")]
async fn tcp_initial_sync_throughput_report() {
    let inv = invite();
    let ra = scratch("tpa");
    let mut bytes = 0usize;
    for i in 0..1000 {
        let body = format!("// file {i}\n{}", "let x = 1;\n".repeat(300));
        bytes += body.len();
        put(&ra, &format!("src/m{}/f{i}.rs", i % 25), body.as_bytes());
    }
    for i in 0..5 {
        let blob = vec![(i * 17) as u8; 4 * 1024 * 1024];
        bytes += blob.len();
        put(&ra, &format!("assets/blob{i}.bin"), &blob);
    }
    let a = peer(&inv, "pw-tp-xyz", "A", "aaaa000000000001", ra).await;
    let b = peer(&inv, "pw-tp-xyz", "B", "bbbb000000000002", scratch("tpb")).await;
    wait_until("a indexed", 60, || async {
        a.sync.snapshot(Duration::from_secs(5)).map(|s| s.live >= 1005).unwrap_or(false)
    })
    .await;
    let t = Instant::now();
    connect(&b, &a).await;
    converge(&a, &b).await;
    let el = t.elapsed();
    println!(
        "[perf-tcp] 1005 files / {:.1} MB over encrypted loopback TCP: {:?} ({:.1} MB/s)",
        bytes as f64 / 1e6,
        el,
        bytes as f64 / 1e6 / el.as_secs_f64()
    );
}


// ── Different networks (iroh). Need internet: ZG_NET_TESTS=1 ────────────────
// LAN discovery is off in these, so the only possible link is the iroh one.

fn net_tests_enabled() -> bool {
    let on = std::env::var("ZG_NET_TESTS").map(|v| v == "1").unwrap_or(false);
    if !on {
        eprintln!("skipped: set ZG_NET_TESTS=1 to run tests that use the internet");
    }
    on
}

async fn iroh_peer(invite: &str, pass: &str, name: &str, device: &str, root: PathBuf) -> Peer {
    let node = Arc::new(NetworkNode::new());
    node.lan_discovery.store(false, std::sync::atomic::Ordering::SeqCst);
    let host = Arc::new(TestHost::default());
    NetworkNode::start(
        node.clone(),
        host.clone(),
        invite,
        pass,
        UserIdentity { username: name.into(), avatar_color: "#0cf".into() },
    )
    .await
    .unwrap();
    crate::iroh_link::start(
        node.clone(),
        crate::iroh_link::IrohOptions { secret: rand::random(), relay_url: None },
    )
    .await
    .expect("iroh endpoint");
    let handle = sync::start(
        SyncConfig {
            root: root.clone(),
            device: device.into(),
            device_name: name.into(),
            workspace: workspace_id(invite),
            watch: false,
            rescan_every: Duration::from_secs(3600),
        },
        Arc::new(|_| {}),
    )
    .unwrap();
    node.set_sync(Some(handle.clone())).await;
    Peer { node, host, root, sync: handle }
}

async fn only_iroh_links(p: &Peer) -> bool {
    let c = p.node.connections.read().await;
    !c.is_empty() && c.values().all(|c| c.iroh_id.is_some())
}

#[tokio::test(flavor = "multi_thread")]
async fn iroh_ticket_links_two_devices_and_syncs() {
    if !net_tests_enabled() {
        return;
    }
    let inv = invite();
    let ra = scratch("ia");
    put(&ra, "src/main.rs", b"fn main() {}");
    put(&ra, "assets/bin.dat", &vec![5u8; 600_000]);
    let a = iroh_peer(&inv, "pw-iroh-xyz", "A", "aaaa000000000001", ra).await;
    let b = iroh_peer(&inv, "pw-iroh-xyz", "B", "bbbb000000000002", scratch("ib")).await;
    let ticket = crate::iroh_link::my_ticket(&a.node).await.expect("ticket");
    println!("[iroh] ticket: {}…", &ticket[..ticket.len().min(60)]);
    let t = Instant::now();
    crate::iroh_link::dial_ticket(b.node.clone(), &ticket).await.expect("dial");
    converge(&a, &b).await;
    println!("[iroh] ticket connect + 600 KB sync in {:?}", t.elapsed());
    assert!(only_iroh_links(&a).await && only_iroh_links(&b).await, "link must be iroh");
}

#[tokio::test(flavor = "multi_thread")]
async fn iroh_connects_through_the_relay_when_no_direct_address_is_known() {
    if !net_tests_enabled() {
        return;
    }
    // The dialer is given ONLY the relay URL: no IP address at all. The link
    // can therefore only be set up through the relay — the situation of two
    // laptops that cannot see each other's addresses (client-isolated Wi-Fi,
    // symmetric NAT). iroh may later upgrade the path to direct if it can.
    let inv = invite();
    let ra = scratch("ra");
    for i in 0..50 {
        put(&ra, &format!("f{i}.txt"), format!("relayed file {i}").as_bytes());
    }
    put(&ra, "big.bin", &vec![9u8; 1_500_000]);
    let a = iroh_peer(&inv, "pw-relay-xyz", "A", "aaaa000000000001", ra).await;
    let b = iroh_peer(&inv, "pw-relay-xyz", "B", "bbbb000000000002", scratch("rb")).await;
    // Reaching the first relay can take ~25 s on some networks (measured
    // here); the Team panel waits for it the same way.
    let ep = a.node.iroh.read().await.clone().unwrap();
    let t0 = Instant::now();
    tokio::time::timeout(Duration::from_secs(120), ep.online()).await.expect("a reaches a relay within 2 min");
    println!("[iroh] relay reached after {:?}", t0.elapsed());
    let full = crate::iroh_link::decode_ticket(&crate::iroh_link::my_ticket(&a.node).await.expect("ticket")).unwrap();
    let relay = full.relay_urls().next().cloned().expect("a reached a relay");
    let relay_only = iroh::EndpointAddr::new(full.id).with_relay_url(relay.clone());
    assert_eq!(relay_only.ip_addrs().count(), 0);
    println!("[iroh] dialing via relay {relay} with no direct address");
    let t = Instant::now();
    crate::iroh_link::dial_ticket(b.node.clone(), &crate::iroh_link::encode_ticket(&relay_only))
        .await
        .expect("dial via relay");
    converge(&a, &b).await;
    println!("[iroh] relay-introduced link: 51 files / 1.5 MB synced in {:?}", t.elapsed());
}

#[tokio::test(flavor = "multi_thread")]
async fn iroh_known_peer_is_redialed_after_the_link_drops() {
    if !net_tests_enabled() {
        return;
    }
    let inv = invite();
    let a = iroh_peer(&inv, "pw-redial-xyz", "A", "aaaa000000000001", scratch("da")).await;
    let b = iroh_peer(&inv, "pw-redial-xyz", "B", "bbbb000000000002", scratch("db")).await;
    let ticket = crate::iroh_link::my_ticket(&a.node).await.expect("ticket");
    crate::iroh_link::dial_ticket(b.node.clone(), &ticket).await.expect("dial");
    wait_until("linked", 60, || async { links(&a).await == 1 && links(&b).await == 1 }).await;
    assert!(!b.node.known_iroh_peers().await.is_empty(), "b remembers a's key");

    // The link dies (laptop sleeps / Wi-Fi drops). A edits meanwhile.
    b.node.disconnect_all().await;
    wait_until("link down", 30, || async { links(&a).await == 0 }).await;
    put(&a.root, "while_apart.txt", b"written while the link was down");
    a.sync.local_changed(vec!["while_apart.txt".into()], true);

    // Nobody pastes anything: the reconnect loop finds a again by key.
    wait_until("re-dialed by key", 90, || async { links(&b).await == 1 }).await;
    converge(&a, &b).await;
    assert_eq!(read(&b.root, "while_apart.txt").unwrap(), b"written while the link was down");
}


#[tokio::test(flavor = "multi_thread")]
async fn iroh_network_report() {
    // Diagnostic, not an assertion: how this machine's network looks to iroh.
    if !net_tests_enabled() {
        return;
    }
    let _ = env_logger::builder().is_test(true).parse_filters("iroh::net_report=warn").try_init();
    let node = Arc::new(NetworkNode::new());
    let t = Instant::now();
    let ep = crate::iroh_link::start(node, crate::iroh_link::IrohOptions { secret: rand::random(), relay_url: None })
        .await
        .expect("bind");
    let online = tokio::time::timeout(Duration::from_secs(25), ep.online()).await.is_ok();
    let addr = ep.addr();
    println!(
        "[iroh] online={online} after {:?}; home relay={:?}; direct addresses={}",
        t.elapsed(),
        addr.relay_urls().collect::<Vec<_>>(),
        addr.ip_addrs().count()
    );
    ep.close().await;
}


#[tokio::test(flavor = "multi_thread")]
async fn iroh_relay_eventually_reachable() {
    // Diagnostic: does an endpoint that starts offline reach a relay later?
    if !net_tests_enabled() {
        return;
    }
    let mut results = Vec::new();
    for attempt in 0..3 {
        let node = Arc::new(NetworkNode::new());
        let t = Instant::now();
        let ep = crate::iroh_link::start(node, crate::iroh_link::IrohOptions { secret: rand::random(), relay_url: None })
            .await
            .expect("bind");
        let online = tokio::time::timeout(Duration::from_secs(120), ep.online()).await.is_ok();
        let relay = ep.addr().relay_urls().next().map(|u| u.to_string());
        println!("[iroh] attempt {attempt}: online={online} after {:?} relay={relay:?}", t.elapsed());
        results.push(online);
        ep.close().await;
    }
}
