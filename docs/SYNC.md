# Workspace sync — design, guarantees, limits

Status: implemented (LAN + manual connect; cross-network transport: see §7).
Code: `src-tauri/src/sync/` (engine), `src-tauri/src/network.rs` (mesh),
`src-tauri/src/workspace_sync.rs` (app glue).

---

## 1. Why the old sync failed (verified)

Reproduced with two real nodes, each with its own folder, over real encrypted
TCP, running the unmodified code:

| Scenario | Old behaviour |
|---|---|
| Both peers already have (different) files | Connected, **nothing transferred either way** |
| Joiner with an empty folder | Got 2 of 7 files: dotfiles, lockfiles, images, fonts dropped |
| A edits while B is offline, then they connect | **B keeps stale content**, never recovers |
| A save while both are connected | Works |
| An unsolicited snapshot message | **Overwrote local work** |

Root cause: sync was *event-only*. Content moved only (a) as a live broadcast
at save time to peers connected at that instant, or (b) as a one-shot snapshot
into a completely empty folder. There was no reconciliation and no record of
what each peer had seen. Separately, the connection layer could leave the two
ends holding different links (simultaneous dials), never noticed dead links,
and refused reconnects behind a zombie.

Testing on one laptop hid all of it: two instances on one folder share a disk,
so the file watcher, not the mesh, made files "appear".

## 2. The design

The model is Syncthing's Block Exchange Protocol, simplified for source trees.
Syncthing has a decade of production use at exactly this job.

Each device keeps an **index** (SQLite, `<workspace>/.0g/sync/index.db`):

* `local_files`: one row per path this device knows. Each row holds the path's
  version vector, SHA-256, size and kind (file or directory), whether it is a
  **tombstone**, and a per-device **sequence number**.
* `remote_files`: what each peer last announced.
* `peers`: per peer, its index epoch and how far into its sequence we've read.

**Version vectors** (device → change count) decide "newer" without clocks. One
version can dominate the other (adopt it, or ignore it). Or the two can be
concurrent (a real conflict). Wall-clock time is used only to pick a conflict
winner deterministically.

**On every link** (both directions, independently):

```
Hello   → my device, my index epoch
Want    ← "send records with seq > N"     (N from the db: delta, not full)
Index   → records, then live updates as they happen
Request ← content by hash, only what is missing
Data    → bytes, verified against the hash before use
```

**Decision rule** (`sync::model::decide`, pure and exhaustively unit-tested):

| Local vs remote | Action |
|---|---|
| unknown locally | adopt |
| remote dominates | adopt |
| local dominates | nothing |
| concurrent, same content | merge versions only, no bytes move |
| concurrent, one side deleted | the edit survives |
| concurrent, different content | deterministic winner; **the loser keeps its version as `name.sync-conflict-<date>-<device>.ext`** |

Only the losing side acts in a conflict. If the winner also merged versions,
it could announce "I've seen your edit" before the loser had saved that edit
aside.

## 3. Guarantees

* **Initial sync of pre-existing trees.** On first contact both indexes are
  exchanged and reconciled. Files on one side are copied to the other.
  Identical files transfer **zero bytes**. That includes Windows CRLF vs Linux
  LF checkouts of the same text, via a line-ending-normalised hash; the bytes on
  disk are never rewritten for this. Nested and empty directories sync.
* **Eventual consistency.** Once peers can reach each other, either directly
  or through peers that relay changes onward (A–B–C converges without A–C),
  their folders converge. This was verified repeatedly; repeated syncs produce no
  further changes.
* **Offline recovery.** A peer that was away receives exactly what changed
  (delta by sequence number), including deletions (tombstones).
* **No silent loss.** Before changing a file because of a peer, the engine
  re-checks that the disk still matches its index. If not, the local edit is
  recorded first and decided on its merits. Deleted files move to
  `.0g/sync/versions/` (kept 30 days). Losing concurrent edits become visible
  conflict copies and are also handed to the existing conflict resolver.
* **Integrity.** Content is written to a temp file, verified against its
  SHA-256 (computed while receiving), then atomically renamed into place.
  Corrupt or truncated data is never written. Peer-supplied paths are validated
  (no `..`, absolute paths, drive letters, backslashes, `.0g`/`.git`).
* **Resumable transfers.** Partial downloads persist and resume from the last
  verified byte.
* **Idempotence.** Duplicated or replayed messages, repeated catch-ups and
  rescans cause no extra versions, files, or transfers.
* **Renames** reuse the local bytes: the new path is filled from the old file,
  with no transfer.

## 4. What is synced

