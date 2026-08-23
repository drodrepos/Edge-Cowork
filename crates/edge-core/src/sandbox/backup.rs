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
///
/// Note what is NOT here: any record that makes a path SKIP its backup.
/// There used to be one — "the session created this file, so there is no
/// original to protect" — and it was an off-switch: once written, the
/// safety net was off for that path for the rest of the session. It could
/// be left behind by a refused creation, a failed write, a crash, a
/// delete-then-recreate, or a folder that moved, and then the user's own
/// file at that path was overwritten with nothing to restore and an
/// ordinary-looking card. Six review rounds of guards did not converge,
/// because the danger was the shape of the thing: derived state that must
/// stay true about the filesystem forever, whose failure mode is silent
/// data loss (fifteenth round, the user's 2026-08-13 decision).
///
/// Now the only question a record answers is "does a copy already exist
/// for this path in this task", and provenance rides ON the copy instead
/// of deciding whether to take one.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum FileRecord {
    /// Baseline captured at `id`. If the user has since cleared backups,
    /// the baseline is forfeit — never re-cloned from mutated content.
    BackedUp { id: String },
    /// The file pre-existed but its original is unrecoverable, and the
    /// user has acknowledged that on a "nothing restorable" card. Later
    /// mutations keep surfacing the override card and re-arm only behind
    /// it — without this record, the next mutation would silently clone
    /// mid-session content as a fresh "original" (sixth round).
    Forfeit,
    /// A record kind this build does not know: written by a build that had
    /// kinds this one has dropped (or has yet to learn). Treated as "no
    /// useful record", which is the safe direction — the path gets a fresh
    /// copy before it is changed.
    ///
    /// This variant exists because serde is STRICT about unknown variants
    /// where it is lenient about unknown fields: without it, one record
    /// from an earlier build makes the WHOLE index unparseable, and since
    /// the index fails closed, every intact baseline beside it is orphaned
    /// and every later card degrades to "proceed without backup"
    /// (sixteenth round — the same shape of bug the fifteenth round fixed
    /// for the session log and missed here).
    ///
    /// It keeps the original JSON and writes it back unchanged. Flattening
    /// it to a literal "unknown" kind on the next save destroyed the other
    /// build's record and made the file unreadable to THAT build — the
    /// same bug in the opposite direction (seventeenth round).
    ///
    /// Reached only for a record whose `kind` this build does not know —
    /// see the hand-written `Deserialize` below for why serde's own
    /// untagged fallback is the wrong tool on the READ side. On the write
    /// side it is exactly right: untagged means the value goes back out as
    /// it came in, with no `kind` of ours inserted into it.
    #[serde(untagged)]
    Unknown(serde_json::Value),
}

/// The kinds this build understands. Deserialized STRICTLY: a record that
/// names one of these and then fails to parse is a corrupt record, and the
/// index fails closed on it.
#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum KnownRecord {
    BackedUp { id: String },
    Forfeit,
}

impl KnownRecord {
    /// Every `kind` string this build claims. The round-trip test walks the
    /// real variants against this list, so adding a variant and forgetting
    /// this one fails a test rather than silently routing it to `Unknown`.
    const KINDS: &'static [&'static str] = &["backed_up", "forfeit"];
}

/// Hand-written because `#[serde(untagged)]` on `Unknown` would swallow
/// the WRONG failures: serde_derive discards the tagged attempt's error
/// and falls through to the untagged variant, so a corrupt `backed_up`
/// record — one with a numeric `id`, say — stops being an error and
/// becomes "no useful record". The index then takes a fresh copy of
/// content this task has already changed and files it as the version from
/// before (eighteenth round). Only an unrecognized `kind` is tolerated
/// here; a known kind that will not parse is an error, and the "proceed
/// without backup" card is how the user gets past it.
impl<'de> Deserialize<'de> for FileRecord {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let raw = serde_json::Value::deserialize(d)?;
        let known = raw
            .get("kind")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|k| KnownRecord::KINDS.contains(&k));
        if !known {
            return Ok(FileRecord::Unknown(raw));
        }
        match KnownRecord::deserialize(raw).map_err(serde::de::Error::custom)? {
            KnownRecord::BackedUp { id } => Ok(FileRecord::BackedUp { id }),
            KnownRecord::Forfeit => Ok(FileRecord::Forfeit),
        }
    }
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

/// What a file's record was when the snapshot was taken — or that the
/// index could not be read to find out.
enum PriorRecord {
    /// The index was readable; `None` means the key genuinely held no
    /// record.
    Known(Option<FileRecord>),
    /// The index could not be read, so the prior record is UNKNOWN. This
    /// is NOT "there was no record": collapsing the two let a restore
    /// delete a live Forfeit, which is the erasure the snapshot exists to
    /// prevent (thirteenth round). Carries the read error for the log.
    Unknown(String),
}

/// An opaque snapshot of one file's index record, taken BEFORE a re-take
/// so a failed resolution can put the record back via
/// [`BackupStore::restore_record`]. [`BackupStore::discard`] alone erases
/// the record along with the clone, silently downgrading a Forfeit (or
/// stale baseline) to "no record" — and the next mutation would then
/// rebaseline agent content as the user's original (twelfth round).
pub struct RecordSnapshot {
    key: String,
    prior: PriorRecord,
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

    /// Whether the backup file or tree recorded under `id` still exists.
    /// An approval can sit parked while Clear now or the 30-day GC sweeps
    /// its baseline; executing then would carry less protection than the
    /// card promised, so the approval path re-verifies before running.
    pub fn contains(&self, id: &str) -> bool {
        self.dir.join(id).exists()
    }

    /// Back up `file` ahead of a mutation. Returns `None` when the path
    /// holds no file, so there is nothing to protect and — deliberately —
    /// nothing is written down about it: a verdict recorded here is what a
    /// refused or failed creation used to leave behind to disarm the path
    /// later (fifteenth round).
    ///
    /// Errors when a copy was taken for this path but is gone (cleared or
    /// expired), or when an earlier change here ran without one: the
    /// mutation must then go through the "proceed without backup" card,
    /// because running silently unprotected and re-copying already-changed
    /// content as if it were the pre-change version are both wrong.
    pub fn ensure_backup(&self, file: &Path) -> Result<Option<BackupOutcome>, BackupError> {
        self.backup_inner(file, false)
    }

    /// Like [`Self::ensure_backup`], but a recorded baseline whose file is
    /// gone is *healed*: replaced with a fresh clone of the file's current
    /// content. Only the approval of a "proceed without backup" card
    /// reaches this — the user has acknowledged the pre-agent original is
    /// unrecoverable, and protection re-arms from the version they can
    /// still see, so the forfeit costs one card per file, not a card per
    /// write for the rest of the session.
    pub fn rearm_backup(&self, file: &Path) -> Result<Option<BackupOutcome>, BackupError> {
        self.backup_inner(file, true)
    }

