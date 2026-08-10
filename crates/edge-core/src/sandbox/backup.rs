//! Clone-before-first-mutation backups.
//!
//! Before a session's first mutation of any pre-existing file, the file is
//! cloned into `sessions/<id>/backups/`, preserving its path relative to
//! the granted folder under a per-grant namespace. On APFS the clone is
//! instant and costs nothing until either copy diverges; off-volume it
//! falls back to a real copy. A backup that cannot be taken is an error
//! the caller must surface — never a silent skip.
//!
//! What counts as "first mutation" is owned by a small per-session index
//! (`backup-index.json`, beside — not inside — the backups folder), never
//! by what happens to exist on disk: "Clear now" and the GC delete backup
//! *files*, and must not reset the baseline so that mid-session content
//! gets re-recorded as the session-found original. The index also records
//! files the session itself created, whose drafts must never masquerade as
//! restorable originals, and which namespace each grant root owns.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::storage::{now_ms, write_json_atomic};

#[derive(Debug, Error)]
pub enum BackupError {
    #[error("the file to back up is outside every granted folder")]
    OutsideGrants,
    #[error("could not back up {file}: {message}")]
    Failed { file: String, message: String },
}

/// What `ensure_backup` did.
#[derive(Debug, Clone, PartialEq)]
pub struct BackupOutcome {
    /// The backup's path relative to the session's backups folder — what
    /// the approval entry records.
    pub id: String,
    /// True when this call took the clone (vs. an earlier mutation having
    /// taken it). A denied approval discards only a fresh clone: the copy
    /// exists solely because of the request the user just refused.
    pub fresh: bool,
}

/// What the session knows about a path it was asked to mutate.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum FileRecord {
    /// Baseline captured at `id`. If the user has since cleared backups,
    /// the baseline is forfeit — never re-cloned from mutated content.
    BackedUp { id: String },
    /// The session created this file; there is no original to protect.
    CreatedBySession,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Index {
    #[serde(default)]
    files: HashMap<String, FileRecord>,
    /// Grant root -> namespace folder. The first root with a given folder
    /// name keeps it; a second, different root with the same name gets a
    /// deterministic suffix, so colliding inner paths cannot collide here.
    #[serde(default)]
    roots: HashMap<String, String>,
}

/// One session's backup folder, its index, and the grant roots backups are
/// relative to.
pub struct BackupStore {
    dir: PathBuf,
    index_path: PathBuf,
    roots: Vec<PathBuf>,
}

impl BackupStore {
    /// `session_dir` is the session's own folder: backups go to
    /// `<session_dir>/backups/`, the index beside them — outside the tree
    /// that "Clear now" and the GC delete.
    pub fn new(session_dir: PathBuf, roots: Vec<PathBuf>) -> Self {
        // Files arrive here guard-resolved, i.e. canonical (`/private/var`,
        // not `/var`), so the roots must be canonical too or nothing would
        // ever match. A root that no longer resolves stays as given and
        // simply never matches — the sandbox refuses those paths anyway.
        let roots = roots
            .iter()
            .map(|r| std::fs::canonicalize(r).unwrap_or_else(|_| r.clone()))
            .collect();
        Self {
            dir: session_dir.join("backups"),
            index_path: session_dir.join("backup-index.json"),
            roots,
        }
    }

