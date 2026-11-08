//! The sync engine: one thread per open workspace that owns the index, watches
//! the folder, talks to peers, and applies their changes.
//!
//! Being a single owner thread is deliberate. Every decision reads the index,
//! touches the disk, and writes the index; doing that from several tasks would
//! need locks around each step and still race with the file watcher. Here a
//! command is handled start to finish before the next one is looked at.
//!
//! Safety rules the engine never breaks:
//!   1. Before changing a file because of a peer, re-check that the file on
//!      disk is exactly what the index says. If not, someone edited it since the
//!      last scan: register that edit first, then decide again.
//!   2. Bytes from a peer are written to a temp file and verified against the
//!      expected SHA-256 before they replace anything.
//!   3. A file is replaced by an atomic rename, never written in place.
//!   4. Nothing is destroyed: a deleted file is moved to `.0g/sync/versions/`,
//!      a losing concurrent edit becomes a visible `.sync-conflict-` copy.

use base64::Engine as _;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc::UnboundedSender;

use super::hash::{identify_file, hex, ContentId, Identifier};
use super::ignore_rules::IgnoreRules;
use super::index::{Index, LocalEntry};
use super::model::{
    conflict_copy_path, decide, same_content, wins_over, Decision, DeviceId, FileRecord, Order,
    Version,
};
use super::protocol::{validate_record, SyncMessage, CHUNK, INDEX_BATCH, SYNC_PROTO};
use super::scan::{mtime_ns, now_ns, Scan};

/// Requests in flight per file, and across the whole engine.
const JOB_WINDOW: usize = 4;
const GLOBAL_WINDOW: usize = 32;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const RETRY_FAILED_AFTER: Duration = Duration::from_secs(60);
const MAX_ATTEMPTS: u32 = 3;
/// Tombstones and silent peers are forgotten after this (Syncthing 2.x uses
/// the same default). See docs/SYNC.md for what that trades away.
const TOMBSTONE_RETENTION_SECS: i64 = 180 * 24 * 3600;
const VERSIONS_RETENTION: Duration = Duration::from_secs(30 * 24 * 3600);
const TEMP_RETENTION: Duration = Duration::from_secs(2 * 24 * 3600);
/// Conflict contents are handed to the resolver UI only below this size.
const CONFLICT_INLINE_MAX: u64 = 512 * 1024;

pub type ConnId = u64;

#[derive(Clone, Debug)]
pub struct SyncConfig {
    pub root: PathBuf,
    pub device: DeviceId,
    pub device_name: String,
    /// Peers must present the same workspace id to sync with each other.
    pub workspace: String,
    pub watch: bool,
    pub rescan_every: Duration,
}

#[cfg_attr(not(test), allow(dead_code))] // FullScan/Snapshot are driven by tests and diagnostics
pub enum Command {
    PeerUp { conn: ConnId, outbox: UnboundedSender<SyncMessage> },
    PeerDown { conn: ConnId },
    Message { conn: ConnId, msg: SyncMessage },
    LocalChanged { paths: Vec<String>, force: bool },
    FullScan,
    Snapshot(Sender<Snapshot>),
    Shutdown,
}

