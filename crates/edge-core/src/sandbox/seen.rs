//! What the assistant has seen of each file in a task.
//!
//! A whole-file write composes its content from the assistant's picture of
//! that file, which is only as fresh as the last time it read it. If
//! someone else changes the file in between — in practice the user,
//! refining the output to steer it — that write silently replaces their
//! work with a version composed against a file that no longer exists. The
//! backup does not save them either: it deliberately holds the version
//! from before ANY edits, so the user's refinements are not in it (the
//! user's 2026-08-13 decision). So the write is refused instead, and the
//! assistant is told to read the file again.
//!
//! The assistant's OWN writes are recorded here too. Otherwise its second
//! write to a file would be blocked by its own first one. The question
//! this answers is only ever "did anything other than us touch this file".
//!
//! On disk beside the backup index, because it must survive the runtime
//! rebuild that happens between every command — state kept in memory would
//! be gone by the time the next write arrives.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::storage::write_json_atomic;

#[derive(Debug, Default, Serialize, Deserialize)]
struct Index {
    /// Absolute path -> hash of the content when the assistant last saw it.
    #[serde(default)]
    files: HashMap<String, u64>,
}

/// Records, per session, what the assistant last saw in each file.
pub struct SeenFiles {
    index_path: PathBuf,
}

impl SeenFiles {
    /// `session_dir` is the session's own folder; the index sits beside the
    /// backup index, outside the tree "Clear now" and the GC delete.
    pub fn new(session_dir: PathBuf) -> Self {
        Self {
            index_path: session_dir.join("seen-index.json"),
        }
    }

    /// Remember what `file` held when the assistant last saw it — after a
    /// read, and after each of its own writes.
    ///
    /// Best-effort: this is a guard against overwriting someone else's
    /// edits, never a reason to fail the call the user approved. A record
    /// that fails to save costs the guard for that file, which is where it
    /// was before this existed.
    pub fn record(&self, file: &Path, content: &str) {
        let mut index = self.load();
        index
            .files
            .insert(file.to_string_lossy().into_owned(), hash(content));
        if let Err(e) = write_json_atomic(&self.index_path, &index) {
            tracing::warn!(
                file = %file.display(),
                error = %e,
                "could not record what the assistant has seen of this file; a later \
                 whole-file write to it will not be checked for other people's edits"
            );
        }
    }

    /// True when the file on disk differs from what the assistant last saw.
    ///
    /// False when it matches, when nothing was ever recorded (a file the
    /// assistant has not read is not one it can hold a stale picture of),
    /// and when the file cannot be read (that failure belongs to the write
    /// itself, which will report it properly).
    pub fn changed_since_seen(&self, file: &Path) -> bool {
        let key = file.to_string_lossy().into_owned();
        let Some(seen) = self.load().files.get(&key).copied() else {
            return false;
        };
        std::fs::read_to_string(file).is_ok_and(|current| hash(&current) != seen)
    }

    fn load(&self) -> Index {
        std::fs::read(&self.index_path)
            .ok()
            .and_then(|raw| serde_json::from_slice(&raw).ok())
            .unwrap_or_default()
    }
}

/// FNV-1a, matching the backup store's: a content fingerprint for spotting
/// someone else's edit, not a defence against a crafted collision.
fn hash(content: &str) -> u64 {
    let mut h = 0xcbf29ce484222325u64;
    for b in content.as_bytes() {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn seen(dir: &TempDir) -> SeenFiles {
        SeenFiles::new(dir.path().to_path_buf())
    }

    #[test]
    fn a_file_nobody_touched_is_not_stale() {
        let dir = TempDir::new().unwrap();
        let file = dir.path().join("notes.md");
        std::fs::write(&file, "one").unwrap();
        let s = seen(&dir);

        s.record(&file, "one");
        assert!(!s.changed_since_seen(&file));
    }

    #[test]
    fn someone_elses_edit_is_stale() {
        let dir = TempDir::new().unwrap();
        let file = dir.path().join("notes.md");
        std::fs::write(&file, "one").unwrap();
        let s = seen(&dir);

        s.record(&file, "one");
        std::fs::write(&file, "the user refined it").unwrap();
        assert!(s.changed_since_seen(&file));
    }

    #[test]
    fn the_assistants_own_write_is_not_someone_elses_edit() {
        let dir = TempDir::new().unwrap();
        let file = dir.path().join("notes.md");
        std::fs::write(&file, "one").unwrap();
        let s = seen(&dir);

        s.record(&file, "one");
        // It writes, and records what it wrote.
        std::fs::write(&file, "two").unwrap();
        s.record(&file, "two");
        assert!(
            !s.changed_since_seen(&file),
            "its own change must not block its next write"
        );
    }

    #[test]
    fn a_file_never_seen_is_never_stale() {
        let dir = TempDir::new().unwrap();
        let file = dir.path().join("fresh.md");
        std::fs::write(&file, "the user's file").unwrap();
        assert!(
            !seen(&dir).changed_since_seen(&file),
            "a file the assistant never read is not one it holds a stale picture of"
        );
    }

    #[test]
    fn an_unreadable_index_does_not_block_writes() {
        let dir = TempDir::new().unwrap();
        let file = dir.path().join("notes.md");
        std::fs::write(&file, "one").unwrap();
        let s = seen(&dir);
        s.record(&file, "one");
        std::fs::write(&file, "changed by someone").unwrap();

        std::fs::write(dir.path().join("seen-index.json"), "{ not json").unwrap();
        assert!(
            !s.changed_since_seen(&file),
            "a broken index costs the guard, never the user's ability to work"
        );
    }
}