    fn load_index(&self) -> Result<Index, BackupError> {
        match std::fs::read(&self.index_path) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| BackupError::Failed {
                // Fail closed: a corrupt index means first-mutation truth is
                // gone, and guessing would record mutated content as an
                // original. The card override is the way past.
                file: self.index_path.display().to_string(),
                message: format!("backup index unreadable: {e}"),
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Index::default()),
            Err(e) => Err(BackupError::Failed {
                file: self.index_path.display().to_string(),
                message: e.to_string(),
            }),
        }
    }

    fn save_index(&self, index: &Index) -> Result<(), BackupError> {
        write_json_atomic(&self.index_path, index).map_err(|e| BackupError::Failed {
            file: self.index_path.display().to_string(),
            message: e.to_string(),
        })
    }

    /// The namespace folder for a grant root, chosen once per session: the
    /// folder's own name if no *different* root claimed it, else the name
    /// plus a stable hash of the full path — `~/Work/notes` and
    /// `~/Personal/notes` must never share a backup subtree.
    fn prefix_for(index: &mut Index, root: &Path) -> String {
        let key = root.to_string_lossy().into_owned();
        if let Some(existing) = index.roots.get(&key) {
            return existing.clone();
        }
        let name = root
            .file_name()
            .unwrap_or(root.as_os_str())
            .to_string_lossy()
            .into_owned();
        let taken = index.roots.values().any(|v| *v == name);
        let prefix = if taken {
            format!("{name}-{:08x}", fnv1a(key.as_bytes()) as u32)
        } else {
            name
        };
        index.roots.insert(key, prefix.clone());
        prefix
    }

    /// Back up `file` ahead of a mutation, according to what the index
    /// knows. Returns `None` when there is nothing to protect (the file
    /// does not pre-exist, or the session itself created it) and an error
    /// when a baseline was taken but is gone (cleared or expired): the
    /// mutation must then go through the "proceed without backup" card —
    /// running silently unprotected and re-cloning mutated content as the
    /// original are both wrong.
    pub fn ensure_backup(&self, file: &Path) -> Result<Option<BackupOutcome>, BackupError> {
        let mut index = self.load_index()?;
        let key = file.to_string_lossy().into_owned();

        match index.files.get(&key) {
            Some(FileRecord::CreatedBySession) => return Ok(None),
            Some(FileRecord::BackedUp { id }) => {
                if self.dir.join(id).exists() {
                    return Ok(Some(BackupOutcome {
                        id: id.clone(),
                        fresh: false,
                    }));
                }
                return Err(BackupError::Failed {
                    file: file.display().to_string(),
                    message: "its earlier backup was cleared or expired, so this change would have no restorable original".into(),
                });
            }
            None => {}
        }

        if !file.exists() {
            // Remember the creation: this file's later revisions are agent
            // drafts, not originals, and must never be backed up.
            index.files.insert(key, FileRecord::CreatedBySession);
            self.save_index(&index)?;
            return Ok(None);
        }

        let root = self
            .roots
            .iter()
            .find(|r| file.starts_with(r))
            .cloned()
            .ok_or(BackupError::OutsideGrants)?;
        let prefix = Self::prefix_for(&mut index, &root);
        // Every backup unit lives under its own ULID directory: the name IS
        // the record of when it was taken (ULIDs embed their creation time),
        // so the GC can age units with no bookkeeping that could drift.
        let unit = crate::storage::new_id();
        let rel = Path::new(&unit)
            .join(&prefix)
            .join(file.strip_prefix(&root).expect("starts_with checked"));
        let dest = self.dir.join(&rel);
        let fail = |message: String| BackupError::Failed {
            file: file.display().to_string(),
            message,
        };

        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent).map_err(|e| fail(e.to_string()))?;
        }
        let len = std::fs::metadata(file).map(|m| m.len()).unwrap_or(0);
        if len > FALLBACK_COPY_CAP {
            // Past the cap only an APFS clone (free at any size) is
            // acceptable; a cross-volume byte copy of this magnitude would
            // stall the card and fill the disk. Clone-or-fail, never
            // clone-or-copy.
            clone_only(file, &dest).map_err(fail)?;
        } else {
            clone_or_copy(file, &dest).map_err(fail)?;
        }

        let id = rel.to_string_lossy().into_owned();
        index
            .files
            .insert(key, FileRecord::BackedUp { id: id.clone() });
        self.save_index(&index)?;
        Ok(Some(BackupOutcome { id, fresh: true }))
    }

    /// Clone every granted folder subtree under `backups/<label>/…` before a
    /// shell command runs — shell children bypass PathGuard, and this is what
    /// makes their damage restorable. On APFS `clonefile(2)` makes the tree
    /// near-free and instant; elsewhere it degrades to a fidelity-preserving
    /// recursive copy, bounded by [`FALLBACK_COPY_CAP`] so a huge folder on a
    /// non-APFS volume cannot stall the card or fill the disk — over the cap
    /// the request routes to the "proceed without backup" card instead.
    ///
    /// On any failure the partial tree is removed before returning, so the
    /// deny path never has residue it cannot see (the label carries no
    /// per-file baseline that an earlier approval might share).
    pub fn clone_tree(&self, label: &str) -> Result<String, BackupError> {
        match self.clone_tree_inner(label) {
            Ok(()) => Ok(label.to_string()),
            Err(e) => {
                let _ = std::fs::remove_dir_all(self.dir.join(label));
                Err(e)
            }
        }
    }

    fn clone_tree_inner(&self, label: &str) -> Result<(), BackupError> {
        let mut index = self.load_index()?;
        let base = self.dir.join(label);
        let fail = |root: &Path, message: String| BackupError::Failed {
            file: root.display().to_string(),
            message,
        };
        let mut budget = FALLBACK_COPY_CAP;
        for root in &self.roots {
            let prefix = Self::prefix_for(&mut index, root);
            let dest = base.join(&prefix);
            std::fs::create_dir_all(dest.parent().unwrap_or(&base))
                .map_err(|e| fail(root, e.to_string()))?;
            clone_dir(root, &dest, &mut budget).map_err(|e| fail(root, e))?;
        }
        // The label (a ULID from the caller) is the unit's age record; the
        // index only learns the namespace mapping.
        self.save_index(&index)?;
        Ok(())
    }

    /// Undo a fresh clone whose approval the user denied: the copy exists
    /// solely because of a request they refused, so retaining it for 30
    /// days would keep exactly what they said no to. Best-effort — the
    /// denial itself must never fail on cleanup.
    pub fn discard(&self, id: &str) {
        let target = self.dir.join(id);
        if target.is_dir() {
            // A denied shell command's tree clone goes as one unit.
            let _ = std::fs::remove_dir_all(&target);
        } else {
            let _ = std::fs::remove_file(&target);
        }
        // Prune directories the removal emptied, up to the backups root.
        let mut parent = target.parent();
        while let Some(p) = parent {
            if p == self.dir || std::fs::remove_dir(p).is_err() {
                break;
            }
            parent = p.parent();
        }
        if let Ok(mut index) = self.load_index() {
            index
                .files
                .retain(|_, r| !matches!(r, FileRecord::BackedUp { id: rid } if rid == id));
            let _ = self.save_index(&index);
        }
    }
}

