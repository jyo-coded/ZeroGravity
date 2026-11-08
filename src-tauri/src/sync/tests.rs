//! End-to-end engine tests: real engines, real folders on disk, real SQLite,
//! connected by an in-memory link that can drop, duplicate, corrupt or cut
//! traffic. The network transport is exercised separately (network tests).

use super::engine::{start, Snapshot, SyncConfig, SyncEvent, SyncHandle};
use super::model::FileRecord;
use super::protocol::SyncMessage;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

static NEXT_CONN: AtomicU64 = AtomicU64::new(1);

struct Node {
    handle: SyncHandle,
    root: PathBuf,
    device: String,
    events: Arc<Mutex<Vec<SyncEvent>>>,
}

impl Drop for Node {
    fn drop(&mut self) {
        self.handle.shutdown();
    }
}

fn scratch(tag: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!("0g-sync-{tag}-{}", uuid::Uuid::new_v4().simple()));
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

fn node_at(root: PathBuf, device: &str, watch: bool) -> Node {
    let events: Arc<Mutex<Vec<SyncEvent>>> = Arc::default();
    let sink = events.clone();
    let handle = start(
        SyncConfig {
            root: root.clone(),
            device: device.into(),
            device_name: format!("user-{device}"),
            workspace: "ws-test".into(),
            watch,
            rescan_every: Duration::from_secs(3600),
        },
        Arc::new(move |e| sink.lock().unwrap().push(e)),
    )
    .unwrap();
    Node { handle, root, device: device.into(), events }
}

fn node(tag: &str, device: &str) -> Node {
    node_at(scratch(tag), device, false)
}

/// Fault knobs for one direction of a link.
#[derive(Default, Clone)]
struct Faults {
    duplicate: bool,
    corrupt_data: bool,
    /// Cut the whole link after this many Data messages pass this direction.
    cut_after_data: Option<usize>,
    /// Inject these (hostile) records into the first Index message.
    inject: Vec<FileRecord>,
    /// Lose the first Hello in this direction (it arrived before the engine
    /// was attached — the race found in the mesh tests).
    drop_first_hello: bool,
}

struct Link {
    stop: Arc<AtomicBool>,
    a: (SyncHandle, u64),
    b: (SyncHandle, u64),
}

impl Link {
    fn cut(&self) {
        if !self.stop.swap(true, Ordering::SeqCst) {
            self.a.0.peer_down(self.a.1);
            self.b.0.peer_down(self.b.1);
        }
    }
}
impl Drop for Link {
    fn drop(&mut self) {
        self.cut();
    }
}

fn link(a: &Node, b: &Node) -> Link {
    link_with(a, b, Faults::default(), Faults::default())
}

/// Connect two engines. `ab` faults apply to traffic from a to b.
fn link_with(a: &Node, b: &Node, ab: Faults, ba: Faults) -> Link {
    let ca = NEXT_CONN.fetch_add(1, Ordering::SeqCst); // b as seen by a
    let cb = NEXT_CONN.fetch_add(1, Ordering::SeqCst); // a as seen by b
    let stop = Arc::new(AtomicBool::new(false));
    let (a_tx, a_rx) = tokio::sync::mpsc::unbounded_channel::<SyncMessage>();
    let (b_tx, b_rx) = tokio::sync::mpsc::unbounded_channel::<SyncMessage>();
    let data_ab = Arc::new(AtomicUsize::new(0));
    let l = Link {
        stop: stop.clone(),
        a: (a.handle.clone(), ca),
        b: (b.handle.clone(), cb),
    };
    pump(a_rx, b.handle.clone(), cb, ab, stop.clone(), data_ab, (a.handle.clone(), ca, b.handle.clone(), cb));
    pump(b_rx, a.handle.clone(), ca, ba, stop.clone(), Arc::new(AtomicUsize::new(0)), (a.handle.clone(), ca, b.handle.clone(), cb));
    a.handle.peer_up(ca, a_tx);
    b.handle.peer_up(cb, b_tx);
    l
}

