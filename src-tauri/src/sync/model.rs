//! The data model every peer agrees on, and the one function that decides what a
//! peer should do when it learns about someone else's copy of a file.
//!
//! Nothing here touches the disk or the network, so the rules can be tested
//! exhaustively. If two peers disagree about the outcome of `decide`, the
//! workspace can never converge — which is why it is a pure function of the two
//! records and nothing else (no clocks, no randomness, no local state).

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// A stable per-device id (16 hex chars), created once per installation.
pub type DeviceId = String;

/// A version vector: for each device, how many changes it has made to this path.
///
/// Two versions are either equal, ordered (one has seen everything the other
/// has, plus more), or concurrent (each has changes the other has not seen).
/// Only the concurrent case is a conflict — which is what lets us tell "my
/// teammate edited this after me" apart from "we both edited this".
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Version(pub BTreeMap<DeviceId, u64>);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Order {
    Equal,
    /// `self` has seen everything `other` has, and more.
    Newer,
    /// `other` has seen everything `self` has, and more.
    Older,
    Concurrent,
}

impl Version {
    pub fn bumped(&self, device: &str) -> Version {
        let mut v = self.clone();
        *v.0.entry(device.to_string()).or_insert(0) += 1;
        v
    }

    pub fn merged(&self, other: &Version) -> Version {
        let mut v = self.clone();
        for (d, &c) in &other.0 {
            let e = v.0.entry(d.clone()).or_insert(0);
            if c > *e {
                *e = c;
            }
        }
        v
    }

    pub fn compare(&self, other: &Version) -> Order {
        let (mut newer, mut older) = (false, false);
        for (d, &a) in &self.0 {
            let b = other.0.get(d).copied().unwrap_or(0);
            if a > b {
                newer = true;
            } else if a < b {
                older = true;
            }
        }
        for (d, &b) in &other.0 {
            if !self.0.contains_key(d) && b > 0 {
                older = true;
            }
        }
        match (newer, older) {
            (false, false) => Order::Equal,
            (true, false) => Order::Newer,
            (false, true) => Order::Older,
            (true, true) => Order::Concurrent,
        }
    }
}

/// One path in the workspace as a device knows it. This is what peers exchange.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileRecord {
    /// Workspace-relative, `/`-separated, validated by [`validate_rel_path`].
    pub path: String,
    pub is_dir: bool,
    /// A tombstone: the path existed and was deleted. Kept so the deletion can
    /// reach peers who were offline when it happened.
    pub deleted: bool,
    pub version: Version,
    /// Hex SHA-256 of the exact bytes. `None` for directories and tombstones.
    pub hash: Option<String>,
    /// Hex SHA-256 after CRLF→LF, only for text files that contain CRLF.
    /// Lets a Windows checkout (CRLF) and a Linux checkout (LF) of the same
    /// repository be recognised as the same content instead of a conflict.
    #[serde(default)]
    pub norm_hash: Option<String>,
    #[serde(default)]
    pub is_text: bool,
    pub size: u64,
    /// When the change was made, by the clock of the device that made it.
    /// Only used to pick a conflict winner deterministically — never to decide
    /// which version is newer (that is what the version vector is for).
    pub modified_ns: i64,
    pub modified_by: DeviceId,
    /// The sender's local sequence number for this record (delta exchange).
    #[serde(default)]
    pub seq: u64,
}

impl FileRecord {
    fn text_identity(&self) -> Option<&str> {
        self.norm_hash.as_deref().or(self.hash.as_deref())
    }
}

/// Do two records describe the same thing on disk?
pub fn same_content(a: &FileRecord, b: &FileRecord) -> bool {
    if a.deleted || b.deleted {
        return a.deleted && b.deleted;
    }
    if a.is_dir || b.is_dir {
        return a.is_dir && b.is_dir;
    }
    match (&a.hash, &b.hash) {
        (Some(x), Some(y)) if x == y => true,
        (Some(_), Some(_)) => a.is_text && b.is_text && a.text_identity() == b.text_identity(),
        _ => false,
    }
}

/// Deterministic conflict winner: the later edit wins, ties broken by device id
/// and then by hash. Every peer evaluates this on the same two records, so every
/// peer picks the same winner.
pub fn wins_over(a: &FileRecord, b: &FileRecord) -> bool {
    (a.modified_ns, &a.modified_by, &a.hash) > (b.modified_ns, &b.modified_by, &b.hash)
}

