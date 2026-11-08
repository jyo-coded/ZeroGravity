//! Glue between the app (Tauri events, AppState) and the mesh + sync engine.
//!
//! The mesh and the engine know nothing about Tauri; this is the only place
//! where their events become UI events and where the engine is started for
//! the open project.

use serde_json::json;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tauri::{AppHandle, Emitter, Manager};

use crate::commands::AppState;
use crate::network::NetHost;
use crate::sync::{self, SyncConfig, SyncEvent};
use crate::types::{ChangelogEntry, ConflictInfo};

pub struct TauriHost {
    pub app: AppHandle,
}

impl NetHost for TauriHost {
    fn emit(&self, event: &str, payload: serde_json::Value) {
        let _ = self.app.emit(event, payload);
    }

    /// Record a teammate's change in our ledger (attribution only — the bytes
    /// come through sync) and tell the UI, as the old FileUpdate path did.
    fn ledger_entry(&self, entry: ChangelogEntry) {
        let app = self.app.clone();
        tauri::async_runtime::spawn(async move {
            let state = app.state::<AppState>();
            {
                let mut cl = state.changelog.lock().await;
                if let Some(cl) = cl.as_mut() {
                    if cl.find_by_id(&entry.id).is_none() {
                        let _ = cl.append(entry.clone()).await;
                    }
                }
            }
            let _ = app.emit("peer_entry", entry);
        });
    }
}

/// Where per-installation state (the device id) lives. Overridable so two
/// instances on one machine can be tested as two distinct devices.
fn data_dir(app: &AppHandle) -> Result<PathBuf, String> {
    if let Ok(d) = std::env::var("ZEROGRAVITY_DATA_DIR") {
        return Ok(PathBuf::from(d));
    }
    app.path().app_data_dir().map_err(|e| e.to_string())
}

/// This installation's iroh key (32 random bytes, stored next to the device id).
fn load_or_create_iroh_secret(dir: &std::path::Path) -> std::io::Result<[u8; 32]> {
    let file = dir.join("iroh-secret");
    if let Ok(s) = std::fs::read_to_string(&file) {
        let s = s.trim();
        if s.len() == 64 {
            let mut out = [0u8; 32];
            let ok = (0..32).all(|i| match u8::from_str_radix(&s[2 * i..2 * i + 2], 16) {
                Ok(b) => {
                    out[i] = b;
                    true
                }
                Err(_) => false,
            });
            if ok {
                return Ok(out);
            }
        }
    }
    std::fs::create_dir_all(dir)?;
    let key: [u8; 32] = rand::random();
    std::fs::write(&file, crate::sync::hash::hex(&key))?;
    Ok(key)
}

/// Start cross-network links (iroh) unless turned off with ZEROGRAVITY_IROH=0.
pub async fn start_iroh(app: &AppHandle, node: Arc<crate::network::NetworkNode>) -> Result<(), String> {
    if std::env::var("ZEROGRAVITY_IROH").map(|v| v == "0").unwrap_or(false) {
        return Ok(());
    }
    let dir = data_dir(app)?;
    let secret = load_or_create_iroh_secret(&dir).map_err(|e| format!("could not create the iroh key: {e}"))?;
    node.set_known_peers_file(dir.join("known-peers.json")).await;
    crate::iroh_link::start(
        node,
        crate::iroh_link::IrohOptions {
            secret,
            relay_url: std::env::var("ZEROGRAVITY_RELAY_URL").ok(),
        },
    )
    .await
    .map(|_| ())
    .map_err(|e| e.to_string())
}

/// Start the sync engine for the open project (idempotent: the restore path
/// calls create_project again on every workspace mount).
pub async fn ensure_sync(app: &AppHandle, state: &AppState, root: PathBuf, invite_code: &str) -> Result<(), String> {
    let workspace = crate::network::workspace_id(invite_code);
    let mut slot = state.sync.lock().await;
    if let Some(h) = slot.as_ref() {
        if h.root == root && h.workspace == workspace {
            return Ok(());
        }
        h.shutdown();
    }
    let device = sync::load_or_create_device_id(&data_dir(app)?)
        .map_err(|e| format!("could not create the device id: {e}"))?;
    let name = state
        .identity
        .lock()
        .await
        .as_ref()
        .map(|i| i.username.clone())
        .unwrap_or_else(|| "teammate".into());
    let handle = sync::start(
        SyncConfig {
            root,
            device,
            device_name: name,
            workspace,
            watch: true,
            rescan_every: Duration::from_secs(300),
        },
        event_sink(app.clone()),
    )?;
    *slot = Some(handle.clone());
    drop(slot);
    state.network.set_sync(Some(handle)).await;
    Ok(())
}

/// Engine events → UI events. Runs on the engine's thread (not in the async
/// runtime), which is why the pending-conflict list uses `blocking_lock`.
fn event_sink(app: AppHandle) -> sync::EventSink {
    Arc::new(move |e| match e {
        SyncEvent::Status { peers, pending } => {
            let _ = app.emit("sync://status", json!({ "peers": peers, "pending": pending }));
        }
        SyncEvent::Synced { peer, received } => {
            if received > 0 {
                // The existing listener refreshes the tree and shows a toast.
                let _ = app.emit("project://synced", json!({ "count": received, "peer": peer }));
            }
        }
        SyncEvent::Applied { path, action, peer } => {
            let _ = app.emit("sync://applied", json!({ "path": path, "action": action, "peer": peer }));
        }
        SyncEvent::Conflict { path, copy, ours, theirs, peer } => match (ours, theirs) {
            (Some(ours), Some(theirs)) => {
                // Hand it to the existing resolver. The disk already holds the
                // winning version and the losing one is saved at `copy`, so
                // nothing is lost whatever the user decides (or if they never do).
                let info = ConflictInfo {
                    id: crate::changelog::new_entry_id(),
                    file: path,
                    base: None,
                    ours,
                    theirs,
                    their_user: peer,
                    their_summary: format!("Edited at the same time as you — your version is kept as {copy}"),
                    their_model: String::new(),
                };
                app.state::<AppState>().pending_conflicts.blocking_lock().push(info.clone());
                let _ = app.emit("conflict://detected", info);
            }
            _ => {
                let _ = app.emit(
                    "sync://error",
                    json!({ "path": path, "message": format!("{peer} edited this at the same time; your version was kept as {copy}") }),
                );
            }
        },
        SyncEvent::Error { path, message } => {
            let _ = app.emit("sync://error", json!({ "path": path, "message": message }));
        }
    })
}
