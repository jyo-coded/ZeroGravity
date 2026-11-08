//! Turning the file system into index records.
//!
//! A file is re-hashed only when its size or mtime changed (or the caller
//! forces it), so a rescan of an unchanged workspace is a directory walk plus a
//! `stat` per file. A content change bumps this device's counter in the file's
//! version; a touch that leaves the bytes identical only refreshes the cached
//! mtime and is not announced to anyone.

use std::collections::HashSet;
use std::fs::Metadata;
use std::path::Path;
use std::time::UNIX_EPOCH;

use super::hash::identify_file;
use super::ignore_rules::IgnoreRules;
use super::index::{Index, LocalEntry, Tx};
use super::model::{validate_rel_path, FileRecord, Version};

pub fn mtime_ns(meta: &Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
}

pub fn now_ns() -> i64 {
    chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
}

pub struct Scan<'a> {
    pub root: &'a Path,
    pub rules: &'a IgnoreRules,
    pub device: &'a str,
}

impl Scan<'_> {
    /// Walk the whole workspace and reconcile the index with it.
    /// Returns the paths whose records changed.
    pub fn full(&self, index: &mut Index) -> rusqlite::Result<Vec<String>> {
        let known: Vec<LocalEntry> = index.all_local();
        let by_path: std::collections::HashMap<&str, &LocalEntry> =
            known.iter().map(|e| (e.rec.path.as_str(), e)).collect();
        let mut seen: HashSet<String> = HashSet::new();
        let mut changed = Vec::new();

        let tx = index.transaction()?;
        let walker = walkdir::WalkDir::new(self.root)
            .follow_links(false)
            .into_iter()
            .filter_entry(|e| {
                if e.depth() == 0 {
                    return true;
                }
                match self.rel(e.path()) {
                    Some(rel) => !self.rules.is_ignored(&rel, e.file_type().is_dir()),
                    None => false,
                }
            });
        for entry in walker.flatten() {
            if entry.depth() == 0 || entry.file_type().is_symlink() {
                continue;
            }
            let Some(rel) = self.rel(entry.path()) else { continue };
            if validate_rel_path(&rel).is_err() {
                continue;
            }
            let Ok(meta) = entry.metadata() else { continue };
            let local = by_path.get(rel.as_str()).copied();
            let did = if meta.is_dir() {
                self.check_dir(&tx, local, &rel)?
            } else if meta.is_file() {
                self.check_file(&tx, local, &rel, &meta, false)?
            } else {
                false
            };
            if did {
                changed.push(rel.clone());
            }
            seen.insert(rel);
        }

        // Anything we knew about that the walk did not see was deleted — unless
        // it is now ignored (left alone: it still exists, it just isn't synced)
        // or it reappeared between the walk and now.
        for e in &known {
            if e.rec.deleted || seen.contains(&e.rec.path) {
                continue;
            }
            if self.rules.is_ignored(&e.rec.path, e.rec.is_dir) {
                continue;
            }
            if self.root.join(&e.rec.path).symlink_metadata().is_ok() {
                continue;
            }
            self.mark_deleted(&tx, e)?;
            changed.push(e.rec.path.clone());
        }
        tx.commit()?;
        Ok(changed)
    }

    /// Re-examine specific paths (from the file watcher or an explicit hint).
    /// `force` re-hashes even when size and mtime look unchanged.
    pub fn paths(&self, index: &mut Index, paths: &[String], force: bool) -> rusqlite::Result<Vec<String>> {
        let mut changed = Vec::new();
        let mut subtrees = Vec::new();
        {
            let tx = index.transaction()?;
            for rel in paths {
                if validate_rel_path(rel).is_err() {
                    continue;
                }
                let local = index_local(&tx, rel);
                let abs = self.root.join(rel);
                match abs.symlink_metadata() {
                    Ok(meta) if meta.file_type().is_symlink() => {}
                    Ok(meta) if meta.is_dir() => {
                        if self.rules.is_ignored(rel, true) {
                            continue;
                        }
                        if self.check_dir(&tx, local.as_ref(), rel)? {
                            changed.push(rel.clone());
                        }
                        // A directory that was moved or copied in arrives as one
                        // event; its contents have to be walked.
                        subtrees.push(rel.clone());
                    }
                    Ok(meta) if meta.is_file() => {
                        if self.rules.is_ignored(rel, false) {
                            continue;
                        }
                        if self.check_file(&tx, local.as_ref(), rel, &meta, force)? {
                            changed.push(rel.clone());
                        }
                    }
                    Ok(_) => {}
                    Err(_) => {
                        // Gone. Tombstone it and, if it was a directory, every
                        // live record beneath it that is also gone.
                        if let Some(l) = &local {
                            if !l.rec.deleted && !self.rules.is_ignored(rel, l.rec.is_dir) {
                                self.mark_deleted(&tx, l)?;
                                changed.push(rel.clone());
                            }
                        }
                        for child in index_under(&tx, rel) {
                            if self.root.join(&child.rec.path).symlink_metadata().is_err() {
                                self.mark_deleted(&tx, &child)?;
                                changed.push(child.rec.path.clone());
                            }
                        }
                    }
                }
            }
            tx.commit()?;
        }
        for dir in subtrees {
            changed.extend(self.subtree(index, &dir)?);
        }
        Ok(changed)
    }

    /// Scan one directory's contents (used when a directory appears whole).
    fn subtree(&self, index: &mut Index, dir: &str) -> rusqlite::Result<Vec<String>> {
        let mut found = Vec::new();
        let base = self.root.join(dir);
        let walker = walkdir::WalkDir::new(&base)
            .min_depth(1)
            .follow_links(false)
            .into_iter()
            .filter_entry(|e| match self.rel(e.path()) {
                Some(rel) => !self.rules.is_ignored(&rel, e.file_type().is_dir()),
                None => false,
            });
        for e in walker.flatten() {
            if let Some(rel) = self.rel(e.path()) {
                found.push(rel);
            }
        }
        if found.is_empty() {
            return Ok(vec![]);
        }
        // Children only: re-entering `paths` with directories would recurse.
        let mut changed = Vec::new();
        let tx = index.transaction()?;
        for rel in &found {
            if validate_rel_path(rel).is_err() {
                continue;
            }
            let abs = self.root.join(rel);
            let Ok(meta) = abs.symlink_metadata() else { continue };
            let local = index_local(&tx, rel);
            let did = if meta.file_type().is_symlink() {
                false
            } else if meta.is_dir() {
                self.check_dir(&tx, local.as_ref(), rel)?
            } else if meta.is_file() {
                self.check_file(&tx, local.as_ref(), rel, &meta, false)?
            } else {
                false
            };
            if did {
                changed.push(rel.clone());
            }
        }
        tx.commit()?;
        Ok(changed)
    }

    fn rel(&self, abs: &Path) -> Option<String> {
        let rel = abs.strip_prefix(self.root).ok()?;
        let s = rel.to_str()?.replace('\\', "/");
        (!s.is_empty()).then_some(s)
    }

    fn check_dir(&self, tx: &Tx, local: Option<&LocalEntry>, rel: &str) -> rusqlite::Result<bool> {
        if let Some(l) = local {
            if l.rec.is_dir && !l.rec.deleted {
                return Ok(false);
            }
        }
        let base = local.map(|l| l.rec.version.clone()).unwrap_or_default();
        let rec = FileRecord {
            path: rel.to_string(),
            is_dir: true,
            deleted: false,
            version: base.bumped(self.device),
            hash: None,
            norm_hash: None,
            is_text: false,
            size: 0,
            modified_ns: now_ns(),
            modified_by: self.device.to_string(),
            seq: 0,
        };
        tx.put_local(&rec, None)?;
        Ok(true)
    }

    fn check_file(
        &self,
        tx: &Tx,
        local: Option<&LocalEntry>,
        rel: &str,
        meta: &Metadata,
        force: bool,
    ) -> rusqlite::Result<bool> {
        let mtime = mtime_ns(meta);
        let live = local.filter(|l| !l.rec.deleted && !l.rec.is_dir);
        if let Some(l) = live {
            if !force && l.rec.size == meta.len() && l.disk_mtime_ns == Some(mtime) {
                return Ok(false);
            }
        }
        // Unreadable right now (locked, vanished mid-scan): skip; the next scan
        // or watcher event will pick it up. Never record a guess.
        let Ok(id) = identify_file(&self.root.join(rel)) else { return Ok(false) };
        if let Some(l) = live {
            if l.rec.hash.as_deref() == Some(id.hash.as_str()) {
                tx.touch_local(rel, mtime)?;
                return Ok(false);
            }
        }
        let base: Version = local.map(|l| l.rec.version.clone()).unwrap_or_default();
        let rec = FileRecord {
            path: rel.to_string(),
            is_dir: false,
            deleted: false,
            version: base.bumped(self.device),
            hash: Some(id.hash),
            norm_hash: id.norm_hash,
            is_text: id.is_text,
            size: id.size,
            modified_ns: mtime,
            modified_by: self.device.to_string(),
            seq: 0,
        };
        tx.put_local(&rec, Some(mtime))?;
        Ok(true)
    }

    fn mark_deleted(&self, tx: &Tx, l: &LocalEntry) -> rusqlite::Result<()> {
        let rec = FileRecord {
            deleted: true,
            hash: None,
            norm_hash: None,
            size: 0,
            version: l.rec.version.bumped(self.device),
            modified_ns: now_ns(),
            modified_by: self.device.to_string(),
            seq: 0,
            ..l.rec.clone()
        };
        tx.put_local(&rec, None)?;
        Ok(())
    }
}

// The transaction borrows the index mutably, so reads during a scan go through
// the transaction's connection. These two helpers keep that plumbing local.
fn index_local(tx: &Tx, path: &str) -> Option<LocalEntry> {
    tx.local(path)
}
fn index_under(tx: &Tx, dir: &str) -> Vec<LocalEntry> {
    tx.local_under(dir)
}