/// What a device should do about a peer's record for a path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    /// Nothing to do: we already have it, or ours is newer, or ours wins.
    Nothing,
    /// Make our copy match theirs, and record `version` as ours.
    Adopt { version: Version },
    /// Same content arrived independently on both sides; only the version
    /// needs merging. No bytes move.
    MergeVersion { version: Version },
    /// Genuine concurrent edit and theirs wins: keep ours as a conflict copy,
    /// then adopt theirs with `version` (which has seen both).
    ConflictTheirsWins { version: Version },
}

/// The convergence rule. Pure: depends only on the two records.
///
/// Note the asymmetry in conflicts: only the LOSING side acts. If the winner
/// also merged versions, it could announce a version claiming to have "seen"
/// the loser's edit before the loser had saved that edit as a conflict copy —
/// and the loser would then overwrite its own work. The winner waits; the loser
/// preserves its copy first and then announces the merged version.
pub fn decide(local: Option<&FileRecord>, remote: &FileRecord) -> Decision {
    let Some(local) = local else {
        return Decision::Adopt { version: remote.version.clone() };
    };
    match remote.version.compare(&local.version) {
        Order::Older => Decision::Nothing,
        Order::Newer => Decision::Adopt { version: remote.version.clone() },
        Order::Equal => {
            if same_content(local, remote) || local.deleted != remote.deleted {
                // Equal versions always describe the same event. A deleted-flag
                // mismatch here cannot happen between correct peers; refusing to
                // act is the safe reading of it.
                Decision::Nothing
            } else if wins_over(remote, local) {
                // Equal versions, different bytes: only possible after index
                // corruption or a cloned device id. Treat it as a conflict so
                // both copies survive.
                Decision::ConflictTheirsWins { version: local.version.merged(&remote.version) }
            } else {
                Decision::Nothing
            }
        }
        Order::Concurrent => {
            let merged = local.version.merged(&remote.version);
            if same_content(local, remote) {
                Decision::MergeVersion { version: merged }
            } else if local.deleted {
                // They kept editing a file we deleted: the edit survives.
                Decision::Adopt { version: merged }
            } else if remote.deleted {
                // We kept editing a file they deleted: ours survives. They will
                // reach the mirror-image case above and restore it.
                Decision::Nothing
            } else if local.is_dir != remote.is_dir {
                // A file on one side, a directory on the other: never destroy
                // either automatically. Surfaced by the engine as an error.
                Decision::Nothing
            } else if wins_over(remote, local) {
                Decision::ConflictTheirsWins { version: merged }
            } else {
                Decision::Nothing
            }
        }
    }
}

/// `dir/name.ext` → `dir/name.sync-conflict-20261024-153012-a1b2c3d.ext`.
///
/// Derived only from the losing record, so every peer that holds the losing
/// content names its copy identically — the copies then arrive as the same file
/// with the same content, instead of multiplying.
pub fn conflict_copy_path(path: &str, loser: &FileRecord) -> String {
    let (dir, name) = match path.rfind('/') {
        Some(i) => (&path[..=i], &path[i + 1..]),
        None => ("", path),
    };
    let secs = loser.modified_ns.div_euclid(1_000_000_000);
    let stamp = chrono::DateTime::from_timestamp(secs, 0)
        .map(|t| t.format("%Y%m%d-%H%M%S").to_string())
        .unwrap_or_else(|| "00000000-000000".into());
    let who: String = loser.modified_by.chars().take(7).collect();
    let tag = format!("sync-conflict-{stamp}-{who}");
    // A leading dot is part of the name, not an extension (".gitignore").
    match name.rfind('.') {
        Some(i) if i > 0 => format!("{dir}{}.{tag}{}", &name[..i], &name[i..]),
        _ => format!("{dir}{name}.{tag}"),
    }
}

/// Is this a conflict copy we generated? Used to keep conflict copies of
/// conflict copies from stacking up names.
#[allow(dead_code)]
pub fn is_conflict_copy(path: &str) -> bool {
    path.contains(".sync-conflict-")
}

/// Directories that are never part of a synced workspace, at any depth.
pub const RESERVED_DIRS: &[&str] = &[".0g", ".git"];