    /// Record that a pre-existing file ran a mutation with no backup at
    /// all — the user approved the bare "nothing restorable" card. A path
    /// with no record would otherwise get a clean fresh baseline of
    /// agent-written content on its NEXT mutation (sixth round); the
    /// Forfeit record keeps routing it through the override card instead.
    /// A path that already has a record keeps its own truth.
    pub fn forfeit_baseline(&self, file: &Path) -> Result<(), BackupError> {
        let mut index = self.load_index()?;
        let key = file.to_string_lossy().into_owned();
        if index.files.contains_key(&key) {
            return Ok(());
        }
        index.files.insert(key, FileRecord::Forfeit);
        self.save_index(&index)
    }

    /// The file's current record, for [`BackupStore::restore_record`].
    /// Taken before a re-take that might need undoing; opaque, so callers
    /// carry it without interpreting it.
    pub fn snapshot_record(&self, file: &Path) -> RecordSnapshot {
        let key = file.to_string_lossy().into_owned();
        // An unreadable index means the prior record is unknown, NOT that
        // there was none: restoring "none" over a live Forfeit is the
        // silent rebaseline this whole mechanism exists to stop.
        let prior = match self.load_index() {
            Ok(index) => PriorRecord::Known(index.files.get(&key).cloned()),
            Err(e) => PriorRecord::Unknown(e.to_string()),
        };
        RecordSnapshot { key, prior }
    }

    /// Put a file's record back as it was at [`BackupStore::snapshot_record`]
    /// time — the record half of undoing a re-take (the clone half is
    /// [`BackupStore::discard`], which also erases whatever record the
    /// re-take wrote; without this restore, a Forfeit or stale baseline
    /// silently became "no record" and the next mutation rebaselined
    /// agent content as the user's original (twelfth round).
    ///
    /// Returns the failure rather than swallowing it: this runs only
    /// because a write already failed, so the disk is suspect, and a
    /// restore that silently does nothing leaves exactly the erased
    /// record it was called to prevent — undiagnosable afterwards
    /// (thirteenth round). The caller cannot repair it, but it can say so.
    pub fn restore_record(&self, snapshot: RecordSnapshot) -> Result<(), BackupError> {
        let prior = match snapshot.prior {
            PriorRecord::Known(prior) => prior,
            PriorRecord::Unknown(e) => {
                return Err(BackupError::Failed {
                    file: snapshot.key,
                    message: format!(
                        "the backup index could not be read when this record was snapshotted \
                         ({e}), so there is nothing safe to put back"
                    ),
                });
            }
        };
        let mut index = self.load_index()?;
        match prior {
            Some(record) => {
                index.files.insert(snapshot.key, record);
            }
            None => {
                index.files.remove(&snapshot.key);
            }
        }
        self.save_index(&index)
    }

    fn backup_inner(&self, file: &Path, heal: bool) -> Result<Option<BackupOutcome>, BackupError> {
        let mut index = self.load_index()?;
        let key = file.to_string_lossy().into_owned();

        // Nothing there is nothing to protect, whatever the index
        // remembers. Asked after the record, a path whose copy had been
        // swept met the "no restorable original" card for a CREATION into
        // an empty path, where nothing whatsoever could be lost
        // (sixteenth round). Healing is different: it re-arms FROM current
        // content, and there is none.
        if !file.exists() {
            if heal {
                return Err(BackupError::Failed {
                    file: file.display().to_string(),
                    message: "its earlier backup was cleared or expired and the file itself is gone, so there is no current version to re-arm from".into(),
                });
            }
            return Ok(None);
        }

        match index.files.get(&key) {
            Some(FileRecord::BackedUp { id }) => {
                if self.dir.join(id).exists() {
                    // One copy per file per task: later changes keep the
                    // file as the task FOUND it rather than re-copying
                    // content the agent has already touched.
                    //
                    // Deliberate (the user's 2026-08-13 decision): the
                    // copy is of the version before ANY edits, the
                    // agent's or the user's own, and that is the restore
                    // point they want. So a human's mid-task refinements
                    // are not separately copied, and if a file were
                    // deleted and a genuinely different one put at the
                    // same path, the copy kept is of the older one. Both
                    // are intended, not gaps.
                    return Ok(Some(BackupOutcome {
                        id: id.clone(),
                        fresh: false,
                    }));
                }
                if !heal {
                    // Says what it knows — a copy was taken and is gone —
                    // and does NOT claim whose content it held. Calling it
                    // "their original" is a lie for a file the task itself
                    // created, and the label that was supposed to tell the
                    // two apart proved wrong in several directions and had
                    // no reader (sixteenth round). Wording that needs no
                    // provenance cannot misstate it.
                    return Err(BackupError::Failed {
                        file: file.display().to_string(),
                        message: "the copy taken earlier in this task was cleared or expired, so this change would have nothing to go back to".into(),
                    });
                }
                // Healing: fall through to clone the current content
                // into a new unit, replacing the stale record.
            }
            Some(FileRecord::Forfeit) => {
                if !heal {
                    // "Approved to run", not "ran": the record is written
                    // before the bare mutation executes (a failed write may
                    // still have partially mutated the file, so the
                    // original is never presumed intact), and the message
                    // must not claim more than the record knows (seventh
                    // round).
                    return Err(BackupError::Failed {
                        file: file.display().to_string(),
                        message: "an earlier change here was approved to run without a backup, so this change would have nothing to go back to".into(),
                    });
                }
                // Healing re-arms from the current content, exactly as
                // for a swept baseline: the forfeit was acknowledged once.
            }
            // A record kind from another build, and no record at all,
            // are treated the same: take a copy before anything changes.
            Some(FileRecord::Unknown(_)) | None => {}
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

        let attempt = || -> Result<(), BackupError> {
            if let Some(parent) = dest.parent() {
                std::fs::create_dir_all(parent).map_err(|e| fail(e.to_string()))?;
            }
            let len = std::fs::metadata(file).map(|m| m.len()).unwrap_or(0);
            if len > FALLBACK_COPY_CAP {
                // Past the cap only an APFS clone (free at any size) is
                // acceptable; a cross-volume byte copy of this magnitude
                // would stall the card and fill the disk. Clone-or-fail,
                // never clone-or-copy.
                clone_only(file, &dest).map_err(fail)
            } else {
                clone_or_copy(file, &dest).map_err(fail)
            }
        };
        if let Err(e) = attempt() {
            // Every attempt mints a new unit, so a stranded skeleton (or a
            // partial copy) would accumulate invisibly on each retry.
            let _ = std::fs::remove_dir_all(self.dir.join(&unit));
            return Err(e);
        }

        let id = rel.to_string_lossy().into_owned();
        index
            .files
            .insert(key, FileRecord::BackedUp { id: id.clone() });
        if let Err(e) = self.save_index(&index) {
            // The clone exists but nothing will ever name it: the card
            // this error produces carries no backup_id, so no denial can
            // discard it and it would sit out the 30-day retention — a
            // copy of a file the user may be about to refuse (fourteenth
            // round). Same rule as the failed-attempt cleanup above.
            let _ = std::fs::remove_dir_all(self.dir.join(&unit));
            return Err(e);
        }
        Ok(Some(BackupOutcome { id, fresh: true }))
    }

    /// Clone every granted folder subtree under `backups/<label>/…` before a
    /// shell command runs — shell children bypass PathGuard, and this is what
    /// makes their damage restorable. On APFS `clonefile(2)` makes the tree
    /// near-free and instant; elsewhere it degrades to a fidelity-preserving
    /// recursive copy, bounded by `FALLBACK_COPY_CAP` so a huge folder on a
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
        // Best-effort, but never silent: if the record cannot be updated
        // the clone is gone while the index still points at it, and the
        // path's next mutation meets the "cleared or expired" card with
        // nothing saying why (fourteenth round — the sibling cleanup two
        // lines up in the caller already logged this same fault).
        match self.load_index() {
            Ok(mut index) => {
                index
                    .files
                    .retain(|_, r| !matches!(r, FileRecord::BackedUp { id: rid, .. } if rid == id));
                if let Err(e) = self.save_index(&index) {
                    tracing::warn!(
                        backup = id,
                        error = %e,
                        "discarded a clone but could not update the backup index"
                    );
                }
            }
            Err(e) => tracing::warn!(
                backup = id,
                error = %e,
                "discarded a clone but could not read the backup index to forget it"
            ),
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

/// The most a single pre-shell tree clone — or a whole branch carry — may
/// copy when `clonefile(2)` is unavailable (a non-APFS or cross-volume
/// grant). On APFS the clone is O(1) regardless of size, so this only
/// bounds the fallback path.
pub(crate) const FALLBACK_COPY_CAP: u64 = 2 * 1024 * 1024 * 1024;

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
            let expired = match plausible_unit_ts(&name) {
                Some(ts) => ts <= cutoff_ms,
                // Legacy layouts age by their newest entry: nested writes
                // never bump the ancestors' own mtimes, so the top dir's
                // timestamp says nothing about what is inside.
                None => newest_activity(&entry.path())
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
        let dir_expired = scan_scratch_dirs(&scratch, cutoff_time);
        deleted += sweep_scratch(&scratch, cutoff_time, &dir_expired);
    }
    deleted
}

/// A directory's pre-scan verdict: its identity when judged, and whether
/// it had already expired. The identity binds the verdict to THAT
/// directory — a recreation at the same path must never inherit it.
type DirVerdicts = std::collections::HashMap<PathBuf, ((u64, u64), bool)>;

/// `(dev, ino)`: the directory itself, not its path.
fn dir_identity(md: &std::fs::Metadata) -> (u64, u64) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        (md.dev(), md.ino())
    }
    #[cfg(not(unix))]
    {
        (0, 0)
    }
}