fn fnv1a(bytes: &[u8]) -> u64 {
    // FNV-1a, written out so backup paths stay stable across Rust and app
    // versions — std's DefaultHasher makes no such promise.
    let mut hash = 0xcbf29ce484222325u64;
    for b in bytes {
        hash ^= u64::from(*b);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

/// How long backups live. Stated in Settings, enforced here — and only
/// ever applied to backup files: sessions are never GC'd.
pub const RETENTION: std::time::Duration = std::time::Duration::from_secs(30 * 24 * 60 * 60);

/// The most a single pre-shell tree clone may copy when `clonefile(2)` is
/// unavailable (a non-APFS or cross-volume grant). On APFS the clone is
/// O(1) regardless of size, so this only bounds the fallback path.
const FALLBACK_COPY_CAP: u64 = 2 * 1024 * 1024 * 1024;

/// Delete backups older than `max_age` across every session under
/// `sessions_dir`, plus expired command-scratch files.
///
/// Each backup unit is a self-describing top-level directory whose ULID
/// name encodes when it was taken — the GC reads ages off the filesystem
/// and NEVER touches the index, so there is nothing to adopt, nothing that
/// can drift, and no write to race a live session. A unit whose name is
/// not a ULID (from an older layout) ages by its directory mtime instead:
/// reclaimed eventually, never deleted on sight. The forfeit that expiry
/// creates is surfaced by `ensure_backup`, which errors (routing the next
/// mutation onto the "proceed without backup" card) when a recorded
/// baseline's file is gone.
///
/// Scratch (`<session>/tmp`) is reclaimed per file by mtime — genuine
/// there, since commands write their own files — and the tmp directory
/// itself always survives: it is a live session's HOME and TMPDIR.
/// Best-effort throughout; returns the number of files removed.
pub fn gc(sessions_dir: &Path, max_age: std::time::Duration) -> u64 {
    let cutoff_ms = now_ms().saturating_sub(max_age.as_millis() as u64);
    let cutoff_time = std::time::SystemTime::now() - max_age;
    let mut deleted = 0;
    for session in read_dirs(sessions_dir) {
        for entry in std::fs::read_dir(session.join("backups"))
            .into_iter()
            .flatten()
            .flatten()
        {
            let name = entry.file_name().to_string_lossy().into_owned();
            let expired = match ulid::Ulid::from_string(&name) {
                Ok(u) => u.timestamp_ms() <= cutoff_ms,
                Err(_) => entry
                    .metadata()
                    .ok()
                    .and_then(|m| m.modified().ok())
                    .map(|t| t <= cutoff_time)
                    .unwrap_or(false),
            };
            if !expired {
                continue;
            }
            let target = entry.path();
            if target.is_dir() {
                deleted += count_files(&target);
                let _ = std::fs::remove_dir_all(&target);
            } else if std::fs::remove_file(&target).is_ok() {
                deleted += 1;
            }
        }

        let scratch = session.join("tmp");
        for entry in walkdir::WalkDir::new(&scratch)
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
                    .map(|t| t <= cutoff_time)
                    .unwrap_or(false);
                if old && std::fs::remove_file(path).is_ok() {
                    deleted += 1;
                }
            } else if entry.file_type().is_dir() && path != scratch {
                // Only succeeds when empty; the scratch root itself stays.
                let _ = std::fs::remove_dir(path);
            }
        }
    }
    deleted
}

fn count_files(dir: &Path) -> u64 {
    walkdir::WalkDir::new(dir)
        .into_iter()
        .flatten()
        .filter(|e| e.file_type().is_file())
        .count() as u64
}

