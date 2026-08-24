//! Local persistence under the app data root (`~/.edgecowork/` in
//! production, an injected temp dir in tests).
//!
//! Sessions are event-sourced: `session.jsonl` is the append-only source of
//! truth; everything else (in-memory runtime state, the SQLite sidebar
//! index) is derived and rebuildable from it.

pub mod grants;
pub mod index;
pub mod paths;
pub mod profiles;
pub mod projects;
pub mod replay;
pub mod sessions;
pub mod settings;

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

/// Serialize as pretty JSON and swap into place via tmp-write + rename, so
/// a crash mid-write can never leave a half-written file where a reader
/// expects JSON. Creates the parent directory if needed. Every JSON file
/// this app writes goes through here — a fix to the write path (fsync,
/// tmp cleanup) then lands everywhere at once.
pub fn write_json_atomic<T: serde::Serialize + ?Sized>(
    path: &Path,
    value: &T,
) -> Result<(), sessions::StorageError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(value)?)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// Milliseconds since the Unix epoch.
pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub fn new_id() -> String {
    ulid::Ulid::new().to_string()
}
