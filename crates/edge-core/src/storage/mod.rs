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
pub mod replay;
pub mod sessions;
pub mod settings;

use std::time::{SystemTime, UNIX_EPOCH};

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