#[derive(Debug, Clone)]
pub enum SyncEvent {
    /// Peers connected, files waiting to arrive.
    Status { peers: usize, pending: usize },
    /// The first catch-up with a peer finished; `received` files arrived.
    Synced { peer: String, received: usize },
    Applied { path: String, action: &'static str, peer: String },
    /// A concurrent edit lost; the local version was kept at `copy`.
    Conflict {
        path: String,
        copy: String,
        ours: Option<String>,
        theirs: Option<String>,
        peer: String,
    },
    Error { path: Option<String>, message: String },
}

pub type EventSink = Arc<dyn Fn(SyncEvent) + Send + Sync>;

/// Counters for tests and diagnostics.
#[derive(Debug, Clone, Default)]
pub struct Snapshot {
    pub peers: usize,
    pub caught_up_peers: usize,
    pub pending: usize,
    pub inflight: usize,
    pub data_msgs_in: u64,
    pub data_bytes_in: u64,
    pub data_bytes_out: u64,
    pub requests_in: u64,
    pub records_in: u64,
    pub local_copies: u64,
    pub max_seq: u64,
    pub live: u64,
    pub tombstones: u64,
    pub epoch: u64,
    pub peer_ups: u64,
    pub peer_downs: u64,
    pub hellos: u64,
    /// Messages for a link the engine does not know (should stay 0).
    pub orphan_msgs: u64,
    /// Time spent per engine stage: (stage, calls, total microseconds).
    pub profile: Vec<(String, u64, u128)>,
}

#[derive(Clone)]
#[allow(dead_code)] // `device` is kept for diagnostics
pub struct SyncHandle {
    tx: Sender<Command>,
    pub device: DeviceId,
    pub root: PathBuf,
    pub workspace: String,
}

#[cfg_attr(not(test), allow(dead_code))]
impl SyncHandle {
    pub fn send(&self, cmd: Command) -> bool {
        self.tx.send(cmd).is_ok()
    }
    pub fn peer_up(&self, conn: ConnId, outbox: UnboundedSender<SyncMessage>) {
        self.send(Command::PeerUp { conn, outbox });
    }
    pub fn peer_down(&self, conn: ConnId) {
        self.send(Command::PeerDown { conn });
    }
    pub fn message(&self, conn: ConnId, msg: SyncMessage) {
        self.send(Command::Message { conn, msg });
    }
    pub fn local_changed(&self, paths: Vec<String>, force: bool) {
        self.send(Command::LocalChanged { paths, force });
    }
    pub fn rescan(&self) {
        self.send(Command::FullScan);
    }
    pub fn shutdown(&self) {
        self.send(Command::Shutdown);
    }
    pub fn snapshot(&self, timeout: Duration) -> Option<Snapshot> {
        let (tx, rx) = mpsc::channel();
        if !self.send(Command::Snapshot(tx)) {
            return None;
        }
        rx.recv_timeout(timeout).ok()
    }
}

/// Open the index, start the engine thread, and (optionally) the watcher.
pub fn start(cfg: SyncConfig, events: EventSink) -> Result<SyncHandle, String> {
    let state = cfg.root.join(".0g").join("sync");
    fs::create_dir_all(state.join("tmp")).map_err(|e| format!("cannot create sync state: {e}"))?;
    let index = Index::open(&state.join("index.db"), &cfg.device)
        .map_err(|e| format!("cannot open sync index: {e}"))?;
    let (tx, rx) = mpsc::channel();
    let handle = SyncHandle {
        tx: tx.clone(),
        device: cfg.device.clone(),
        root: cfg.root.clone(),
        workspace: cfg.workspace.clone(),
    };
    std::thread::Builder::new()
        .name("0g-sync".into())
        .spawn(move || {
            let watcher = if cfg.watch { start_watcher(&cfg.root, tx) } else { None };
            let mut engine = Engine::new(cfg, state, index, events);
            engine.run(rx);
            drop(watcher);
        })
        .map_err(|e| format!("cannot start sync thread: {e}"))?;
    Ok(handle)
}

type Watcher = notify_debouncer_mini::Debouncer<notify_debouncer_mini::notify::RecommendedWatcher>;

fn start_watcher(root: &Path, tx: Sender<Command>) -> Option<Watcher> {
    use notify_debouncer_mini::{new_debouncer, notify::RecursiveMode, DebounceEventResult};
    let base = root.to_path_buf();
    let mut deb = new_debouncer(Duration::from_millis(300), move |res: DebounceEventResult| {
        let Ok(events) = res else { return };
        let mut paths: Vec<String> = events
            .into_iter()
            .filter_map(|e| {
                let rel = e.path.strip_prefix(&base).ok()?.to_str()?.replace('\\', "/");
                let reserved = rel.is_empty()
                    || rel == ".0g"
                    || rel.starts_with(".0g/")
                    || rel == ".git"
                    || rel.starts_with(".git/");
                (!reserved).then_some(rel)
            })
            .collect();
        paths.sort();
        paths.dedup();
        if !paths.is_empty() {
            let _ = tx.send(Command::LocalChanged { paths, force: false });
        }
    })
    .ok()?;
    deb.watcher().watch(root, RecursiveMode::Recursive).ok()?;
    Some(deb)
}

struct Peer {
    outbox: UnboundedSender<SyncMessage>,
    since: Instant,
    last_resend: Option<Instant>,
    device: Option<DeviceId>,
    name: String,
    hello_epoch: u64,
    /// Local sequence we have streamed to this peer (after it sent Want).
    pushed: Option<u64>,
    caught_up: bool,
    received: usize,
    reported: bool,
}

struct Job {
    id: u64,
    target: FileRecord,
    target_device: DeviceId,
    version: Version,
    conflict: bool,
    /// Local record when the decision was made — the precondition.
    base: Option<LocalEntry>,
    source: Option<ConnId>,
    bad_sources: HashSet<ConnId>,
    temp: PathBuf,
    have: u64,
    next_offset: u64,
    buffered: BTreeMap<u64, Vec<u8>>,
    inflight: usize,
    attempts: u32,
    /// Hash of bytes [0, have), computed as they arrive.
    ident: Identifier,
    /// Set when the bytes came from a local file already verified against the
    /// index, so there is nothing new to hash.
    known: Option<ContentId>,
}

struct Pending {
    path: String,
    job: u64,
    offset: u64,
    len: u32,
    conn: ConnId,
    sent: Instant,
}

enum Step {
    /// Applied; the caller may re-evaluate the path.
    Done,
    /// Waiting for bytes from a peer.
    Pending,
    /// Gave up for now (error already reported).
    Stop,
}

struct Engine {
    cfg: SyncConfig,
    state: PathBuf,
    index: Index,
    rules: IgnoreRules,
    events: EventSink,
    peers: HashMap<ConnId, Peer>,
    jobs: BTreeMap<String, Job>,
    inflight: HashMap<u64, Pending>,
    next_id: u64,
    failed: HashMap<String, (Version, Instant)>,
    last_scan: Instant,
    last_pump: Instant,
    last_retry: Instant,
    last_gc: Option<Instant>,
    last_status: (usize, usize),
    stats: Snapshot,
    prof: BTreeMap<&'static str, (u64, Duration)>,
}

impl Engine {
    fn new(cfg: SyncConfig, state: PathBuf, index: Index, events: EventSink) -> Engine {
        let rules = IgnoreRules::load(&cfg.root);
        let now = Instant::now();
        Engine {
            cfg,
            state,
            index,
            rules,
            events,
            peers: HashMap::new(),
            jobs: BTreeMap::new(),
            inflight: HashMap::new(),
            next_id: 1,
            failed: HashMap::new(),
            last_scan: now,
            last_pump: now,
            last_retry: now,
            last_gc: None,
            last_status: (usize::MAX, usize::MAX),
            stats: Snapshot::default(),
            prof: BTreeMap::new(),
        }
    }

    fn run(&mut self, rx: Receiver<Command>) {
        self.full_scan();
        self.reconcile_all();
        let (live, dead) = self.index.count_local();
        log::info!(
            "sync engine ready: {} ({} paths, {} tombstones, device {}, epoch {})",
            self.cfg.root.display(),
            live,
            dead,
            self.cfg.device,
            self.index.epoch
        );
        loop {
            match rx.recv_timeout(Duration::from_millis(200)) {
                Ok(Command::Shutdown) | Err(RecvTimeoutError::Disconnected) => break,
                Ok(cmd) => self.handle(cmd),
                Err(RecvTimeoutError::Timeout) => {}
            }
            self.tick();
        }
    }

    fn hello(&self) -> SyncMessage {
        SyncMessage::Hello {
            workspace: self.cfg.workspace.clone(),
            device: self.cfg.device.clone(),
            name: self.cfg.device_name.clone(),
            epoch: self.index.epoch,
            max_seq: self.index.max_seq(),
            proto: SYNC_PROTO,
        }
    }

    /// Ask an anonymous link to introduce itself again (rate-limited), and
    /// re-send our own introduction in case that was lost too.
    fn request_hello(&mut self, conn: ConnId) {
        let hello = self.hello();
        if let Some(p) = self.peers.get_mut(&conn) {
            if p.device.is_none() && p.last_resend.map_or(true, |t| t.elapsed() > Duration::from_secs(2)) {
                p.last_resend = Some(Instant::now());
                let _ = p.outbox.send(SyncMessage::Resend);
                let _ = p.outbox.send(hello);
            }
        }
    }

    fn prof(&mut self, stage: &'static str, since: Instant) {
        let e = self.prof.entry(stage).or_insert((0, Duration::ZERO));
        e.0 += 1;
        e.1 += since.elapsed();
    }

    // ── Events ────────────────────────────────────────────────────────────────

    fn emit(&self, e: SyncEvent) {
        (self.events)(e);
    }

