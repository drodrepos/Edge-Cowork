//! Clone-before-first-mutation backups.
//!
//! Before a session's first mutation of any pre-existing file, the file is
//! cloned into `sessions/<id>/backups/`, preserving its path relative to
//! the granted folder (prefixed with the grant's folder name, so two grants
//! with colliding inner paths cannot overwrite each other's backups). On
//! APFS the clone is instant and costs nothing until either copy diverges;
//! off-volume it falls back to a real copy. A backup that cannot be taken
//! is an error the caller must surface — never a silent skip.

use std::path::{Path, PathBuf};

use thiserror::Error;

#[derive(Debug, Error)]
pub enum BackupError {
    #[error("the file to back up is outside every granted folder")]
    OutsideGrants,
    #[error("could not back up {file}: {message}")]
    Failed { file: String, message: String },
}

/// One session's backup folder plus the grant roots backups are relative to.
pub struct BackupStore {
    dir: PathBuf,
    roots: Vec<PathBuf>,
}

impl BackupStore {
    pub fn new(dir: PathBuf, roots: Vec<PathBuf>) -> Self {
        // Files arrive here guard-resolved, i.e. canonical (`/private/var`,
        // not `/var`), so the roots must be canonical too or nothing would
        // ever match. A root that no longer resolves stays as given and
        // simply never matches — the sandbox refuses those paths anyway.
        let roots = roots
            .iter()
            .map(|r| std::fs::canonicalize(r).unwrap_or_else(|_| r.clone()))
            .collect();
        Self { dir, roots }
    }

    /// Where a file's backup lives: `<dir>/<grant-folder-name>/<relative>`.
    fn backup_path(&self, file: &Path) -> Result<PathBuf, BackupError> {
        let root = self
            .roots
            .iter()
            .find(|r| file.starts_with(r))
            .ok_or(BackupError::OutsideGrants)?;
        let prefix = root.file_name().unwrap_or(root.as_os_str());
        let rel = file.strip_prefix(root).expect("starts_with checked");
        Ok(self.dir.join(prefix).join(rel))
    }

    /// Back up `file` if it pre-exists and has no backup yet this session.
    /// Returns the backup's path relative to the session's backups dir
    /// (recorded on the approval entry), or `None` when the file does not
    /// exist yet — creating a new file destroys nothing.
    pub fn ensure_backup(&self, file: &Path) -> Result<Option<String>, BackupError> {
        if !file.exists() {
            return Ok(None);
        }
        let dest = self.backup_path(file)?;
        if dest.exists() {
            // First-mutation semantics: the backup is the file as the
            // session found it, not as the last write left it.
            return Ok(Some(rel_id(&self.dir, &dest)));
        }
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent).map_err(|e| BackupError::Failed {
                file: file.display().to_string(),
                message: e.to_string(),
            })?;
        }
        clone_or_copy(file, &dest).map_err(|message| BackupError::Failed {
            file: file.display().to_string(),
            message,
        })?;
        Ok(Some(rel_id(&self.dir, &dest)))
    }
}

/// How long backups live. Stated in Settings, enforced here — and only
/// ever applied to backup files: sessions are never GC'd.
pub const RETENTION: std::time::Duration = std::time::Duration::from_secs(30 * 24 * 60 * 60);

/// Delete backup files older than `max_age` across every session under
/// `sessions_dir`, pruning directories the deletions emptied. Best-effort:
/// an unreadable entry is skipped, never fatal. Returns files deleted.
pub fn gc(sessions_dir: &Path, max_age: std::time::Duration) -> u64 {
    let cutoff = std::time::SystemTime::now() - max_age;
    let mut deleted = 0;
    for session in read_dirs(sessions_dir) {
        let backups = session.join("backups");
        if !backups.is_dir() {
            continue;
        }
        // contents_first so emptied directories prune on the same pass.
        for entry in walkdir::WalkDir::new(&backups)
            .contents_first(true)
            .into_iter()
            .flatten()
        {
            let path = entry.path();
            if entry.file_type().is_file() {
                let old = entry
                    .metadata()
                    .ok()
                    .and_then(|m| m.modified().ok())
                    .map(|t| t <= cutoff)
                    .unwrap_or(false);
                if old && std::fs::remove_file(path).is_ok() {
                    deleted += 1;
                }
            } else if entry.file_type().is_dir() && path != backups {
                // Only succeeds when empty — exactly what pruning means.
                let _ = std::fs::remove_dir(path);
            }
        }
    }
    deleted
}

/// Total bytes held by every session's backups — the Settings size line.
pub fn total_bytes(sessions_dir: &Path) -> u64 {
    read_dirs(sessions_dir)
        .flat_map(|session| {
            walkdir::WalkDir::new(session.join("backups"))
                .into_iter()
                .flatten()
        })
        .filter(|e| e.file_type().is_file())
        .filter_map(|e| e.metadata().ok())
        .map(|m| m.len())
        .sum()
}

/// Delete every session's backups outright — the Settings "Clear now".
pub fn clear(sessions_dir: &Path) {
    for session in read_dirs(sessions_dir) {
        let backups = session.join("backups");
        if backups.is_dir() {
            let _ = std::fs::remove_dir_all(backups);
        }
    }
}

