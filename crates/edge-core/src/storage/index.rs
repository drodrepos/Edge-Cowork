//! SQLite sidebar index — a rebuildable cache over `sessions/*/meta.json`.
//! Deleting it loses nothing; `rebuild` reconstructs it by scanning disk.

use std::path::Path;

use rusqlite::{Connection, params};

use crate::storage::sessions::{SessionMeta, SessionStore, StorageError};

#[derive(Debug, Clone, PartialEq)]
pub struct IndexRow {
    pub id: String,
    pub title: String,
    pub profile_id: String,
    pub project_id: Option<String>,
    pub parent_session_id: Option<String>,
    pub status: String,
    pub updated_at: u64,
}

pub struct SessionIndex {
    conn: Connection,
}

impl SessionIndex {
    pub fn open(path: &Path) -> Result<Self, rusqlite::Error> {
        let conn = Connection::open(path)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS sessions (
                id TEXT PRIMARY KEY,
                title TEXT NOT NULL,
                profile_id TEXT NOT NULL,
                project_id TEXT,
                parent_session_id TEXT,
                status TEXT NOT NULL,
                updated_at INTEGER NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_sessions_profile ON sessions(profile_id, updated_at DESC);",
        )?;
        Ok(Self { conn })
    }

    pub fn upsert(&self, meta: &SessionMeta) -> Result<(), rusqlite::Error> {
        let status = serde_json::to_string(&meta.status)
            .unwrap_or_default()
            .trim_matches('"')
            .to_string();
        self.conn.execute(
            "INSERT INTO sessions (id, title, profile_id, project_id, parent_session_id, status, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(id) DO UPDATE SET
               title = excluded.title,
               profile_id = excluded.profile_id,
               project_id = excluded.project_id,
               parent_session_id = excluded.parent_session_id,
               status = excluded.status,
               updated_at = excluded.updated_at",
            params![
                meta.id,
                meta.title,
                meta.profile_id,
                meta.project_id,
                meta.parent_session_id,
                status,
                meta.updated_at as i64,
            ],
        )?;
        Ok(())
    }

    pub fn remove(&self, id: &str) -> Result<(), rusqlite::Error> {
        self.conn
            .execute("DELETE FROM sessions WHERE id = ?1", params![id])?;
        Ok(())
    }

    /// Sidebar listing, newest first; `profile` filters ("current profile")
    /// vs `None` ("all profiles").
    pub fn list(&self, profile: Option<&str>) -> Result<Vec<IndexRow>, rusqlite::Error> {
        let mut rows = Vec::new();
        let mut push = |r: &rusqlite::Row<'_>| -> Result<(), rusqlite::Error> {
            rows.push(IndexRow {
                id: r.get(0)?,
                title: r.get(1)?,
                profile_id: r.get(2)?,
                project_id: r.get(3)?,
                parent_session_id: r.get(4)?,
                status: r.get(5)?,
                updated_at: r.get::<_, i64>(6)? as u64,
            });
            Ok(())
        };
        match profile {
            Some(p) => {
                let mut stmt = self.conn.prepare(
                    "SELECT id, title, profile_id, project_id, parent_session_id, status, updated_at
                     FROM sessions WHERE profile_id = ?1 ORDER BY updated_at DESC",
                )?;
                let mut q = stmt.query(params![p])?;
                while let Some(r) = q.next()? {
                    push(r)?;
                }
            }
            None => {
                let mut stmt = self.conn.prepare(
                    "SELECT id, title, profile_id, project_id, parent_session_id, status, updated_at
                     FROM sessions ORDER BY updated_at DESC",
                )?;
                let mut q = stmt.query([])?;
                while let Some(r) = q.next()? {
                    push(r)?;
                }
            }
        }
        Ok(rows)
    }

    /// Drop everything and rescan disk. The index is a cache, never truth.
    pub fn rebuild(&mut self, store: &SessionStore) -> Result<usize, StorageError> {
        let metas = store.list()?;
        let tx = self.conn.transaction().map_err(io_from_sql)?;
        tx.execute("DELETE FROM sessions", [])
            .map_err(io_from_sql)?;
        tx.commit().map_err(io_from_sql)?;
        for meta in &metas {
            self.upsert(meta).map_err(io_from_sql)?;
        }
        Ok(metas.len())
    }
}

fn io_from_sql(e: rusqlite::Error) -> StorageError {
    StorageError::Io(std::io::Error::other(e))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::permission::PermissionMode;
    use crate::storage::paths::DataRoot;
    use tempfile::TempDir;

    #[test]
    fn upsert_list_filter_remove_rebuild() {
        let tmp = TempDir::new().unwrap();
        let root = DataRoot::at(tmp.path().into());
        let store = SessionStore::new(root.clone());
        let mut index = SessionIndex::open(&root.index_path()).unwrap();

        let m1 = store
            .create(
                "alpha",
                "personal",
                PermissionMode::AskEveryTime,
                Some("m"),
                None,
                Vec::new(),
            )
            .unwrap();
        let m2 = store
            .create(
                "beta",
                "work",
                PermissionMode::AskToMakeChanges,
                Some("m"),
                None,
                Vec::new(),
            )
            .unwrap();
        index.upsert(&m1).unwrap();
        index.upsert(&m2).unwrap();

        assert_eq!(index.list(None).unwrap().len(), 2);
        let work_only = index.list(Some("work")).unwrap();
        assert_eq!(work_only.len(), 1);
        assert_eq!(work_only[0].title, "beta");
        assert_eq!(work_only[0].status, "idle");

        // Upsert updates in place.
        let renamed = store.rename(&m1.id, "alpha-renamed").unwrap();
        index.upsert(&renamed).unwrap();
        let all = index.list(None).unwrap();
        assert_eq!(all.len(), 2);
        assert!(all.iter().any(|r| r.title == "alpha-renamed"));

        index.remove(&m2.id).unwrap();
        assert_eq!(index.list(None).unwrap().len(), 1);

        // Rebuild from disk restores everything present on disk.
        let n = index.rebuild(&store).unwrap();
        assert_eq!(n, 2);
        assert_eq!(index.list(None).unwrap().len(), 2);
    }
}