    fn error(&self, path: Option<&str>, message: String) {
        log::warn!("sync: {}{}", path.map(|p| format!("{p}: ")).unwrap_or_default(), message);
        self.emit(SyncEvent::Error { path: path.map(str::to_string), message });
    }

    fn status(&mut self) {
        let s = (self.peers.values().filter(|p| p.device.is_some()).count(), self.jobs.len());
        if s != self.last_status {
            self.last_status = s;
            self.emit(SyncEvent::Status { peers: s.0, pending: s.1 });
        }
    }

    // ── Commands ──────────────────────────────────────────────────────────────

    fn handle(&mut self, cmd: Command) {
        match cmd {
            Command::PeerUp { conn, outbox } => {
                self.stats.peer_ups += 1;
                // Make sure what we announce reflects the disk right now.
                if self.last_scan.elapsed() > Duration::from_secs(2) {
                    self.full_scan();
                }
                let _ = outbox.send(self.hello());
                self.peers.insert(
                    conn,
                    Peer {
                        outbox,
                        since: Instant::now(),
                        last_resend: None,
                        device: None,
                        name: String::new(),
                        hello_epoch: 0,
                        pushed: None,
                        caught_up: false,
                        received: 0,
                        reported: false,
                    },
                );
            }
            Command::PeerDown { conn } => {
                self.stats.peer_downs += 1;
                self.peers.remove(&conn);
                self.inflight.retain(|_, p| p.conn != conn);
                for job in self.jobs.values_mut() {
                    if job.source == Some(conn) {
                        reset_transfer(job);
                    }
                }
            }
            Command::Message { conn, msg } => self.on_message(conn, msg),
            Command::LocalChanged { paths, force } => self.local_changed(paths, force),
            Command::FullScan => {
                self.full_scan();
                self.reconcile_all();
            }
            Command::Snapshot(reply) => {
                let mut s = self.stats.clone();
                s.peers = self.peers.values().filter(|p| p.device.is_some()).count();
                s.caught_up_peers = self.peers.values().filter(|p| p.caught_up).count();
                s.pending = self.jobs.len();
                s.inflight = self.inflight.len();
                s.max_seq = self.index.max_seq();
                let (live, dead) = self.index.count_local();
                s.live = live;
                s.tombstones = dead;
                s.epoch = self.index.epoch;
                s.profile = self
                    .prof
                    .iter()
                    .map(|(k, (n, d))| (k.to_string(), *n, d.as_micros()))
                    .collect();
                let _ = reply.send(s);
            }
            Command::Shutdown => {}
        }
        self.status();
    }

    fn tick(&mut self) {
        let now = Instant::now();

        // Requests that were never answered: restart that file's transfer from
        // the last byte we actually have.
        let expired: Vec<u64> = self
            .inflight
            .iter()
            .filter(|(_, p)| now.duration_since(p.sent) > REQUEST_TIMEOUT)
            .map(|(id, _)| *id)
            .collect();
        for id in expired {
            if let Some(p) = self.inflight.remove(&id) {
                if let Some(job) = self.jobs.get_mut(&p.path) {
                    if job.id == p.job {
                        if let Some(c) = job.source {
                            job.bad_sources.insert(c);
                        }
                        reset_transfer(job);
                    }
                }
                let job = p.job;
                self.inflight.retain(|_, q| q.job != job);
            }
        }

        if now.duration_since(self.last_pump) > Duration::from_secs(2) {
            self.last_pump = now;
            self.pump_all();
            let anonymous: Vec<ConnId> = self
                .peers
                .iter()
                .filter(|(_, p)| p.device.is_none() && p.since.elapsed() > Duration::from_secs(2))
                .map(|(c, _)| *c)
                .collect();
            for c in anonymous {
                self.request_hello(c);
            }
        }
        if now.duration_since(self.last_retry) > RETRY_FAILED_AFTER {
            self.last_retry = now;
            let retry: Vec<String> = self
                .failed
                .iter()
                .filter(|(_, (_, at))| at.elapsed() >= RETRY_FAILED_AFTER)
                .map(|(p, _)| p.clone())
                .collect();
            for p in retry {
                self.failed.remove(&p);
                self.reconcile(&p);
            }
        }
        if now.duration_since(self.last_scan) > self.cfg.rescan_every {
            self.full_scan();
            self.reconcile_all();
        }
        if self.last_gc.map_or(true, |t| now.duration_since(t) > Duration::from_secs(6 * 3600)) {
            self.last_gc = Some(now);
            self.gc();
        }
        self.status();
    }

    // ── Local side ────────────────────────────────────────────────────────────

    fn full_scan(&mut self) {
        self.last_scan = Instant::now();
        let root = self.cfg.root.clone();
        // Rules are reloaded on every full scan: a .gitignore can change while
        // the watcher is not looking (app closed, event overflow).
        self.rules = IgnoreRules::load(&root);
        let device = self.cfg.device.clone();
        let scan = Scan { root: &root, rules: &self.rules, device: &device };
        if let Err(e) = scan.full(&mut self.index) {
            self.error(None, format!("scan failed: {e}"));
        }
        self.push_updates();
    }

    fn local_changed(&mut self, paths: Vec<String>, force: bool) {
        if paths.iter().any(|p| IgnoreRules::is_rules_file(p)) {
            // The definition of the workspace changed: rescan everything.
            self.full_scan();
            self.reconcile_all();
            return;
        }
        let root = self.cfg.root.clone();
        let device = self.cfg.device.clone();
        let changed = {
            let scan = Scan { root: &root, rules: &self.rules, device: &device };
            match scan.paths(&mut self.index, &paths, force) {
                Ok(c) => c,
                Err(e) => {
                    self.error(None, format!("scan failed: {e}"));
                    vec![]
                }
            }
        };
        // A local edit may unblock (or supersede) a pending remote decision.
        let touched: HashSet<String> = changed.into_iter().chain(paths).collect();
        for p in touched {
            if self.index.remotes_for(&p).is_empty() {
                continue;
            }
            self.reconcile(&p);
        }
        self.push_updates();
    }

    /// Stream every local change the peer has not seen yet.
    fn push_updates(&mut self) {
        let t = Instant::now();
        self.push_updates_inner();
        self.prof("push_updates", t);
    }