/// Judge directory expiry BEFORE deleting anything: removing an expired
/// file bumps its parent's mtime, which must not save the emptied dir from
/// pruning — while a dir a live command created moments ago (still empty,
/// about to be written into) must survive.
fn scan_scratch_dirs(scratch: &Path, cutoff_time: std::time::SystemTime) -> DirVerdicts {
    let mut dir_expired = DirVerdicts::new();
    for entry in walkdir::WalkDir::new(scratch).into_iter().flatten() {
        if entry.file_type().is_dir()
            && let Ok(md) = entry.metadata()
        {
            let old = last_activity(&md)
                .map(|t| t <= cutoff_time)
                .unwrap_or(false);
            dir_expired.insert(entry.path().to_path_buf(), (dir_identity(&md), old));
        }
    }
    dir_expired
}

/// Reclaim expired scratch entries and prune the directories that emptied.
fn sweep_scratch(
    scratch: &Path,
    cutoff_time: std::time::SystemTime,
    dir_expired: &DirVerdicts,
) -> u64 {
    let mut deleted = 0;
    for entry in walkdir::WalkDir::new(scratch)
        .contents_first(true)
        .into_iter()
        .flatten()
    {
        let path = entry.path();
        let ft = entry.file_type();
        if !ft.is_dir() {
            // Anything that is not a directory expires: files, symlinks,
            // and (fifth round) FIFOs and sockets, which `is_file()` let
            // pin their whole directory skeleton as non-empty forever.
            // The git seeding pair at the scratch root is the exception —
            // configuration, not scratch: sweeping it erased exactly the
            // agent-written config the include design preserves.
            let seeded = path.parent() == Some(scratch)
                && matches!(
                    path.file_name().and_then(|n| n.to_str()),
                    Some(".gitconfig" | "identity.gitconfig")
                );
            let old = !seeded
                && entry
                    .metadata()
                    .ok()
                    .and_then(|m| last_activity(&m))
                    .map(|t| t <= cutoff_time)
                    .unwrap_or(false);
            if old && std::fs::remove_file(path).is_ok() {
                deleted += 1;
            }
        } else if path != scratch {
            // Only expired dirs, and only when empty (remove_dir never
            // takes contents); anything created after the pre-scan is
            // absent from the map and treated as fresh — and the verdict
            // is bound to the directory's (dev, ino), not its path, so a
            // staging dir a live command just recreated at an expired
            // path does not inherit its predecessor's death sentence
            // (fifth round). The scratch root itself always stays: it is
            // a live session's HOME and TMPDIR.
            let expired = dir_expired.get(path).is_some_and(|&(identity, old)| {
                old && std::fs::metadata(path)
                    .map(|md| dir_identity(&md) == identity)
                    .unwrap_or(false)
            });
            if expired {
                let _ = std::fs::remove_dir(path);
            }
        }
    }
    deleted
}

/// A unit name is trusted as a ULID age record only when its embedded
/// timestamp is one this app could plausibly have written — after backup
/// stores existed at all, and no further than a day ahead of now. A legacy
/// 26-char folder name can parse as a ULID by accident (hex is a subset of
/// the Crockford alphabet) with a timestamp that would make it deletable
/// on sight or immortal; implausible names age as legacy dirs instead.
fn plausible_unit_ts(name: &str) -> Option<u64> {
    // 2026-01-01T00:00:00Z, months before the first store could exist.
    const STORE_EPOCH_MS: u64 = 1_767_225_600_000;
    let ts = ulid::Ulid::from_string(name).ok()?.timestamp_ms();
    (STORE_EPOCH_MS..=now_ms().saturating_add(86_400_000))
        .contains(&ts)
        .then_some(ts)
}