/// Everything a session holds on the user's behalf that is not the session
/// itself: its backups and its command scratch dir. Both are counted by the
/// Settings size line and emptied by "Clear now" — scratch left by shell
/// commands is disk the user should be able to see and reclaim.
fn reclaimable_dirs(session: &Path) -> [PathBuf; 2] {
    [session.join("backups"), session.join("tmp")]
}

/// Total bytes held by every session's backups and command scratch — the
/// Settings size line.
pub fn total_bytes(sessions_dir: &Path) -> u64 {
    read_dirs(sessions_dir)
        .flat_map(|session| reclaimable_dirs(&session))
        .flat_map(|dir| walkdir::WalkDir::new(dir).into_iter().flatten())
        .filter(|e| e.file_type().is_file())
        .filter_map(|e| e.metadata().ok())
        .map(|m| m.len())
        .sum()
}

/// Delete every session's backups and command scratch — the Settings
/// "Clear now". Sessions themselves are untouched.
pub fn clear(sessions_dir: &Path) {
    for session in read_dirs(sessions_dir) {
        for dir in reclaimable_dirs(&session) {
            if dir.is_dir() {
                let _ = std::fs::remove_dir_all(&dir);
            }
        }
        // The scratch dir is a live session's HOME and TMPDIR; emptying it
        // is fine, removing it breaks every later command in that session.
        let _ = std::fs::create_dir_all(session.join("tmp"));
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

/// Clone a directory tree: `clonefile(2)` (instant, full-fidelity on APFS),
/// falling back to a recursive copy across volumes or filesystems. `budget`
/// is decremented by the bytes the fallback copies and refused past zero, so
/// the clone can never run unbounded; clonefile ignores it (it is O(1)).
fn clone_dir(from: &Path, to: &Path, budget: &mut u64) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::ffi::OsStrExt;
        let c_from =
            std::ffi::CString::new(from.as_os_str().as_bytes()).map_err(|e| e.to_string())?;
        let c_to = std::ffi::CString::new(to.as_os_str().as_bytes()).map_err(|e| e.to_string())?;
        if unsafe { clonefile(c_from.as_ptr(), c_to.as_ptr(), 0) } == 0 {
            return Ok(());
        }
    }
    copy_dir_recursive(from, to, budget)
}

/// Full-fidelity recursive copy for the non-APFS fallback. Walk errors are
/// propagated, never dropped (a partial clone that reports success is worse
/// than none); symlinks are recreated as symlinks; regular files go through
/// the same `copyfile(COPYFILE_ALL)` path as single-file backups, preserving
/// xattrs and ACLs; empty directories are reproduced.
fn copy_dir_recursive(from: &Path, to: &Path, budget: &mut u64) -> Result<(), String> {
    for entry in walkdir::WalkDir::new(from) {
        // Walk errors are propagated, never dropped: a NotFound here can be
        // a whole directory whose subtree would silently vanish from a
        // "successful" snapshot. The listed-then-vanished race is tolerated
        // at the single-file copy step below instead, where the blast
        // radius is exactly one already-gone file.
        let entry = entry.map_err(|e| e.to_string())?;
        let rel = entry.path().strip_prefix(from).map_err(|e| e.to_string())?;
        let dest = to.join(rel);
        let ft = entry.file_type();
        if ft.is_symlink() {
            let target = std::fs::read_link(entry.path()).map_err(|e| e.to_string())?;
            if let Some(p) = dest.parent() {
                std::fs::create_dir_all(p).map_err(|e| e.to_string())?;
            }
            std::os::unix::fs::symlink(target, &dest).map_err(|e| e.to_string())?;
        } else if ft.is_dir() {
            std::fs::create_dir_all(&dest).map_err(|e| e.to_string())?;
        } else if ft.is_file() {
            // Charge the budget before writing: charging after would copy up
            // to the whole cap and then throw it away.
            let len = entry.metadata().map(|m| m.len()).unwrap_or(0);
            *budget = budget.checked_sub(len).ok_or_else(|| {
                "this working folder is too large to snapshot on its volume".to_string()
            })?;
            if let Some(p) = dest.parent() {
                std::fs::create_dir_all(p).map_err(|e| e.to_string())?;
            }
            match clone_or_copy(entry.path(), &dest) {
                Ok(()) => {}
                // Listed, then gone before the copy: the one tolerable race
                // — this single file no longer exists to protect.
                Err(_) if !entry.path().exists() => {}
                Err(e) => return Err(e),
            }
        }
    }
    Ok(())
}

#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn clonefile(
        from: *const libc::c_char,
        to: *const libc::c_char,
        flags: libc::c_int,
    ) -> libc::c_int;
}