    fn push_updates_inner(&mut self) {
        let conns: Vec<ConnId> = self
            .peers
            .iter()
            .filter(|(_, p)| p.pushed.is_some())
            .map(|(c, _)| *c)
            .collect();
        for conn in conns {
            let from = self.peers[&conn].pushed.unwrap_or(0);
            let upto = self.send_since(conn, from, false);
            if let Some(p) = self.peers.get_mut(&conn) {
                p.pushed = Some(upto);
            }
        }
    }

    /// Send local records with seq > `from` in batches. Records the peer is
    /// already known to hold (same version, same content) are skipped, but the
    /// watermark still advances. Returns the last sequence covered.
    fn send_since(&mut self, conn: ConnId, from: u64, initial: bool) -> u64 {
        let Some(peer) = self.peers.get(&conn) else { return from };
        let device = peer.device.clone();
        let outbox = peer.outbox.clone();
        let mut cursor = from;
        loop {
            let batch = self.index.local_since(cursor, INDEX_BATCH);
            let Some(last) = batch.last().map(|r| r.seq) else { break };
            let records: Vec<FileRecord> = batch
                .into_iter()
                .filter(|r| match &device {
                    Some(d) => !self.peer_has(d, r),
                    None => true,
                })
                .collect();
            if !records.is_empty() || initial {
                let _ = outbox.send(SyncMessage::Index {
                    epoch: self.index.epoch,
                    records,
                    upto: last,
                    done: false,
                });
            }
            cursor = last;
        }
        if initial {
            let _ = outbox.send(SyncMessage::Index {
                epoch: self.index.epoch,
                records: vec![],
                upto: cursor,
                done: true,
            });
        }
        cursor
    }

    fn peer_has(&self, device: &str, rec: &FileRecord) -> bool {
        self.index
            .remote(device, &rec.path)
            .map(|r| r.version == rec.version && same_content(&r, rec))
            .unwrap_or(false)
    }

    // ── Remote side ───────────────────────────────────────────────────────────

    fn on_message(&mut self, conn: ConnId, msg: SyncMessage) {
        if !self.peers.contains_key(&conn) {
            self.stats.orphan_msgs += 1;
            log::warn!("sync: message for unknown link {conn}: {msg:?}");
            return;
        }
        if matches!(msg, SyncMessage::Hello { .. }) {
            self.stats.hellos += 1;
        } else if !matches!(msg, SyncMessage::Resend) && self.peers[&conn].device.is_none() {
            // Traffic from a link that never introduced itself: its Hello was lost.
            self.request_hello(conn);
        }
        match msg {
            SyncMessage::Hello { workspace, device, name, epoch, proto, .. } => {
                if proto != SYNC_PROTO {
                    self.error(None, format!("{name} runs an incompatible sync protocol ({proto})"));
                    return;
                }
                if workspace != self.cfg.workspace {
                    self.error(None, format!("{name} is in a different workspace"));
                    return;
                }
                if device == self.cfg.device || device.is_empty() || device.len() > 64 {
                    self.error(
                        None,
                        format!("{name} presented device id {device:?}, which cannot sync with this device \
                                 (two installs sharing one data folder?)"),
                    );
                    return;
                }
                let from_seq = match self.index.peer(&device) {
                    Some(p) if p.epoch == epoch => p.max_seq,
                    _ => 0,
                };
                if let Some(p) = self.peers.get_mut(&conn) {
                    p.device = Some(device);
                    p.name = name;
                    p.hello_epoch = epoch;
                    let _ = p.outbox.send(SyncMessage::Want { epoch, from_seq });
                }
            }
            SyncMessage::Want { epoch, from_seq } => {
                let from = if epoch == self.index.epoch { from_seq } else { 0 };
                let upto = self.send_since(conn, from, true);
                if let Some(p) = self.peers.get_mut(&conn) {
                    p.pushed = Some(upto);
                }
            }
            SyncMessage::Index { epoch, records, upto, done } => {
                self.on_index(conn, epoch, records, upto, done)
            }
            SyncMessage::Request { id, hash, offset, len } => self.serve(conn, id, &hash, offset, len),
            SyncMessage::Data { id, data, .. } => self.on_data(conn, id, &data),
            SyncMessage::NotFound { id } => self.on_not_found(conn, id),
            SyncMessage::Resend => {
                let hello = self.hello();
                if let Some(p) = self.peers.get(&conn) {
                    let _ = p.outbox.send(hello);
                }
            }
        }
    }

    fn on_index(&mut self, conn: ConnId, epoch: u64, records: Vec<FileRecord>, upto: u64, done: bool) {
        let Some(peer) = self.peers.get(&conn) else { return };
        let Some(device) = peer.device.clone() else { return };
        if epoch != peer.hello_epoch {
            return; // left over from before the peer rebuilt its index
        }
        let name = peer.name.clone();
        let mut valid = Vec::with_capacity(records.len());
        for r in records {
            match validate_record(&r) {
                Ok(()) => valid.push(r),
                Err(e) => self.error(Some(&r.path), format!("rejected record from {name}: {e}")),
            }
        }
        self.stats.records_in += valid.len() as u64;
        let stored = (|| -> rusqlite::Result<()> {
            let tx = self.index.transaction()?;
            tx.put_remote(&device, &name, epoch, upto, &valid)?;
            tx.commit()
        })();
        if let Err(e) = stored {
            self.error(None, format!("could not store index from {name}: {e}"));
            return;
        }
        // Creations shallow-first, then deletions deep-first: a renamed file's
        // new path is filled (from the old file, locally) before the old one goes.
        valid.sort_by_key(|r| {
            let depth = r.path.matches('/').count() as i64;
            (r.deleted, if r.deleted { -depth } else { depth }, r.path.clone())
        });
        for r in &valid {
            self.reconcile(&r.path);
        }
        if done {
            if let Some(p) = self.peers.get_mut(&conn) {
                p.caught_up = true;
            }
            // Also picks up anything stored earlier but not applied (a crash
            // between storing a batch and acting on it).
            self.reconcile_all();
        }
        self.push_updates();
        self.report_caught_up();
    }

    fn reconcile_all(&mut self) {
        let mut paths = self.index.remote_paths();
        paths.sort_by_key(|p| (p.matches('/').count(), p.clone()));
        for p in paths {
            self.reconcile(&p);
        }
        self.push_updates();
        self.report_caught_up();
    }

    /// Bring one path in line with what peers have announced.
    fn reconcile(&mut self, path: &str) {
        let t = Instant::now();
        self.reconcile_inner(path);
        self.prof("reconcile", t);
    }