/// Validate a path received from a peer before it is used for anything.
///
/// Rejects anything that could escape the workspace or touch device-local
/// state: absolute paths, drive prefixes, `..`, empty or `.` components,
/// backslashes, NUL, and the reserved `.0g` / `.git` trees.
pub fn validate_rel_path(path: &str) -> Result<(), String> {
    if path.is_empty() {
        return Err("empty path".into());
    }
    if path.len() > 1024 {
        return Err("path longer than 1024 bytes".into());
    }
    if path.contains('\\') || path.contains('\0') {
        return Err(format!("illegal character in path {path:?}"));
    }
    if path.starts_with('/') || path.as_bytes().get(1) == Some(&b':') {
        return Err(format!("absolute path {path:?}"));
    }
    for part in path.split('/') {
        if part.is_empty() || part == "." || part == ".." {
            return Err(format!("bad component in {path:?}"));
        }
        if RESERVED_DIRS.contains(&part) {
            return Err(format!("reserved directory in {path:?}"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(pairs: &[(&str, u64)]) -> Version {
        Version(pairs.iter().map(|(d, c)| (d.to_string(), *c)).collect())
    }
    fn file(path: &str, ver: Version, hash: &str, mt: i64, by: &str) -> FileRecord {
        FileRecord {
            path: path.into(),
            is_dir: false,
            deleted: false,
            version: ver,
            hash: Some(hash.into()),
            norm_hash: None,
            is_text: true,
            size: 1,
            modified_ns: mt,
            modified_by: by.into(),
            seq: 0,
        }
    }
    fn tomb(path: &str, ver: Version, mt: i64, by: &str) -> FileRecord {
        FileRecord { deleted: true, hash: None, ..file(path, ver, "", mt, by) }
    }

    #[test]
    fn version_ordering() {
        assert_eq!(v(&[("a", 1)]).compare(&v(&[("a", 1)])), Order::Equal);
        assert_eq!(v(&[("a", 2)]).compare(&v(&[("a", 1)])), Order::Newer);
        assert_eq!(v(&[("a", 1)]).compare(&v(&[("a", 1), ("b", 1)])), Order::Older);
        assert_eq!(v(&[("a", 2)]).compare(&v(&[("a", 1), ("b", 1)])), Order::Concurrent);
        assert_eq!(v(&[]).compare(&v(&[])), Order::Equal);
        assert_eq!(v(&[("a", 0)]).compare(&v(&[])), Order::Equal, "zero counters are absent");
    }

    #[test]
    fn merge_and_bump() {
        let m = v(&[("a", 3), ("b", 1)]).merged(&v(&[("a", 1), ("c", 4)]));
        assert_eq!(m, v(&[("a", 3), ("b", 1), ("c", 4)]));
        assert_eq!(v(&[("a", 3)]).bumped("b"), v(&[("a", 3), ("b", 1)]));
        assert_eq!(v(&[("a", 3)]).bumped("a"), v(&[("a", 4)]));
    }

    #[test]
    fn unknown_path_is_adopted() {
        let r = file("x", v(&[("b", 1)]), "h", 1, "b");
        assert_eq!(decide(None, &r), Decision::Adopt { version: v(&[("b", 1)]) });
    }

    #[test]
    fn newer_remote_is_adopted_older_is_ignored() {
        let l = file("x", v(&[("a", 1)]), "h1", 1, "a");
        let r = file("x", v(&[("a", 1), ("b", 1)]), "h2", 2, "b");
        assert!(matches!(decide(Some(&l), &r), Decision::Adopt { .. }));
        assert_eq!(decide(Some(&r), &l), Decision::Nothing);
    }

    #[test]
    fn identical_preexisting_files_merge_without_transfer() {
        // Two laptops each indexed the same file independently.
        let l = file("x", v(&[("a", 1)]), "same", 10, "a");
        let r = file("x", v(&[("b", 1)]), "same", 20, "b");
        assert_eq!(
            decide(Some(&l), &r),
            Decision::MergeVersion { version: v(&[("a", 1), ("b", 1)]) }
        );
    }

    #[test]
    fn crlf_and_lf_copies_are_the_same_content() {
        let mut l = file("x", v(&[("a", 1)]), "crlf-bytes", 10, "a");
        l.norm_hash = Some("lf-bytes".into());
        let r = file("x", v(&[("b", 1)]), "lf-bytes", 20, "b");
        assert!(matches!(decide(Some(&l), &r), Decision::MergeVersion { .. }));
        // ...but a binary file with the same bytes-after-normalisation is not.
        l.is_text = false;
        assert!(matches!(decide(Some(&l), &r), Decision::ConflictTheirsWins { .. }));
    }

    #[test]
    fn concurrent_edit_only_the_loser_acts() {
        let a = file("x", v(&[("a", 1)]), "A", 10, "a");
        let b = file("x", v(&[("b", 1)]), "B", 20, "b"); // later edit wins
        // On device a (loser): keep a copy, adopt b's content with merged version.
        assert_eq!(
            decide(Some(&a), &b),
            Decision::ConflictTheirsWins { version: v(&[("a", 1), ("b", 1)]) }
        );
        // On device b (winner): wait for a to resolve.
        assert_eq!(decide(Some(&b), &a), Decision::Nothing);
        // When a announces its resolution, b sees a strictly newer version with
        // b's own content: adopting it moves no bytes (the engine short-circuits).
        let resolved = file("x", v(&[("a", 1), ("b", 1)]), "B", 20, "b");
        assert!(matches!(decide(Some(&b), &resolved), Decision::Adopt { .. }));
    }

    #[test]
    fn edit_beats_concurrent_delete_on_both_sides() {
        let edited = file("x", v(&[("a", 2)]), "E", 10, "a");
        let deleted = tomb("x", v(&[("a", 1), ("b", 1)]), 99, "b");
        assert_eq!(decide(Some(&edited), &deleted), Decision::Nothing);
        assert_eq!(
            decide(Some(&deleted), &edited),
            Decision::Adopt { version: v(&[("a", 2), ("b", 1)]) }
        );
    }

    #[test]
    fn delete_after_seeing_the_file_is_adopted() {
        let l = file("x", v(&[("a", 1)]), "h", 1, "a");
        let r = tomb("x", v(&[("a", 1), ("b", 1)]), 2, "b");
        assert!(matches!(decide(Some(&l), &r), Decision::Adopt { .. }));
    }

    #[test]
    fn concurrent_deletes_merge() {
        let l = tomb("x", v(&[("a", 2)]), 1, "a");
        let r = tomb("x", v(&[("a", 1), ("b", 1)]), 2, "b");
        assert!(matches!(decide(Some(&l), &r), Decision::MergeVersion { .. }));
    }

    #[test]
    fn decide_is_deterministic_for_every_pair() {
        // For any concurrent pair, exactly one side may act on content.
        let recs = [
            file("x", v(&[("a", 1)]), "A", 5, "a"),
            file("x", v(&[("b", 1)]), "B", 5, "b"),
            file("x", v(&[("c", 1)]), "C", 7, "c"),
            tomb("x", v(&[("d", 1)]), 9, "d"),
        ];
        for x in &recs {
            for y in &recs {
                if x == y {
                    continue;
                }
                let xy = decide(Some(x), y);
                let yx = decide(Some(y), x);
                let x_acts = !matches!(xy, Decision::Nothing);
                let y_acts = !matches!(yx, Decision::Nothing);
                assert!(x_acts ^ y_acts, "{x:?} vs {y:?}: {xy:?} / {yx:?}");
            }
        }
    }

    #[test]
    fn conflict_copy_names() {
        let r = file("src/main.rs", v(&[]), "h", 1_700_000_000_000_000_000, "abcdef0123");
        assert_eq!(
            conflict_copy_path("src/main.rs", &r),
            "src/main.sync-conflict-20231114-221320-abcdef0.rs"
        );
        assert_eq!(
            conflict_copy_path(".gitignore", &r),
            ".gitignore.sync-conflict-20231114-221320-abcdef0"
        );
        assert_eq!(
            conflict_copy_path("Makefile", &r),
            "Makefile.sync-conflict-20231114-221320-abcdef0"
        );
        assert!(validate_rel_path(&conflict_copy_path("a/b.tar.gz", &r)).is_ok());
    }

    #[test]
    fn hostile_paths_are_rejected() {
        for bad in [
            "", "/etc/passwd", "C:/x", "c:x", "../x", "a/../../b", "a//b", "./a", "a/./b",
            "a\\b", "a\0b", ".0g/sync/index.db", "x/.git/config", ".git",
        ] {
            assert!(validate_rel_path(bad).is_err(), "{bad:?} should be rejected");
        }
        for ok in ["a", "src/main.rs", ".gitignore", ".github/workflows/ci.yml", "a b/c.txt"] {
            assert!(validate_rel_path(ok).is_ok(), "{ok:?} should be accepted");
        }
    }
}
