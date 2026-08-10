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
    /// Backup id (single-file rel path) or tree-clone label -> when it was
    /// taken (ms epoch). The GC ages backups by this, never by file mtime:
    /// a clone inherits the source's timestamps, and read-only files (git
    /// objects at 0444) cannot be restamped at all, so an mtime-based GC
    /// would delete a fresh backup of an old file the day it was born.
    #[serde(default)]
    created: HashMap<String, u64>,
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
    /// knows. Returns `None` when there is nothing to protect: the file
    /// does not pre-exist, the session itself created it, or the user has
    /// discarded the captured baseline (cleared backups) — re-cloning then
    /// would present mutated content as the session-found original.
    pub fn ensure_backup(&self, file: &Path) -> Result<Option<BackupOutcome>, BackupError> {
        let mut index = self.load_index()?;
        let key = file.to_string_lossy().into_owned();

        match index.files.get(&key) {
            Some(FileRecord::CreatedBySession) => return Ok(None),
            Some(FileRecord::BackedUp { id }) => {
                let outcome = self.dir.join(id).exists().then(|| BackupOutcome {
                    id: id.clone(),
                    fresh: false,
                });
                return Ok(outcome);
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
        let rel = Path::new(&prefix).join(file.strip_prefix(&root).expect("starts_with checked"));
        let dest = self.dir.join(&rel);
        let fail = |message: String| BackupError::Failed {
            file: file.display().to_string(),
            message,
        };

        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent).map_err(|e| fail(e.to_string()))?;
        }
        clone_or_copy(file, &dest).map_err(fail)?;

        let id = rel.to_string_lossy().into_owned();
        index
            .files
            .insert(key, FileRecord::BackedUp { id: id.clone() });
        // Age from now, recorded in the index — not the clone's mtime, which
        // it inherited from a possibly-ancient source.
        index.created.insert(id.clone(), now_ms());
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
        index.created.insert(label.to_string(), now_ms());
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
            index.created.remove(id);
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
/// `sessions_dir`. Age comes from each session's index (`created`), never
/// from file mtime, and only backups the index knows are touched — a backup
/// from before the index existed is left alone rather than aged by an
/// inherited timestamp. Best-effort: an unreadable session is skipped.
/// Returns the number of backup files removed.
pub fn gc(sessions_dir: &Path, max_age: std::time::Duration) -> u64 {
    let cutoff = now_ms().saturating_sub(max_age.as_millis() as u64);
    let mut deleted = 0;
    for session in read_dirs(sessions_dir) {
        let index_path = session.join("backup-index.json");
        let backups = session.join("backups");
        let Ok(bytes) = std::fs::read(&index_path) else {
            continue;
        };
        let Ok(mut index) = serde_json::from_slice::<Index>(&bytes) else {
            continue;
        };

        // Backups written before the index existed have no recorded age.
        // Adopt them at first sight rather than ignoring them forever —
        // Settings promises a 30-day window, and "no entry" must not mean
        // "kept indefinitely". They age from adoption, never deleted on
        // sight, because their true age is unknowable.
        let mut adopted = false;
        for entry in std::fs::read_dir(&backups).into_iter().flatten().flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let known = index.created.contains_key(&name)
                || index
                    .created
                    .keys()
                    .any(|id| id.starts_with(&format!("{name}/")));
            if !known {
                index.created.insert(name, now_ms());
                adopted = true;
            }
        }

        let expired: Vec<String> = index
            .created
            .iter()
            .filter(|(_, ts)| **ts <= cutoff)
            .map(|(id, _)| id.clone())
            .collect();
        if expired.is_empty() {
            if adopted {
                let _ = write_json_atomic(&index_path, &index);
            }
            continue;
        }
        for id in &expired {
            let target = backups.join(id);
            if target.is_dir() {
                deleted += count_files(&target);
                let _ = std::fs::remove_dir_all(&target);
            } else if std::fs::remove_file(&target).is_ok() {
                deleted += 1;
            }
            index.created.remove(id);
            // The BackedUp record deliberately STAYS. Expiry forfeits a
            // baseline; it must not erase the fact that one was taken, or
            // the next mutation would clone the agent's current content and
            // record it as the session-found original.
            // Prune only the directories this removal emptied — never a
            // young clone's own empty dirs, which no deletion touched.
            let mut parent = target.parent();
            while let Some(p) = parent {
                if p == backups || std::fs::remove_dir(p).is_err() {
                    break;
                }
                parent = p.parent();
            }
        }
        // Re-read before writing: a live session may have recorded a new
        // backup while this pass ran, and a stale snapshot would erase it.
        // Only this pass's removals are applied to the current file.
        if let Ok(bytes) = std::fs::read(&index_path)
            && let Ok(mut current) = serde_json::from_slice::<Index>(&bytes)
        {
            for id in &expired {
                current.created.remove(id);
            }
            for (id, ts) in &index.created {
                current.created.entry(id.clone()).or_insert(*ts);
            }
            let _ = write_json_atomic(&index_path, &current);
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
                let _ = std::fs::remove_dir_all(dir);
            }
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
        let entry = match entry {
            Ok(e) => e,
            // A file that disappeared between listing and copying has
            // nothing left to protect — skip it. Every other error (notably
            // permission denied) still fails: a backup missing files the
            // user cannot see is worse than an honest refusal.
            Err(e) if e.io_error().map(|io| io.kind()) == Some(std::io::ErrorKind::NotFound) => {
                continue;
            }
            Err(e) => return Err(e.to_string()),
        };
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
            clone_or_copy(entry.path(), &dest)?;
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
impl BackupStore {
    /// Force a backup's recorded age, so a test can drive the GC without
    /// waiting 30 days.
    fn backdate_for_test(&self, id: &str, ms: u64) {
        let mut index = self.load_index().unwrap();
        index.created.insert(id.to_string(), ms);
        self.save_index(&index).unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, SystemTime};
    use tempfile::TempDir;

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

        assert_eq!(
            s.ensure_backup(&file).unwrap(),
            None,
            "the baseline is gone; nothing may pose as the original"
        );
        assert!(!data.path().join("S1/backups").join("report.md").exists());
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
    fn gc_deletes_expired_backups_and_never_session_data() {
        let data = TempDir::new().unwrap();
        let sessions = data.path().join("sessions");
        // A real backup carries an index entry — the GC ages by that.
        let (grant, file) = grant_with_file("reports/q3.md", "original");
        let store = BackupStore::new(sessions.join("S1"), vec![grant.path().to_path_buf()]);
        let id = store.ensure_backup(&file).unwrap().unwrap().id;
        // Session-owned files the GC must never touch.
        std::fs::write(sessions.join("S1/meta.json"), "{}").unwrap();
        std::fs::write(sessions.join("S1/session.jsonl"), "").unwrap();

        // Fresh: a 30-day horizon keeps it. A backup with no index entry
        // (from before the index existed) is likewise left alone.
        std::fs::create_dir_all(sessions.join("S2/backups")).unwrap();
        std::fs::write(sessions.join("S2/backups/legacy.md"), "x").unwrap();
        std::fs::write(sessions.join("S2/backup-index.json"), "{}").unwrap();
        assert_eq!(gc(&sessions, RETENTION), 0);
        assert!(sessions.join("S1/backups").join(&id).exists());
        assert!(sessions.join("S2/backups/legacy.md").exists());

        // Backdate the index entry past the horizon: now it is reaped, its
        // emptied dirs pruned, and the session's own files survive.
        store.backdate_for_test(&id, 0);
        assert_eq!(gc(&sessions, RETENTION), 1);
        assert!(!sessions.join("S1/backups").join(&id).exists());
        // The id is "<grant-namespace>/reports/q3.md"; deleting it empties
        // the directories above it, which must be pruned. (An earlier
        // version of this assertion named "S1/backups/reports" — a path the
        // test never created — so it passed without checking anything.)
        let namespace = std::path::Path::new(&id)
            .parent()
            .and_then(|p| p.parent())
            .expect("the id is namespaced by grant");
        assert!(
            !sessions.join("S1/backups").join(namespace).exists(),
            "directories the deletion emptied must be pruned"
        );
        assert!(sessions.join("S1/meta.json").exists());
        assert!(sessions.join("S1/session.jsonl").exists());
    }

    /// Reviewer reproduction (2026-08-09, second xhigh round): the GC
    /// stripped the index's BackedUp record along with the file, so the
    /// next mutation found no record and cloned the AGENT-MODIFIED content
    /// as the session-found original. Expiry forfeits a baseline; it must
    /// never manufacture a false one.
    #[test]
    fn gc_expiry_forfeits_a_baseline_without_recreating_it() {
        let data = TempDir::new().unwrap();
        let sessions = data.path().join("sessions");
        let (grant, file) = grant_with_file("notes.md", "the user's original");
        let store = BackupStore::new(sessions.join("S1"), vec![grant.path().to_path_buf()]);

        let id = store
            .ensure_backup(&file)
            .unwrap()
            .expect("baseline taken")
            .id;
        std::fs::write(&file, "agent's edit").unwrap();

        // 30 days pass; the launch GC reaps the expired backup file.
        store.backdate_for_test(&id, 0);
        assert_eq!(gc(&sessions, RETENTION), 1);

        // The next mutation must NOT re-clone: the baseline is forfeit, and
        // the agent's content may never be recorded as the original.
        assert_eq!(
            store.ensure_backup(&file).unwrap(),
            None,
            "an expired baseline must not be replaced by mutated content"
        );
        assert!(
            !sessions.join("S1/backups").join(&id).exists(),
            "nothing may pose as the original after expiry"
        );
    }

    /// Reviewer reproduction (2026-08-09, second xhigh round): the
    /// index-only GC ignored backups written by earlier versions, so they
    /// were retained forever while Settings promised a 30-day window.
    #[test]
    fn backups_with_no_index_entry_are_still_reclaimed() {
        let data = TempDir::new().unwrap();
        let sessions = data.path().join("sessions");
        let legacy = sessions.join("S1/backups/reports");
        std::fs::create_dir_all(&legacy).unwrap();
        std::fs::write(legacy.join("q3.md"), "from an older build").unwrap();
        std::fs::write(sessions.join("S1/backup-index.json"), "{}").unwrap();

        // First pass adopts it (age unknown, so it starts aging from now).
        assert_eq!(gc(&sessions, RETENTION), 0);
        assert!(legacy.join("q3.md").exists(), "not deleted on sight");

        // Once its adopted age passes the horizon it is reclaimed like any
        // other backup — never retained forever.
        assert_eq!(gc(&sessions, Duration::ZERO), 1);
        assert!(!legacy.join("q3.md").exists());
    }

    /// Reviewer reproduction (2026-08-09, second xhigh round): the non-APFS
    /// fallback propagated every walk error, so one entry that vanished
    /// mid-walk aborted the whole pre-shell clone and downgraded the card to
    /// "proceed without backup". Exercised directly: on APFS `clone_tree`
    /// takes the clonefile path and never reaches this code.
    #[test]
    fn the_fallback_copy_preserves_symlinks_and_empty_dirs() {
        let src = TempDir::new().unwrap();
        let dst = TempDir::new().unwrap();
        let root = src.path().canonicalize().unwrap();
        std::fs::write(root.join("keep.md"), "content").unwrap();
        std::fs::create_dir(root.join("empty-dir")).unwrap();
        std::os::unix::fs::symlink("keep.md", root.join("alias")).unwrap();
        // A dangling link: its target is already gone.
        std::os::unix::fs::symlink(root.join("gone.md"), root.join("dangling")).unwrap();

        let mut budget = u64::MAX;
        let out = dst.path().join("copy");
        copy_dir_recursive(&root, &out, &mut budget).expect("must not abort");

        assert_eq!(
            std::fs::read_to_string(out.join("keep.md")).unwrap(),
            "content"
        );
        assert!(out.join("empty-dir").is_dir(), "empty dirs are reproduced");
        assert!(
            std::fs::symlink_metadata(out.join("alias"))
                .unwrap()
                .is_symlink(),
            "symlinks stay symlinks"
        );
        assert!(
            std::fs::symlink_metadata(out.join("dangling"))
                .unwrap()
                .is_symlink()
        );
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
        assert!(!scratch.exists(), "Clear now reclaims command scratch too");
        assert!(sessions.join("S1").exists(), "sessions survive Clear now");
    }
}