    fn reconcile_inner(&mut self, path: &str) {
        for _ in 0..4 {
            let local = self.index.local(path);
            let candidates = frontier(self.index.remotes_for(path));
            let mut action = None;
            for (device, r) in candidates {
                if self.rules.is_ignored(path, r.is_dir) {
                    return;
                }
                let d = decide(local.as_ref().map(|l| &l.rec), &r);
                if d != Decision::Nothing {
                    action = Some((device, r, d));
                    break;
                }
            }
            let Some((device, r, d)) = action else { return };

            if let Some(job) = self.jobs.get(path) {
                if job.target.version == r.version && job.target.hash == r.hash {
                    return; // already fetching exactly this
                }
            }
            if let Some((v, at)) = self.failed.get(path) {
                if *v == r.version && at.elapsed() < RETRY_FAILED_AFTER {
                    return;
                }
            }

            // On Windows and macOS "README.md" and "readme.md" are one file.
            // This must be checked before looking at the disk: a lookup of the
            // peer's spelling would find our differently-cased file and treat it
            // as the same path.
            let creating = local.as_ref().map_or(true, |l| l.rec.deleted) && !r.deleted;
            if creating && cfg!(any(windows, target_os = "macos")) {
                if let Some(twin) = self.index.case_twin(path) {
                    self.fail(
                        path,
                        &r.version,
                        format!("differs only in letter case from {twin}; this file system cannot hold both"),
                    );
                    return;
                }
            }

            if !self.disk_matches(path, local.as_ref()) {
                // Edited since the last scan. Record that edit as ours first —
                // it may well beat the peer's version — then decide again.
                let root = self.cfg.root.clone();
                let device_id = self.cfg.device.clone();
                let scan = Scan { root: &root, rules: &self.rules, device: &device_id };
                let _ = scan.paths(&mut self.index, &[path.to_string()], true);
                continue;
            }

            let step = match d {
                Decision::Nothing => Step::Done,
                Decision::MergeVersion { version } => {
                    if let Some(l) = &local {
                        let mut rec = l.rec.clone();
                        rec.version = version;
                        self.put_local(&rec, l.disk_mtime_ns);
                    }
                    Step::Done
                }
                Decision::Adopt { version } => self.adopt(path, local, &device, r, version, false),
                Decision::ConflictTheirsWins { version } => {
                    self.adopt(path, local, &device, r, version, true)
                }
            };
            match step {
                Step::Done => continue,
                Step::Pending | Step::Stop => return,
            }
        }
    }

    /// Does the disk still hold exactly what the local record says?
    fn disk_matches(&self, path: &str, local: Option<&LocalEntry>) -> bool {
        let abs = self.cfg.root.join(path);
        let meta = abs.symlink_metadata();
        match (local.filter(|l| !l.rec.deleted), meta) {
            (None, Err(_)) => true,
            (None, Ok(_)) => false,
            (Some(_), Err(_)) => false,
            (Some(l), Ok(m)) => {
                if l.rec.is_dir {
                    return m.is_dir();
                }
                if !m.is_file() {
                    return false;
                }
                if m.len() == l.rec.size && l.disk_mtime_ns == Some(mtime_ns(&m)) {
                    return true;
                }
                identify_file(&abs).map(|id| Some(id.hash) == l.rec.hash).unwrap_or(false)
            }
        }
    }

    fn put_local(&mut self, rec: &FileRecord, disk_mtime: Option<i64>) {
        let t = Instant::now();
        if let Err(e) = self.index.put_local_now(rec, disk_mtime) {
            self.error(Some(&rec.path), format!("index write failed: {e}"));
        }
        self.prof("index.put_local", t);
    }

    fn peer_name(&self, device: &str) -> String {
        self.peers
            .values()
            .find(|p| p.device.as_deref() == Some(device))
            .map(|p| p.name.clone())
            .or_else(|| self.index.peer(device).map(|p| p.name))
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| device.chars().take(7).collect())
    }

    fn fail(&mut self, path: &str, version: &Version, message: String) -> Step {
        self.failed.insert(path.to_string(), (version.clone(), Instant::now()));
        self.error(Some(path), message);
        Step::Stop
    }