fn pump(
    mut rx: tokio::sync::mpsc::UnboundedReceiver<SyncMessage>,
    to: SyncHandle,
    conn: u64,
    f: Faults,
    stop: Arc<AtomicBool>,
    data_count: Arc<AtomicUsize>,
    ends: (SyncHandle, u64, SyncHandle, u64),
) {
    std::thread::spawn(move || {
        let mut injected = f.inject.is_empty();
        let mut hello_dropped = !f.drop_first_hello;
        while let Some(mut msg) = rx.blocking_recv() {
            if stop.load(Ordering::SeqCst) {
                break;
            }
            if !hello_dropped && matches!(msg, SyncMessage::Hello { .. }) {
                hello_dropped = true;
                continue;
            }
            match &mut msg {
                SyncMessage::Data { data, .. } => {
                    let n = data_count.fetch_add(1, Ordering::SeqCst) + 1;
                    if f.corrupt_data {
                        // Flip a base64 character: same length, wrong bytes.
                        let mut c: Vec<char> = data.chars().collect();
                        if let Some(x) = c.first_mut() {
                            *x = if *x == 'A' { 'B' } else { 'A' };
                        }
                        *data = c.into_iter().collect();
                    }
                    if f.cut_after_data.is_some_and(|k| n > k) {
                        if !stop.swap(true, Ordering::SeqCst) {
                            ends.0.peer_down(ends.1);
                            ends.2.peer_down(ends.3);
                        }
                        break;
                    }
                }
                SyncMessage::Index { records, .. } if !injected => {
                    records.extend(f.inject.iter().cloned());
                    injected = true;
                }
                _ => {}
            }
            if f.duplicate {
                to.message(conn, msg.clone());
            }
            to.message(conn, msg);
        }
    });
}

fn snap(n: &Node) -> Snapshot {
    n.handle.snapshot(Duration::from_secs(10)).expect("engine responsive")
}

/// Everything under root except `.0g`, as path → content (None for dirs).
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

fn settled(nodes: &[&Node]) -> bool {
    nodes.iter().all(|n| {
        let s = snap(n);
        s.pending == 0 && s.inflight == 0
    })
}