/// When an entry last saw activity: the newer of mtime and (on Unix)
/// ctime. mtime alone lies in both directions — `tar -x` and `cp -p`
/// write brand-new files carrying ancient mtimes — but every arrival
/// bumps ctime, and nothing can backdate it.
///
/// Accepted trade (user decision, 2026-08-10): a wholesale copy of the
/// data root — Migration Assistant, a Time Machine restore, `cp -R` —
/// resets every ctime, so already-expired scratch and legacy units linger
/// one extra retention period after a migration. That errs in the only
/// safe direction (retained too long, never deleted too early), touches
/// only legacy units and scratch (ULID-named units age by their embedded
/// timestamp, which migration cannot touch), and every mechanism that
/// would bound it makes this deliberately stateless GC stateful.
fn last_activity(md: &std::fs::Metadata) -> Option<std::time::SystemTime> {
    let modified = md.modified().ok();
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let ctime = std::time::SystemTime::UNIX_EPOCH
            + std::time::Duration::new(md.ctime().max(0) as u64, md.ctime_nsec().max(0) as u32);
        Some(modified.map_or(ctime, |m| m.max(ctime)))
    }
    #[cfg(not(unix))]
    {
        modified
    }
}

/// The newest activity anywhere under a legacy unit — the unit is only as
/// old as its youngest entry.
fn newest_activity(root: &Path) -> Option<std::time::SystemTime> {
    walkdir::WalkDir::new(root)
        .into_iter()
        .flatten()
        .filter_map(|e| e.metadata().ok())
        .filter_map(|m| last_activity(&m))
        .max()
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
/// `pub(crate)` for the branch carry (`SessionStore::branch`), which clones
/// referenced backup units into the child through this same path.
pub(crate) fn clone_dir(from: &Path, to: &Path, budget: &mut u64) -> Result<(), String> {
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

    /// A unit name whose ULID timestamp is just past the retention horizon
    /// — a plausible unit this app could have written, 31 days ago.
    fn expired_unit() -> String {
        let ts = now_ms() - RETENTION.as_millis() as u64 - 86_400_000;
        ulid::Ulid::from_parts(ts, 42).to_string()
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

    /// Reviewer reproduction (2026-08-13, fourteenth round): the freshly
    /// minted unit was removed when the CLONE failed, but not when the
    /// index write failed after it. The call then returns an error, the
    /// card it produces carries no backup id, and no denial can ever
    /// discard the copy — a full copy of a file the user may be about to
    /// refuse, sitting out the retention window.
    #[test]
    fn a_clone_whose_index_write_fails_leaves_nothing_behind() {
        let data = TempDir::new().unwrap();
        let (grant, file) = grant_with_file("private.md", "the user's file");
        let s = session_store(&data, "S1", vec![grant.path().to_path_buf()]);
        let session_dir = data.path().join("S1");
        std::fs::create_dir_all(session_dir.join("backups")).unwrap();

        // The index is readable, the backups folder is writable, but the
        // session folder cannot take the atomic write's temp file.
        let set_mode = |mode: u32| {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mut p = std::fs::metadata(&session_dir).unwrap().permissions();
                p.set_mode(mode);
                std::fs::set_permissions(&session_dir, p).unwrap();
            }
        };
        set_mode(0o555);
        let failed = s.ensure_backup(&file).is_err();
        set_mode(0o755);

        assert!(failed, "the index write really did fail (not as root)");
        let leftovers: Vec<_> = walkdir::WalkDir::new(session_dir.join("backups"))
            .into_iter()
            .flatten()
            .filter(|e| e.file_type().is_file())
            .map(|e| e.path().to_path_buf())
            .collect();
        assert!(
            leftovers.is_empty(),
            "a clone nothing can ever name must not survive its own failure: {leftovers:?}"
        );
    }

    /// Thirteenth round: snapshot/restore were the only public methods with
    /// no unit test, covered solely through one end-to-end shape. The
    /// contract is "the index ends byte-identical to what it was before the
    /// re-take" — including the arm where the prior state was NO record.
    #[test]
    fn a_snapshot_puts_back_exactly_the_record_a_retake_replaced() {
        let data = TempDir::new().unwrap();
        let (grant, file) = grant_with_file("locked.md", "original");
        let s = session_store(&data, "S1", vec![grant.path().to_path_buf()]);
        let index_path = data.path().join("S1/backup-index.json");

        // A forfeited path: later mutations must keep meeting the override
        // card rather than rebaselining agent content.
        s.forfeit_baseline(&file).unwrap();
        // Only the file records are this mechanism's business: a re-take
        // also registers the grant root's namespace, which it keeps.
        let files = |path: &Path| -> String {
            let v: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
            v["files"].to_string()
        };
        let before = files(&index_path);

        // The re-take replaces the Forfeit with a fresh baseline...
        let snapshot = s.snapshot_record(&file);
        std::fs::write(&file, "agent content").unwrap();
        let taken = s.rearm_backup(&file).unwrap().expect("re-armed");
        assert!(s.ensure_backup(&file).is_ok(), "the baseline is live");

        // ...and undoing it must leave the index as it was found.
        s.discard(&taken.id);
        s.restore_record(snapshot).unwrap();
        assert_eq!(
            files(&index_path),
            before,
            "the file records are back to exactly their pre-re-take state"
        );
        let err = s.ensure_backup(&file).unwrap_err();
        assert!(
            err.to_string().contains("approved to run without a backup"),
            "the forfeit still routes the next change onto the override card: {err}"
        );
    }

    /// The `None` arm, which no end-to-end path discriminates: when the
    /// snapshot found no record, restoring must REMOVE whatever the re-take
    /// wrote, and touch nothing else.
    #[test]
    fn restoring_an_absent_record_removes_what_the_retake_wrote() {
        let data = TempDir::new().unwrap();
        let (grant, file) = grant_with_file("fresh.md", "original");
        let other = grant.path().canonicalize().unwrap().join("other.md");
        std::fs::write(&other, "elsewhere").unwrap();
        let s = session_store(&data, "S1", vec![grant.path().to_path_buf()]);

        s.ensure_backup(&other).unwrap();
        let snapshot = s.snapshot_record(&file); // no record for `file` yet
        let taken = s.ensure_backup(&file).unwrap().expect("baseline taken");

        s.restore_record(snapshot).unwrap();
        // `file` is unrecorded again: its next backup is a fresh baseline.
        let after = s.ensure_backup(&file).unwrap().expect("baseline retaken");
        assert!(after.fresh, "the record really was removed");
        assert_ne!(after.id, taken.id);
        // Another path's record is untouched.
        assert!(
            !s.ensure_backup(&other).unwrap().unwrap().fresh,
            "restoring one key must not disturb another"
        );
    }

    /// Reviewer reproduction (2026-08-12, thirteenth round): an unreadable
    /// index at snapshot time was collapsed into "there was no record", and
    /// the restore then EXECUTED that as a removal — deleting the live
    /// Forfeit it was called to protect.
    #[test]
    fn a_snapshot_of_an_unreadable_index_never_erases_the_record() {
        let data = TempDir::new().unwrap();
        let (grant, file) = grant_with_file("locked.md", "original");
        let s = session_store(&data, "S1", vec![grant.path().to_path_buf()]);
        let index_path = data.path().join("S1/backup-index.json");

        s.forfeit_baseline(&file).unwrap();
        let before = std::fs::read_to_string(&index_path).unwrap();

        // The index cannot be read at snapshot time (here: a directory sits
        // at its path), so the prior record is UNKNOWN, not absent.
        std::fs::remove_file(&index_path).unwrap();
        std::fs::create_dir(&index_path).unwrap();
        let snapshot = s.snapshot_record(&file);
        std::fs::remove_dir(&index_path).unwrap();
        std::fs::write(&index_path, &before).unwrap();

        let err = s
            .restore_record(snapshot)
            .expect_err("an unknown prior record cannot be restored");
        assert!(
            err.to_string().contains("could not be read"),
            "the failure has to say why: {err}"
        );
        assert_eq!(
            std::fs::read_to_string(&index_path).unwrap(),
            before,
            "the live record survives a restore that had nothing to put back"
        );
        let err = s.ensure_backup(&file).unwrap_err();
        assert!(
            err.to_string().contains("approved to run without a backup"),
            "the forfeit still routes the next change onto the override card: {err}"
        );
    }

    /// The write half of the same rule: a restore that cannot save reports
    /// it, so the caller can log that the path's next change may treat
    /// agent content as the original.
    #[test]
    fn a_restore_that_cannot_be_written_reports_the_failure() {
        let data = TempDir::new().unwrap();
        let (grant, file) = grant_with_file("locked.md", "original");
        let s = session_store(&data, "S1", vec![grant.path().to_path_buf()]);
        let index_path = data.path().join("S1/backup-index.json");

        s.forfeit_baseline(&file).unwrap();
        let snapshot = s.snapshot_record(&file);
        std::fs::remove_file(&index_path).unwrap();
        std::fs::create_dir(&index_path).unwrap();

        s.restore_record(snapshot)
            .expect_err("an unwritable index is not a silent no-op");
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

    /// The rule from the 2026-08-09 reproduction, restated for the design
    /// the user chose on 2026-08-13: a file the session created IS copied
    /// before its next revision (there is no path where protection is
    /// silently off), and nothing is written down at creation, when there
    /// is nothing there to copy.
    ///
    /// The other half of that rule — such a copy must never be described
    /// to the user as THEIR original — briefly lived here as a provenance
    /// label. The label was wrong in several directions and no shipping
    /// code read it, so it went (sixteenth round); the card wording it was
    /// meant to fix no longer claims whose content a copy held, and the
    /// restore view carries the requirement instead.
    #[test]
    fn a_session_created_files_draft_is_copied_before_it_is_revised() {
        let data = TempDir::new().unwrap();
        let grant = TempDir::new().unwrap();
        let file = grant.path().canonicalize().unwrap().join("summary.md");
        let s = session_store(&data, "S1", vec![grant.path().to_path_buf()]);

        // Creation: nothing to copy, and nothing recorded either.
        assert_eq!(s.ensure_backup(&file).unwrap(), None);
        assert!(!data.path().join("S1/backups").exists());

        std::fs::write(&file, "draft one").unwrap();
        let taken = s
            .ensure_backup(&file)
            .unwrap()
            .expect("the first revision copies what is there");
        assert!(taken.fresh);
        assert_eq!(
            std::fs::read_to_string(data.path().join("S1/backups").join(&taken.id)).unwrap(),
            "draft one"
        );
    }

    /// The user's 2026-08-13 question: a copy of an assistant-created file
    /// ages out on the same 30-day clock as any other. When it does, the
    /// card must not tell the user their ORIGINAL is unrecoverable — they
    /// never had a version of this file. Wording that never claims whose
    /// content a copy held cannot get that wrong, whichever kind of file
    /// it is, and needs no provenance bookkeeping to be right.
    #[test]
    fn an_expired_copy_never_claims_to_have_been_the_users_original() {
        let data = TempDir::new().unwrap();
        let grant = TempDir::new().unwrap();
        let theirs = grant.path().canonicalize().unwrap().join("theirs.md");
        let ours = grant.path().canonicalize().unwrap().join("ours.md");
        std::fs::write(&theirs, "the user's file").unwrap();
        let s = session_store(&data, "S1", vec![grant.path().to_path_buf()]);

        s.ensure_backup(&theirs).unwrap().unwrap();
        std::fs::write(&ours, "agent draft").unwrap();
        s.ensure_backup(&ours).unwrap().unwrap();
        clear(data.path());

        for (path, what) in [
            (&theirs, "the user's own file"),
            (&ours, "a file the task made"),
        ] {
            let err = s.ensure_backup(path).unwrap_err().to_string();
            assert!(
                err.contains("the copy taken earlier in this task"),
                "{what}: {err}"
            );
            assert!(
                !err.contains("original"),
                "the card must not claim anything about whose content it was — {what}: {err}"
            );
        }
    }

    /// The forfeit card carries the same rule: an earlier change here ran
    /// without a copy, which says nothing about whose content it was.
    #[test]
    fn a_forfeit_card_does_not_claim_a_lost_original_either() {
        let data = TempDir::new().unwrap();
        let (grant, file) = grant_with_file("draft.md", "whatever was there");
        let s = session_store(&data, "S1", vec![grant.path().to_path_buf()]);

        s.forfeit_baseline(&file).unwrap();
        let err = s.ensure_backup(&file).unwrap_err().to_string();
        assert!(err.contains("approved to run without a backup"), "{err}");
        assert!(!err.contains("original"), "{err}");
    }

    /// Reviewer reproduction (2026-08-13, sixteenth round): the record
    /// kind deleted in the fifteenth round still exists in every index an
    /// earlier build wrote, and serde is STRICT about unknown variants
    /// where it is lenient about unknown fields. One such record made the
    /// whole index unparseable, and since the index fails closed, every
    /// intact baseline beside it was orphaned and every later card
    /// degraded to "proceed without backup" — permanently, since nothing
    /// rewrites the file. The same commit fixed this shape of bug for the
    /// session log and missed it here.
    #[test]
    fn an_index_from_an_earlier_build_still_loads() {
        let data = TempDir::new().unwrap();
        let (grant, kept) = grant_with_file("kept.md", "the user's file");
        let s = session_store(&data, "S1", vec![grant.path().to_path_buf()]);

        // Take a real baseline, then splice in a record kind this build no
        // longer knows, exactly as an earlier build would have left it.
        let taken = s.ensure_backup(&kept).unwrap().expect("baseline");
        let path = data.path().join("S1/backup-index.json");
        let mut index: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        index["files"]["/gone/notes.md"] = serde_json::json!({"kind": "created_by_session"});
        std::fs::write(&path, serde_json::to_string(&index).unwrap()).unwrap();

        // The baseline recorded before the upgrade must survive the
        // unknown record sitting beside it.
        let again = s
            .ensure_backup(&kept)
            .unwrap()
            .expect("the baseline from before the upgrade is still usable");
        assert_eq!(again.id, taken.id);
        assert!(!again.fresh, "it is the same copy, not a re-clone");

        // And the unknown record is written back as it was found, once
        // something makes this build SAVE the index. Rewriting it as a kind
        // of this build's invention destroys the other build's record and
        // makes the file unreadable to it in turn (seventeenth round).
        let other = grant.path().canonicalize().unwrap().join("other.md");
        std::fs::write(&other, "another file").unwrap();
        s.ensure_backup(&other).unwrap().expect("saves the index");

        let after: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            after["files"]["/gone/notes.md"],
            serde_json::json!({"kind": "created_by_session"}),
            "a record from another build must survive this build touching the index"
        );
    }

    /// Reviewer reproduction (2026-08-13, eighteenth round): tolerating an
    /// unknown record kind must not tolerate a CORRUPT known one.
    /// `#[serde(untagged)]` did both — serde_derive discards the tagged
    /// attempt's error and falls through — so a `backed_up` record whose
    /// id had the wrong type stopped being an error and became "no record
    /// here", and the next mutation cloned already-changed content as this
    /// path's pre-change version. The index fails closed everywhere else;
    /// this is the one place it quietly did not.
    #[test]
    fn a_corrupt_record_of_a_known_kind_still_fails_closed() {
        let data = TempDir::new().unwrap();
        let (grant, kept) = grant_with_file("kept.md", "the user's file");
        let s = session_store(&data, "S1", vec![grant.path().to_path_buf()]);

        s.ensure_backup(&kept).unwrap().expect("baseline");
        let path = data.path().join("S1/backup-index.json");
        let mut index: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        // A known kind that will not parse — an id written as a number by
        // a build that spelled the field differently.
        index["files"][kept.to_string_lossy().as_ref()] =
            serde_json::json!({"kind": "backed_up", "id": 42});
        std::fs::write(&path, serde_json::to_string(&index).unwrap()).unwrap();

        let err = s
            .ensure_backup(&kept)
            .expect_err("a record this build claims to understand, and cannot, is an error");
        assert!(
            err.to_string().contains("backup index unreadable"),
            "the user is routed to the override card, not silently rebaselined: {err}"
        );
    }

    /// Every kind this build writes must come back as itself, and the
    /// name list the deserializer trusts must hold exactly those kinds.
    ///
    /// What this does NOT do, stated plainly after two rounds of claiming
    /// otherwise: it does not prove a NEW variant is covered. Rust cannot
    /// enumerate an enum's variants, so `samples` is written by hand, and
    /// a variant added to `kind_of` but to neither `KINDS` nor `samples`
    /// leaves this green. What it does do is make a new variant impossible
    /// to add WITHOUT reading this test — `kind_of` is exhaustive, so the
    /// test stops compiling — and it catches every inconsistency between
    /// `samples` and `KINDS` once someone is here. The cost of getting it
    /// wrong is real: a kind missing from `KINDS` deserializes to
    /// `Unknown`, which `backup_inner` treats as "no record", so it takes
    /// a fresh copy of already-changed content and files it as the version
    /// from before.
    #[test]
    fn every_known_record_kind_round_trips() {
        fn kind_of(record: &FileRecord) -> &'static str {
            match record {
                FileRecord::BackedUp { .. } => "backed_up",
                FileRecord::Forfeit => "forfeit",
                FileRecord::Unknown(_) => {
                    panic!("Unknown is another build's record; this build never writes one")
                }
            }
        }
        let samples = [
            FileRecord::BackedUp { id: "abc".into() },
            FileRecord::Forfeit,
        ];
        assert_eq!(
            samples.len(),
            KnownRecord::KINDS.len(),
            "add the new kind's sample here, or drop it from KINDS"
        );
        for record in samples {
            let kind = kind_of(&record);
            assert!(
                KnownRecord::KINDS.contains(&kind),
                "{kind} is written by this build but not in KINDS, so it reads back as Unknown"
            );
            let raw = serde_json::to_string(&record).unwrap();
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&raw).unwrap()["kind"],
                serde_json::json!(kind),
                "the serialized kind must be the one KINDS names"
            );
            let back: FileRecord = serde_json::from_str(&raw).unwrap();
            assert!(
                !matches!(back, FileRecord::Unknown(_)),
                "{raw} came back as an unknown kind"
            );
        }
    }

    /// The whole reason the exemption was deleted: a record kind this
    /// build does not understand must never stop a file from being
    /// copied. Under the old code a leftover record of the deleted kind
    /// disarmed the path; under this one an unreadable record kind is
    /// treated as no record at all, which is the safe direction.
    #[test]
    fn a_record_kind_this_build_cannot_read_never_suppresses_a_backup() {
        let data = TempDir::new().unwrap();
        let grant = TempDir::new().unwrap();
        let file = grant.path().canonicalize().unwrap().join("notes.md");
        let s = session_store(&data, "S1", vec![grant.path().to_path_buf()]);
        std::fs::create_dir_all(data.path().join("S1")).unwrap();
        std::fs::write(
            data.path().join("S1/backup-index.json"),
            format!(
                r#"{{"files":{{"{}":{{"kind":"created_by_session"}}}},"roots":{{}}}}"#,
                file.to_string_lossy()
            ),
        )
        .unwrap();

        std::fs::write(&file, "the user's own notes").unwrap();
        let taken = s
            .ensure_backup(&file)
            .unwrap()
            .expect("an unreadable record must never disarm the backup");
        assert_eq!(
            std::fs::read_to_string(data.path().join("S1/backups").join(&taken.id)).unwrap(),
            "the user's own notes",
            "the user's content is what gets protected"
        );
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
    /// The user's "re-arm on override" decision (2026-08-10): approving a
    /// "proceed without backup" card acknowledges the pre-agent original
    /// is gone — and re-arms protection from the version still on disk.
    /// One card per file, once; never a permanent loop.
    #[test]
    fn rearm_replaces_a_forfeit_baseline_with_the_current_content() {
        let data = TempDir::new().unwrap();
        let (grant, file) = grant_with_file("report.md", "original");
        let s = session_store(&data, "S1", vec![grant.path().to_path_buf()]);
        s.ensure_backup(&file).unwrap().expect("baseline taken");
        std::fs::write(&file, "mutated by the agent").unwrap();
        clear(data.path());
        s.ensure_backup(&file).expect_err("the baseline is forfeit");

        // The override approval re-arms from what the user can still see.
        let healed = s.rearm_backup(&file).unwrap().expect("re-armed");
        assert!(healed.fresh);
        assert_eq!(
            std::fs::read_to_string(data.path().join("S1/backups").join(&healed.id)).unwrap(),
            "mutated by the agent",
            "the new baseline is the current content, clearly not the lost original"
        );
        // And the loop is broken: the next mutation is protected normally.
        let next = s.ensure_backup(&file).unwrap().expect("record healed");
        assert_eq!(next.id, healed.id);
        assert!(!next.fresh);
    }

    /// Sixth round: a bare "nothing restorable" approval used to leave the
    /// path with NO record, so the next mutation silently cloned agent
    /// content as a fresh clean "original". The forfeit record keeps
    /// routing the path through the override card, and re-arms only
    /// behind one.
    #[test]
    fn a_forfeited_baseline_keeps_carding_instead_of_rebaselining() {
        let data = TempDir::new().unwrap();
        let (grant, file) = grant_with_file("locked.md", "original");
        let s = session_store(&data, "S1", vec![grant.path().to_path_buf()]);

        s.forfeit_baseline(&file).unwrap();
        std::fs::write(&file, "agent draft").unwrap();
        let err = s.ensure_backup(&file).unwrap_err();
        assert!(
            err.to_string().contains("approved to run without a backup"),
            "the forfeit still routes the next change onto the override card: {err}"
        );

        // Behind the override card, protection re-arms from what is there
        // — the user has seen "the original can't be restored".
        let healed = s.rearm_backup(&file).unwrap().expect("re-armed");
        assert_eq!(
            std::fs::read_to_string(data.path().join("S1/backups").join(&healed.id)).unwrap(),
            "agent draft"
        );

        // A path with no file has nothing to forfeit and nothing to
        // record; once a file appears there it is protected like any
        // other, forfeit bookkeeping or not.
        let created = grant.path().canonicalize().unwrap().join("draft.md");
        assert_eq!(s.ensure_backup(&created).unwrap(), None);
        s.forfeit_baseline(&created).unwrap();
        std::fs::write(&created, "revision").unwrap();
        let err = s.ensure_backup(&created).unwrap_err();
        assert!(
            err.to_string().contains("approved to run without a backup"),
            "a forfeit still routes the next change onto the override card: {err}"
        );
    }

    /// Reviewer reproduction (2026-08-10, fifth xhigh round): healing a
    /// missing file used to insert CreatedBySession over a BackedUp record,
    /// permanently exempting the path from every future backup and card —
    /// content the user later restored there was overwritten silently.
    #[test]
    fn rearm_of_a_missing_file_errors_instead_of_downgrading_the_record() {
        let data = TempDir::new().unwrap();
        let (grant, file) = grant_with_file("notes.md", "original");
        let s = session_store(&data, "S1", vec![grant.path().to_path_buf()]);
        s.ensure_backup(&file).unwrap().expect("baseline taken");
        clear(data.path()); // Settings > Clear now
        std::fs::remove_file(&file).unwrap(); // and the user deleted it too

        s.rearm_backup(&file)
            .expect_err("nothing to re-arm from: no baseline, no file");

        // The record survived as BackedUp: content the user restores at
        // this path still surfaces the forfeit and re-arms.
        std::fs::write(&file, "restored by the user").unwrap();
        let err = s.ensure_backup(&file).unwrap_err();
        assert!(err.to_string().contains("cleared or expired"), "{err}");
        let healed = s.rearm_backup(&file).unwrap().expect("re-armed");
        assert_eq!(
            std::fs::read_to_string(data.path().join("S1/backups").join(&healed.id)).unwrap(),
            "restored by the user"
        );
    }

    /// Reviewer reproduction (2026-08-10, fourth xhigh round): a failed
    /// clone strands its freshly-minted unit skeleton (and any partial
    /// copy), and every retry mints another orphan. clone_tree cleans up
    /// after itself; ensure_backup must too.
    #[test]
    fn a_failed_backup_strands_no_partial_unit() {
        use std::os::unix::fs::PermissionsExt;
        let data = TempDir::new().unwrap();
        let (grant, file) = grant_with_file("locked.md", "unreadable");
        let s = session_store(&data, "S1", vec![grant.path().to_path_buf()]);

        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o000)).unwrap();
        let result = s.ensure_backup(&file);
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        result.expect_err("an unreadable source must fail the backup");
        let units = std::fs::read_dir(data.path().join("S1/backups"))
            .map(|d| d.flatten().count())
            .unwrap_or(0);
        assert_eq!(units, 0, "a failed attempt must not strand its unit");
    }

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

    /// Reviewer reproductions (2026-08-10, fourth xhigh round): a legacy
    /// unit's top-level mtime misses nested writes, and tar/cp -p style
    /// tools write brand-new files carrying ancient mtimes. Aging by the
    /// newest activity (max of mtime and ctime, over the whole subtree)
    /// keeps both alive; genuine age still reclaims.
    #[test]
    fn legacy_units_age_by_their_newest_entry_not_the_top_dir() {
        let data = TempDir::new().unwrap();
        let sessions = data.path().join("sessions");
        let legacy = sessions.join("S1/backups/notes");
        std::fs::create_dir_all(legacy.join("reports")).unwrap();
        std::fs::write(legacy.join("reports/q4.md"), "two days old").unwrap();
        // The upgrade-day shape: every *mtime* in the unit is ancient (the
        // old build set none of them fresh), but the files just arrived.
        let ancient = SystemTime::now() - RETENTION - Duration::from_secs(86_400 * 30);
        for p in [
            legacy.clone(),
            legacy.join("reports"),
            legacy.join("reports/q4.md"),
        ] {
            std::fs::File::options()
                .read(true)
                .write(!p.is_dir())
                .open(&p)
                .unwrap()
                .set_modified(ancient)
                .unwrap();
        }

        assert_eq!(
            gc(&sessions, RETENTION),
            0,
            "a unit whose entries just arrived is not expired, whatever its mtimes say"
        );
        assert!(legacy.join("reports/q4.md").exists());

        // Genuinely old (by wall clock, not backdating): reclaimed.
        std::thread::sleep(Duration::from_millis(15));
        assert_eq!(gc(&sessions, Duration::from_millis(1)), 1);
        assert!(!legacy.exists(), "legacy units must not be immortal");
    }

    /// Reviewer reproduction (2026-08-10, fourth xhigh round): a legacy
    /// folder name of 26 Crockford-alphabet chars (hex names qualify)
    /// parses as a ULID with a bogus timestamp — deletable on sight or
    /// immortal. Only plausible timestamps are trusted as age records.
    #[test]
    fn a_lookalike_ulid_name_ages_as_a_legacy_dir() {
        let data = TempDir::new().unwrap();
        let sessions = data.path().join("sessions");
        // Decodes to timestamp zero: implausible, so it ages as legacy.
        let ancient_name = sessions.join("S1/backups/00000000000000000000000000");
        // Decodes to year ~10889: implausible, so not immortal either.
        let future_name = sessions.join("S1/backups/7ZZZZZZZZZZZZZZZZZZZZZZZZZ");
        for unit in [&ancient_name, &future_name] {
            std::fs::create_dir_all(unit).unwrap();
            std::fs::write(unit.join("doc.md"), "day-old backup").unwrap();
        }

        assert_eq!(
            gc(&sessions, RETENTION),
            0,
            "a fresh unit must not be deleted on sight over its name"
        );
        std::thread::sleep(Duration::from_millis(15));
        assert_eq!(gc(&sessions, Duration::from_millis(1)), 2);
        assert!(!ancient_name.exists());
        assert!(
            !future_name.exists(),
            "a far-future name must not immortalize"
        );
    }

    /// Third-round reproduction, tightened by the fourth: scratch needs
    /// real retention, but aged by wall clock (newest of mtime/ctime), and
    /// the sweep must not delete what a live command just made.
    #[test]
    fn expired_scratch_is_reclaimed_but_fresh_work_and_the_root_survive() {
        let data = TempDir::new().unwrap();
        let sessions = data.path().join("sessions");
        let scratch = sessions.join("S1/tmp");
        std::fs::create_dir_all(scratch.join("sub")).unwrap();
        std::fs::write(scratch.join("sub/old.log"), "stale").unwrap();
        // A symlink expires like a file (fourth round: is_file() skipped
        // them, so symlink farms kept their dirs non-empty forever).
        #[cfg(unix)]
        std::os::unix::fs::symlink("old.log", scratch.join("sub/link")).unwrap();
        std::thread::sleep(Duration::from_millis(400));
        // What a live command created moments ago — a still-empty staging
        // dir and a fresh file — must survive the sweep (fourth round: any
        // empty dir was removed regardless of age). The 200ms retention
        // sits well clear of both ages, so parallel-test jitter cannot tip
        // fresh items over the horizon.
        std::fs::create_dir_all(scratch.join("stage")).unwrap();
        std::fs::write(scratch.join("recent.log"), "fresh").unwrap();

        let reaped = gc(&sessions, Duration::from_millis(200));
        assert!(reaped >= 1, "the expired file goes");
        assert!(!scratch.join("sub").exists(), "emptied expired dirs prune");
        assert!(scratch.join("recent.log").exists());
        assert!(
            scratch.join("stage").exists(),
            "a fresh empty dir is a live command's staging area, not garbage"
        );
        assert!(scratch.exists(), "the scratch root must survive");
    }

    /// Reviewer reproduction (2026-08-10, fourth xhigh round): `tar -x` and
    /// `cp -p` write brand-new scratch files with ancient mtimes; the next
    /// launch GC deleted them the day they were born. ctime says when they
    /// actually arrived, and nothing can backdate it.
    #[test]
    fn scratch_written_yesterday_with_an_ancient_mtime_survives() {
        let data = TempDir::new().unwrap();
        let sessions = data.path().join("sessions");
        let scratch = sessions.join("S1/tmp");
        std::fs::create_dir_all(&scratch).unwrap();
        let extracted = scratch.join("fixture.csv");
        std::fs::write(&extracted, "archived content").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&extracted)
            .unwrap()
            .set_modified(SystemTime::now() - RETENTION - Duration::from_secs(86_400 * 300))
            .unwrap();

        assert_eq!(
            gc(&sessions, RETENTION),
            0,
            "a file that just entered scratch is not expired, whatever its mtime says"
        );
        assert!(extracted.exists());
    }

    /// Fifth round: the sweep removed only regular files and symlinks, so
    /// FIFOs and sockets (mkfifo, agent sockets in HOME/TMPDIR — which are
    /// exactly this dir) survived forever and pinned their whole directory
    /// skeleton as permanently non-empty.
    #[test]
    fn fifos_and_sockets_expire_like_any_other_scratch() {
        let data = TempDir::new().unwrap();
        let sessions = data.path().join("sessions");
        let scratch = sessions.join("S1/tmp");
        std::fs::create_dir_all(scratch.join("sock")).unwrap();
        let fifo = scratch.join("sock/pipe");
        let c_fifo = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0);
        let _listener =
            std::os::unix::net::UnixListener::bind(scratch.join("sock/S.agent")).unwrap();
        std::thread::sleep(Duration::from_millis(400));

        gc(&sessions, Duration::from_millis(200));
        assert!(!fifo.exists(), "the fifo is reclaimed");
        assert!(!scratch.join("sock/S.agent").exists(), "the socket too");
        assert!(!scratch.join("sock").exists(), "the emptied dir prunes");
        assert!(scratch.exists(), "the scratch root survives");
    }

    /// Fifth round (PLAUSIBLE, made deterministic through the scan/sweep
    /// seam): the launch GC runs concurrently with live sessions, and a
    /// command can rm -rf and recreate a staging dir at a path the
    /// pre-scan judged expired. The sweep must judge the directory it
    /// finds, not the path.
    #[test]
    fn a_recreated_staging_dir_survives_a_stale_verdict() {
        let data = TempDir::new().unwrap();
        let scratch = data.path().join("S1/tmp");
        std::fs::create_dir_all(scratch.join("build")).unwrap();
        std::thread::sleep(Duration::from_millis(400));

        let cutoff = SystemTime::now() - Duration::from_millis(200);
        let verdicts = scan_scratch_dirs(&scratch, cutoff);
        // Between the scan and the sweep, a live command starts over.
        std::fs::remove_dir(scratch.join("build")).unwrap();
        std::fs::create_dir(scratch.join("build")).unwrap();

        sweep_scratch(&scratch, cutoff, &verdicts);
        assert!(
            scratch.join("build").exists(),
            "a recreated dir must not inherit its predecessor's verdict"
        );
    }

    /// Fifth round: the sandbox HOME's .gitconfig and identity.gitconfig
    /// live in the scratch tree, and the sweep deleted them once idle for
    /// a retention period — erasing exactly the agent-written config the
    /// include design promises survives. They are configuration, not
    /// scratch.
    #[test]
    fn the_git_seed_files_survive_the_scratch_sweep() {
        let data = TempDir::new().unwrap();
        let sessions = data.path().join("sessions");
        let scratch = sessions.join("S1/tmp");
        std::fs::create_dir_all(&scratch).unwrap();
        std::fs::write(scratch.join(".gitconfig"), "[include]\n").unwrap();
        std::fs::write(scratch.join("identity.gitconfig"), "[user]\n").unwrap();
        std::fs::write(scratch.join("build.log"), "stale").unwrap();
        std::thread::sleep(Duration::from_millis(400));

        assert_eq!(
            gc(&sessions, Duration::from_millis(200)),
            1,
            "only the ordinary scratch file expires"
        );
        assert!(scratch.join(".gitconfig").exists());
        assert!(scratch.join("identity.gitconfig").exists());
        assert!(!scratch.join("build.log").exists());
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
