//! Persistent folder grants — the "Always allow" outcome of the grant
//! dialog, kept in `grants.json`.
//!
//! A record here does not widen any sandbox by itself. A task can only touch
//! folders explicitly attached to it (its meta's `session_grants`); what a
//! persistent grant buys is *instant re-attach* — the folder appears in the
//! composer quick-pick and attaches without another dialog. Revoking one
//! removes that shortcut, nothing more: sessions that already attached the
//! folder keep the access the user explicitly gave them.

use std::fs;

use serde::{Deserialize, Serialize};

use crate::storage::now_ms;
use crate::storage::paths::DataRoot;
use crate::storage::sessions::StorageError;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ts_rs::TS)]
#[ts(export, export_to = "../../../src/ipc/generated/")]
pub struct GrantRecord {
    /// Canonicalized at grant time, so later comparisons are symlink-stable.
    pub path: String,
    #[ts(type = "number")]
    pub granted_at: u64,
    /// Refreshed on every attach; orders the quick-pick.
    #[ts(type = "number")]
    pub last_used_at: u64,
}

/// On-disk wrapper so the format can grow fields without breaking old files.
#[derive(Debug, Default, Serialize, Deserialize)]
struct GrantsFile {
    #[serde(default)]
    grants: Vec<GrantRecord>,
}

/// Read grants, falling back to empty when the file is missing. A corrupt
/// file is an error rather than a silent reset — quietly forgetting what the
/// user allowed would make the quick-pick lie about their past decisions.
pub fn load(root: &DataRoot) -> Result<Vec<GrantRecord>, StorageError> {
    let path = root.root().join("grants.json");
    match fs::read(&path) {
        Ok(bytes) => Ok(serde_json::from_slice::<GrantsFile>(&bytes)?.grants),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(StorageError::Io(e)),
    }
}

pub fn save(root: &DataRoot, grants: &[GrantRecord]) -> Result<(), StorageError> {
    fs::create_dir_all(root.root())?;
    let path = root.root().join("grants.json");
    let tmp = path.with_extension("json.tmp");
    let file = GrantsFile {
        grants: grants.to_vec(),
    };
    fs::write(&tmp, serde_json::to_vec_pretty(&file)?)?;
    fs::rename(&tmp, &path)?;
    Ok(())
}

/// Add a grant, or refresh `last_used_at` if the folder is already granted.
pub fn upsert(grants: &mut Vec<GrantRecord>, path: &str) {
    let now = now_ms();
    match grants.iter_mut().find(|g| g.path == path) {
        Some(existing) => existing.last_used_at = now,
        None => grants.push(GrantRecord {
            path: path.to_string(),
            granted_at: now,
            last_used_at: now,
        }),
    }
}

/// Refresh `last_used_at` for a granted folder. Returns false (and changes
/// nothing) when the folder isn't persistently granted — using a
/// session-only folder must never quietly create a standing grant.
pub fn touch(grants: &mut [GrantRecord], path: &str) -> bool {
    match grants.iter_mut().find(|g| g.path == path) {
        Some(g) => {
            g.last_used_at = now_ms();
            true
        }
        None => false,
    }
}

/// Remove a grant. Returns false when no such grant existed.
pub fn revoke(grants: &mut Vec<GrantRecord>, path: &str) -> bool {
    let before = grants.len();
    grants.retain(|g| g.path != path);
    grants.len() != before
}

/// Most-recently-used first — the quick-pick and Folder Access ordering.
pub fn sort_mru(grants: &mut [GrantRecord]) {
    grants.sort_by_key(|g| std::cmp::Reverse(g.last_used_at));
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn missing_file_yields_empty_and_round_trips() {
        let tmp = TempDir::new().unwrap();
        let root = DataRoot::at(tmp.path().into());

        let mut grants = load(&root).unwrap();
        assert!(grants.is_empty());

        upsert(&mut grants, "/Users/someone/Reports");
        save(&root, &grants).unwrap();
        assert_eq!(load(&root).unwrap(), grants);
    }

    #[test]
    fn corrupt_file_errors_rather_than_silently_resetting() {
        let tmp = TempDir::new().unwrap();
        let root = DataRoot::at(tmp.path().into());
        fs::create_dir_all(root.root()).unwrap();
        fs::write(root.root().join("grants.json"), b"{not json").unwrap();
        assert!(load(&root).is_err());
    }

    #[test]
    fn upsert_dedupes_and_refreshes_last_used() {
        let mut grants = Vec::new();
        upsert(&mut grants, "/a");
        let first_granted = grants[0].granted_at;
        let first_used = grants[0].last_used_at;
        upsert(&mut grants, "/a");
        assert_eq!(grants.len(), 1, "same folder must not duplicate");
        assert!(grants[0].last_used_at >= first_used);
        assert_eq!(
            grants[0].granted_at, first_granted,
            "granted_at keeps the original grant time"
        );
    }

    #[test]
    fn touch_refuses_to_create_a_grant() {
        let mut grants = Vec::new();
        upsert(&mut grants, "/granted");
        assert!(touch(&mut grants, "/granted"));
        assert!(!touch(&mut grants, "/session-only"));
        assert_eq!(grants.len(), 1);
    }

    #[test]
    fn revoke_removes_only_the_named_grant() {
        let mut grants = Vec::new();
        upsert(&mut grants, "/a");
        upsert(&mut grants, "/b");
        assert!(revoke(&mut grants, "/a"));
        assert!(!revoke(&mut grants, "/a"), "already gone");
        assert_eq!(grants.len(), 1);
        assert_eq!(grants[0].path, "/b");
    }

    #[test]
    fn sort_mru_orders_most_recent_first() {
        let mut grants = vec![
            GrantRecord {
                path: "/old".into(),
                granted_at: 1,
                last_used_at: 10,
            },
            GrantRecord {
                path: "/new".into(),
                granted_at: 2,
                last_used_at: 30,
            },
            GrantRecord {
                path: "/mid".into(),
                granted_at: 3,
                last_used_at: 20,
            },
        ];
        sort_mru(&mut grants);
        let order: Vec<&str> = grants.iter().map(|g| g.path.as_str()).collect();
        assert_eq!(order, ["/new", "/mid", "/old"]);
    }
}