fn read_dirs(dir: &Path) -> impl Iterator<Item = PathBuf> {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
}

fn rel_id(dir: &Path, dest: &Path) -> String {
    dest.strip_prefix(dir)
        .unwrap_or(dest)
        .to_string_lossy()
        .into_owned()
}

/// `copyfile(3)` with `COPYFILE_CLONE | COPYFILE_ALL`; falls back to a real
/// copy when cloning is impossible (non-APFS, cross-volume).
fn clone_or_copy(from: &Path, to: &Path) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::ffi::OsStrExt;
        const COPYFILE_ALL: u32 = 0xF; // ACL | STAT | XATTR | DATA
        const COPYFILE_CLONE: u32 = 1 << 24;
        let c_from =
            std::ffi::CString::new(from.as_os_str().as_bytes()).map_err(|e| e.to_string())?;
        let c_to = std::ffi::CString::new(to.as_os_str().as_bytes()).map_err(|e| e.to_string())?;
        let rc = unsafe {
            copyfile(
                c_from.as_ptr(),
                c_to.as_ptr(),
                std::ptr::null_mut(),
                COPYFILE_CLONE | COPYFILE_ALL,
            )
        };
        if rc == 0 {
            return Ok(());
        }
        // Fall through to the plain copy below.
    }
    std::fs::copy(from, to)
        .map(|_| ())
        .map_err(|e| e.to_string())
}

#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn copyfile(
        from: *const libc::c_char,
        to: *const libc::c_char,
        state: *mut libc::c_void,
        flags: u32,
    ) -> libc::c_int;
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn store(grant: &TempDir, backups: &TempDir) -> BackupStore {
        BackupStore::new(
            backups.path().to_path_buf(),
            vec![grant.path().to_path_buf()],
        )
    }

    #[test]
    fn first_mutation_clones_and_later_ones_keep_the_original() {
        let grant = TempDir::new().unwrap();
        let backups = TempDir::new().unwrap();
        let s = store(&grant, &backups);

        // Canonical, as PathGuard::resolve delivers paths in production.
        let file = grant.path().canonicalize().unwrap().join("reports/q3.md");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, "original").unwrap();

        let id = s.ensure_backup(&file).unwrap().expect("pre-existing file");
        let backup = backups.path().join(&id);
        assert_eq!(std::fs::read_to_string(&backup).unwrap(), "original");
        // Relative path preserved under the grant's folder name.
        assert!(id.ends_with("reports/q3.md"), "got {id}");

        // A second mutation must keep the file as the session FOUND it.
        std::fs::write(&file, "changed once").unwrap();
        let again = s.ensure_backup(&file).unwrap().unwrap();
        assert_eq!(again, id);
        assert_eq!(std::fs::read_to_string(&backup).unwrap(), "original");
    }

    #[test]
    fn creating_a_new_file_needs_no_backup() {
        let grant = TempDir::new().unwrap();
        let backups = TempDir::new().unwrap();
        let s = store(&grant, &backups);
        assert_eq!(
            s.ensure_backup(&grant.path().join("brand-new.md")).unwrap(),
            None
        );
    }

    #[test]
    fn gc_deletes_only_old_backup_files_and_never_session_data() {
        let data = TempDir::new().unwrap();
        let sessions = data.path().join("sessions");
        let backups = sessions.join("S1/backups/reports");
        std::fs::create_dir_all(&backups).unwrap();
        std::fs::write(backups.join("q3.md"), "old backup").unwrap();
        std::fs::write(sessions.join("S1/meta.json"), "{}").unwrap();
        std::fs::write(sessions.join("S1/session.jsonl"), "").unwrap();

        // With a one-hour horizon nothing just written qualifies.
        assert_eq!(gc(&sessions, std::time::Duration::from_secs(3600)), 0);
        assert!(backups.join("q3.md").exists());

        // With a zero horizon the backup goes and its emptied dirs prune —
        // while the session's own files are untouchable by construction.
        assert_eq!(gc(&sessions, std::time::Duration::ZERO), 1);
        assert!(!backups.exists(), "emptied backup dirs are pruned");
        assert!(sessions.join("S1/meta.json").exists());
        assert!(sessions.join("S1/session.jsonl").exists());
    }

    #[test]
    fn stats_and_clear_cover_every_session() {
        let data = TempDir::new().unwrap();
        let sessions = data.path().join("sessions");
        for (id, content) in [("S1", "12345"), ("S2", "123")] {
            let dir = sessions.join(id).join("backups");
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("f.md"), content).unwrap();
        }
        assert_eq!(total_bytes(&sessions), 8);
        clear(&sessions);
        assert_eq!(total_bytes(&sessions), 0);
        assert!(sessions.join("S1").exists(), "sessions survive Clear now");
    }

    #[test]
    fn a_file_outside_every_grant_is_refused() {
        let grant = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        let backups = TempDir::new().unwrap();
        let s = store(&grant, &backups);
        let file = outside.path().join("x.md");
        std::fs::write(&file, "x").unwrap();
        assert!(matches!(
            s.ensure_backup(&file),
            Err(BackupError::OutsideGrants)
        ));
    }
}
