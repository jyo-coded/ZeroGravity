//! Sync messages, carried inside the mesh's encrypted frames.
//!
//! Conversation on every new link (both sides run it independently):
//!
//!   A → B  Hello   { my device, my index epoch, my max seq }
//!   B → A  Want    { your epoch, send records with seq > N }   (N from B's db)
//!   A → B  Index…  { records, upto, done }   initial delta, then live updates
//!   B → A  Request { hash, offset, len }      only for content B lacks
//!   A → B  Data | NotFound
//!
//! Content is requested by hash, so it can come from any peer that has it and is
//! verified against the hash before it is used.

use serde::{Deserialize, Serialize};

use super::model::{validate_rel_path, FileRecord};

pub const SYNC_PROTO: u32 = 1;
/// Records per Index message (keeps frames far below the 16 MB ceiling).
pub const INDEX_BATCH: usize = 500;
/// Bytes per Data message.
pub const CHUNK: u32 = 256 * 1024;

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum SyncMessage {
    Hello {
        workspace: String,
        device: String,
        name: String,
        epoch: u64,
        max_seq: u64,
        proto: u32,
    },
    Want {
        epoch: u64,
        from_seq: u64,
    },
    Index {
        epoch: u64,
        records: Vec<FileRecord>,
        /// Sender's sequence covered by this batch, even if records were
        /// filtered out of it — lets the receiver advance its watermark.
        upto: u64,
        /// End of the initial catch-up stream.
        done: bool,
    },
    Request {
        id: u64,
        hash: String,
        offset: u64,
        len: u32,
    },
    Data {
        id: u64,
        /// Base64; the mesh frames are JSON.
        data: String,
        eof: bool,
    },
    NotFound {
        id: u64,
    },
    /// "I never got your Hello" — sent when a link stays anonymous. A Hello can
    /// be lost if it arrives before the engine is attached to the link (a
    /// discovery dial racing app startup, or an engine restart), and without a
    /// way to ask again sync would silently run in one direction only.
    Resend,
}

/// Reject malformed or hostile metadata before it reaches the database.
pub fn validate_record(r: &FileRecord) -> Result<(), String> {
    validate_rel_path(&r.path)?;
    if r.version.0.is_empty() || r.version.0.len() > 256 {
        return Err(format!("{}: implausible version vector", r.path));
    }
    if r.version.0.keys().any(|d| d.is_empty() || d.len() > 64) {
        return Err(format!("{}: bad device id in version", r.path));
    }
    let is_hex64 = |h: &str| h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit());
    match (&r.hash, r.deleted || r.is_dir) {
        (Some(h), false) if is_hex64(h) => {}
        (None, true) => {}
        _ => return Err(format!("{}: hash does not match record kind", r.path)),
    }
    if let Some(n) = &r.norm_hash {
        if !is_hex64(n) {
            return Err(format!("{}: bad normalised hash", r.path));
        }
    }
    if r.modified_by.is_empty() || r.modified_by.len() > 64 {
        return Err(format!("{}: bad modified_by", r.path));
    }
    Ok(())
}