    fn adopt(
        &mut self,
        path: &str,
        local: Option<LocalEntry>,
        device: &str,
        r: FileRecord,
        version: Version,
        conflict: bool,
    ) -> Step {
        let abs = self.cfg.root.join(path);
        let peer = self.peer_name(device);

        if r.deleted {
            if let Ok(meta) = abs.symlink_metadata() {
                if meta.is_dir() {
                    if fs::remove_dir(&abs).is_err() {
                        // Not empty: it holds something the deleting peer never
                        // saw. Keep the directory and out-version the deletion so
                        // peers restore it instead.
                        if let Some(l) = &local {
                            let mut rec = l.rec.clone();
                            rec.version = l.rec.version.merged(&r.version).bumped(&self.cfg.device);
                            self.put_local(&rec, None);
                        }
                        return Step::Done;
                    }
                } else if let Err(e) = self.preserve(path) {
                    return self.fail(path, &r.version, format!("could not set aside before deleting: {e}"));
                }
                self.emit(SyncEvent::Applied { path: path.into(), action: "deleted", peer });
            }
            let mut rec = r.clone();
            rec.version = version;
            self.put_local(&rec, None);
            return Step::Done;
        }

        if r.is_dir {
            if let Ok(meta) = abs.symlink_metadata() {
                if !meta.is_dir() {
                    if let Err(e) = self.preserve(path) {
                        return self.fail(path, &r.version, format!("file in the way of a folder: {e}"));
                    }
                }
            }
            if let Err(e) = fs::create_dir_all(&abs) {
                return self.fail(path, &r.version, format!("could not create folder: {e}"));
            }
            let mut rec = r.clone();
            rec.version = version;
            self.put_local(&rec, None);
            return Step::Done;
        }

        // We may already hold these bytes (identical content reached us some
        // other way, or a CRLF/LF twin): then only the version changes.
        if !conflict {
            if let Some(l) = &local {
                if !l.rec.deleted && !l.rec.is_dir && same_content(&l.rec, &r) {
                    let mut rec = r.clone();
                    rec.version = version;
                    rec.hash = l.rec.hash.clone();
                    rec.norm_hash = l.rec.norm_hash.clone();
                    rec.is_text = l.rec.is_text;
                    rec.size = l.rec.size;
                    self.put_local(&rec, l.disk_mtime_ns);
                    return Step::Done;
                }
            }
        }

        let Some(hash) = r.hash.clone() else { return Step::Stop };
        let temp = self.temp_path(path, &hash);
        // Resume: hash the bytes already on disk once, then keep hashing new ones.
        let mut ident = Identifier::default();
        let mut have = 0u64;
        if let Ok(mut f) = fs::File::open(&temp) {
            let mut buf = vec![0u8; 64 * 1024];
            while have < r.size {
                match f.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let n = n.min((r.size - have) as usize);
                        ident.update(&buf[..n]);
                        have += n as u64;
                    }
                }
            }
        }
        let id = self.next_id;
        self.next_id += 1;
        let job = Job {
            id,
            target: r,
            target_device: device.to_string(),
            version,
            conflict,
            base: local,
            source: None,
            bad_sources: HashSet::new(),
            temp,
            have,
            next_offset: have,
            buffered: BTreeMap::new(),
            inflight: 0,
            attempts: 0,
            ident,
            known: None,
        };
        self.jobs.insert(path.to_string(), job);

        if self.copy_locally(path) {
            return self.finish(path);
        }
        if self.jobs.get(path).is_some_and(|j| j.have >= j.target.size) {
            return self.finish(path); // empty file, or a complete leftover temp
        }
        self.pump(path);
        Step::Pending
    }

    /// Fill the job from a file we already have with the same content (a
    /// rename, a copy, a duplicate). No network involved.
    fn copy_locally(&mut self, path: &str) -> bool {
        let Some(job) = self.jobs.get(path) else { return false };
        let Some(hash) = job.target.hash.clone() else { return false };
        let temp = job.temp.clone();
        for e in self.index.local_with_hash(&hash) {
            if e.rec.path == path {
                continue;
            }
            let src = self.cfg.root.join(&e.rec.path);
            if !self.disk_matches(&e.rec.path, Some(&e)) {
                continue;
            }
            if fs::copy(&src, &temp).is_ok() {
                if let Some(job) = self.jobs.get_mut(path) {
                    job.have = job.target.size;
                    job.next_offset = job.target.size;
                    job.known = Some(ContentId {
                        hash: hash.clone(),
                        norm_hash: e.rec.norm_hash.clone(),
                        is_text: e.rec.is_text,
                        size: e.rec.size,
                    });
                }
                self.stats.local_copies += 1;
                return true;
            }
        }
        false
    }

    fn temp_path(&self, path: &str, hash: &str) -> PathBuf {
        use sha2::{Digest, Sha256};
        let tag = hex(&Sha256::digest(path.as_bytes())[..6]);
        self.state.join("tmp").join(format!("{}-{tag}.part", &hash[..hash.len().min(32)]))
    }

    /// Move a file out of the way into `.0g/sync/versions/` instead of deleting it.
    fn preserve(&self, path: &str) -> std::io::Result<()> {
        let src = self.cfg.root.join(path);
        if !src.exists() {
            return Ok(());
        }
        let stamp = chrono::Utc::now().timestamp();
        let dest = self.state.join("versions").join(format!("{path}~{stamp}"));
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::rename(&src, &dest)
    }

    // ── Transfers ─────────────────────────────────────────────────────────────

    fn pump_all(&mut self) {
        // Only jobs that could send something now; cloning every pending path
        // on each completion made a 2000-file sync quadratic.
        let paths: Vec<String> = self
            .jobs
            .iter()
            .filter(|(_, j)| j.inflight < JOB_WINDOW && j.next_offset < j.target.size)
            .map(|(p, _)| p.clone())
            .take(GLOBAL_WINDOW)
            .collect();
        for p in paths {
            if self.inflight.len() >= GLOBAL_WINDOW {
                break;
            }
            self.pump(&p);
        }
    }

    /// Choose a source for a job (if it has none) and keep its window full.
    fn pump(&mut self, path: &str) {
        let connected: Vec<(ConnId, DeviceId)> = self
            .peers
            .iter()
            .filter_map(|(c, p)| p.device.clone().map(|d| (*c, d)))
            .collect();
        let Some(job) = self.jobs.get(path) else { return };
        if job.have >= job.target.size {
            return;
        }
        let hash = job.target.hash.clone().unwrap_or_default();
        let source_ok = job.source.is_some_and(|c| connected.iter().any(|(cc, _)| *cc == c));
        if !source_ok {
            let holders = self.index.devices_with_hash(&hash);
            let preferred = job.target_device.clone();
            let bad = job.bad_sources.clone();
            let pick = connected
                .iter()
                .filter(|(c, d)| holders.contains(d) && !bad.contains(c))
                .min_by_key(|(_, d)| *d != preferred)
                .map(|(c, _)| *c);
            let job = self.jobs.get_mut(path).unwrap();
            job.source = pick;
            if pick.is_none() {
                return; // nobody online has it yet; retried on the next pump
            }
        }

        let job = self.jobs.get_mut(path).unwrap();
        let conn = job.source.unwrap();
        let Some(outbox) = self.peers.get(&conn).map(|p| p.outbox.clone()) else { return };
        while job.inflight < JOB_WINDOW
            && job.next_offset < job.target.size
            && self.inflight.len() < GLOBAL_WINDOW
        {
            let len = (job.target.size - job.next_offset).min(CHUNK as u64) as u32;
            let id = self.next_id;
            self.next_id += 1;
            self.inflight.insert(
                id,
                Pending {
                    path: path.to_string(),
                    job: job.id,
                    offset: job.next_offset,
                    len,
                    conn,
                    sent: Instant::now(),
                },
            );
            let _ = outbox.send(SyncMessage::Request {
                id,
                hash: hash.clone(),
                offset: job.next_offset,
                len,
            });
            job.next_offset += len as u64;
            job.inflight += 1;
        }
    }

    fn on_data(&mut self, conn: ConnId, id: u64, data: &str) {
        let Some(p) = self.inflight.remove(&id) else { return }; // late or duplicate
        let bytes = base64::engine::general_purpose::STANDARD.decode(data).unwrap_or_default();
        self.stats.data_msgs_in += 1;
        self.stats.data_bytes_in += bytes.len() as u64;
        let Some(job) = self.jobs.get_mut(&p.path) else { return };
        if job.id != p.job {
            return; // the job was replaced by a newer version of the file
        }
        job.inflight = job.inflight.saturating_sub(1);
        if bytes.len() != p.len as usize {
            // A short or long chunk is a broken or lying peer: restart elsewhere.
            job.bad_sources.insert(conn);
            reset_transfer(job);
            let jid = job.id;
            self.inflight.retain(|_, q| q.job != jid);
            self.pump(&p.path);
            return;
        }
        if p.offset == job.have {
            let t = Instant::now();
            let appended = append(&job.temp, &bytes);
            let el = t.elapsed();
            let e = self.prof.entry("on_data.append").or_insert((0, Duration::ZERO));
            e.0 += 1;
            e.1 += el;
            if appended.is_err() {
                let v = job.target.version.clone();
                self.jobs.remove(&p.path);
                self.fail(&p.path, &v, "could not write temp file".into());
                return;
            }
            job.ident.update(&bytes);
            job.have += bytes.len() as u64;
            while let Some(next) = job.buffered.remove(&job.have) {
                if append(&job.temp, &next).is_err() {
                    // Leave it buffered-out; the gap is re-requested on the next pump.
                    job.next_offset = job.have;
                    break;
                }
                job.ident.update(&next);
                job.have += next.len() as u64;
            }
        } else if p.offset > job.have {
            job.buffered.insert(p.offset, bytes);
        }
        let complete = job.have >= job.target.size;
        if complete {
            let path = p.path.clone();
            if let Step::Done = self.finish(&path) {
                self.reconcile(&path);
            }
            self.push_updates();
            self.report_caught_up();
            self.pump_all();
        } else {
            self.pump(&p.path);
        }
    }

    fn on_not_found(&mut self, conn: ConnId, id: u64) {
        let Some(p) = self.inflight.remove(&id) else { return };
        if let Some(job) = self.jobs.get_mut(&p.path) {
            if job.id == p.job {
                job.bad_sources.insert(conn);
                reset_transfer(job);
                let jid = job.id;
                self.inflight.retain(|_, q| q.job != jid);
            }
        }
        self.pump(&p.path);
    }

    /// Verify the downloaded bytes and swap them into place.
    fn finish(&mut self, path: &str) -> Step {
        let t = Instant::now();
        let step = self.finish_inner(path);
        self.prof("finish(total)", t);
        step
    }

    fn finish_inner(&mut self, path: &str) -> Step {
        let Some(mut job) = self.jobs.remove(path) else { return Step::Stop };
        let expected = job.target.hash.clone().unwrap_or_default();
        let t = Instant::now();
        // An empty file never receives a chunk, so its temp file must be made here.
        if job.target.size == 0 && fs::File::create(&job.temp).is_err() {
            let v = job.target.version.clone();
            return self.fail(path, &v, "could not create temp file".into());
        }
        let id: Option<ContentId> = Some(match job.known.take() {
            Some(k) => k,
            None => std::mem::take(&mut job.ident).finish(),
        });
        self.prof("finish.verify_hash", t);
        let verified = id.as_ref().is_some_and(|i| i.hash == expected);
        if !verified {
            let _ = fs::remove_file(&job.temp);
            job.attempts += 1;
            if let Some(c) = job.source {
                job.bad_sources.insert(c);
            }
            if job.attempts >= MAX_ATTEMPTS {
                let v = job.target.version.clone();
                return self.fail(path, &v, "content failed verification repeatedly; not applied".into());
            }
            self.error(Some(path), "received content did not match its hash; refetching".into());
            job.ident = Identifier::default();
            job.have = 0;
            job.next_offset = 0;
            job.buffered.clear();
            job.source = None;
            self.jobs.insert(path.to_string(), job);
            self.pump(path);
            return Step::Pending;
        }
        let id = id.unwrap();

        // Rule 1 again: the download took time; the user may have typed.
        if !self.disk_matches(path, job.base.as_ref()) {
            let root = self.cfg.root.clone();
            let device = self.cfg.device.clone();
            let scan = Scan { root: &root, rules: &self.rules, device: &device };
            let _ = scan.paths(&mut self.index, &[path.to_string()], true);
            return Step::Done; // the temp is kept; the next decision can reuse it
        }

        let abs = self.cfg.root.join(path);
        if let Some(parent) = abs.parent() {
            if let Err(e) = fs::create_dir_all(parent) {
                let v = job.target.version.clone();
                return self.fail(path, &v, format!("could not create parent folder: {e}"));
            }
        }
        if abs.is_dir() && fs::remove_dir(&abs).is_err() {
            let v = job.target.version.clone();
            return self.fail(path, &v, "a non-empty folder is in the way of this file".into());
        }

        let mut copy: Option<String> = None;
        if job.conflict {
            if let Some(base) = job.base.as_ref().filter(|b| !b.rec.deleted && !b.rec.is_dir) {
                let mut cp = conflict_copy_path(path, &base.rec);
                let mut n = 1;
                while self.cfg.root.join(&cp).exists() {
                    cp = format!("{}-{n}", conflict_copy_path(path, &base.rec));
                    n += 1;
                }
                if let Err(e) = fs::rename(&abs, self.cfg.root.join(&cp)) {
                    let v = job.target.version.clone();
                    return self.fail(path, &v, format!("could not keep local version aside: {e}"));
                }
                copy = Some(cp);
            }
        }

        let t = Instant::now();
        let renamed = fs::rename(&job.temp, &abs);
        self.prof("finish.rename", t);
        if let Err(e) = renamed {
            // Put our version back if we had moved it.
            if let Some(cp) = &copy {
                let _ = fs::rename(self.cfg.root.join(cp), &abs);
            }
            let v = job.target.version.clone();
            return self.fail(path, &v, format!("could not replace file (open elsewhere?): {e}"));
        }
        let disk_mtime = fs::metadata(&abs).map(|m| mtime_ns(&m)).ok();
        let rec = FileRecord {
            path: path.to_string(),
            is_dir: false,
            deleted: false,
            version: job.version.clone(),
            hash: Some(id.hash),
            norm_hash: id.norm_hash,
            is_text: id.is_text,
            size: id.size,
            modified_ns: job.target.modified_ns,
            modified_by: job.target.modified_by.clone(),
            seq: 0,
        };
        self.put_local(&rec, disk_mtime);

        let peer = self.peer_name(&job.target_device);
        if let Some(cp) = copy {
            self.register_copy(&cp);
            let read_small = |p: &Path| -> Option<String> {
                let m = fs::metadata(p).ok()?;
                if m.len() > CONFLICT_INLINE_MAX {
                    return None;
                }
                fs::read_to_string(p).ok()
            };
            self.emit(SyncEvent::Conflict {
                path: path.to_string(),
                copy: cp.clone(),
                ours: read_small(&self.cfg.root.join(&cp)),
                theirs: read_small(&abs),
                peer: peer.clone(),
            });
        }
        let action = if job.base.as_ref().is_some_and(|b| !b.rec.deleted) { "updated" } else { "created" };
        self.emit(SyncEvent::Applied { path: path.to_string(), action, peer });
        if let Some(conn) = job.source {
            if let Some(p) = self.peers.get_mut(&conn) {
                p.received += 1;
            }
        } else if let Some(p) = self
            .peers
            .values_mut()
            .find(|p| p.device.as_deref() == Some(job.target_device.as_str()))
        {
            p.received += 1;
        }
        Step::Done
    }

    /// Index a conflict copy we just created as a new local file.
    fn register_copy(&mut self, rel: &str) {
        let abs = self.cfg.root.join(rel);
        let (Ok(id), Ok(meta)) = (identify_file(&abs), fs::metadata(&abs)) else { return };
        let rec = FileRecord {
            path: rel.to_string(),
            is_dir: false,
            deleted: false,
            version: Version::default().bumped(&self.cfg.device),
            hash: Some(id.hash),
            norm_hash: id.norm_hash,
            is_text: id.is_text,
            size: id.size,
            modified_ns: now_ns(),
            modified_by: self.cfg.device.clone(),
            seq: 0,
        };
        self.put_local(&rec, Some(mtime_ns(&meta)));
    }

    fn serve(&mut self, conn: ConnId, id: u64, hash: &str, offset: u64, len: u32) {
        let t = Instant::now();
        self.serve_inner(conn, id, hash, offset, len);
        self.prof("serve", t);
    }

    fn serve_inner(&mut self, conn: ConnId, id: u64, hash: &str, offset: u64, len: u32) {
        self.stats.requests_in += 1;
        let Some(outbox) = self.peers.get(&conn).map(|p| p.outbox.clone()) else { return };
        // Only answer peers that completed the Hello (i.e. are in this workspace).
        if self.peers.get(&conn).and_then(|p| p.device.as_ref()).is_none() {
            return;
        }
        let len = len.min(CHUNK * 4) as u64;
        for e in self.index.local_with_hash(hash) {
            let abs = self.cfg.root.join(&e.rec.path);
            let Ok(m) = fs::metadata(&abs) else { continue };
            if m.len() != e.rec.size || e.disk_mtime_ns != Some(mtime_ns(&m)) || offset > m.len() {
                continue; // changed since indexed; the watcher will catch up
            }
            let Ok(mut f) = fs::File::open(&abs) else { continue };
            let want = len.min(m.len() - offset) as usize;
            let mut buf = vec![0u8; want];
            if f.seek(SeekFrom::Start(offset)).is_err() || f.read_exact(&mut buf).is_err() {
                continue;
            }
            self.stats.data_bytes_out += want as u64;
            let _ = outbox.send(SyncMessage::Data {
                id,
                data: base64::engine::general_purpose::STANDARD.encode(&buf),
                eof: offset + want as u64 >= m.len(),
            });
            return;
        }
        let _ = outbox.send(SyncMessage::NotFound { id });
    }

    /// Tell the UI once per connection when the initial catch-up is complete.
    fn report_caught_up(&mut self) {
        if self.jobs.values().any(|j| j.source.is_some()) {
            return;
        }
        let mut done = Vec::new();
        for p in self.peers.values_mut() {
            if p.caught_up && !p.reported {
                p.reported = true;
                done.push((p.name.clone(), p.received));
            }
        }
        for (peer, received) in done {
            self.emit(SyncEvent::Synced { peer, received });
        }
    }

    fn gc(&mut self) {
        let cutoff_ns = now_ns() - TOMBSTONE_RETENTION_SECS * 1_000_000_000;
        let cutoff_s = chrono::Utc::now().timestamp() - TOMBSTONE_RETENTION_SECS;
        if let Ok(tx) = self.index.transaction() {
            if tx.gc(cutoff_ns, cutoff_s).is_ok() {
                let _ = tx.commit();
            }
        }
        prune_versions(&self.state.join("versions"), VERSIONS_RETENTION);
        prune_older_than(&self.state.join("tmp"), TEMP_RETENTION);
    }
}