/// Wait until every node's folder is identical and nothing is in flight.
fn converge(nodes: &[&Node], within: Duration) {
    let deadline = Instant::now() + within;
    loop {
        // Cheap check first: reading every file each poll would dominate the
        // run time of the large tests and distort the throughput numbers.
        if !settled(nodes) {
            assert!(Instant::now() < deadline, "did not settle within {within:?}");
            std::thread::sleep(Duration::from_millis(100));
            continue;
        }
        let first = tree(&nodes[0].root);
        let same = nodes.iter().all(|n| tree(&n.root) == first);
        if same && settled(nodes) {
            // Hold still for a moment: still the same?
            std::thread::sleep(Duration::from_millis(300));
            if nodes.iter().all(|n| tree(&n.root) == first) && settled(nodes) {
                return;
            }
        }
        if Instant::now() > deadline {
            for n in nodes {
                eprintln!("--- {} ---\n{:#?}", n.device, tree(&n.root).keys().collect::<Vec<_>>());
                eprintln!("{:?}", snap(n));
                eprintln!("{:?}", n.events.lock().unwrap());
            }
            panic!("did not converge within {within:?}");
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn wait_for(what: &str, within: Duration, mut ok: impl FnMut() -> bool) {
    let deadline = Instant::now() + within;
    while !ok() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn hint(n: &Node, paths: &[&str]) {
    n.handle.local_changed(paths.iter().map(|s| s.to_string()).collect(), true);
}

fn events_of(n: &Node) -> Vec<SyncEvent> {
    n.events.lock().unwrap().clone()
}

const T: Duration = Duration::from_secs(20);

// ── 1-2. Pre-existing, different trees ──────────────────────────────────────

#[test]
fn preexisting_different_trees_converge_to_the_union() {
    let a = node("pre-a", "aaaa000000000001");
    let b = node("pre-b", "bbbb000000000002");
    put(&a.root, "src/main.rs", b"fn main() {}");
    put(&a.root, "src/deep/x/y/z/leaf.rs", b"// deep");
    put(&a.root, ".gitignore", b"secret.env\nbuild/\n");
    put(&a.root, ".github/workflows/ci.yml", b"on: push");
    put(&a.root, "assets/logo.png", &[0x89, b'P', b'N', b'G', 0, 0, 0xff, 0x10]);
    put(&a.root, "pkg/__init__.py", b""); // empty files are files too
    put(&a.root, "secret.env", b"KEY=only-on-a"); // gitignored: must stay on a
    put(&a.root, "build/out.bin", b"generated"); // gitignored dir
    put(&a.root, "node_modules/dep/index.js", b"x"); // never synced
    fs::create_dir_all(a.root.join("empty/nested/dir")).unwrap();
    put(&b.root, "notes/todo.md", b"- ship sync");
    put(&b.root, "src/lib.rs", b"pub fn lib() {}");
    put(&b.root, "Cargo.lock", b"# lock");
    // Restart the scans now that the files exist.
    a.handle.rescan();
    b.handle.rescan();

    let _l = link(&a, &b);
    wait_for("both sides caught up", T, || snap(&a).caught_up_peers == 1 && snap(&b).caught_up_peers == 1);
    wait_for("transfers done", T, || settled(&[&a, &b]) && read(&b.root, "src/deep/x/y/z/leaf.rs").is_some());

    for p in ["pkg/__init__.py", "src/main.rs", "src/deep/x/y/z/leaf.rs", ".gitignore", ".github/workflows/ci.yml", "assets/logo.png", "notes/todo.md", "src/lib.rs", "Cargo.lock"] {
        assert_eq!(read(&a.root, p), read(&b.root, p), "{p} differs");
        assert!(read(&a.root, p).is_some(), "{p} missing");
    }
    assert!(b.root.join("empty/nested/dir").is_dir(), "empty directories sync");
    assert!(read(&b.root, "secret.env").is_none(), "gitignored file must not leave a");
    assert!(read(&b.root, "build/out.bin").is_none(), "gitignored dir must not leave a");
    assert!(read(&b.root, "node_modules/dep/index.js").is_none(), "node_modules never syncs");
    assert!(!events_of(&a).iter().any(|e| matches!(e, SyncEvent::Conflict { .. })));
    assert!(events_of(&b).iter().any(|e| matches!(e, SyncEvent::Synced { received, .. } if *received > 0)));
}

// ── 3. Identical content never transfers ────────────────────────────────────

#[test]
fn identical_preexisting_files_transfer_no_content() {
    let a = node("same-a", "aaaa000000000001");
    let b = node("same-b", "bbbb000000000002");
    for r in [&a.root, &b.root] {
        put(r, "README.md", b"# same\n");
        put(r, "src/a.rs", &vec![b'x'; 300_000]);
    }
    // Same text, different line endings (Windows vs Linux checkout).
    put(&a.root, "docs/guide.md", b"line 1\r\nline 2\r\n");
    put(&b.root, "docs/guide.md", b"line 1\nline 2\n");
    a.handle.rescan();
    b.handle.rescan();
    let _l = link(&a, &b);
    wait_for("caught up", T, || snap(&a).caught_up_peers == 1 && snap(&b).caught_up_peers == 1 && settled(&[&a, &b]));
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(snap(&a).data_bytes_in + snap(&b).data_bytes_in, 0, "no content may move");
    assert_eq!(read(&a.root, "docs/guide.md").unwrap(), b"line 1\r\nline 2\r\n", "a keeps its CRLF");
    assert_eq!(read(&b.root, "docs/guide.md").unwrap(), b"line 1\nline 2\n", "b keeps its LF");
    for n in [&a, &b] {
        assert!(!events_of(n).iter().any(|e| matches!(e, SyncEvent::Conflict { .. })), "no conflicts");
        assert!(!tree(&n.root).keys().any(|k| k.contains("sync-conflict")));
    }
}

// ── 4. Changes after sync: add, modify, rename, delete (files and folders) ──

#[test]
fn changes_after_initial_sync_propagate() {
    let a = node("chg-a", "aaaa000000000001");
    let b = node("chg-b", "bbbb000000000002");
    put(&a.root, "keep.txt", b"keep");
    put(&a.root, "big/blob.bin", &vec![7u8; 700_000]);
    put(&a.root, "dir/sub/one.txt", b"1");
    put(&a.root, "dir/sub/two.txt", b"2");
    a.handle.rescan();
    let _l = link(&a, &b);
    converge(&[&a, &b], T);
    let before = snap(&b).data_bytes_in;

    put(&a.root, "added.txt", b"new");
    put(&a.root, "keep.txt", b"keep v2");
    fs::rename(a.root.join("big/blob.bin"), a.root.join("big/renamed.bin")).unwrap();
    fs::remove_dir_all(a.root.join("dir")).unwrap();
    hint(&a, &["added.txt", "keep.txt", "big/blob.bin", "big/renamed.bin", "dir"]);
    converge(&[&a, &b], T);

    assert_eq!(read(&b.root, "keep.txt").unwrap(), b"keep v2");
    assert!(read(&b.root, "big/blob.bin").is_none());
    assert_eq!(read(&b.root, "big/renamed.bin").unwrap().len(), 700_000);
    assert!(!b.root.join("dir").exists(), "deleted folder tree is gone");
    let moved = snap(&b).data_bytes_in - before;
    assert!(moved < 100, "rename must reuse local bytes, but {moved} bytes were transferred");
    assert!(snap(&b).local_copies >= 1);
    // Deleted files were set aside, not destroyed.
    let versions = b.root.join(".0g/sync/versions/dir/sub");
    assert!(versions.exists(), "deleted files kept in versions");
}

// ── 5. Concurrent edits → deterministic winner + preserved copy ─────────────

#[test]
fn concurrent_edits_keep_both_versions_and_converge() {
    let a = node("cc-a", "aaaa000000000001");
    let b = node("cc-b", "bbbb000000000002");
    put(&a.root, "shared.rs", b"v0");
    a.handle.rescan();
    let l = link(&a, &b);
    converge(&[&a, &b], T);
    l.cut();

    put(&a.root, "shared.rs", b"edited on a");
    hint(&a, &["shared.rs"]);
    std::thread::sleep(Duration::from_millis(20)); // b's edit is later -> b wins
    put(&b.root, "shared.rs", b"edited on b, later");
    hint(&b, &["shared.rs"]);
    std::thread::sleep(Duration::from_millis(300));

    let _l = link(&a, &b);
    converge(&[&a, &b], T);
    assert_eq!(read(&a.root, "shared.rs").unwrap(), b"edited on b, later");
    let copies: Vec<String> = tree(&a.root).keys().filter(|k| k.contains("sync-conflict")).cloned().collect();
    assert_eq!(copies.len(), 1, "exactly one conflict copy, got {copies:?}");
    assert_eq!(read(&a.root, &copies[0]).unwrap(), b"edited on a", "loser's work preserved");
    assert!(events_of(&a).iter().any(|e| matches!(e, SyncEvent::Conflict { ours: Some(o), .. } if o == "edited on a")));
    assert!(!events_of(&b).iter().any(|e| matches!(e, SyncEvent::Conflict { .. })), "winner is not bothered");
}

#[test]
fn edit_beats_a_concurrent_delete() {
    let a = node("ed-a", "aaaa000000000001");
    let b = node("ed-b", "bbbb000000000002");
    put(&a.root, "doc.md", b"v0");
    a.handle.rescan();
    let l = link(&a, &b);
    converge(&[&a, &b], T);
    l.cut();
    fs::remove_file(a.root.join("doc.md")).unwrap();
    hint(&a, &["doc.md"]);
    put(&b.root, "doc.md", b"kept editing");
    hint(&b, &["doc.md"]);
    std::thread::sleep(Duration::from_millis(300));
    let _l = link(&a, &b);
    converge(&[&a, &b], T);
    assert_eq!(read(&a.root, "doc.md").unwrap(), b"kept editing");
}

// ── 6. Interrupted transfers resume ─────────────────────────────────────────

#[test]
fn interrupted_transfer_resumes_without_starting_over() {
    let a = node("res-a", "aaaa000000000001");
    let b = node("res-b", "bbbb000000000002");
    let big: Vec<u8> = (0..4_000_000u32).map(|i| (i.wrapping_mul(2654435761) >> 13) as u8).collect();
    put(&a.root, "video.bin", &big);
    a.handle.rescan();

    let l = link_with(&a, &b, Faults { cut_after_data: Some(6), ..Default::default() }, Faults::default());
    wait_for("link cut mid-transfer", T, || l.stop.load(Ordering::SeqCst));
    std::thread::sleep(Duration::from_millis(300));
    assert!(read(&b.root, "video.bin").is_none(), "a partial file must never appear");
    let partial: u64 = fs::read_dir(b.root.join(".0g/sync/tmp")).unwrap().flatten()
        .map(|e| e.metadata().unwrap().len()).sum();
    assert!(partial > 0, "partial bytes kept for resume");
    let after_first = snap(&b).data_bytes_in;

    let _l = link(&a, &b);
    converge(&[&a, &b], T);
    assert_eq!(read(&b.root, "video.bin").unwrap(), big);
    let total = snap(&b).data_bytes_in;
    assert!(
        total < big.len() as u64 + after_first,
        "resumed: {total} bytes received for a {} byte file ({after_first} before the cut)",
        big.len()
    );
    assert!(total - after_first <= big.len() as u64 - partial + 4 * 256 * 1024);
}

// ── 7. Offline peer catches up with only the delta ──────────────────────────

#[test]
fn offline_peer_recovers_missed_changes_with_a_delta() {
    let a = node("off-a", "aaaa000000000001");
    let b = node("off-b", "bbbb000000000002");
    for i in 0..300 {
        put(&a.root, &format!("many/f{i:03}.txt"), format!("file {i}").as_bytes());
    }
    a.handle.rescan();
    let l = link(&a, &b);
    converge(&[&a, &b], T);
    l.cut();
    let records_before = snap(&b).records_in;

    // While b is away: edit, add, delete, rename a folder.
    put(&a.root, "many/f000.txt", b"changed while offline");
    put(&a.root, "new/while/offline.txt", b"new");
    fs::remove_file(a.root.join("many/f001.txt")).unwrap();
    hint(&a, &["many/f000.txt", "new/while/offline.txt", "many/f001.txt"]);
    std::thread::sleep(Duration::from_millis(300));

    let _l = link(&a, &b);
    converge(&[&a, &b], T);
    assert_eq!(read(&b.root, "many/f000.txt").unwrap(), b"changed while offline");
    assert!(read(&b.root, "many/f001.txt").is_none());
    assert_eq!(read(&b.root, "new/while/offline.txt").unwrap(), b"new");
    let delta = snap(&b).records_in - records_before;
    assert!(delta < 20, "reconnect should send only the changes, sent {delta} records");
}

// ── 8. Duplicated and replayed messages ─────────────────────────────────────

#[test]
fn duplicated_messages_do_not_create_inconsistency() {
    let a = node("dup-a", "aaaa000000000001");
    let b = node("dup-b", "bbbb000000000002");
    put(&a.root, "x/one.txt", b"1");
    put(&a.root, "x/big.bin", &vec![3u8; 900_000]);
    put(&b.root, "y/two.txt", b"2");
    a.handle.rescan();
    b.handle.rescan();
    let dup = Faults { duplicate: true, ..Default::default() };
    let l = link_with(&a, &b, dup.clone(), dup);
    converge(&[&a, &b], T);
    // Reconnect twice more: repeated catch-up must be a no-op.
    l.cut();
    let max_a = snap(&a).max_seq;
    let max_b = snap(&b).max_seq;
    for _ in 0..2 {
        let l2 = link(&a, &b);
        wait_for("caught up", T, || snap(&a).caught_up_peers == 1 && snap(&b).caught_up_peers == 1);
        converge(&[&a, &b], T);
        l2.cut();
        std::thread::sleep(Duration::from_millis(100));
    }
    assert_eq!(snap(&a).max_seq, max_a, "no spurious local changes on a");
    assert_eq!(snap(&b).max_seq, max_b, "no spurious local changes on b");
    for n in [&a, &b] {
        assert!(!tree(&n.root).keys().any(|k| k.contains("sync-conflict")));
        assert_eq!(tree(&n.root).len(), 5, "x, x/one, x/big, y, y/two");
    }
}

// ── 9. Corrupted content and hostile metadata ───────────────────────────────

#[test]
fn corrupted_content_is_rejected_and_refetched_cleanly() {
    let a = node("bad-a", "aaaa000000000001");
    let b = node("bad-b", "bbbb000000000002");
    put(&a.root, "payload.bin", &vec![9u8; 50_000]);
    put(&b.root, "local.txt", b"b's file");
    a.handle.rescan();
    b.handle.rescan();
    let l = link_with(&a, &b, Faults { corrupt_data: true, ..Default::default() }, Faults::default());
    wait_for("verification failure reported", T, || {
        events_of(&b).iter().any(|e| matches!(e, SyncEvent::Error { message, .. } if message.contains("verification") || message.contains("did not match")))
    });
    assert!(read(&b.root, "payload.bin").is_none(), "corrupt bytes must never be written");
    l.cut();
    let _l = link(&a, &b);
    wait_for("clean refetch", T, || read(&b.root, "payload.bin").map(|v| v == vec![9u8; 50_000]).unwrap_or(false));
}

#[test]
fn hostile_metadata_is_rejected() {
    let a = node("evil-a", "aaaa000000000001");
    let b = node("evil-b", "bbbb000000000002");
    put(&a.root, "ok.txt", b"fine");
    a.handle.rescan();
    let evil = |path: &str| FileRecord {
        path: path.into(),
        is_dir: false,
        deleted: false,
        version: super::model::Version::default().bumped("aaaa000000000001"),
        hash: Some("e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855".into()),
        norm_hash: None,
        is_text: true,
        size: 0,
        modified_ns: 1,
        modified_by: "aaaa000000000001".into(),
        seq: 999,
    };
    let inject = vec![evil("../escape.txt"), evil(".0g/sync/index.db"), evil("/abs.txt"), evil("a\\b.txt")];
    let _l = link_with(&a, &b, Faults { inject, ..Default::default() }, Faults::default());
    wait_for("ok.txt arrives", T, || read(&b.root, "ok.txt").is_some());
    std::thread::sleep(Duration::from_millis(300));
    let parent = b.root.parent().unwrap();
    assert!(!parent.join("escape.txt").exists(), "path traversal blocked");
    let rejected = events_of(&b).iter().filter(|e| matches!(e, SyncEvent::Error { message, .. } if message.contains("rejected record"))).count();
    assert_eq!(rejected, 4, "every hostile record reported");
    assert!(tree(&b.root).keys().all(|k| k == "ok.txt"), "{:?}", tree(&b.root));
}

// ── 10. Three peers, transitive propagation, bounded metadata ───────────────

#[test]
fn three_peers_converge_transitively_with_bounded_metadata() {
    let a = node("tri-a", "aaaa000000000001");
    let b = node("tri-b", "bbbb000000000002");
    let c = node("tri-c", "cccc000000000003");
    put(&a.root, "from_a.txt", b"a");
    put(&c.root, "from_c.txt", b"c");
    a.handle.rescan();
    c.handle.rescan();
    // a—b and b—c only: a and c never talk directly.
    let _ab = link(&a, &b);
    let _bc = link(&b, &c);
    converge(&[&a, &b, &c], T);
    put(&a.root, "from_a.txt", b"a edited");
    hint(&a, &["from_a.txt"]);
    converge(&[&a, &b, &c], T);
    assert_eq!(read(&c.root, "from_a.txt").unwrap(), b"a edited");

    // Idempotence: rescans and reconciles after convergence change nothing.
    let seqs: Vec<u64> = [&a, &b, &c].iter().map(|n| snap(n).max_seq).collect();
    for n in [&a, &b, &c] {
        n.handle.rescan();
    }
    std::thread::sleep(Duration::from_millis(800));
    let after: Vec<u64> = [&a, &b, &c].iter().map(|n| snap(n).max_seq).collect();
    assert_eq!(seqs, after, "no metadata churn once converged");

    // Version vectors only ever name devices that changed the file.
    let ix = super::index::Index::open(&c.root.join(".0g/sync/index.db"), "cccc000000000003");
    // (opening a second connection read-only is fine with WAL)
    if let Ok(ix) = ix {
        let rec = ix.local("from_a.txt").unwrap().rec;
        assert!(rec.version.0.len() <= 3, "{:?}", rec.version);
    }
}

// ── Restart: nothing is re-announced, catch-up is a delta ───────────────────

#[test]
fn restart_keeps_versions_and_sends_only_deltas() {
    let root_b = scratch("rs-b");
    let a = node("rs-a", "aaaa000000000001");
    for i in 0..100 {
        put(&a.root, &format!("f{i}.txt"), b"x");
    }
    a.handle.rescan();
    {
        let b = node_at(root_b.clone(), "bbbb000000000002", false);
        let _l = link(&a, &b);
        converge(&[&a, &b], T);
    } // b shuts down
    std::thread::sleep(Duration::from_millis(300));
    put(&a.root, "after_restart.txt", b"new");
    hint(&a, &["after_restart.txt"]);

    let b = node_at(root_b, "bbbb000000000002", false);
    let seq_before = {
        std::thread::sleep(Duration::from_millis(300));
        snap(&b).max_seq
    };
    let _l = link(&a, &b);
    converge(&[&a, &b], T);
    assert!(snap(&b).records_in < 10, "delta only, got {}", snap(&b).records_in);
    assert_eq!(read(&b.root, "after_restart.txt").unwrap(), b"new");
    assert!(snap(&b).max_seq <= seq_before + 2, "restart must not re-version unchanged files");
}

// ── The file watcher (no explicit hints) ────────────────────────────────────

#[test]
fn watcher_picks_up_external_edits() {
    let a = node_at(scratch("w-a"), "aaaa000000000001", true);
    let b = node_at(scratch("w-b"), "bbbb000000000002", true);
    let _l = link(&a, &b);
    std::thread::sleep(Duration::from_millis(500));
    put(&a.root, "edited/by/another/tool.txt", b"from an external editor");
    wait_for("watcher-driven sync", T, || read(&b.root, "edited/by/another/tool.txt").is_some());
    fs::remove_file(a.root.join("edited/by/another/tool.txt")).unwrap();
    wait_for("watcher-driven delete", T, || read(&b.root, "edited/by/another/tool.txt").is_none());
}

// ── Case-insensitive file systems ───────────────────────────────────────────

#[cfg(windows)]
#[test]
fn case_only_twins_are_refused_not_merged() {
    let a = node("case-a", "aaaa000000000001");
    let b = node("case-b", "bbbb000000000002");
    put(&a.root, "README.md", b"a's readme");
    put(&b.root, "readme.md", b"b's readme");
    a.handle.rescan();
    b.handle.rescan();
    let _l = link(&a, &b);
    wait_for("caught up", T, || snap(&a).caught_up_peers == 1 && snap(&b).caught_up_peers == 1);
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(read(&a.root, "README.md").unwrap(), b"a's readme", "a's file untouched");
    assert_eq!(read(&b.root, "readme.md").unwrap(), b"b's readme", "b's file untouched");
    assert!(events_of(&b).iter().any(|e| matches!(e, SyncEvent::Error { message, .. } if message.contains("letter case"))));
}

// ── Throughput (printed, not asserted) ──────────────────────────────────────

#[test]
fn initial_sync_throughput_report() {
    let a = node("perf-a", "aaaa000000000001");
    let b = node("perf-b", "bbbb000000000002");
    let mut bytes = 0usize;
    for i in 0..2000 {
        let body = format!("// file {i}\n{}", "let x = 1;\n".repeat(300));
        bytes += body.len();
        put(&a.root, &format!("src/m{}/f{i}.rs", i % 40), body.as_bytes());
    }
    for i in 0..10 {
        let blob = vec![(i * 31) as u8; 2 * 1024 * 1024];
        bytes += blob.len();
        put(&a.root, &format!("assets/blob{i}.bin"), &blob);
    }
    let t0 = Instant::now();
    a.handle.rescan();
    wait_for("scan", T, || snap(&a).live >= 2010);
    let scan = t0.elapsed();
    let t1 = Instant::now();
    let _l = link(&a, &b);
    converge(&[&a, &b], Duration::from_secs(120));
    let sync = t1.elapsed();
    println!(
        "[perf] 2010 files / {:.1} MB: initial scan {:?}, initial sync over in-memory link {:?} ({:.1} MB/s)",
        bytes as f64 / 1e6,
        scan,
        sync,
        bytes as f64 / 1e6 / sync.as_secs_f64()
    );
    for (who, n) in [("sender", &a), ("receiver", &b)] {
        for (stage, calls, us) in snap(n).profile {
            println!("[perf] {who:8} {stage:22} calls={calls:6} total={:8.1}ms avg={:7.1}us", us as f64 / 1000.0, us as f64 / calls.max(1) as f64);
        }
    }
}

// ── A lost Hello is recovered instead of leaving sync one-directional ───────

#[test]
fn lost_hello_is_recovered() {
    let a = node("hello-a", "aaaa000000000001");
    let b = node("hello-b", "bbbb000000000002");
    put(&a.root, "from_a.txt", b"a");
    put(&b.root, "from_b.txt", b"b");
    a.handle.rescan();
    b.handle.rescan();
    let _l = link_with(&a, &b, Faults { drop_first_hello: true, ..Default::default() }, Faults::default());
    converge(&[&a, &b], T);
    assert_eq!(read(&b.root, "from_a.txt").unwrap(), b"a");
    assert_eq!(read(&a.root, "from_b.txt").unwrap(), b"b");
}