/// `copyfile(3)` with `COPYFILE_CLONE_FORCE`: clone or fail, never a byte
/// copy. For files past the fallback cap, where an APFS clone is free at
/// any size but a cross-volume copy would stall the card and fill the disk.
#[cfg(target_os = "macos")]
fn clone_only(from: &Path, to: &Path) -> Result<(), String> {
    use std::os::unix::ffi::OsStrExt;
    const COPYFILE_ALL: u32 = 0xF;
    const COPYFILE_CLONE_FORCE: u32 = 1 << 25;
    let c_from = std::ffi::CString::new(from.as_os_str().as_bytes()).map_err(|e| e.to_string())?;
    let c_to = std::ffi::CString::new(to.as_os_str().as_bytes()).map_err(|e| e.to_string())?;
    let rc = unsafe {
        copyfile(
            c_from.as_ptr(),
            c_to.as_ptr(),
            std::ptr::null_mut(),
            COPYFILE_CLONE_FORCE | COPYFILE_ALL,
        )
    };
    if rc == 0 {
        Ok(())
    } else {
        Err("this file is too large to copy to the backup store on this volume".into())
    }
}

#[cfg(not(target_os = "macos"))]
fn clone_only(_from: &Path, _to: &Path) -> Result<(), String> {
    Err("this file is too large to copy to the backup store".into())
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
    use std::time::{Duration, SystemTime};
    use tempfile::TempDir;

    /// A unit name whose ULID timestamp is far past any retention horizon.
    fn expired_unit() -> String {
        ulid::Ulid::from_parts(0, 42).to_string()
    }

    /// data/<id>/ is the session dir; data/ doubles as the sessions root
    /// for gc/stats, which walk `<root>/*/backups`.
    fn session_store(data: &TempDir, id: &str, roots: Vec<PathBuf>) -> BackupStore {
        BackupStore::new(data.path().join(id), roots)
    }

    fn grant_with_file(name: &str, content: &str) -> (TempDir, PathBuf) {
        let grant = TempDir::new().unwrap();
        let file = grant.path().canonicalize().unwrap().join(name);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, content).unwrap();
        (grant, file)
    }

    #[test]
    fn first_mutation_clones_and_later_ones_keep_the_original() {
        let data = TempDir::new().unwrap();
        let (grant, file) = grant_with_file("reports/q3.md", "original");
        let s = session_store(&data, "S1", vec![grant.path().to_path_buf()]);

        let first = s.ensure_backup(&file).unwrap().expect("pre-existing file");
        assert!(first.fresh);
        assert!(first.id.ends_with("reports/q3.md"), "got {}", first.id);
        let backup = data.path().join("S1/backups").join(&first.id);
        assert_eq!(std::fs::read_to_string(&backup).unwrap(), "original");

        // A second mutation must keep the file as the session FOUND it.
        std::fs::write(&file, "changed once").unwrap();
        let again = s.ensure_backup(&file).unwrap().unwrap();
        assert_eq!(again.id, first.id);
        assert!(!again.fresh);
        assert_eq!(std::fs::read_to_string(&backup).unwrap(), "original");
    }

    /// Reviewer reproduction (2026-08-09): a file the session itself
    /// created got its first draft cloned on the second write and shown to
    /// the user as a restorable "original".
    #[test]
    fn a_session_created_file_is_never_backed_up() {
        let data = TempDir::new().unwrap();
        let grant = TempDir::new().unwrap();
        let file = grant.path().canonicalize().unwrap().join("summary.md");
        let s = session_store(&data, "S1", vec![grant.path().to_path_buf()]);

        assert_eq!(
            s.ensure_backup(&file).unwrap(),
            None,
            "creation: nothing to protect"
        );
        std::fs::write(&file, "draft one").unwrap();
        assert_eq!(
            s.ensure_backup(&file).unwrap(),
            None,
            "revising the session's own file must not record a draft as an original"
        );
        assert!(!data.path().join("S1/backups").exists());
    }

    /// Reviewer reproduction (2026-08-09): "Clear now" mid-session made
    /// dest.exists() false, so the next mutation re-cloned already-mutated
    /// content and recorded it as the session-found original.
    #[test]
    fn cleared_baselines_are_forfeit_not_recloned() {
        let data = TempDir::new().unwrap();
        let (grant, file) = grant_with_file("report.md", "original");
        let s = session_store(&data, "S1", vec![grant.path().to_path_buf()]);

        s.ensure_backup(&file).unwrap().expect("baseline taken");
        std::fs::write(&file, "mutated by the agent").unwrap();
        clear(data.path()); // the user's Settings "Clear now"

        // Round-3 refinement (finding 3): silence was also wrong — a
        // forfeit baseline must surface, routing the mutation onto the
        // "proceed without backup" card. Still never a re-clone.
        let err = s.ensure_backup(&file).unwrap_err();
        assert!(err.to_string().contains("cleared or expired"), "{err}");
        let units = std::fs::read_dir(data.path().join("S1/backups"))
            .map(|d| d.flatten().count())
            .unwrap_or(0);
        assert_eq!(units, 0, "nothing may be re-cloned to pose as the original");
    }

    /// Reviewer reproduction (2026-08-09): two grants named `notes` mapped
    /// to one namespace; the second file was silently never backed up and
    /// restore produced the wrong grant's content.
    #[test]
    fn same_named_grants_get_distinct_namespaces() {
        let data = TempDir::new().unwrap();
        let work = TempDir::new().unwrap();
        let personal = TempDir::new().unwrap();
        let mk = |base: &TempDir, content: &str| {
            let root = base.path().join("notes");
            std::fs::create_dir_all(&root).unwrap();
            let file = root.canonicalize().unwrap().join("todo.md");
            std::fs::write(&file, content).unwrap();
            (root, file)
        };
        let (work_root, work_file) = mk(&work, "work todo");
        let (personal_root, personal_file) = mk(&personal, "personal todo");
        let s = session_store(&data, "S1", vec![work_root, personal_root]);

        let a = s.ensure_backup(&work_file).unwrap().unwrap();
        let b = s.ensure_backup(&personal_file).unwrap().unwrap();
        assert_ne!(a.id, b.id, "colliding grant names must not share a subtree");
        assert!(b.fresh, "the second file gets its own clone");
        let read =
            |id: &str| std::fs::read_to_string(data.path().join("S1/backups").join(id)).unwrap();
        assert_eq!(read(&a.id), "work todo");
        assert_eq!(read(&b.id), "personal todo");
    }

    /// Reviewer reproduction (2026-08-09): COPYFILE_STAT made the clone
    /// inherit the source's mtime, so a fresh backup of an old file was
    /// born expired and the next GC deleted it.
    #[test]
    fn backups_age_from_when_they_were_taken_not_source_mtime() {
        let data = TempDir::new().unwrap();
        let (grant, file) = grant_with_file("old.md", "ancient content");
        std::fs::File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(SystemTime::now() - Duration::from_secs(60 * 86_400))
            .unwrap();
        let s = session_store(&data, "S1", vec![grant.path().to_path_buf()]);

        let outcome = s.ensure_backup(&file).unwrap().unwrap();
        assert_eq!(
            gc(data.path(), RETENTION),
            0,
            "a day-old backup is not expired"
        );
        assert!(data.path().join("S1/backups").join(&outcome.id).exists());
    }

    /// A denied approval discards the clone it caused — and only then does
    /// a later, approved mutation take a fresh baseline.
    #[test]
    fn discard_removes_the_clone_and_forgets_the_baseline() {
        let data = TempDir::new().unwrap();
        let (grant, file) = grant_with_file("a.md", "before deny");
        let s = session_store(&data, "S1", vec![grant.path().to_path_buf()]);

        let taken = s.ensure_backup(&file).unwrap().unwrap();
        s.discard(&taken.id);
        assert!(!data.path().join("S1/backups").join(&taken.id).exists());

        let again = s.ensure_backup(&file).unwrap().unwrap();
        assert!(
            again.fresh,
            "the forgotten baseline is retaken, not replayed"
        );
        assert_eq!(
            std::fs::read_to_string(data.path().join("S1/backups").join(&again.id)).unwrap(),
            "before deny"
        );
    }

    /// The pre-shell tree clone: every root lands under the label, stamped
    /// so the GC ages it from clone time, and a denial discards it whole.
    #[test]
    fn clone_tree_copies_roots_survives_gc_and_discards_as_one_unit() {
        let data = TempDir::new().unwrap();
        let (grant, file) = grant_with_file("docs/deep.md", "tree content");
        // Age the source so an mtime-inheriting clone would be born expired.
        std::fs::File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(SystemTime::now() - Duration::from_secs(60 * 86_400))
            .unwrap();
        let s = session_store(&data, "S1", vec![grant.path().to_path_buf()]);

        let label = s.clone_tree("shell-1").unwrap();
        let backups = data.path().join("S1/backups");
        let grant_name = grant
            .path()
            .canonicalize()
            .unwrap()
            .file_name()
            .unwrap()
            .to_os_string();
        let cloned = backups.join(&label).join(&grant_name).join("docs/deep.md");
        assert_eq!(std::fs::read_to_string(&cloned).unwrap(), "tree content");

        // Re-stamped at clone time: a 30-day GC keeps the day-old clone.
        assert_eq!(gc(data.path(), RETENTION), 0);
        assert!(cloned.exists());

        s.discard(&label);
        assert!(!backups.join(&label).exists(), "discarded as one unit");
    }

    /// Reviewer reproduction (2026-08-09, third xhigh round): a walk error
    /// during the tree clone must fail the clone — an unreadable subtree
    /// skipped silently would produce a "backup" missing whole directories.
    #[test]
    fn an_unreadable_subdir_fails_the_tree_clone() {
        use std::os::unix::fs::PermissionsExt;
        let data = TempDir::new().unwrap();
        let (grant, _file) = grant_with_file("docs/deep.md", "content");
        let locked = grant.path().canonicalize().unwrap().join("docs");
        let s = session_store(&data, "S1", vec![grant.path().to_path_buf()]);

        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        let result = s.clone_tree("shell-1");
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        result.expect_err("an unreadable subtree must fail the clone, not thin it");
        assert!(
            !data.path().join("S1/backups/shell-1").exists(),
            "the partial tree is removed on failure"
        );
    }

    /// Reviewer reproduction (2026-08-09, third xhigh round): a file past
    /// the fallback-copy cap must still be protected — by an APFS clone,
    /// which is O(1) regardless of size. Only the byte-copy fallback is
    /// forbidden at that size. The 3 GB file here is sparse; a clone takes
    /// no time and no space, while an accidental full copy would be obvious.
    #[test]
    fn an_oversized_file_is_cloned_never_byte_copied() {
        let data = TempDir::new().unwrap();
        let (grant, file) = grant_with_file("huge.bin", "");
        std::fs::File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_len(FALLBACK_COPY_CAP + 1)
            .unwrap();
        let s = session_store(&data, "S1", vec![grant.path().to_path_buf()]);

        let taken = s.ensure_backup(&file).unwrap().expect("clone succeeds");
        let backup = data.path().join("S1/backups").join(&taken.id);
        assert_eq!(
            std::fs::metadata(&backup).unwrap().len(),
            FALLBACK_COPY_CAP + 1
        );
    }

    #[test]
    fn a_file_outside_every_grant_is_refused() {
        let data = TempDir::new().unwrap();
        let grant = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        let s = session_store(&data, "S1", vec![grant.path().to_path_buf()]);
        let file = outside.path().canonicalize().unwrap().join("x.md");
        std::fs::write(&file, "x").unwrap();
        assert!(matches!(
            s.ensure_backup(&file),
            Err(BackupError::OutsideGrants)
        ));
    }

    #[test]
    fn gc_deletes_expired_units_and_never_session_data() {
        let data = TempDir::new().unwrap();
        let sessions = data.path().join("sessions");
        // A fresh, real backup: its ULID unit name says it was taken now.
        let (grant, file) = grant_with_file("reports/q3.md", "original");
        let store = BackupStore::new(sessions.join("S1"), vec![grant.path().to_path_buf()]);
        let fresh_id = store.ensure_backup(&file).unwrap().unwrap().id;
        // An expired unit beside it — its own directory, its own age.
        let old_unit = sessions.join("S1/backups").join(expired_unit()).join("ns");
        std::fs::create_dir_all(&old_unit).unwrap();
        std::fs::write(old_unit.join("stale.md"), "long forgotten").unwrap();
        // Session-owned files the GC must never touch.
        std::fs::write(sessions.join("S1/meta.json"), "{}").unwrap();
        std::fs::write(sessions.join("S1/session.jsonl"), "").unwrap();

        assert_eq!(gc(&sessions, RETENTION), 1, "only the expired unit goes");
        assert!(
            sessions.join("S1/backups").join(&fresh_id).exists(),
            "a fresh unit is untouched by a neighbour's expiry"
        );
        assert!(!old_unit.exists());
        assert!(sessions.join("S1/meta.json").exists());
        assert!(sessions.join("S1/session.jsonl").exists());
    }

    /// Reviewer reproduction (2026-08-09, third xhigh round): the GC never
    /// wrote the index at all in this design — a live session's records
    /// cannot be clobbered because there is nothing to clobber them with.
    #[test]
    fn gc_never_touches_the_index() {
        let data = TempDir::new().unwrap();
        let sessions = data.path().join("sessions");
        let (grant, file) = grant_with_file("notes.md", "original");
        let store = BackupStore::new(sessions.join("S1"), vec![grant.path().to_path_buf()]);
        store.ensure_backup(&file).unwrap().unwrap();
        let old_unit = sessions.join("S1/backups").join(expired_unit());
        std::fs::create_dir_all(&old_unit).unwrap();
        std::fs::write(old_unit.join("stale.md"), "x").unwrap();

        let before = std::fs::read(sessions.join("S1/backup-index.json")).unwrap();
        assert_eq!(gc(&sessions, RETENTION), 1);
        let after = std::fs::read(sessions.join("S1/backup-index.json")).unwrap();
        assert_eq!(before, after, "the GC must not rewrite the index");
    }

    /// Reviewer reproduction (2026-08-09, third xhigh round): a baseline
    /// whose unit expires is forfeit — the next mutation of that file must
    /// surface the loss, not silently re-clone the mutated content as if it
    /// were the original.
    #[test]
    fn gc_expiry_forfeits_a_baseline_without_recreating_it() {
        let data = TempDir::new().unwrap();
        let (grant, file) = grant_with_file("report.md", "original");
        let s = session_store(&data, "S1", vec![grant.path().to_path_buf()]);
        let taken = s.ensure_backup(&file).unwrap().unwrap();
        std::fs::write(&file, "mutated by the agent").unwrap();

        // Age the unit past the horizon: rename its dir to an expired ULID
        // and rewrite the index to match, exactly as if 30 days had passed.
        let unit = std::path::Path::new(&taken.id)
            .components()
            .next()
            .unwrap()
            .as_os_str()
            .to_string_lossy()
            .into_owned();
        let backups = data.path().join("S1/backups");
        std::fs::rename(backups.join(&unit), backups.join(expired_unit())).unwrap();
        let index_path = data.path().join("S1/backup-index.json");
        let patched = std::fs::read_to_string(&index_path)
            .unwrap()
            .replace(&unit, &expired_unit());
        std::fs::write(&index_path, patched).unwrap();

        assert_eq!(gc(data.path(), RETENTION), 1);
        let err = s.ensure_backup(&file).unwrap_err();
        assert!(err.to_string().contains("cleared or expired"), "{err}");
    }

    /// Reviewer reproduction (2026-08-09, third xhigh round): legacy
    /// entries (pre-ULID layouts) must eventually be reclaimed — aged by
    /// their own mtime, never deleted on sight, never kept forever.
    #[test]
    fn legacy_units_age_by_mtime_and_are_reclaimed() {
        let data = TempDir::new().unwrap();
        let sessions = data.path().join("sessions");
        let legacy = sessions.join("S1/backups/notes");
        std::fs::create_dir_all(&legacy).unwrap();
        std::fs::write(legacy.join("old.md"), "from an older build").unwrap();

        // Fresh mtime: survives the horizon.
        assert_eq!(gc(&sessions, RETENTION), 0);
        assert!(legacy.join("old.md").exists(), "never deleted on sight");

        // Backdate the directory itself past the horizon.
        std::fs::File::open(&legacy)
            .unwrap()
            .set_modified(SystemTime::now() - RETENTION - Duration::from_secs(60))
            .unwrap();
        assert_eq!(gc(&sessions, RETENTION), 1);
        assert!(!legacy.exists());
    }

    /// Reviewer reproduction (2026-08-09, third xhigh round): scratch was
    /// counted by the size line but no retention ever applied to it. The GC
    /// now reclaims expired scratch files while the tmp dir itself — a live
    /// session's HOME and TMPDIR — always survives.
    #[test]
    fn expired_scratch_files_are_reclaimed_but_the_dir_survives() {
        let data = TempDir::new().unwrap();
        let sessions = data.path().join("sessions");
        let scratch = sessions.join("S1/tmp");
        std::fs::create_dir_all(scratch.join("sub")).unwrap();
        std::fs::write(scratch.join("sub/old.log"), "stale").unwrap();
        std::fs::write(scratch.join("recent.log"), "fresh").unwrap();
        let old = SystemTime::now() - RETENTION - Duration::from_secs(60);
        std::fs::File::options()
            .write(true)
            .open(scratch.join("sub/old.log"))
            .unwrap()
            .set_modified(old)
            .unwrap();

        assert_eq!(gc(&sessions, RETENTION), 1);
        assert!(!scratch.join("sub").exists(), "emptied scratch dirs prune");
        assert!(scratch.join("recent.log").exists());
        assert!(scratch.exists(), "the scratch root must survive");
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
        // Reviewer reproduction (2026-08-09, second xhigh round): a shell
        // command's scratch dir was never counted and never cleared, so it
        // grew unseen and unreclaimable.
        let scratch = sessions.join("S1/tmp");
        std::fs::create_dir_all(&scratch).unwrap();
        std::fs::write(scratch.join("build.log"), "0123456789").unwrap();

        assert_eq!(total_bytes(&sessions), 18, "scratch counts toward the size");
        clear(&sessions);
        assert_eq!(total_bytes(&sessions), 0);
        assert!(
            !scratch.join("build.log").exists(),
            "Clear now reclaims command scratch too"
        );
        // The dir itself is recreated: a live session already exported it
        // as HOME and TMPDIR, and commands must not start failing mid-run.
        assert!(scratch.exists(), "the scratch root survives Clear now");
        assert!(sessions.join("S1").exists(), "sessions survive Clear now");
    }
}