/// Peer records not dominated by another peer's record for the same path,
/// winner-first. Intermediate versions are skipped so a file that changed five
/// times while we were offline is fetched once, not five times.
fn frontier(records: Vec<(DeviceId, FileRecord)>) -> Vec<(DeviceId, FileRecord)> {
    let mut out: Vec<(DeviceId, FileRecord)> = records
        .iter()
        .filter(|(_, r)| {
            !records.iter().any(|(_, o)| o.version.compare(&r.version) == Order::Newer)
        })
        .cloned()
        .collect();
    out.sort_by(|a, b| {
        if wins_over(&a.1, &b.1) {
            std::cmp::Ordering::Less
        } else if wins_over(&b.1, &a.1) {
            std::cmp::Ordering::Greater
        } else {
            a.0.cmp(&b.0)
        }
    });
    out.dedup_by(|a, b| a.1.version == b.1.version && same_content(&a.1, &b.1));
    out
}

fn reset_transfer(job: &mut Job) {
    job.source = None;
    job.inflight = 0;
    job.buffered.clear();
    job.next_offset = job.have;
}

fn append(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut f = OpenOptions::new().create(true).append(true).open(path)?;
    f.write_all(bytes)
}

/// Versions are named `<path>~<unix seconds when set aside>`. The file's own
/// mtime is useless here: a rename keeps it, so a years-old file deleted a
/// minute ago would look ancient and be purged at once.
fn prune_versions(dir: &Path, age: Duration) {
    let cutoff = chrono::Utc::now().timestamp() - age.as_secs() as i64;
    for e in walkdir::WalkDir::new(dir).min_depth(1).into_iter().flatten() {
        if !e.file_type().is_file() {
            continue;
        }
        let name = e.file_name().to_string_lossy();
        let stamp = name.rsplit('~').next().and_then(|s| s.parse::<i64>().ok());
        if stamp.is_some_and(|t| t < cutoff) {
            let _ = fs::remove_file(e.path());
        }
    }
}

fn prune_older_than(dir: &Path, age: Duration) {
    for e in walkdir::WalkDir::new(dir).min_depth(1).into_iter().flatten() {
        if !e.file_type().is_file() {
            continue;
        }
        let old = e
            .metadata()
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|el| el > age);
        if old {
            let _ = fs::remove_file(e.path());
        }
    }
}
