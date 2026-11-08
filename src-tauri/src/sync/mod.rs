//! Workspace synchronization: makes every peer's copy of the workspace folder
//! converge, including files that existed before peers ever connected, changes
//! made while a peer was offline, and concurrent edits.
//!
//! Design (Syncthing's Block Exchange Protocol, simplified — see docs/SYNC.md):
//! each device keeps an index of every path with a version vector and a content
//! hash; peers exchange the part of each other's index they have not seen, then
//! pull exactly the content they lack, by hash, verified.
//!
//! This module knows nothing about Tauri or sockets. It is driven through
//! [`SyncHandle`] with peer links that carry [`SyncMessage`]s, which is what
//! lets it be tested end to end without the app and run over any transport.

pub mod engine;
pub mod hash;
pub mod ignore_rules;
pub mod index;
pub mod model;
pub mod protocol;
pub mod scan;

#[cfg(test)]
mod tests;

#[allow(unused_imports)]
pub use engine::{start, ConnId, EventSink, Snapshot, SyncConfig, SyncEvent, SyncHandle};
pub use protocol::SyncMessage;

use std::path::Path;

/// This installation's device id: random, created once, stored outside any
/// workspace (so copying a project folder never copies the identity).
pub fn load_or_create_device_id(data_dir: &Path) -> std::io::Result<String> {
    let file = data_dir.join("device-id");
    if let Ok(s) = std::fs::read_to_string(&file) {
        let s = s.trim().to_string();
        if s.len() == 16 && s.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Ok(s);
        }
    }
    std::fs::create_dir_all(data_dir)?;
    let id = format!("{:016x}", rand::random::<u64>());
    std::fs::write(&file, &id)?;
    Ok(id)
}