The rule you already know: **if git would ignore it, 0G doesn't sync it.**
`.gitignore` files are honoured at every level with git's semantics.
`.0gignore` (same syntax) adds sync-only rules. Always excluded: `.0g/`,
`.git/`, `node_modules/`, `__pycache__/`, OS clutter. Secrets listed in
`.gitignore` (e.g. `.env`) stay on their machine. Dotfiles, lockfiles and
binaries are synced.

## 5. Connection layer changes (network.rs)

* Both sides dial on discovery. If two links form, both ends keep the **same**
  one by a deterministic rule.
* A link is removed only by its own cleanup; a stale link can't evict its
  replacement.
* Keepalive: ping every 15 s, drop after 45 s of silence, so a sleeping laptop's
  link dies and the peer can reconnect.
* Dial timeouts (5 s). A slow peer no longer stalls broadcasts to everyone.
* Protocol version in the handshake. Old builds are refused with a clear
  message instead of half-working.
* Wrong passphrase and refused peers are reported to the UI.
* Switching projects drops the old project's links.
* The engine can recover a lost `Hello`. A discovery dial racing app startup
  could otherwise leave sync running in one direction only.

## 6. Limits and trade-offs (honest list)

* **Concurrent edits of the same file** are not merged at character level by
  sync; one version wins and the other is preserved. Live co-editing (CRDT) is
  the mechanism for same-file simultaneous editing.
* **Tombstones expire after 180 days** (Syncthing 2.x uses the same default).
  A peer offline longer than that can resurrect files deleted in the meantime.
* **File permissions and symlinks are not synced** (Unix executable bits are
  lost; symlinks are skipped).
* **Case-only name clashes** (`README.md` vs `readme.md`) cannot both exist on
  Windows/macOS. The engine refuses and reports rather than merge them.
* **One engine thread per workspace.** Hashing a multi-GB file briefly delays
  other sync work.
* **The ledger is not replicated.** Teammates' ledger entries arrive only for
  changes made while connected; offline catch-up syncs content without ledger
  history.
* **Trust model unchanged.** Anyone with the invite code and passphrase is a
  full member and can modify or delete files. Deletions are recoverable from
  `.0g/sync/versions/` for 30 days.

## 7. Different networks: what is and isn't possible

Plain-English facts this design is built on:

* **No central file server is needed.** Files live only on teammates' devices.
* **But two devices on different networks cannot find or reach each other with
  nothing in between.** Home routers, campus networks and mobile carriers put
  devices behind NAT and firewalls. Something reachable by both must at least
  tell them each other's address (a rendezvous). When direct paths are blocked,
  it must also forward their traffic (a relay). Large measurements put direct
  "hole-punched" success around 70% (libp2p, 4.4M attempts; arXiv 2510.27500).
  The rest needs a relay. Campus Wi-Fi with client isolation blocks even
  same-network direct links.
* **Serverless file storage ≠ serverless connectivity.** Data availability
  also depends on peers: if the only device holding a change is off, nobody can
  fetch it until it returns.

What 0G does:

| Situation | How peers connect | Infrastructure involved |
|---|---|---|
| Same LAN, no client isolation | UDP discovery + direct TCP | none |
| Different subnets / port forwarded | manual `ip:port` | none |
| Different networks (NAT, CGNAT, campus Wi-Fi) | iroh: QUIC hole punching, else encrypted relay | relay + address lookup (see below) |

**iroh's dependencies** (verified from its docs): by default it uses **n0's
public relays** and **n0's DNS/pkarr address lookup**. Relays forward
end-to-end-encrypted traffic they cannot read. They do see that two endpoints
are talking, plus traffic volume and timing. n0 states its public relays are
*for development and testing*: rate-limited, no SLA. For production, run the
open-source `iroh-relay` on any public server and point 0G at it
(`ZEROGRAVITY_RELAY_URL`), or use n0's paid relays.

The claim 0G can make honestly: **no server stores or can read your code;
relays, when needed, forward encrypted bytes, and you can run your own.**

**How it works in the app.** The Team panel shows a *connection ticket*: this
device's iroh key plus its current relay and addresses. Paste a teammate's
ticket into the connect box. Every link's handshake carries the device's iroh
key, and each device remembers its teammates' keys per workspace
(`known-peers.json`). After the first meeting, on the LAN or by ticket, devices
re-dial each other by key every 20 s from any network, with nothing to paste.

Measured on the development network (campus Wi-Fi, no IPv6). iroh's own
network report logs *"IPv4 address detected by QAD varies by destination"*.
That means endpoint-dependent (symmetric) NAT, the kind that defeats hole
punching. Two laptops on such networks will usually talk through the relay.
Reaching the first relay took 0.7–25 s after startup (24 s outliers recur,
consistent with IPv6 attempts timing out). Within 120 s it succeeded 3/3 times.
The Team panel therefore marks a ticket as not yet relay-ready and refreshes
it until it is.

## 8. Configuration

| Variable | Effect |
|---|---|
| `ZEROGRAVITY_IROH=0` | Turn cross-network links off (LAN + manual `ip:port` only; no contact with any relay or lookup service) |
| `ZEROGRAVITY_RELAY_URL=https://…` | Use your own `iroh-relay` instead of n0's public relays |
| `ZEROGRAVITY_DATA_DIR=…` | Where the device id, iroh key and known peers live (default: the app data dir). Lets two instances on one machine act as two devices for testing |

`.0gignore` in the workspace adds sync-only ignore rules.

## 9. Verification (what was run, and what was not)

Run on Windows 11, debug builds unless noted. Every number below was observed.

* **Unit tests:** decision rule (determinism over all record pairs, conflicts,
  deletes, CRLF identity), version vectors, hashing at every chunk boundary,
  `.gitignore` semantics, SQLite constraints/rollback/epoch reset, path
  validation, ticket encoding.
* **Engine end-to-end** (real engines, real folders, in-memory link with fault
  injection): pre-existing different trees (incl. nested, empty dirs,
  dotfiles, binaries, empty files) converge to the union. Identical files
  transfer 0 bytes. CRLF vs LF produce no conflicts. Add/modify/rename/delete
  propagate, and a rename transfers < 100 bytes. Concurrent edits converge,
  with exactly one conflict copy kept. Edit beats concurrent delete. An
  interrupted 4 MB transfer resumes instead of restarting. An offline peer
  catches up with < 20 records for 3 changes in a 300-file tree. Duplicated
  messages create no spurious versions. Corrupted data is rejected and
  refetched. Hostile paths (all 4) are rejected. Three peers converge
  transitively, and metadata doesn't churn once converged. A restart sends
  deltas only. The watcher detects external edits. Case-only twins are refused.
  A lost `Hello` is recovered.
* **Mutation check:** breaking the identical-content rule, hash verification,
  or delete-preservation each makes the corresponding test fail.
* **Mesh end-to-end** (real `NetworkNode`s, real TCP, real cipher): the
  original failing scenarios R1–R3 now converge. The live save arrives with its
  ledger entry. Wrong passphrase and old protocol versions are refused and
  reported. Simultaneous dials settle on one shared link. A silent link is
  dropped and the peer reconnects. A workspace switch drops old links.
* **Cross-network** (`ZG_NET_TESTS=1`, real internet via n0, both endpoints on
  this one laptop): ticket connect plus a 600 KB sync in 0.47–0.63 s. A
  relay-introduced link (dialer knows only the relay URL) synced 51 files /
  1.5 MB in 1.7–10.3 s. Re-dial by key after the link drops recovered a
  missed change with no ticket.
* **Throughput** (release build, loopback): 1,005 files / 24.3 MB over
  encrypted TCP in 4.3 s (5.7 MB/s). Initial scan of 2,010 files / 27.6 MB in
  0.6 s. Per-file cost is dominated by Windows file creation + rename (~1 ms
  each, antivirus included).

**Not validated:** two physical laptops on two different networks (only one
machine was available). The GUI flow end to end (onboarding → Team panel →
ticket) was not driven; backend paths and frontend type-checks/build were.

### Two-laptop test procedure

1. Build the same commit on both laptops (protocol version must match).
2. Laptop A: create a workspace with some existing files. Laptop B: create or
   join the same workspace (same invite code + passphrase) in a folder that
   *also* has some existing files, including one file with the same name but
   different content.
3. Same Wi-Fi: wait ~5 s for discovery, or paste A's `ip:port`.
   Different networks (e.g. B on a phone hotspot): open the Team panel on A,
   wait until the ticket stops saying "Reaching a relay…", and paste it on B.
4. Expect: both folders end up with the union of files; the differing file
   wins on the side edited later, and the other version appears as
   `name.sync-conflict-…` with a conflict prompt on that laptop.
5. Disconnect B (Wi-Fi off), edit/delete/rename files on A, reconnect B. B
   catches up without pasting anything.

## 10. Build note

iroh 1.4 pulls `wmi` 0.18.4, which accepts a range of `windows` crate versions.
Cargo initially resolved it to mismatched `windows` 0.61 / `windows-core` 0.62,
which does not compile. `Cargo.lock` pins `wmi` to `windows` 0.62.2, matching
its `windows-core`. If a future `cargo update` brings the error back
(`IWbemObjectSink: windows_core::Interface is not satisfied`), restore that
lock entry.
