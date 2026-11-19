//! Session persistence: meta.json + append-only session.jsonl, plus
//! branching (copy-up-to-entry with a parent link).

use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::permission::{PermissionMode, RiskTier};
use crate::protocol::{StopReason, ToolCall, Usage};
use crate::storage::paths::DataRoot;
use crate::storage::{new_id, now_ms};
use crate::tools::trash::TrashDetail;

/// The placeholder title new sessions start with. Whether a session may be
/// retitled automatically is tracked by `SessionMeta::auto_titled`, never by
/// comparing against this string.
pub const DEFAULT_TITLE: &str = "New task";

/// Sessions written before `auto_titled` existed carried the placeholder or
/// a user title; treating them as auto-titled matches the old behaviour.
fn default_auto_titled() -> bool {
    true
}

/// The session format this build writes, stamped into every new session's
/// meta. The release compatibility contract (2026-08-11): logs from
/// unreleased dev builds carry no guarantee — they are stamped (or, from
/// builds older still, read as) version 0, pre-versioned, and every
/// absent field takes its plain default, never an inferred meaning.
/// Flipping this constant to 1 is the v1.0 release act: nothing before
/// that flip may claim a released format. From then on, any change to a
/// field's meaning bumps this number and keys its migration on it, with
/// a captured fixture test per released format.
///
/// The stamp describes the WHOLE log — a session log is wholly in its
/// stamped format. A build whose format is newer than a session's stamp
/// must migrate the entire log and restamp it on first open, before
/// appending anything; appending newer-format entries into an
/// older-stamped log would make the stamp attribute entries it cannot
/// vouch for. (No such machinery exists yet — building it is a
/// precondition of ever bumping this number past 1.) Two corollaries
/// already implemented: a stamp NEWER than this build's format reads as
/// pre-versioned ([`SessionStore::load_meta`] clamps it — pre-release,
/// such logs are another dev build's; the v1.0 flip must revisit this
/// into a refusal, since post-release a future stamp means a downgraded
/// app), and [`SessionStore::branch`] stamps the PARENT's format because
/// the copied entries are the parent's — both are flip-audit sites.
pub const SESSION_FORMAT_VERSION: u32 = 0;

/// Derive a sidebar title from a message: its first non-empty line, cut at
/// a word boundary when it runs long. Interim until agent-authored titles;
/// returns an empty string when the content has nothing usable.
pub fn derive_title(content: &str) -> String {
    const MAX_CHARS: usize = 48;
    let line = content
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    if line.chars().count() <= MAX_CHARS {
        return line.to_string();
    }
    let cut: String = line.chars().take(MAX_CHARS).collect();
    // Break at a space if one falls in the back half; otherwise mid-word
    // beats overflowing. The comparison must be in characters: `rfind`
    // returns a *byte* offset, and on non-Latin text those run 2-4x the
    // character count, so an early space looked late enough and titles were
    // truncated to a word or two.
    let cut = match cut.rfind(' ') {
        Some(pos) if cut[..pos].chars().count() >= MAX_CHARS / 2 => &cut[..pos],
        _ => cut.as_str(),
    };
    format!("{}…", cut.trim_end())
}

#[derive(Debug, Error)]
pub enum StorageError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("corrupt session log at line {line}: {source}")]
    Corrupt {
        line: usize,
        source: serde_json::Error,
    },
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("session {0} not found")]
    NotFound(String),
    #[error("entry {0} not found in session")]
    EntryNotFound(String),
    #[error("turn {0} is still waiting on its actions")]
    BranchUnsettled(String),
    #[error("{0} is not a valid id")]
    InvalidId(String),
    #[error("task {0} is not blank")]
    NotBlank(String),
    /// A bulk profile move that could not finish: how much moved, how
    /// many tasks refused, the first of them by title, and its error.
    /// Everything that could move did.
    #[error("moved {moved} of {total} tasks; {failed} could not be updated ({title}): {source}")]
    MoveIncomplete {
        moved: usize,
        total: usize,
        failed: usize,
        title: String,
        source: Box<StorageError>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ts_rs::TS)]
#[serde(rename_all = "snake_case")]
#[ts(export, export_to = "../../../src/ipc/generated/")]
pub enum SessionStatus {
    Idle,
    Running,
    AwaitingApproval,
    AwaitingAnswer,
    Interrupted,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, ts_rs::TS)]
#[ts(export, export_to = "../../../src/ipc/generated/")]
pub struct SessionMeta {
    pub id: String,
    /// Which session format wrote this session — see
    /// [`SESSION_FORMAT_VERSION`]. `0` (the absent-field default) marks a
    /// pre-versioned session from an unreleased dev build; a stamp newer
    /// than this build's format clamps to 0 in [`SessionStore::load_meta`]
    /// for the same reason.
    #[serde(default)]
    pub format_version: u32,
    pub title: String,
    pub profile_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_session_id: Option<String>,
    /// The entry id in the parent session this branch was cut at.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch_entry_id: Option<String>,
    /// True until the user names the session themselves. "Unnamed" has to be
    /// state, not a magic title string: a user who types the placeholder
    /// text had their deliberate choice overwritten on the next message.
    #[serde(default = "default_auto_titled")]
    pub auto_titled: bool,
    pub status: SessionStatus,
    pub permission_mode: PermissionMode,
    /// The model this task uses; None until one is chosen. A removed
    /// model reads as none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
    /// Canonical paths of the folders attached to this task — the sandbox
    /// scope. Only explicit user action (the grant dialog or the quick-pick)
    /// adds to it; sessions from before folder grants load as empty.
    #[serde(default)]
    pub session_grants: Vec<String>,
    /// The web-search provider this task uses; None is "Search off".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub search_provider_id: Option<String>,
    #[ts(type = "number")]
    pub created_at: u64,
    #[ts(type = "number")]
    pub updated_at: u64,
}

/// True for a reply that did not end where the model meant it to: the
/// user stopped it, the stream dropped, or the provider stopped it at its
/// length limit. Such a reply is told to the model as cut off, and closes
/// no turn.
pub fn cut_off(interrupted: bool, stop: Option<crate::protocol::StopReason>) -> bool {
    interrupted || stop == Some(crate::protocol::StopReason::Length)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ts_rs::TS)]
#[serde(rename_all = "snake_case")]
#[ts(export, export_to = "../../../src/ipc/generated/")]
pub enum ToolResultStatus {
    Ok,
    Denied,
    Error,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ts_rs::TS)]
#[serde(rename_all = "snake_case")]
#[ts(export, export_to = "../../../src/ipc/generated/")]
pub enum ApprovalOutcome {
    Approved,
    Denied,
}

/// One line of `session.jsonl`. Every state transition in a session is an
/// appended entry; runtime state is always reconstructible by replay.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, ts_rs::TS)]
#[serde(tag = "t", rename_all = "snake_case")]
#[ts(export, export_to = "../../../src/ipc/generated/")]
pub enum SessionEntry {
    User {
        id: String,
        // u64 crosses the wire as a JSON number, not a bigint.
        #[ts(type = "number")]
        ts: u64,
        content: String,
        /// True if this message was sent while a run was in flight (UI
        /// renders it as queued); replay treats it like any other user turn.
        #[serde(default)]
        queued: bool,
        /// The skills whose keywords this message mentions, by name, as
        /// the catalog stood when it was logged. Replay adds a note naming
        /// them to the message the model reads; the transcript shows the
        /// message as typed.
        #[serde(default, skip_serializing_if = "SkillHints::is_empty")]
        skill_hints: SkillHints,
    },
    Assistant {
        id: String,
        #[ts(type = "number")]
        ts: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        content: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        tool_calls: Vec<ToolCall>,
        model: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        usage: Option<Usage>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stop: Option<StopReason>,
        #[serde(default)]
        interrupted: bool,
        /// The newest user message the request behind this step contained,
        /// by entry id. A user message logged after it and before this step
        /// (typed while the reply streamed) was not seen by the model:
        /// replay places it after the step and its tool results, and the
        /// transcript keeps it marked queued. Absent in logs from before
        /// this existed, where a step is taken to have seen everything
        /// logged before it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        answers_through: Option<String>,
        /// The model's reasoning for this step: shown behind the
        /// transcript's disclosure, never sent back to the model.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        thinking: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional, type = "number")]
        thinking_ms: Option<u64>,
    },
    Tool {
        call_id: String,
        // Lines written before every entry type carried `ts` (pre-M3)
        // deserialize as 0 — visibly synthetic, never mistaken for a real
        // clock reading.
        #[ts(type = "number")]
        #[serde(default)]
        ts: u64,
        name: String,
        status: ToolResultStatus,
        // Opaque JSON payloads are `unknown` on the TS side: consumers must
        // narrow before use, and no cross-crate JsonValue import is needed.
        #[ts(type = "unknown")]
        result: serde_json::Value,
    },
    ApprovalRequest {
        id: String,
        #[ts(type = "number")]
        #[serde(default)]
        ts: u64,
        call_id: String,
        tool: String,
        summary: String,
        risk: RiskTier,
        /// Whether this card offers "Always allow", as the engine decided
        /// when it made the card ([`crate::permission::can_remember`]); a
        /// card restored after a restart reads it here. Absent in older
        /// logs, which reads as no offer.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        can_remember: bool,
        /// The exact text the call would write, when the tool can say it
        /// ([`crate::tools::Tool::preview`]): the card shows it as it will be
        /// saved, and a card restored after a restart shows the same.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        preview: Option<String>,
        /// Every path the call names, spelled as the call wrote them when it
        /// made the card; a card restored after a restart lists the same.
        /// Absent in older logs, whose cards list the call's own path
        /// arguments.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        paths: Vec<String>,
        /// Set when this card is the blast-radius pause: how many mutations
        /// a remembered rule had auto-approved this run before the gate
        /// stopped to check in. Absent on ordinary cards and in old logs.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        paused_after: Option<u32>,
        /// The clone taken before this mutation, relative to the session's
        /// backups folder. Absent for reads, creations, and old logs.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        backup_id: Option<String>,
        /// True when THIS request took the clone (vs. an earlier approved
        /// mutation having captured a shared baseline). Persisted so a
        /// deny after a restart can still discard a clone it exclusively
        /// caused — a tree clone is always exclusive, so this is what stops
        /// a refused shell command's full-folder copy from lingering.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        backup_fresh: bool,
        // No created-by-session field: this entry used to persist one so a
        // denial could take that record back, and the record itself was an
        // off-switch that disarmed backups for a path whose stale entries
        // cost users their files. Both are gone (fifteenth round). Old
        // logs carrying the field — in either the bool or the string shape
        // it briefly had — still parse: serde ignores fields it does not
        // know, so a session written by an older build stays readable.
        /// Set when the backup could not be taken. Approving a card that
        /// carries this is the explicit "proceed without backup" override —
        /// the write is otherwise blocked, never silently unprotected.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        backup_error: Option<String>,
        /// Only meaningful beside `backup_error`: true when approving first
        /// re-takes a baseline of the file's current content (the
        /// single-file override). False when the card's word is final —
        /// shell tree clones are never re-taken, and a failed re-take
        /// re-presents the card as "nothing restorable". Absent reads as
        /// false, the conservative side (approving runs bare; protection
        /// re-arms behind the NEXT card). Per the pre-release log policy
        /// (2026-08-11), no inference is attempted for entries written by
        /// unreleased dev builds; from v1.0 on, any change to this field's
        /// meaning keys on `SessionMeta::format_version` with a captured
        /// fixture test per released format.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        backup_rearm: bool,
        /// Set when a boundary this call cannot honor was found before the
        /// card (a confinement profile that will not apply): approving is
        /// the explicit decision to lift that boundary. Never rememberable.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        escalation: Option<String>,
        /// The digest of the file this call would replace WHOLE, as it was
        /// when the card was made. Approving compares it with the file
        /// again: a card that outlives a restart can sit for days, and the
        /// user may edit the file in that time. Absent for calls that do
        /// not replace a whole file, for a path holding no file, and in
        /// logs from before this existed — all of which read as "no
        /// comparison to make". See [`crate::digest`].
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        target_digest: Option<String>,
        /// What a destructive card itemised when it was made: each entry
        /// bound for the Trash with its kind and size, and the model's
        /// stated reason. Persisted because parked cards are rebuilt from
        /// this log after a restart, and because the log is the record of
        /// what was proposed. Absent on non-destructive cards and in older
        /// logs — the card then lists bare paths.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        trash_detail: Option<TrashDetail>,
    },
    /// Written BEFORE the approved tool executes (decision-before-execution:
    /// a decision with no following Tool entry means "unknown outcome" and
    /// is reconciled on resume).
    ApprovalDecision {
        request_id: String,
        #[ts(type = "number")]
        #[serde(default)]
        ts: u64,
        decision: ApprovalOutcome,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<String>,
        #[serde(default)]
        remember: bool,
    },
    Event {
        kind: String,
        #[ts(type = "number")]
        #[serde(default)]
        ts: u64,
        #[ts(type = "unknown")]
        data: serde_json::Value,
    },
}

impl SessionEntry {
    /// The id of this entry, for entries that carry one (branch targets).
    pub fn id(&self) -> Option<&str> {
        match self {
            SessionEntry::User { id, .. } | SessionEntry::Assistant { id, .. } => Some(id),
            _ => None,
        }
    }
}

/// The skills a user message calls for, by name, as the catalog stood
/// when the message was logged.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, ts_rs::TS)]
#[ts(export, export_to = "../../../src/ipc/generated/")]
pub struct SkillHints {
    /// Asked for by name: the message holds `/` and the skill's name.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub named: Vec<String>,
    /// The message mentions the skill's keywords.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mentioned: Vec<String>,
}

impl SkillHints {
    pub fn is_empty(&self) -> bool {
        self.named.is_empty() && self.mentioned.is_empty()
    }
}

/// Filesystem store for sessions under a [`DataRoot`].
#[derive(Debug, Clone)]
pub struct SessionStore {
    root: DataRoot,
    /// Serializes every load-modify-save of an existing meta.json (shared
    /// across clones). The run loop settles status while the user attaches
    /// or detaches folders; without this, each writer saves its own stale
    /// copy and silently undoes the other's change.
    meta_lock: std::sync::Arc<std::sync::Mutex<()>>,
    /// Serializes appends (shared across clones). Two log writers exist
    /// since branching: the runtime appending mid-run, and `branch()`
    /// stamping a `branch_created` event into the PARENT's log — which can
    /// be that very run's. Unserialized, `discard_torn_tail` could read
    /// the other writer's half-flushed line as a crash artifact and
    /// truncate it out from under them.
    log_lock: std::sync::Arc<std::sync::Mutex<()>>,
}

impl SessionStore {
    pub fn new(root: DataRoot) -> Self {
        Self {
            root,
            meta_lock: std::sync::Arc::new(std::sync::Mutex::new(())),
            log_lock: std::sync::Arc::new(std::sync::Mutex::new(())),
        }
    }

    pub fn data_root(&self) -> &DataRoot {
        &self.root
    }

    fn meta_path(&self, id: &str) -> PathBuf {
        self.root.session_dir(id).join("meta.json")
    }

    fn log_path(&self, id: &str) -> PathBuf {
        self.root.session_dir(id).join("session.jsonl")
    }

    pub fn create(
        &self,
        title: &str,
        profile_id: &str,
        permission_mode: PermissionMode,
        model_id: Option<&str>,
        project_id: Option<String>,
        // A task born in a project starts with the project's folders — a
        // snapshot taken here, so later edits to the project never move a
        // sandbox boundary under an existing transcript.
        session_grants: Vec<String>,
    ) -> Result<SessionMeta, StorageError> {
        let meta = SessionMeta {
            id: new_id(),
            format_version: SESSION_FORMAT_VERSION,
            title: title.to_string(),
            profile_id: profile_id.to_string(),
            project_id,
            parent_session_id: None,
            branch_entry_id: None,
            auto_titled: true,
            status: SessionStatus::Idle,
            permission_mode,
            model_id: model_id.map(str::to_string),
            session_grants,
            search_provider_id: None,
            created_at: now_ms(),
            updated_at: now_ms(),
        };
        let dir = self.root.session_dir(&meta.id);
        fs::create_dir_all(&dir)?;
        self.save_meta(&meta)?;
        fs::write(self.log_path(&meta.id), b"")?;
        Ok(meta)
    }

    /// Write a meta wholesale, bumping `updated_at`. For metas this call
    /// site newly created (`create`, `branch`); mutating an *existing*
    /// session's meta must go through [`SessionStore::update_meta`], which
    /// holds the lock across the read AND preserves the on-disk stamp.
    /// Private on purpose (eleventh round): a public load_meta→save_meta
    /// pair outside this module would re-launder a newer build's stamp
    /// through the clamped view, with only a doc comment standing guard.
    fn save_meta(&self, meta: &SessionMeta) -> Result<(), StorageError> {
        let mut m = meta.clone();
        m.updated_at = now_ms();
        crate::storage::write_json_atomic(&self.meta_path(&meta.id), &m)
    }

    /// Load-modify-save under the store's meta lock — the only safe way to
    /// change an existing meta.json. The closure returns whether it changed
    /// anything: a no-op writes nothing, so `updated_at` (the sidebar's
    /// recency order) only moves when something real happened. Returns the
    /// meta as it stands after the call either way.
    ///
    /// `format_version` is NOT this method's to change: any value the
    /// closure writes there is discarded and the on-disk stamp preserved
    /// (twelfth round: making this the restamp path would also make it
    /// the laundering path). There is deliberately NO restamp API before
    /// v1.0 — the flip's migration machinery must add its own explicit
    /// store method, named in the flip-guard test's checklist.
    pub fn update_meta<F>(&self, id: &str, f: F) -> Result<SessionMeta, StorageError>
    where
        F: FnOnce(&mut SessionMeta) -> bool,
    {
        let lock = std::sync::Arc::clone(&self.meta_lock);
        // A poisoned lock means another thread panicked mid-update; the
        // disk state is still coherent (writes are atomic), so recover.
        let _guard = lock.lock().unwrap_or_else(|p| p.into_inner());
        // Load RAW — saving the clamped view back would launder a newer
        // build's stamp into 0 on any unrelated touch (tenth round) — but
        // hand the CLOSURE the clamped view: it is a caller-side consumer
        // like any other reader, and must never branch on a stamp value
        // the rest of the program has agreed cannot be trusted (eleventh
        // round). The raw stamp is restored before the save: it is not
        // update_meta's to change — a future migration restamps
        // deliberately through its own path.
        let mut meta = self.load_meta_raw(id)?;
        let raw_stamp = meta.format_version;
        Self::clamp_stamp(&mut meta);
        if f(&mut meta) {
            meta.format_version = raw_stamp;
            self.save_meta(&meta)?;
            // Re-read so the caller sees the updated_at the save stamped.
            meta = self.load_meta_raw(id)?;
        }
        // Callers consume the read-side view; only the disk keeps raw.
        Self::clamp_stamp(&mut meta);
        Ok(meta)
    }

    /// The raw on-disk meta, clamp NOT applied. The WRITE path must load
    /// through here: a load-modify-save cycle through the clamped view
    /// laundered a newer build's stamp into 0 on any unrelated meta
    /// touch, destroying on disk the evidence the v1.0 flip's refusal
    /// will need (tenth round).
    fn load_meta_raw(&self, id: &str) -> Result<SessionMeta, StorageError> {
        Self::checked_id(id)?;
        let path = self.meta_path(id);
        let bytes = fs::read(&path).map_err(|_| StorageError::NotFound(id.to_string()))?;
        Ok(serde_json::from_slice(&bytes)?)
    }

    /// A stamp newer than this build's format was written by a newer dev
    /// build (the short-lived 1-stamping builds of 2026-08-11): its log
    /// is still a guarantee-free dev log, so it READS as pre-versioned
    /// rather than letting the stamp vouch for entries this build cannot
    /// read as claimed — and rather than letting v1.0's stamp-keyed
    /// migration mistake it for released format. A view, never persisted.
    fn clamp_stamp(meta: &mut SessionMeta) {
        if meta.format_version > SESSION_FORMAT_VERSION {
            meta.format_version = 0;
        }
    }

    /// Every meta READ funnels through here — `list` included — so the
    /// clamp holds everywhere a caller consumes a meta.
    pub fn load_meta(&self, id: &str) -> Result<SessionMeta, StorageError> {
        let mut meta = self.load_meta_raw(id)?;
        Self::clamp_stamp(&mut meta);
        Ok(meta)
    }

    pub fn list(&self) -> Result<Vec<SessionMeta>, StorageError> {
        let dir = self.root.sessions_dir();
        if !dir.exists() {
            return Ok(Vec::new());
        }
        let mut out = Vec::new();
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let id = entry.file_name().to_string_lossy().into_owned();
            // A damaged session must not take the sidebar (or boot) down
            // with it: skipped here, with a warning, and loud the moment
            // it is opened — load_meta reports the real error then. Same
            // rule as projects::list.
            match self.load_meta(&id) {
                Ok(meta) => out.push(meta),
                Err(StorageError::NotFound(_) | StorageError::InvalidId(_)) => {}
                Err(e) => {
                    tracing::warn!(session = %id, error = %e, "skipping a session whose meta cannot be read");
                }
            }
        }
        out.sort_by_key(|m| std::cmp::Reverse(m.updated_at));
        Ok(out)
    }

    /// Append one entry — a single buffered write of `json + \n`, flushed.
    ///
    /// If a crash left an unterminated fragment at the tail, it is discarded
    /// first. That fragment is an entry that never landed durably; appending
    /// onto it would fuse the two into one unparseable line, silently losing
    /// the new entry and eventually making the whole log unreadable.
    pub fn append(&self, id: &str, entry: &SessionEntry) -> Result<(), StorageError> {
        Self::checked_id(id)?;
        // One appender at a time (see log_lock). A poisoned lock means a
        // writer panicked; the log itself is still line-coherent, recover.
        let lock = std::sync::Arc::clone(&self.log_lock);
        let _one_writer = lock.lock().unwrap_or_else(|p| p.into_inner());
        self.discard_torn_tail(id)?;
        let mut line = serde_json::to_vec(entry)?;
        line.push(b'\n');
        let mut f = OpenOptions::new()
            .append(true)
            .open(self.log_path(id))
            .map_err(|_| StorageError::NotFound(id.to_string()))?;
        f.write_all(&line)?;
        f.flush()?;
        Ok(())
    }

    /// Truncate back to the last complete line if the log does not end in a
    /// newline. Mirrors what [`SessionStore::entries`] does in memory, so
    /// disk and the read path agree.
    fn discard_torn_tail(&self, id: &str) -> Result<(), StorageError> {
        use std::io::{Read as _, Seek as _, SeekFrom};
        let mut f = OpenOptions::new()
            .read(true)
            .write(true)
            .open(self.log_path(id))
            .map_err(|_| StorageError::NotFound(id.to_string()))?;
        let len = f.metadata()?.len();
        if len == 0 {
            return Ok(());
        }
        f.seek(SeekFrom::End(-1))?;
        let mut last = [0u8; 1];
        f.read_exact(&mut last)?;
        if last[0] == b'\n' {
            return Ok(());
        }
        let mut raw = Vec::new();
        f.seek(SeekFrom::Start(0))?;
        f.read_to_end(&mut raw)?;
        let keep = raw.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
        tracing::warn!(
            session = id,
            dropped_bytes = raw.len() - keep,
            "discarding torn final log line before append"
        );
        f.set_len(keep as u64)?;
        f.sync_data()?;
        Ok(())
    }

    /// Read the log file. Only an absent log means "no such session":
    /// reporting EACCES or EIO as NotFound tells the user a session that
    /// is right there in the sidebar does not exist, and the natural next
    /// move — delete it and start over — destroys a log that was never
    /// lost (thirteenth round).
    fn read_log_raw(&self, id: &str) -> Result<String, StorageError> {
        Self::checked_id(id)?;
        fs::read_to_string(self.log_path(id)).map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => StorageError::NotFound(id.to_string()),
            _ => StorageError::Io(e),
        })
    }

    /// The ONE definition of what a log line means: blank lines skipped, a
    /// torn FINAL line (crash mid-append) dropped, corruption anywhere else
    /// an error — that log needs attention, not silent repair.
    ///
    /// Hands each kept line and its parsed entry to `keep`, rather than
    /// returning both, so callers pay only for what they use: `entries()`
    /// runs on every runtime rebuild and every transcript read and wants
    /// the entries alone, while `branch()` needs the bytes too (it copies
    /// them verbatim but cuts by parsed entry). Returning both allocated a
    /// second full copy of the log on the hot path (fourteenth round);
    /// hand-copying the loop instead let the two readers drift, which is
    /// the bug class the eleventh and twelfth rounds were spent on.
    fn parse_log<'a>(
        id: &str,
        raw: &'a str,
        mut keep: impl FnMut(&'a str, SessionEntry),
    ) -> Result<(), StorageError> {
        // Peeked rather than collected: knowing whether a line is the last
        // one does not require a vector with an entry per line, on a path
        // that runs on every rebuild and every transcript read.
        let mut lines = raw.lines().enumerate().peekable();
        while let Some((i, line)) = lines.next() {
            if line.trim().is_empty() {
                continue;
            }
            match serde_json::from_str::<SessionEntry>(line) {
                Ok(e) => keep(line, e),
                Err(_) if lines.peek().is_none() => {
                    tracing::warn!(session = id, "dropping torn final log line");
                    break;
                }
                Err(source) => {
                    return Err(StorageError::Corrupt {
                        line: i + 1,
                        source,
                    });
                }
            }
        }
        Ok(())
    }

    /// The NEWEST entry `want` accepts, without deserializing the whole
    /// log: lines are scanned from the end and parsed one at a time,
    /// stopping at the first match.
    ///
    /// For callers that ask a narrow question of a log that can hold the
    /// full text of every file a session has read. The read-before-
    /// overwrite check runs on every whole-file write and needs exactly
    /// one entry; parsing the entire session for it, twice per carded
    /// write, was megabytes of work per click (twentieth round).
    ///
    /// Same torn-final-line rule as `parse_log`: a crash
    /// mid-append leaves a partial last line, which is dropped rather than
    /// reported as corruption, and corruption anywhere else is an error.
    /// "Last" is decided over RAW lines, as `parse_log` decides it — over
    /// blank-filtered lines the two readers disagreed about a torn line
    /// followed by a blank one (twenty-first round).
    ///
    /// Unlike `parse_log` it stops at the first match, so a corrupt line
    /// older than the match is not reached. That is a consequence of
    /// scanning backwards, not a robustness guarantee: in this build every
    /// caller has already read the whole log through `entries`, which
    /// fails closed on that same line.
    pub fn last_entry_matching(
        &self,
        id: &str,
        want: impl Fn(&SessionEntry) -> bool,
    ) -> Result<Option<SessionEntry>, StorageError> {
        let raw = self.read_log_raw(id)?;
        // One pass, no vector. The FIRST line `.rev()` yields is the last
        // raw line, which is the only thing the torn-tail rule needs to
        // know; the 1-based line number is needed only to report
        // corruption, so it is counted there rather than tracked
        // throughout. (`parse_log` peeks for the same reason: a log
        // holding the full text of every file the session has read must
        // not be walked twice, or indexed per line, on a path that runs on
        // every whole-file write.)
        let mut from_end = 0usize;
        for line in raw.lines().rev() {
            from_end += 1;
            if line.trim().is_empty() {
                continue;
            }
            match serde_json::from_str::<SessionEntry>(line) {
                Ok(e) if want(&e) => return Ok(Some(e)),
                Ok(_) => {}
                Err(_) if from_end == 1 => {
                    tracing::warn!(session = id, "dropping torn final log line");
                }
                Err(source) => {
                    // Only here does the position matter, so only here is
                    // the log walked a second time to find it.
                    return Err(StorageError::Corrupt {
                        line: raw.lines().count() - from_end + 1,
                        source,
                    });
                }
            }
        }
        Ok(None)
    }

    /// Read the full log.
    pub fn entries(&self, id: &str) -> Result<Vec<SessionEntry>, StorageError> {
        let raw = self.read_log_raw(id)?;
        // One line per entry at most, so the line count is the right
        // reservation: without it this regrows and memmoves its way up on
        // every rebuild of a long session.
        let mut out = Vec::with_capacity(raw.lines().count());
        Self::parse_log(id, &raw, |_, e| out.push(e))?;
        Ok(out)
    }

    /// Rename a session. A title the user typed is theirs to keep, so this
    /// also ends automatic titling — including when they happen to type the
    /// placeholder text itself.
    pub fn rename(&self, id: &str, title: &str) -> Result<SessionMeta, StorageError> {
        self.update_meta(id, |meta| {
            meta.title = title.to_string();
            meta.auto_titled = false;
            true
        })
    }

    /// Give an unnamed session a title derived from its first message. Does
    /// nothing once the session has a title — whether the user chose it or
    /// an earlier message supplied it. The flag is cleared here as well as
    /// in `rename`, or every follow-up message would rename the task and a
    /// long conversation would end up called "yes".
    pub fn auto_title(&self, id: &str, title: &str) -> Result<(), StorageError> {
        self.update_meta(id, |meta| {
            if !meta.auto_titled || title.is_empty() {
                return false;
            }
            meta.title = title.to_string();
            meta.auto_titled = false;
            true
        })?;
        Ok(())
    }

    pub fn set_status(&self, id: &str, status: SessionStatus) -> Result<SessionMeta, StorageError> {
        self.update_meta(id, |meta| {
            meta.status = status;
            true
        })
    }

    /// Session ids are DATA — every command takes one over IPC and joins
    /// it onto the data root — so each entry point gates them through the
    /// shared plain-name rule before any path is formed. Unchecked,
    /// delete("..") removed the whole data root and reported success
    /// (fix-round review: the third id kind to repeat the hole the shared
    /// gate exists to stop).
    fn checked_id(id: &str) -> Result<(), StorageError> {
        if crate::storage::is_plain_name(id) {
            Ok(())
        } else {
            Err(StorageError::InvalidId(id.to_string()))
        }
    }

    /// Delete the session directory from disk (the sidebar delete).
    pub fn delete(&self, id: &str) -> Result<(), StorageError> {
        Self::checked_id(id)?;
        let dir = self.root.session_dir(id);
        if !dir.exists() {
            return Err(StorageError::NotFound(id.to_string()));
        }
        fs::remove_dir_all(dir)?;
        Ok(())
    }

    /// At launch, when no run can be live: every task still marked
    /// `running` was cut off, and reads as interrupted from now on. A
    /// bookkeeping write like `move_tasks`, with its rule: neither the
    /// format stamp nor `updated_at` changes, and a task that cannot be
    /// written is logged and skipped, never a stop. Returns how many
    /// were marked.
    pub fn interrupt_cut_off_runs(&self) -> Result<usize, StorageError> {
        let lock = std::sync::Arc::clone(&self.meta_lock);
        let _guard = lock.lock().unwrap_or_else(|p| p.into_inner());
        let mut marked = 0;
        for meta in self.list()? {
            if meta.status != SessionStatus::Running {
                continue;
            }
            let written = self.load_meta_raw(&meta.id).and_then(|mut raw| {
                raw.status = SessionStatus::Interrupted;
                crate::storage::write_json_atomic(&self.meta_path(&raw.id), &raw)
            });
            match written {
                Ok(()) => marked += 1,
                Err(e) => {
                    tracing::warn!(session = %meta.id, error = %e, "a cut-off run could not be marked interrupted");
                }
            }
        }
        Ok(marked)
    }

    /// Move every task `select` picks to profile `to`. Each task keeps its
    /// place in Recents: removing a profile (or adopting tasks whose
    /// profile vanished) is bookkeeping, not activity, so `updated_at`
    /// is deliberately left alone — re-stamping thirty tasks at once
    /// would scramble the sidebar's order. The meta lock is held for the
    /// whole pass, so the set moved is the set that was counted. A task
    /// that cannot be written is skipped, not a stop (fix-round review:
    /// stopping at the first one put a permanently bad task first on
    /// every retry, so the rest could never move); everything else
    /// moves, and the error names what did not so the caller can keep
    /// whatever it was about to remove.
    pub fn move_tasks(
        &self,
        select: impl Fn(&SessionMeta) -> bool,
        to: &str,
    ) -> Result<usize, StorageError> {
        let lock = std::sync::Arc::clone(&self.meta_lock);
        let _guard = lock.lock().unwrap_or_else(|p| p.into_inner());
        let chosen: Vec<SessionMeta> = self.list()?.into_iter().filter(|m| select(m)).collect();
        let mut moved = 0;
        let mut first_failure: Option<(String, StorageError)> = None;
        let mut failed = 0;
        for meta in &chosen {
            // Raw load, raw save: neither the format stamp nor updated_at
            // is this path's to change.
            let written = self.load_meta_raw(&meta.id).and_then(|mut raw| {
                raw.profile_id = to.to_string();
                crate::storage::write_json_atomic(&self.meta_path(&raw.id), &raw)
            });
            match written {
                Ok(()) => moved += 1,
                Err(e) => {
                    failed += 1;
                    if first_failure.is_none() {
                        first_failure = Some((meta.title.clone(), e));
                    }
                }
            }
        }
        match first_failure {
            None => Ok(moved),
            Some((title, source)) => Err(StorageError::MoveIncomplete {
                moved,
                total: chosen.len(),
                failed,
                title,
                source: Box::new(source),
            }),
        }
    }

    /// Whether a task is blank: never sent a message. Only such a task
    /// still wears [`DEFAULT_TITLE`] with `auto_titled` set (the first
    /// message retitles it; a user's own title clears the flag), is not a
    /// branch (a branch holds copied history), and has no conversation in
    /// its log — bookkeeping events alone do not make a task lived-in.
    /// Attached folders, the permission mode, and the model deliberately
    /// do NOT count (user ruling, 2026-08-27): they are metadata a
    /// recycled blank must shed, or a folder chosen for an abandoned task
    /// would ride into the next one unnoticed. The title check comes
    /// first so only tasks still called "New task" have their log read.
    pub fn is_blank(&self, meta: &SessionMeta) -> Result<bool, StorageError> {
        if meta.title != DEFAULT_TITLE || !meta.auto_titled || meta.parent_session_id.is_some() {
            return Ok(false);
        }
        let entries = self.entries(&meta.id)?;
        Ok(entries
            .iter()
            .all(|e| matches!(e, SessionEntry::Event { .. })))
    }

    /// Every blank task, newest first — in ANY profile: scoped to one, a
    /// blank left under another profile stayed in the All-profiles view
    /// as exactly the orphan New task exists to remove (live run,
    /// 2026-08-28). A task whose log cannot be read is NOT blank: skipped
    /// with a warning, never an error — this feeds New task, the only way
    /// to start any task, and one torn log must not brick it (fix-round
    /// review).
    pub fn blank_sessions(&self) -> Result<Vec<SessionMeta>, StorageError> {
        let mut out = Vec::new();
        for meta in self.list()? {
            match self.is_blank(&meta) {
                Ok(true) => out.push(meta),
                Ok(false) => {}
                Err(e) => tracing::warn!(
                    session = %meta.id,
                    error = %e,
                    "a task whose log cannot be read is not treated as blank"
                ),
            }
        }
        out.sort_by_key(|m| std::cmp::Reverse(m.created_at));
        Ok(out)
    }

    /// Remove a task only if it is still blank at the moment of removal,
    /// judged under the appender's lock so a message cannot land between
    /// the check and the deletion — the sweep used to trust a judgement
    /// made back in `blank_sessions`, outside any lock (fix-round
    /// review). Returns whether it was removed; an unreadable log is not
    /// blank, so such a task is left alone.
    pub fn delete_if_blank(&self, id: &str) -> Result<bool, StorageError> {
        let lock = std::sync::Arc::clone(&self.log_lock);
        let _no_appends = lock.lock().unwrap_or_else(|p| p.into_inner());
        let meta = self.load_meta(id)?;
        if !self.is_blank(&meta)? {
            return Ok(false);
        }
        self.delete(id)?;
        Ok(true)
    }

    /// New task. The newest blank — in any profile; it holds nothing, so
    /// nothing crosses over — is made fresh again under its own id in the
    /// active profile, else a new session is created — and only THEN are
    /// the other blanks swept, each re-judged under the lock and
    /// each failure logged and skipped: nothing is removed unless the
    /// fresh task exists, and New task never fails over a task it was
    /// merely tidying (fix-round review: the sweep ran first, so a
    /// failing recycle destroyed the extras and produced nothing). A
    /// blank that stopped being blank between the listing and the
    /// recycle is left as the lived-in task it became, and a new session
    /// is created instead. Returns the fresh task and the ids swept.
    pub fn fresh_task(
        &self,
        profile_id: &str,
        title: &str,
        permission_mode: PermissionMode,
        model_id: Option<&str>,
        project_id: Option<String>,
        session_grants: Vec<String>,
    ) -> Result<(SessionMeta, Vec<String>), StorageError> {
        let mut blanks = self.blank_sessions()?.into_iter();
        let session = match blanks.next() {
            Some(blank) => match self.recycle(
                &blank.id,
                title,
                profile_id,
                permission_mode,
                model_id,
                project_id.clone(),
                session_grants.clone(),
            ) {
                Ok(meta) => meta,
                // Whatever stopped the recycle — the blank turned lived-in,
                // its directory unwritable, its log gone — a new task is
                // made instead and the blank left where it is. Failing
                // here bricked New task for the profile: the same blank
                // was picked on every click (second fix round).
                Err(e) => {
                    if !matches!(e, StorageError::NotBlank(_)) {
                        tracing::warn!(
                            session = %blank.id,
                            error = %e,
                            "could not recycle the blank task; creating a new one"
                        );
                    }
                    self.create(
                        title,
                        profile_id,
                        permission_mode,
                        model_id,
                        project_id,
                        session_grants,
                    )?
                }
            },
            None => self.create(
                title,
                profile_id,
                permission_mode,
                model_id,
                project_id,
                session_grants,
            )?,
        };
        let mut swept = Vec::new();
        for extra in blanks {
            if extra.id == session.id {
                continue;
            }
            match self.delete_if_blank(&extra.id) {
                Ok(true) => swept.push(extra.id),
                Ok(false) => {}
                Err(e) => tracing::warn!(
                    session = %extra.id,
                    error = %e,
                    "could not sweep a blank task; left in place"
                ),
            }
        }
        Ok((session, swept))
    }

    /// Make a blank task fresh again under the SAME id: everything `create`
    /// would set is set anew — title, mode, model, project, and folders
    /// replaced wholesale, the log emptied, the clock restarted — so
    /// nothing set on the abandoned blank carries over. The id is kept on
    /// purpose: the open view, and any text typed into its composer (the
    /// frontend keys drafts by id), stays put. Refused for anything that
    /// is not blank ([`StorageError::NotBlank`]): a lived-in task is never
    /// emptied by this path. The blank check and the reset happen under
    /// the appender's lock, so a message cannot slip in between them.
    #[allow(clippy::too_many_arguments)]
    pub fn recycle(
        &self,
        id: &str,
        title: &str,
        profile_id: &str,
        permission_mode: PermissionMode,
        model_id: Option<&str>,
        project_id: Option<String>,
        session_grants: Vec<String>,
    ) -> Result<SessionMeta, StorageError> {
        let lock = std::sync::Arc::clone(&self.log_lock);
        let _no_appends = lock.lock().unwrap_or_else(|p| p.into_inner());
        let current = self.load_meta(id)?;
        if !self.is_blank(&current)? {
            return Err(StorageError::NotBlank(id.to_string()));
        }
        // The log first: empty of conversation by the check above, it
        // loses only bookkeeping events, so a failure here leaves the
        // blank exactly as it was. The meta only after — written first,
        // a failed log write left a blank wearing another project's
        // folders (third round).
        fs::write(self.log_path(id), b"")?;
        let meta = self.update_meta(id, |m| {
            m.title = title.to_string();
            m.profile_id = profile_id.to_string();
            m.project_id = project_id.clone();
            m.parent_session_id = None;
            m.branch_entry_id = None;
            m.auto_titled = true;
            m.status = SessionStatus::Idle;
            m.permission_mode = permission_mode;
            m.model_id = model_id.map(str::to_string);
            m.session_grants = session_grants.clone();
            m.search_provider_id = None;
            m.created_at = now_ms();
            true
        })?;
        Ok(meta)
    }

    /// Branch: copy history up to and including `entry_id` into a new
    /// session that records its parent. If the branch point is an assistant
    /// entry with tool calls, the bookkeeping entries that belong to those
    /// calls (tool results, approval request/decision) are carried along so
    /// the copied log replays to a valid wire history. A cut whose copy
    /// would wake up waiting — a parked card, a call without a result — is
    /// refused ([`StorageError::BranchUnsettled`]): only completed turns
    /// are branch points. Records of the parent's other cuts are NOT
    /// copied; the backup units the copied approvals reference ARE. The
    /// parent's log gains a `branch_created` event recording the cut
    /// (best-effort — the child is already complete when it is written).
    ///
    /// The copied decisions include `remember: true` ones, and the child's
    /// runtime re-arms its "always allow" rules from them — deliberate
    /// (user ruling, 2026-08-23): a branch pivots from the cut onwards and
    /// does not re-litigate decisions made before it, the same principle
    /// as the copied `session_grants` below.
    pub fn branch(
        &self,
        parent_id: &str,
        entry_id: &str,
        title: &str,
    ) -> Result<SessionMeta, StorageError> {
        // RAW: the child's disk stamp must be the parent's true stamp —
        // the copied entries are the parent's format, and copying the
        // clamped view would launder a newer stamp (tenth round).
        let parent_meta = self.load_meta_raw(parent_id)?;
        // ONE read of the parent log: the raw lines are what gets COPIED
        // (re-serializing through this build's schema silently rewrote
        // newer-format entries while the inherited stamp kept vouching
        // for them — eleventh round), and the parsed entries that drive
        // the cut logic come from those SAME lines, so the two index
        // spaces cannot desynchronize under a concurrent append (twelfth
        // round: a second read could see more lines than the first and
        // index out of bounds, or copy a torn fragment into the child).
        // parse_log() is the single definition of what a log line means —
        // missing log, torn final line, blank lines, corruption — so a
        // branch can never read the parent by a different rule than the
        // transcript does. Both halves come from ONE read, so the raw and
        // parsed index spaces cannot desynchronize under a concurrent
        // append (twelfth round).
        let raw = self.read_log_raw(parent_id)?;
        let mut raw_lines: Vec<&str> = Vec::new();
        let mut entries: Vec<SessionEntry> = Vec::new();
        Self::parse_log(parent_id, &raw, |line, e| {
            raw_lines.push(line);
            entries.push(e);
        })?;

        let cut = entries
            .iter()
            .position(|e| e.id() == Some(entry_id))
            .ok_or_else(|| StorageError::EntryNotFound(entry_id.to_string()))?;

        // The prefix, minus records of the parent's OTHER cuts: a sibling's
        // branch_created inside the child would claim a branch that never
        // happened there (first Opus review round).
        let mut copied: Vec<usize> = (0..=cut)
            .filter(|&i| {
                !matches!(&entries[i], SessionEntry::Event { kind, .. } if kind == "branch_created")
            })
            .collect();

        // Carry trailing bookkeeping tied to the branch-point entry's calls.
        if let SessionEntry::Assistant { tool_calls, .. } = &entries[cut] {
            let call_ids: Vec<&str> = tool_calls.iter().map(|c| c.id.as_str()).collect();
            if !call_ids.is_empty() {
                for (offset, e) in entries[cut + 1..].iter().enumerate() {
                    let belongs = match e {
                        SessionEntry::Tool { call_id, .. } => call_ids.contains(&call_id.as_str()),
                        SessionEntry::ApprovalRequest { call_id, .. } => {
                            call_ids.contains(&call_id.as_str())
                        }
                        SessionEntry::ApprovalDecision { .. } => true, // follows its request
                        // Neither an event nor a queued user message ends
                        // the turn's bookkeeping window. An event is the
                        // parent's own history (a branch cut elsewhere,
                        // written while this turn sat parked); a user
                        // message typed while the card was up is the
                        // parent's NEXT exchange. Both are read past and
                        // neither is carried — the window ends at the next
                        // assistant turn, which is also what keeps a later
                        // turn's reused call id from claiming this one's
                        // bookkeeping.
                        SessionEntry::Event { .. } | SessionEntry::User { .. } => continue,
                        _ => false,
                    };
                    if belongs {
                        copied.push(cut + 1 + offset);
                    } else {
                        break;
                    }
                }
            }
        }

        // Only completed turns are branch points: a cut whose copy would
        // wake up waiting — an open card, a decided-but-unexecuted call, a
        // call with no result — would put the SAME undecided action live
        // in two sessions over the same folders, and deciding it in one
        // falsifies the card still showing in the other (live run of
        // 2026-08-23). The judge is replay() over exactly the entries the
        // child would hold — the ONE definition of what a log wakes up as
        // — not a parallel re-derivation here: the first version of this
        // check re-derived it and had three holes (a queued user message
        // read as a barrier, duplicate call ids vouching for each other,
        // and user-entry cuts skipping the check entirely; first Opus
        // review round). Refused before anything is created.
        //
        // First, the same judge decides what the cut reply never saw: a
        // message queued while that reply streamed sits BEFORE it in the
        // log, but its `answers_through` marker says the request did not
        // contain it. Like a message typed while a card was up, it is the
        // parent's next exchange and stays there — copied, it would wake
        // the child with a message the cut reply never answered. The cut
        // entry itself is never dropped.
        // Only a cut at a reply has messages the reply never saw; a cut
        // at a user message keeps every message before it (the first
        // version dropped them — queueing unit review). One clone and
        // one replay on every path: dropping user messages cannot change
        // what the child wakes up as (pending and unresolved calls come
        // from steps, results, and cards alone), so the copy is filtered
        // in place and the first judgement stands.
        let mut child_entries: Vec<SessionEntry> =
            copied.iter().map(|&i| entries[i].clone()).collect();
        let woken = crate::storage::replay::replay(&child_entries);
        if matches!(entries[cut], SessionEntry::Assistant { .. })
            && !woken.unanswered_users.is_empty()
        {
            let unseen = |e: &SessionEntry| matches!(e, SessionEntry::User { id, .. } if woken.unanswered_users.contains(id));
            copied.retain(|&i| !unseen(&entries[i]));
            child_entries.retain(|e| !unseen(e));
        }
        if woken.pending.is_some() || !woken.unresolved_calls.is_empty() {
            return Err(StorageError::BranchUnsettled(entry_id.to_string()));
        }

        let meta = SessionMeta {
            id: new_id(),
            // The copied entries are the PARENT's format, so the stamp is
            // too — stamping this build's constant would let the stamp
            // vouch for entries it cannot (the whole-log invariant).
            format_version: parent_meta.format_version,
            title: title.to_string(),
            profile_id: parent_meta.profile_id.clone(),
            project_id: parent_meta.project_id.clone(),
            parent_session_id: Some(parent_id.to_string()),
            branch_entry_id: Some(entry_id.to_string()),
            // A branch is given its title at creation, not derived later.
            auto_titled: false,
            status: SessionStatus::Idle,
            permission_mode: parent_meta.permission_mode,
            model_id: parent_meta.model_id.clone(),
            // The copied transcript was produced with the parent's folder
            // access; a branch that couldn't see those folders would replay
            // work it can no longer continue.
            session_grants: parent_meta.session_grants.clone(),
            search_provider_id: parent_meta.search_provider_id.clone(),
            created_at: now_ms(),
            updated_at: now_ms(),
        };
        let dir = self.root.session_dir(&meta.id);
        fs::create_dir_all(&dir)?;
        self.save_meta(&meta)?;

        let mut buf = Vec::new();
        for i in copied {
            buf.extend(raw_lines[i].as_bytes());
            buf.push(b'\n');
        }
        fs::write(self.log_path(&meta.id), buf)?;

        // The backups the copied history references ride along, and so
        // does the index that says what those bytes ARE (user ruling,
        // 2026-08-23: a branch keeps what its past promised — the same
        // principle as the copied session_grants and remembered
        // approvals). Without the index, the child's next mutation of an
        // already-baselined file would mint a fresh "baseline" from
        // agent-written content, and a proceed-without-backup record would
        // stop forcing the override card; a carried record naming a unit
        // that is gone degrades exactly like the already-modeled
        // backups-cleared state. Units go through the backup module's own
        // clone_dir — clonefile-instant on APFS, budget-bounded elsewhere
        // — after the second Opus round showed the first carry's per-file
        // hard links walking huge shell units one link at a time,
        // double-counting in Settings, and bumping source ctimes the
        // legacy GC ages by. Best-effort like the cut record below: a unit
        // the retention GC already removed is simply not there to carry.
        let parent_dir = self.root.session_dir(parent_id);
        let child_dir = self.root.session_dir(&meta.id);
        let index_src = parent_dir.join("backup-index.json");
        if index_src.exists()
            && let Err(err) = fs::copy(&index_src, child_dir.join("backup-index.json"))
        {
            tracing::warn!(
                session = %meta.id,
                error = %err,
                "branch created, but the backup index could not be carried"
            );
        }
        let parent_backups = parent_dir.join("backups");
        let child_backups = child_dir.join("backups");
        let mut seen_units: Vec<&str> = Vec::new();
        // One byte budget across the whole carry, as for one tree clone;
        // only the non-clonefile fallback spends it.
        let mut budget = crate::sandbox::backup::FALLBACK_COPY_CAP;
        for e in &child_entries {
            if let SessionEntry::ApprovalRequest {
                backup_id: Some(id),
                ..
            } = e
            {
                if seen_units.contains(&id.as_str()) {
                    continue;
                }
                seen_units.push(id);
                // The id is DATA from a log line, joined onto two session
                // paths: only a plain name may pass. "..", a separator, or
                // an absolute path would walk out of the backups folders —
                // unchecked, ".." resolved to the parent's whole session
                // dir and the copy fallback overwrote the child's fresh
                // meta and log with the parent's (second Opus round).
                if !crate::storage::is_plain_name(id) {
                    tracing::warn!(
                        session = %meta.id,
                        backup = %id,
                        "branch created, but a malformed backup id was not carried"
                    );
                    continue;
                }
                let src = parent_backups.join(id);
                if !src.exists() {
                    continue;
                }
                let dest = child_backups.join(id);
                let carried = fs::create_dir_all(&child_backups)
                    .map_err(|e| e.to_string())
                    .and_then(|()| crate::sandbox::backup::clone_dir(&src, &dest, &mut budget));
                if let Err(err) = carried {
                    // No partial residue: a half-carried unit reads as a
                    // complete snapshot in "Show file backups". clone_tree
                    // removes its partial tree for the same reason.
                    let _ = fs::remove_dir_all(&dest);
                    tracing::warn!(
                        session = %meta.id,
                        backup = %id,
                        error = %err,
                        "branch created, but a referenced backup could not be carried"
                    );
                }
            }
        }

        // The parent's own record of the cut — the log is the record of
        // what happened, and a branch happened here. Best-effort: the
        // child is complete at this point, and failing the whole call for
        // its bookkeeping would invite a retry that creates a second child.
        let event = SessionEntry::Event {
            kind: "branch_created".into(),
            ts: now_ms(),
            data: serde_json::json!({
                "child_id": meta.id,
                "entry_id": entry_id,
                "title": title,
            }),
        };
        if let Err(e) = self.append(parent_id, &event) {
            tracing::warn!(
                session = parent_id,
                error = %e,
                "branch created, but the parent log could not record it"
            );
        }

        // The disk keeps the raw inherited stamp; the caller, like every
        // reader, sees the clamped view.
        let mut meta = meta;
        Self::clamp_stamp(&mut meta);
        Ok(meta)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tempfile::TempDir;

    fn store() -> (TempDir, SessionStore) {
        let tmp = TempDir::new().unwrap();
        let s = SessionStore::new(DataRoot::at(tmp.path().into()));
        (tmp, s)
    }

    /// Stamp a session's on-disk meta.json directly, bypassing every
    /// store API — "a newer dev build wrote this". One definition: a
    /// drifted hand copy that wrote to the wrong path would leave its
    /// test silently non-discriminating (eleventh round).
    fn stamp_on_disk(store: &SessionStore, id: &str, v: u32) {
        let path = store.meta_path(id);
        let mut raw: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        raw["format_version"] = json!(v);
        std::fs::write(&path, serde_json::to_vec(&raw).unwrap()).unwrap();
    }

    /// The raw on-disk stamp, read past every clamped view.
    fn disk_stamp(store: &SessionStore, id: &str) -> serde_json::Value {
        let path = store.meta_path(id);
        let raw: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        raw["format_version"].clone()
    }

    /// The release compatibility contract (2026-08-11): every new session
    /// is stamped with the format that wrote it, and a pre-versioned meta
    /// (an unreleased dev build's, no field) reads as 0 — from v1.0 on,
    /// migrations key on this number with a captured fixture per released
    /// format, never on inferring what an absent field meant.
    #[test]
    fn sessions_are_stamped_and_old_metas_read_as_preversioned() {
        let (_tmp, store) = store();
        let meta = store
            .create(
                "t",
                "p",
                PermissionMode::AskEveryTime,
                Some("m"),
                None,
                Vec::new(),
            )
            .unwrap();
        assert_eq!(meta.format_version, SESSION_FORMAT_VERSION);
        assert_eq!(
            SESSION_FORMAT_VERSION, 0,
            "pre-release builds stamp 0 — flipping this to 1 is the v1.0 \
             release act, and the flip must update this assertion \
             deliberately, bring the whole-log migration contract, revisit \
             EVERY clamp_stamp call site (a future stamp becomes a refusal, \
             not a silent downgrade — load_meta, BOTH of update_meta's \
             (the view handed to the closure and the meta returned), and \
             branch()'s child meta; hardening only the load_meta one leaves \
             set_status and rename deciding on a downgraded stamp), audit \
             branch() with a 0-stamped-parent fixture, and add an explicit \
             restamp store method — update_meta deliberately discards \
             format_version writes, so no restamp path exists until the \
             migration builds its own"
        );

        let old: SessionMeta = serde_json::from_value(json!({
            "id": "S1",
            "title": "t",
            "profile_id": "p",
            "status": "idle",
            "permission_mode": meta.permission_mode,
            "model_label": "m",
            "created_at": 1,
            "updated_at": 1,
        }))
        .unwrap();
        assert_eq!(old.format_version, 0, "pre-versioned dev metas read as 0");
        assert_eq!(
            old.model_id, None,
            "a task file from before model ids has no model"
        );
    }

    /// Ninth round: interim dev builds stamped 1 before the constant went
    /// back to 0. A stamp NEWER than the running build's format is by
    /// definition another dev build's — pre-release it reads as
    /// pre-versioned, or the stamp would vouch for entries this build
    /// cannot (and at v1.0, migration keyed on the stamp would skip those
    /// mixed logs entirely).
    #[test]
    fn a_future_stamp_reads_as_preversioned() {
        let (_tmp, store) = store();
        let meta = store
            .create(
                "t",
                "p",
                PermissionMode::AskEveryTime,
                Some("m"),
                None,
                Vec::new(),
            )
            .unwrap();

        // Hand the on-disk meta a stamp from a newer dev build; every
        // read goes through load_meta, so the clamp is what all callers
        // see.
        stamp_on_disk(&store, &meta.id, SESSION_FORMAT_VERSION + 1);

        assert_eq!(
            store.load_meta(&meta.id).unwrap().format_version,
            0,
            "a stamp newer than this build's format is another dev build's"
        );
    }

    /// Eleventh round: the child's stamp vouches for the child's BYTES,
    /// so branch must copy the parent's log lines verbatim — the old
    /// deserialize/re-serialize pass silently rewrote newer-format
    /// entries into this build's shape (dropping unknown fields) while
    /// the inherited raw stamp kept claiming the newer format.
    #[test]
    fn a_branch_keeps_newer_entry_bytes_verbatim() {
        let (_tmp, store) = store();
        let parent = store
            .create(
                "t",
                "p",
                PermissionMode::AskEveryTime,
                Some("m"),
                None,
                Vec::new(),
            )
            .unwrap();
        // A newer build wrote this entry: it carries a field this build's
        // schema does not know.
        let log = store.log_path(&parent.id);
        std::fs::write(
            &log,
            concat!(
                r#"{"t":"user","id":"u1","ts":1,"content":"hello","queued":false,"novel_field":"kept"}"#,
                "\n"
            ),
        )
        .unwrap();

        let child = store.branch(&parent.id, "u1", "b").unwrap();
        let child_log = std::fs::read_to_string(store.log_path(&child.id)).unwrap();
        assert!(
            child_log.contains("novel_field"),
            "the copied bytes are the parent's, unknown fields included: {child_log}"
        );
    }

    /// Twelfth round: a missing parent log surfaces as NotFound from
    /// branch(), the shape entries() always mapped it to — the raw read
    /// leaked a bare io::Error past callers matching on NotFound.
    #[test]
    fn branching_a_logless_session_says_not_found() {
        let (_tmp, store) = store();
        let parent = store
            .create(
                "t",
                "p",
                PermissionMode::AskEveryTime,
                Some("m"),
                None,
                Vec::new(),
            )
            .unwrap();
        std::fs::remove_file(store.log_path(&parent.id)).unwrap();
        assert!(matches!(
            store.branch(&parent.id, "u1", "b"),
            Err(StorageError::NotFound(_))
        ));
    }

    /// Reviewer reproduction (2026-08-13, fifteenth round): a field that
    /// changed shape between builds made every session written by the
    /// older one unreadable — one unparseable line fails the whole log, so
    /// the transcript, the parked card and branching all error out and the
    /// user's natural response is to delete a log that was never damaged.
    /// The field is gone now; what this pins is that its absence is
    /// TOLERANT, in both shapes it ever had.
    #[test]
    fn log_lines_from_older_builds_still_parse() {
        for legacy in [
            r#"{"t":"approval_request","id":"r1","ts":1,"call_id":"c1","tool":"write_file","summary":"s","risk":"write","backup_created":true}"#,
            r#"{"t":"approval_request","id":"r1","ts":1,"call_id":"c1","tool":"write_file","summary":"s","risk":"write","backup_created":"/Users/x/notes.md"}"#,
        ] {
            let parsed = serde_json::from_str::<SessionEntry>(legacy);
            assert!(
                parsed.is_ok(),
                "a log line from an older build must still open: {:?}",
                parsed.err()
            );
        }
    }

    /// Reviewer reproduction (2026-08-12, thirteenth round): every read
    /// failure of the log was reported as "session not found". A session
    /// whose log is intact but momentarily unreadable then looks deleted —
    /// and the natural response, deleting it and starting over, destroys a
    /// log that was never lost.
    #[test]
    fn an_unreadable_log_is_not_reported_as_a_missing_session() {
        let (_tmp, store) = store();
        let s = store
            .create(
                "t",
                "p",
                PermissionMode::AskEveryTime,
                Some("m"),
                None,
                Vec::new(),
            )
            .unwrap();
        // Present, non-empty, and unreadable as a file.
        let log = store.log_path(&s.id);
        std::fs::remove_file(&log).unwrap();
        std::fs::create_dir(&log).unwrap();

        let err = store.entries(&s.id).unwrap_err();
        assert!(
            !matches!(err, StorageError::NotFound(_)),
            "an unreadable log is not a missing session: {err}"
        );
        // branch() reads through the same definition, so it agrees.
        let err = store.branch(&s.id, "u1", "b").unwrap_err();
        assert!(
            !matches!(err, StorageError::NotFound(_)),
            "branch must not call it missing either: {err}"
        );
    }

    /// Tenth round: the clamp is a READ-side view. The write path must
    /// never launder a newer stamp into 0 — update_meta's load-modify-save
    /// used to persist the clamped view, destroying on disk the very
    /// evidence the v1.0 flip's refusal will need.
    #[test]
    fn an_update_never_launders_a_newer_stamp() {
        let (_tmp, store) = store();
        let meta = store
            .create(
                "t",
                "p",
                PermissionMode::AskEveryTime,
                Some("m"),
                None,
                Vec::new(),
            )
            .unwrap();
        stamp_on_disk(&store, &meta.id, SESSION_FORMAT_VERSION + 1);

        // An unrelated meta touch (a rename) must not rewrite the stamp —
        // and the closure is a caller-side consumer, so it sees the same
        // clamped view every other reader is promised (eleventh round).
        let seen = store
            .update_meta(&meta.id, |m| {
                assert_eq!(
                    m.format_version, 0,
                    "the closure sees the read-side view, never the raw stamp"
                );
                m.title = "renamed".into();
                true
            })
            .unwrap();
        assert_eq!(seen.format_version, 0, "callers still see the clamped view");

        assert_eq!(
            disk_stamp(&store, &meta.id),
            json!(SESSION_FORMAT_VERSION + 1),
            "the disk keeps the newer build's stamp"
        );
    }

    /// Ninth/tenth round: a branch copies the parent's entries verbatim,
    /// so its meta must carry the PARENT's RAW format stamp, never this
    /// build's constant — the whole-log invariant says the stamp vouches
    /// for the entries, and the copied entries are the parent's format.
    /// A newer-build parent makes the test discriminating today: the
    /// child's disk stamp is the parent's raw stamp, while every reader
    /// of either sees the clamped view.
    #[test]
    fn a_branch_carries_its_parents_format_stamp() {
        let (_tmp, store) = store();
        let parent = store
            .create(
                "t",
                "p",
                PermissionMode::AskEveryTime,
                Some("m"),
                None,
                Vec::new(),
            )
            .unwrap();
        store
            .append(
                &parent.id,
                &SessionEntry::User {
                    id: "u1".into(),
                    ts: 1,
                    content: "hello".into(),
                    queued: false,
                    skill_hints: Default::default(),
                },
            )
            .unwrap();
        // The parent was written by a newer dev build.
        stamp_on_disk(&store, &parent.id, SESSION_FORMAT_VERSION + 1);

        let child = store.branch(&parent.id, "u1", "b").unwrap();
        assert_eq!(child.format_version, 0, "readers see the clamped view");
        assert_eq!(
            disk_stamp(&store, &child.id),
            json!(SESSION_FORMAT_VERSION + 1),
            "the copied entries are the parent's format, so the disk stamp is too"
        );
    }

    /// Reviewer reproduction (2026-08-09): the run loop settles status while
    /// the user attaches folders. Two unlocked load-modify-save cycles each
    /// saved a stale copy of meta.json, silently undoing the other's change
    /// — a detached folder came back, or an attach vanished.
    #[test]
    fn concurrent_meta_updates_do_not_lose_writes() {
        let (_tmp, store) = store();
        let meta = store
            .create(
                "t",
                "p",
                PermissionMode::AskEveryTime,
                Some("m"),
                None,
                Vec::new(),
            )
            .unwrap();

        let attacher = {
            let store = store.clone();
            let id = meta.id.clone();
            std::thread::spawn(move || {
                for i in 0..50 {
                    store
                        .update_meta(&id, |m| {
                            m.session_grants.push(format!("/f{i}"));
                            true
                        })
                        .unwrap();
                }
            })
        };
        let settler = {
            let store = store.clone();
            let id = meta.id.clone();
            std::thread::spawn(move || {
                for i in 0..50 {
                    let status = if i % 2 == 0 {
                        SessionStatus::Running
                    } else {
                        SessionStatus::Idle
                    };
                    store.set_status(&id, status).unwrap();
                }
            })
        };
        attacher.join().unwrap();
        settler.join().unwrap();

        let final_meta = store.load_meta(&meta.id).unwrap();
        assert_eq!(
            final_meta.session_grants.len(),
            50,
            "every attach must survive the race with status writes"
        );
        // The settler's last write is Idle, and no interleaving can revive
        // an older status: each locked update rereads the latest state.
        assert_eq!(final_meta.status, SessionStatus::Idle);
    }

    fn sample_entries() -> Vec<SessionEntry> {
        vec![
            SessionEntry::User {
                id: "u1".into(),
                ts: 1,
                content: "organize my folder".into(),
                queued: false,
                skill_hints: Default::default(),
            },
            SessionEntry::Assistant {
                id: "a1".into(),
                ts: 2,
                content: None,
                tool_calls: vec![ToolCall {
                    id: "call_1".into(),
                    name: "list_dir".into(),
                    arguments: json!({"path": "/g"}),
                }],
                model: "mock-model".into(),
                usage: Some(Usage {
                    input_tokens: 10,
                    output_tokens: 5,
                }),
                stop: Some(StopReason::ToolCalls),
                interrupted: false,
                thinking: None,
                thinking_ms: None,
                answers_through: None,
            },
            SessionEntry::ApprovalRequest {
                id: "apr1".into(),
                ts: 0,
                call_id: "call_1".into(),
                tool: "list_dir".into(),
                summary: "List /g".into(),
                risk: RiskTier::Read,
                paused_after: None,
                backup_id: None,
                backup_fresh: false,
                backup_error: None,
                backup_rearm: false,
                escalation: None,
                target_digest: None,
                trash_detail: None,
                can_remember: false,
                preview: None,
                paths: Vec::new(),
            },
            SessionEntry::ApprovalDecision {
                request_id: "apr1".into(),
                ts: 0,
                decision: ApprovalOutcome::Approved,
                message: None,
                remember: false,
            },
            SessionEntry::Tool {
                call_id: "call_1".into(),
                ts: 0,
                name: "list_dir".into(),
                status: ToolResultStatus::Ok,
                result: json!({"entries": ["a.txt"]}),
            },
            SessionEntry::Assistant {
                id: "a2".into(),
                ts: 3,
                content: Some("Done — one file found.".into()),
                tool_calls: vec![],
                model: "mock-model".into(),
                usage: None,
                stop: Some(StopReason::EndTurn),
                interrupted: false,
                thinking: None,
                thinking_ms: None,
                answers_through: None,
            },
            SessionEntry::Event {
                kind: "title_set".into(),
                ts: 0,
                data: json!({"title": "Organize folder"}),
            },
        ]
    }

    /// A destructive card's itemisation rides the approval entry through
    /// the log and back; an entry without it (every other card, and logs
    /// from before it existed) reads as none and writes no key.
    #[test]
    fn approval_request_round_trips_its_trash_detail() {
        use crate::tools::trash::{TrashItem, TrashItemKind};
        let entry = SessionEntry::ApprovalRequest {
            id: "apr9".into(),
            ts: 7,
            call_id: "d1".into(),
            tool: "delete_path".into(),
            summary: "Move old.md to Trash".into(),
            risk: RiskTier::Delete,
            paused_after: None,
            backup_id: None,
            backup_fresh: false,
            backup_error: None,
            backup_rearm: false,
            escalation: None,
            target_digest: None,
            trash_detail: Some(TrashDetail {
                items: vec![TrashItem {
                    path: "/g/old.md".into(),
                    kind: TrashItemKind::File,
                    bytes: Some(10),
                    items: None,
                    capped: false,
                }],
            }),
            can_remember: false,
            preview: None,
            paths: Vec::new(),
        };
        let line = serde_json::to_string(&entry).unwrap();
        assert!(
            line.contains(
                r#""trash_detail":{"items":[{"path":"/g/old.md","kind":"file","bytes":10}]}"#
            ),
            "{line}"
        );
        let back: SessionEntry = serde_json::from_str(&line).unwrap();
        assert_eq!(back, entry);

        let bare = sample_entries()
            .into_iter()
            .find(|e| matches!(e, SessionEntry::ApprovalRequest { .. }))
            .unwrap();
        let line = serde_json::to_string(&bare).unwrap();
        assert!(!line.contains("trash_detail"), "{line}");
        let back: SessionEntry = serde_json::from_str(&line).unwrap();
        assert_eq!(back, bare);
    }

    /// The narrow reader must agree with the full one, including about a
    /// torn final line — two readers of the same log drifting is the bug
    /// class the eleventh and twelfth rounds were spent on, so the
    /// agreement is asserted rather than assumed (twentieth round).
    #[test]
    fn the_newest_match_agrees_with_a_full_read() {
        let (_g, s) = store();
        let meta = s
            .create(
                "t",
                "profile-1",
                PermissionMode::AskEveryTime,
                Some("mock-model"),
                None,
                Vec::new(),
            )
            .unwrap();
        for content in ["first", "second", "third"] {
            s.append(
                &meta.id,
                &SessionEntry::User {
                    id: format!("u-{content}"),
                    ts: 1,
                    content: content.to_string(),
                    queued: false,
                    skill_hints: Default::default(),
                },
            )
            .unwrap();
        }
        let is_user = |e: &SessionEntry| matches!(e, SessionEntry::User { .. });
        let full_last = s.entries(&meta.id).unwrap().into_iter().rfind(is_user);
        assert_eq!(s.last_entry_matching(&meta.id, is_user).unwrap(), full_last);

        // A crash mid-append leaves a partial last line. Both readers drop
        // it and agree on the newest COMPLETE entry.
        let log = s.log_path(&meta.id);
        let mut raw = std::fs::read_to_string(&log).unwrap();
        raw.push_str("{\"t\":\"user\",\"id\":\"torn\"");
        std::fs::write(&log, raw).unwrap();
        let full_last = s.entries(&meta.id).unwrap().into_iter().rfind(is_user);
        assert_eq!(s.last_entry_matching(&meta.id, is_user).unwrap(), full_last);
        assert!(matches!(
            s.last_entry_matching(&meta.id, is_user).unwrap(),
            Some(SessionEntry::User { content, .. }) if content == "third"
        ));

        // Nothing matches: not an error, just no answer.
        assert_eq!(
            s.last_entry_matching(&meta.id, |e| matches!(e, SessionEntry::Assistant { .. }))
                .unwrap(),
            None
        );
    }

    /// A torn line that is NOT the last one is corruption to both readers.
    /// The narrow reader used to decide "last" over blank-filtered lines
    /// while the full one decides it over raw lines, so a torn line
    /// followed by a blank one was corruption to one and a droppable tail
    /// to the other — the drift the pair of them exists to avoid
    /// (twenty-first round).
    #[test]
    fn a_torn_line_before_a_blank_one_is_corrupt_to_both_readers() {
        let (_g, s) = store();
        let meta = s
            .create(
                "t",
                "profile-1",
                PermissionMode::AskEveryTime,
                Some("mock-model"),
                None,
                Vec::new(),
            )
            .unwrap();
        s.append(
            &meta.id,
            &SessionEntry::User {
                id: "u1".into(),
                ts: 1,
                content: "first".into(),
                queued: false,
                skill_hints: Default::default(),
            },
        )
        .unwrap();
        let log = s.log_path(&meta.id);
        let mut raw = std::fs::read_to_string(&log).unwrap();
        raw.push_str("{\"t\":\"user\",\"id\":\"torn\"\n\n");
        std::fs::write(&log, raw).unwrap();

        let full = s.entries(&meta.id);
        let narrow = s.last_entry_matching(&meta.id, |e| matches!(e, SessionEntry::User { .. }));
        assert!(
            matches!(full, Err(StorageError::Corrupt { .. })),
            "the full reader calls it corruption"
        );
        assert!(
            matches!(narrow, Err(StorageError::Corrupt { .. })),
            "and so must the narrow one"
        );
    }

    #[test]
    fn entries_round_trip_all_variants() {
        let (_g, s) = store();
        let meta = s
            .create(
                "t",
                "profile-1",
                PermissionMode::AskEveryTime,
                Some("mock-model"),
                None,
                Vec::new(),
            )
            .unwrap();
        for e in sample_entries() {
            s.append(&meta.id, &e).unwrap();
        }
        let back = s.entries(&meta.id).unwrap();
        assert_eq!(back, sample_entries());
    }

    #[test]
    fn a_step_logged_before_reasoning_existed_reads_with_none_and_a_reasoning_step_round_trips() {
        let old =
            r#"{"t":"assistant","id":"a1","ts":1,"content":"hi","model":"m","interrupted":false}"#;
        let e: SessionEntry = serde_json::from_str(old).unwrap();
        assert!(matches!(
            e,
            SessionEntry::Assistant {
                thinking: None,
                thinking_ms: None,
                ..
            }
        ));
        let without = serde_json::to_string(&e).unwrap();
        assert!(
            !without.contains("thinking"),
            "absent fields stay absent: {without}"
        );

        let with = SessionEntry::Assistant {
            id: "a2".into(),
            ts: 2,
            content: Some("Here.".into()),
            tool_calls: vec![],
            model: "m".into(),
            usage: None,
            stop: Some(StopReason::EndTurn),
            interrupted: false,
            thinking: Some("Let me see.".into()),
            thinking_ms: Some(1200),
            answers_through: None,
        };
        let line = serde_json::to_string(&with).unwrap();
        assert!(
            line.contains(r#""thinking":"Let me see.""#) && line.contains(r#""thinking_ms":1200"#),
            "{line}"
        );
        assert_eq!(serde_json::from_str::<SessionEntry>(&line).unwrap(), with);
    }

    /// Logs written before every entry type carried `ts` must keep loading:
    /// the field defaults to 0 rather than failing the whole session.
    #[test]
    fn pre_ts_log_lines_deserialize_with_default() {
        let old_lines = [
            r#"{"t":"tool","call_id":"c1","name":"list_dir","status":"ok","result":{}}"#,
            r#"{"t":"approval_request","id":"r1","call_id":"c1","tool":"list_dir","summary":"List /g","risk":"read"}"#,
            r#"{"t":"approval_decision","request_id":"r1","decision":"approved"}"#,
            r#"{"t":"event","kind":"title_set","data":{"title":"x"}}"#,
        ];
        for line in old_lines {
            let e: SessionEntry = serde_json::from_str(line).unwrap();
            let ts = match e {
                SessionEntry::Tool { ts, .. }
                | SessionEntry::ApprovalRequest { ts, .. }
                | SessionEntry::ApprovalDecision { ts, .. }
                | SessionEntry::Event { ts, .. } => ts,
                other => panic!("unexpected variant for {line}: {other:?}"),
            };
            assert_eq!(ts, 0, "missing ts must default, not error: {line}");
        }
    }

    #[test]
    fn torn_final_line_is_dropped_but_middle_corruption_errors() {
        let (_g, s) = store();
        let meta = s
            .create(
                "t",
                "p",
                PermissionMode::AskEveryTime,
                Some("m"),
                None,
                Vec::new(),
            )
            .unwrap();
        for e in sample_entries().into_iter().take(2) {
            s.append(&meta.id, &e).unwrap();
        }
        // Simulate a crash mid-append: torn, unterminated JSON at the tail.
        let log = s.data_root().session_dir(&meta.id).join("session.jsonl");
        let mut raw = std::fs::read_to_string(&log).unwrap();
        raw.push_str("{\"t\":\"assistant\",\"id\":\"a9\",\"ts\":9,\"mo");
        std::fs::write(&log, &raw).unwrap();
        let back = s.entries(&meta.id).unwrap();
        assert_eq!(back.len(), 2);

        // Corruption in the middle is a hard error.
        let mut lines: Vec<String> = raw.lines().map(String::from).collect();
        lines[0] = "{broken".into();
        lines.push("".into());
        std::fs::write(&log, lines.join("\n")).unwrap();
        assert!(matches!(
            s.entries(&meta.id),
            Err(StorageError::Corrupt { line: 1, .. })
        ));
    }

    /// A crash leaves a torn tail line; the next append must not fuse onto
    /// it, or that entry is silently lost and the log later unreadable.
    #[test]
    fn append_after_a_torn_line_does_not_fuse_entries() {
        let (_g, s) = store();
        let meta = s
            .create(
                "t",
                "p",
                PermissionMode::AskEveryTime,
                Some("m"),
                None,
                Vec::new(),
            )
            .unwrap();
        for e in sample_entries().into_iter().take(2) {
            s.append(&meta.id, &e).unwrap();
        }

        // Simulate the crash: an unterminated fragment at the tail.
        let log = s.data_root().session_dir(&meta.id).join("session.jsonl");
        let mut raw = std::fs::read_to_string(&log).unwrap();
        raw.push_str("{\"t\":\"assistant\",\"id\":\"a9\",\"ts\":9,\"mo");
        std::fs::write(&log, &raw).unwrap();

        // The next append repairs the newline first.
        let follow_up = SessionEntry::User {
            id: "u2".into(),
            ts: 10,
            content: "still here".into(),
            queued: false,
            skill_hints: Default::default(),
        };
        s.append(&meta.id, &follow_up).unwrap();

        let back = s.entries(&meta.id).unwrap();
        assert_eq!(back.len(), 3, "torn fragment dropped, new entry intact");
        assert_eq!(back.last().unwrap(), &follow_up);

        // And the log stays readable as more entries arrive.
        s.append(&meta.id, &sample_entries()[5]).unwrap();
        assert_eq!(s.entries(&meta.id).unwrap().len(), 4);
    }

    /// A session id is DATA — every command takes one over IPC and it is
    /// joined onto the data root. A hostile or corrupted ".." must not
    /// walk out of sessions/: unchecked, delete("..") removed the whole
    /// data root and returned Ok (fix-round review — the third id kind
    /// to repeat the hole the shared gate exists to stop).
    #[test]
    fn a_hostile_session_id_cannot_escape_the_sessions_folder() {
        let (_g, s) = store();
        std::fs::write(s.data_root().root().join("settings.json"), "{}").unwrap();
        let m = s
            .create(
                "t",
                "p",
                PermissionMode::AskEveryTime,
                Some("m"),
                None,
                Vec::new(),
            )
            .unwrap();

        assert!(s.delete("..").is_err());
        assert!(
            s.data_root().root().join("settings.json").exists(),
            "the data root survived the hostile delete"
        );
        assert!(s.load_meta(&m.id).is_ok(), "other sessions survived");
        assert!(s.load_meta("..").is_err());
        assert!(s.entries("../x").is_err());
        assert!(s.append("..", &sample_entries()[0]).is_err());
        assert!(
            !s.data_root().root().join("session.jsonl").exists(),
            "nothing was written outside sessions/"
        );
    }

    /// The seed grants a task is created with reach its meta on disk — a
    /// task born in a project starts with the project's folders. Asserted
    /// here so the parameter cannot silently revert to an empty vec while
    /// every test stays green (projects-unit review).
    #[test]
    fn create_seeds_the_session_grants() {
        let (_g, s) = store();
        let m = s
            .create(
                "t",
                "p",
                PermissionMode::AskEveryTime,
                Some("m"),
                Some("proj-1".into()),
                vec!["/g/reports".into(), "/g/data".into()],
            )
            .unwrap();
        assert_eq!(m.session_grants, ["/g/reports", "/g/data"]);
        assert_eq!(m.project_id.as_deref(), Some("proj-1"));
        let loaded = s.load_meta(&m.id).unwrap();
        assert_eq!(loaded.session_grants, ["/g/reports", "/g/data"]);
    }

    fn blank_in(s: &SessionStore, profile: &str) -> SessionMeta {
        s.create(
            DEFAULT_TITLE,
            profile,
            PermissionMode::AskEveryTime,
            Some("m"),
            None,
            vec![],
        )
        .unwrap()
    }

    fn user_entry(content: &str) -> SessionEntry {
        SessionEntry::User {
            id: new_id(),
            ts: 1,
            content: content.into(),
            queued: false,
            skill_hints: Default::default(),
        }
    }

    /// A task that has never been sent a message is blank; one message
    /// makes it lived-in for good.
    #[test]
    fn a_fresh_task_is_blank_until_its_first_message() {
        let (_g, s) = store();
        let m = blank_in(&s, "p");
        assert!(s.is_blank(&m).unwrap());
        s.append(&m.id, &user_entry("hello")).unwrap();
        let m = s.load_meta(&m.id).unwrap();
        assert!(!s.is_blank(&m).unwrap());
    }

    /// Metadata does not make a task lived-in — folders, mode, and model
    /// are exactly what a recycled blank must shed (user ruling,
    /// 2026-08-27) — but a user's own title does, even when it is the
    /// placeholder text, and so does a branch's link to its parent.
    #[test]
    fn folders_keep_a_task_blank_but_a_users_title_or_a_parent_does_not() {
        let (_g, s) = store();
        let m = blank_in(&s, "p");
        let m = s
            .update_meta(&m.id, |m| {
                m.session_grants.push("/g/reports".into());
                m.permission_mode = PermissionMode::AskToMakeChanges;
                m.model_id = Some("other".into());
                true
            })
            .unwrap();
        assert!(s.is_blank(&m).unwrap());
        // Bookkeeping alone is not a conversation.
        s.append(
            &m.id,
            &SessionEntry::Event {
                kind: "noted".into(),
                ts: 1,
                data: serde_json::Value::Null,
            },
        )
        .unwrap();
        assert!(s.is_blank(&m).unwrap());

        let named = s
            .update_meta(&m.id, |m| {
                m.title = DEFAULT_TITLE.into();
                m.auto_titled = false;
                true
            })
            .unwrap();
        assert!(!s.is_blank(&named).unwrap(), "a typed title is a choice");

        let b = blank_in(&s, "p");
        let b = s
            .update_meta(&b.id, |m| {
                m.parent_session_id = Some("parent".into());
                true
            })
            .unwrap();
        assert!(!s.is_blank(&b).unwrap(), "a branch holds history");
    }

    /// Recycling makes a blank fresh under the same id: everything set on
    /// it is replaced, its clock restarts, and its log is empty.
    #[test]
    fn recycling_a_blank_replaces_everything_but_its_id() {
        let (_g, s) = store();
        let m = s
            .create(
                DEFAULT_TITLE,
                "p",
                PermissionMode::AskEveryTime,
                Some("old-model"),
                Some("proj-a".into()),
                vec!["/g/a".into()],
            )
            .unwrap();
        s.update_meta(&m.id, |m| {
            m.session_grants.push("/g/stray".into());
            true
        })
        .unwrap();
        s.append(
            &m.id,
            &SessionEntry::Event {
                kind: "noted".into(),
                ts: 1,
                data: serde_json::Value::Null,
            },
        )
        .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(2));

        let fresh = s
            .recycle(
                &m.id,
                DEFAULT_TITLE,
                "p",
                PermissionMode::AskToMakeChanges,
                Some("new-model"),
                Some("proj-b".into()),
                vec!["/g/b".into()],
            )
            .unwrap();
        assert_eq!(fresh.id, m.id);
        assert_eq!(fresh.session_grants, ["/g/b"]);
        assert_eq!(fresh.project_id.as_deref(), Some("proj-b"));
        assert_eq!(fresh.model_id.as_deref(), Some("new-model"));
        assert_eq!(fresh.permission_mode, PermissionMode::AskToMakeChanges);
        assert!(fresh.auto_titled);
        assert!(fresh.created_at > m.created_at);
        assert!(s.entries(&m.id).unwrap().is_empty());
        let loaded = s.load_meta(&m.id).unwrap();
        assert_eq!(loaded.session_grants, ["/g/b"]);
        assert!(s.is_blank(&loaded).unwrap());
    }

    #[test]
    fn a_recycled_blank_drops_its_search_selection() {
        let (_g, s) = store();
        let m = blank_in(&s, "p");
        s.update_meta(&m.id, |m| {
            m.search_provider_id = Some("sp-1".into());
            true
        })
        .unwrap();
        let fresh = s
            .recycle(
                &m.id,
                DEFAULT_TITLE,
                "p",
                PermissionMode::AskToMakeChanges,
                Some("m"),
                None,
                vec![],
            )
            .unwrap();
        assert_eq!(fresh.search_provider_id, None);
        assert_eq!(s.load_meta(&m.id).unwrap().search_provider_id, None);
    }

    #[test]
    fn a_branch_keeps_the_parents_search_selection_and_model() {
        let (_g, s) = store();
        let parent = s
            .create(
                "parent",
                "p",
                PermissionMode::AskEveryTime,
                Some("model-7"),
                None,
                Vec::new(),
            )
            .unwrap();
        s.update_meta(&parent.id, |m| {
            m.search_provider_id = Some("sp-9".into());
            true
        })
        .unwrap();
        for e in sample_entries() {
            s.append(&parent.id, &e).unwrap();
        }
        let branch = s.branch(&parent.id, "a2", "parent — branch").unwrap();
        assert_eq!(branch.search_provider_id.as_deref(), Some("sp-9"));
        assert_eq!(branch.model_id.as_deref(), Some("model-7"));
        assert_eq!(
            s.load_meta(&branch.id)
                .unwrap()
                .search_provider_id
                .as_deref(),
            Some("sp-9")
        );
    }

    #[test]
    fn a_meta_without_a_search_selection_reads_as_search_off_and_writes_none() {
        let (_g, s) = store();
        let m = s
            .create(
                "t",
                "p",
                PermissionMode::AskEveryTime,
                Some("m"),
                None,
                Vec::new(),
            )
            .unwrap();
        assert_eq!(m.search_provider_id, None);
        let raw = std::fs::read_to_string(s.meta_path(&m.id)).unwrap();
        assert!(!raw.contains("search_provider_id"), "{raw}");
    }

    /// A lived-in task is never emptied by the recycle path.
    #[test]
    fn recycling_a_lived_in_task_is_refused() {
        let (_g, s) = store();
        let m = blank_in(&s, "p");
        s.append(&m.id, &user_entry("keep me")).unwrap();
        let err = s
            .recycle(
                &m.id,
                DEFAULT_TITLE,
                "p",
                PermissionMode::AskEveryTime,
                Some("m"),
                None,
                vec![],
            )
            .unwrap_err();
        assert!(matches!(err, StorageError::NotBlank(_)));
        assert_eq!(s.entries(&m.id).unwrap().len(), 1);
    }

    /// The sweep sees every blank, in any profile, newest first — a
    /// lived-in task never.
    #[test]
    fn blank_sessions_span_profiles_newest_first() {
        let (_g, s) = store();
        let older = blank_in(&s, "p");
        std::thread::sleep(std::time::Duration::from_millis(2));
        let elsewhere = blank_in(&s, "q");
        std::thread::sleep(std::time::Duration::from_millis(2));
        let newer = blank_in(&s, "p");
        let lived = blank_in(&s, "p");
        s.append(&lived.id, &user_entry("hi")).unwrap();
        let ids: Vec<String> = s
            .blank_sessions()
            .unwrap()
            .into_iter()
            .map(|m| m.id)
            .collect();
        assert_eq!(ids, [newer.id, elsewhere.id, older.id]);
    }

    /// Live run, 2026-08-28: a blank left under another profile showed in
    /// the All-profiles view beside the fresh one. New task recycles the
    /// newest blank wherever it is, into the active profile, and sweeps
    /// the rest.
    #[test]
    fn fresh_task_recycles_a_blank_from_another_profile() {
        let (_g, s) = store();
        let theirs = blank_in(&s, "q");
        std::thread::sleep(std::time::Duration::from_millis(2));
        let mine = blank_in(&s, "p");
        let (fresh, swept) = s
            .fresh_task(
                "q",
                DEFAULT_TITLE,
                PermissionMode::AskEveryTime,
                Some("m"),
                None,
                vec![],
            )
            .unwrap();
        assert_eq!(
            fresh.id, mine.id,
            "the newest blank, whichever profile it sat in"
        );
        assert_eq!(fresh.profile_id, "q", "now the active profile's");
        assert_eq!(swept, std::slice::from_ref(&theirs.id));
        assert_eq!(s.blank_sessions().unwrap().len(), 1);
    }

    /// Reviewer reproduction (fix-round, 2026-08-27): a blank whose log
    /// is unreadable bricked New task for the whole profile — the sweep
    /// propagated the read error. Unreadable is not blank: it is skipped
    /// with a warning, left alone, and the readable blank is still found.
    #[test]
    fn a_blank_with_an_unreadable_log_is_skipped_not_fatal() {
        let (_g, s) = store();
        let torn = blank_in(&s, "p");
        std::thread::sleep(std::time::Duration::from_millis(2));
        let fine = blank_in(&s, "p");
        std::fs::remove_file(s.log_path(&torn.id)).unwrap();
        let ids: Vec<String> = s
            .blank_sessions()
            .unwrap()
            .into_iter()
            .map(|m| m.id)
            .collect();
        assert_eq!(ids, [fine.id]);
        assert!(s.load_meta(&torn.id).is_ok(), "left alone, not swept");
    }

    /// Make a directory unwritable for a test, or say it cannot be: root
    /// (and mode-blind filesystems) ignore the bits, and a test that
    /// depended on them would then fail for its environment, not the code
    /// (fix-round review). Returns false when the probe write still
    /// succeeded — the caller returns early, inconclusive rather than red.
    pub(super) fn make_unwritable(dir: &std::path::Path) -> bool {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o555)).unwrap();
        let probe = dir.join(".probe");
        if std::fs::write(&probe, b"").is_ok() {
            let _ = std::fs::remove_file(&probe);
            restore_writable(dir);
            return false;
        }
        true
    }

    pub(super) fn restore_writable(dir: &std::path::Path) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// Reviewer reproduction (third round): recycle wrote the new meta
    /// before emptying the log, so a failure at the log write left a
    /// blank wearing another project's folders — and the fallback create
    /// then hid it. A failed recycle must leave the blank exactly as it
    /// was: the log goes first (it holds no conversation by the check
    /// that admitted it), the meta only after.
    #[test]
    fn a_failed_recycle_leaves_the_blank_as_it_was() {
        use std::os::unix::fs::PermissionsExt;
        let (_g, s) = store();
        let m = s
            .create(
                DEFAULT_TITLE,
                "p",
                PermissionMode::AskEveryTime,
                Some("m"),
                Some("client-a".into()),
                vec!["/g/client-a".into()],
            )
            .unwrap();
        let log = s.log_path(&m.id);
        std::fs::set_permissions(&log, std::fs::Permissions::from_mode(0o444)).unwrap();
        if std::fs::OpenOptions::new().write(true).open(&log).is_ok() {
            std::fs::set_permissions(&log, std::fs::Permissions::from_mode(0o644)).unwrap();
            return; // mode bits do not bind here; inconclusive
        }
        let result = s.recycle(
            &m.id,
            DEFAULT_TITLE,
            "p",
            PermissionMode::AskEveryTime,
            Some("m"),
            Some("client-b".into()),
            vec!["/g/client-b".into()],
        );
        std::fs::set_permissions(&log, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(
            result.is_err(),
            "the log write must fail for this test to mean anything"
        );
        let kept = s.load_meta(&m.id).unwrap();
        assert_eq!(kept.project_id.as_deref(), Some("client-a"));
        assert_eq!(kept.session_grants, ["/g/client-a"]);
    }

    /// Reviewer reproduction (second fix round): a recycle that fails for
    /// any reason but "no longer blank" used to fail New task outright —
    /// and the same blank was picked on every click, so the profile could
    /// never start a task again. It falls back to creating one; the
    /// damaged blank stays where it is.
    #[test]
    fn a_recycle_failure_falls_back_to_creating_a_task() {
        let (_g, s) = store();
        let older = blank_in(&s, "p");
        std::thread::sleep(std::time::Duration::from_millis(2));
        let newest = blank_in(&s, "p");
        let dir = s.root.session_dir(&newest.id);
        if !make_unwritable(&dir) {
            return; // cannot make the recycle fail here; inconclusive
        }
        let result = s.fresh_task(
            "p",
            DEFAULT_TITLE,
            PermissionMode::AskEveryTime,
            Some("m"),
            None,
            vec![],
        );
        restore_writable(&dir);
        let (fresh, swept) = result.expect("New task survives a recycle it could not perform");
        assert_ne!(fresh.id, newest.id, "a new task, not the damaged blank");
        assert!(
            s.load_meta(&newest.id).is_ok(),
            "the damaged blank is left in place"
        );
        assert_eq!(
            swept,
            std::slice::from_ref(&older.id),
            "the fresh task exists, so the rest is swept"
        );
    }

    /// Reviewer reproduction: the sweep ran before the recycle, so a
    /// recycle that failed had already destroyed the other blanks and
    /// produced no replacement. Nothing is swept unless a fresh task
    /// exists — so here neither the recycle (the newest blank's directory
    /// is unwritable) nor the fallback create (the sessions root is) can
    /// succeed, and the older blank must survive.
    #[test]
    fn nothing_is_swept_when_no_fresh_task_can_be_made() {
        let (_g, s) = store();
        let older = blank_in(&s, "p");
        std::thread::sleep(std::time::Duration::from_millis(2));
        let newest = blank_in(&s, "p");
        let dir = s.root.session_dir(&newest.id);
        let sessions = s.root.sessions_dir();
        if !make_unwritable(&dir) {
            return; // inconclusive here (see make_unwritable)
        }
        if !make_unwritable(&sessions) {
            restore_writable(&dir);
            return;
        }
        let result = s.fresh_task(
            "p",
            DEFAULT_TITLE,
            PermissionMode::AskEveryTime,
            Some("m"),
            None,
            vec![],
        );
        restore_writable(&sessions);
        restore_writable(&dir);
        assert!(result.is_err(), "nothing could be made fresh");
        assert!(
            s.load_meta(&older.id).is_ok(),
            "the older blank survives when nothing could be made fresh"
        );
    }

    /// Reviewer reproduction: a message that lands after the sweep decided
    /// a task was blank must not be destroyed with it. The removal
    /// re-judges under the lock at the moment it happens.
    #[test]
    fn a_blank_that_just_received_a_message_is_not_swept() {
        let (_g, s) = store();
        let a = blank_in(&s, "p");
        let decided = s.blank_sessions().unwrap();
        assert_eq!(decided.len(), 1);
        s.append(&a.id, &user_entry("sent just now")).unwrap();
        assert!(!s.delete_if_blank(&decided[0].id).unwrap());
        assert_eq!(
            s.entries(&a.id).unwrap().len(),
            1,
            "still there, message and all"
        );

        let b = blank_in(&s, "p");
        assert!(s.delete_if_blank(&b.id).unwrap());
        assert!(matches!(s.load_meta(&b.id), Err(StorageError::NotFound(_))));
    }

    /// The whole of New task in one call: the newest blank recycled under
    /// its id, the older ones swept and named, lived-in tasks untouched.
    #[test]
    fn fresh_task_recycles_the_newest_blank_and_sweeps_the_rest() {
        let (_g, s) = store();
        let lived = blank_in(&s, "p");
        s.append(&lived.id, &user_entry("hi")).unwrap();
        let older = blank_in(&s, "p");
        std::thread::sleep(std::time::Duration::from_millis(2));
        let newest = blank_in(&s, "p");
        let (fresh, swept) = s
            .fresh_task(
                "p",
                DEFAULT_TITLE,
                PermissionMode::AskEveryTime,
                Some("m"),
                Some("proj".into()),
                vec!["/g/x".into()],
            )
            .unwrap();
        assert_eq!(fresh.id, newest.id);
        assert_eq!(fresh.session_grants, ["/g/x"]);
        assert_eq!(swept, std::slice::from_ref(&older.id));
        assert!(matches!(
            s.load_meta(&older.id),
            Err(StorageError::NotFound(_))
        ));
        assert!(s.load_meta(&lived.id).is_ok());

        // With no blank at all, a new session is created and nothing swept.
        s.append(&fresh.id, &user_entry("now lived-in")).unwrap();
        let (made, swept) = s
            .fresh_task(
                "p",
                DEFAULT_TITLE,
                PermissionMode::AskEveryTime,
                Some("m"),
                None,
                vec![],
            )
            .unwrap();
        assert_ne!(made.id, fresh.id);
        assert!(swept.is_empty());
    }

    /// Removing a profile moves its tasks rather than orphaning them
    /// (user ruling, 2026-08-23). The move is bookkeeping: every task
    /// keeps its recency and its format stamp, and tasks outside the
    /// selection are not touched.
    #[test]
    fn moving_a_profiles_tasks_keeps_their_order_and_leaves_others_alone() {
        let (_g, s) = store();
        let older = blank_in(&s, "work");
        std::thread::sleep(std::time::Duration::from_millis(2));
        let elsewhere = blank_in(&s, "personal");
        std::thread::sleep(std::time::Duration::from_millis(2));
        let newer = blank_in(&s, "work");
        stamp_on_disk(&s, &older.id, 7);
        let before: Vec<(String, u64)> = s
            .list()
            .unwrap()
            .into_iter()
            .map(|m| (m.id, m.updated_at))
            .collect();

        let moved = s
            .move_tasks(|m| m.profile_id == "work", "personal")
            .unwrap();
        assert_eq!(moved, 2);

        let after: Vec<(String, u64)> = s
            .list()
            .unwrap()
            .into_iter()
            .map(|m| (m.id, m.updated_at))
            .collect();
        assert_eq!(
            after, before,
            "a move is not activity: order and times stand"
        );
        for id in [&older.id, &elsewhere.id, &newer.id] {
            assert_eq!(s.load_meta(id).unwrap().profile_id, "personal");
        }
        assert_eq!(
            disk_stamp(&s, &older.id),
            json!(7),
            "raw save keeps the stamp"
        );
        assert_eq!(
            s.move_tasks(|m| m.profile_id == "work", "personal")
                .unwrap(),
            0
        );
    }

    /// Fix-round review: stopping at the first task that cannot be
    /// written made a permanently bad task block its profile forever —
    /// newest-first order put it first on every retry, so "try again"
    /// never progressed. The move carries on past it: everything that
    /// can move does, the error names what could not, and the caller
    /// keeps the profile until the rest can follow.
    #[test]
    fn a_move_carries_on_past_a_task_it_cannot_write() {
        let (_g, s) = store();
        let oldest = blank_in(&s, "work");
        std::thread::sleep(std::time::Duration::from_millis(2));
        let stuck = s
            .create(
                "stuck task",
                "work",
                PermissionMode::AskEveryTime,
                Some("m"),
                None,
                vec![],
            )
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(2));
        let newest = blank_in(&s, "work");
        let dir = s.root.session_dir(&stuck.id);
        if !make_unwritable(&dir) {
            return; // inconclusive here (see make_unwritable)
        }
        let result = s.move_tasks(|m| m.profile_id == "work", "personal");
        match result {
            Err(StorageError::MoveIncomplete {
                moved,
                total,
                failed,
                title,
                ..
            }) => {
                assert_eq!((moved, total, failed), (2, 3, 1));
                assert_eq!(title, "stuck task");
            }
            other => {
                restore_writable(&dir);
                panic!("expected an incomplete move, got {other:?}");
            }
        }
        // Both writable tasks moved — the one before AND the one after
        // the stuck task; the stuck task is exactly as it was.
        assert_eq!(s.load_meta(&newest.id).unwrap().profile_id, "personal");
        assert_eq!(s.load_meta(&oldest.id).unwrap().profile_id, "personal");
        assert_eq!(s.load_meta(&stuck.id).unwrap().profile_id, "work");
        // The persistent case: the same task fails again, nothing else
        // is left to move, and the caller still gets told.
        assert!(matches!(
            s.move_tasks(|m| m.profile_id == "work", "personal"),
            Err(StorageError::MoveIncomplete {
                moved: 0,
                total: 1,
                ..
            })
        ));
        restore_writable(&dir);
        // Once it can be written, a retry finishes the job.
        assert_eq!(
            s.move_tasks(|m| m.profile_id == "work", "personal")
                .unwrap(),
            1
        );
    }

    #[test]
    fn create_list_rename_delete() {
        let (_g, s) = store();
        let m1 = s
            .create(
                "first",
                "p",
                PermissionMode::AskEveryTime,
                Some("m"),
                None,
                Vec::new(),
            )
            .unwrap();
        let _m2 = s
            .create(
                "second",
                "p",
                PermissionMode::AskToMakeChanges,
                Some("m"),
                None,
                Vec::new(),
            )
            .unwrap();
        assert_eq!(s.list().unwrap().len(), 2);

        let renamed = s.rename(&m1.id, "renamed").unwrap();
        assert_eq!(renamed.title, "renamed");
        assert_eq!(s.load_meta(&m1.id).unwrap().title, "renamed");

        s.delete(&m1.id).unwrap();
        assert_eq!(s.list().unwrap().len(), 1);
        assert!(matches!(
            s.load_meta(&m1.id),
            Err(StorageError::NotFound(_))
        ));
        assert!(matches!(s.delete(&m1.id), Err(StorageError::NotFound(_))));
    }

    #[test]
    fn branch_at_text_response_copies_prefix_and_links_parent() {
        let (_g, s) = store();
        let parent = s
            .create(
                "parent",
                "p",
                PermissionMode::AskEveryTime,
                Some("m"),
                None,
                Vec::new(),
            )
            .unwrap();
        for e in sample_entries() {
            s.append(&parent.id, &e).unwrap();
        }
        let branch = s.branch(&parent.id, "a2", "parent — branch").unwrap();
        assert_eq!(
            branch.parent_session_id.as_deref(),
            Some(parent.id.as_str())
        );
        assert_eq!(branch.branch_entry_id.as_deref(), Some("a2"));
        assert_eq!(branch.profile_id, parent.profile_id);

        let copied = s.entries(&branch.id).unwrap();
        // Everything up to and including a2, but not the trailing Event.
        assert_eq!(copied.len(), 6);
        assert_eq!(copied.last().unwrap().id(), Some("a2"));

        // The parent's history is untouched; its log gains exactly one
        // entry — the record of the cut.
        let parent_entries = s.entries(&parent.id).unwrap();
        assert_eq!(parent_entries.len(), 8);
        assert_eq!(&parent_entries[..7], sample_entries().as_slice());
        assert!(matches!(
            parent_entries.last().unwrap(),
            SessionEntry::Event { kind, .. } if kind == "branch_created"
        ));
    }

    /// The cut is recorded where it happened: a `branch_created` event in
    /// the parent's log naming the child, the entry, and the title. The
    /// child's own log stays a clean copy — its provenance lives in meta.
    #[test]
    fn branching_records_the_cut_in_the_parents_log() {
        let (_g, s) = store();
        let parent = s
            .create(
                "parent",
                "p",
                PermissionMode::AskEveryTime,
                Some("m"),
                None,
                Vec::new(),
            )
            .unwrap();
        for e in sample_entries() {
            s.append(&parent.id, &e).unwrap();
        }
        let branch = s.branch(&parent.id, "a2", "second try").unwrap();

        let recorded = s
            .entries(&parent.id)
            .unwrap()
            .into_iter()
            .find_map(|e| match e {
                SessionEntry::Event { kind, data, .. } if kind == "branch_created" => Some(data),
                _ => None,
            })
            .expect("the parent log records the cut");
        assert_eq!(recorded["child_id"], branch.id.as_str());
        assert_eq!(recorded["entry_id"], "a2");
        assert_eq!(recorded["title"], "second try");

        assert!(
            !s.entries(&branch.id)
                .unwrap()
                .iter()
                .any(|e| matches!(e, SessionEntry::Event { kind, .. } if kind == "branch_created")),
            "the child log does not carry the parent's cut record"
        );
    }

    /// A branch cut at an EARLIER entry while a later turn sits parked
    /// writes branch_created between that turn's approval request and its
    /// eventual decision. A later branch at the turn itself must still
    /// carry the decision and result — an event is the parent's own
    /// history, not the end of the calls' bookkeeping — or that child
    /// would re-present an answered card and re-run its call on approval.
    #[test]
    fn an_interleaved_event_does_not_end_the_bookkeeping_carry() {
        let (_g, s) = store();
        let parent = s
            .create(
                "parent",
                "p",
                PermissionMode::AskEveryTime,
                Some("m"),
                None,
                Vec::new(),
            )
            .unwrap();
        // The parked prefix: user, tool-calling assistant, its request.
        for e in sample_entries().into_iter().take(3) {
            s.append(&parent.id, &e).unwrap();
        }
        // A branch cut elsewhere interposed its event while this turn was
        // parked…
        s.append(
            &parent.id,
            &SessionEntry::Event {
                kind: "branch_created".into(),
                ts: 9,
                data: json!({"child_id": "elsewhere", "entry_id": "u1", "title": "b"}),
            },
        )
        .unwrap();
        // …and the approval then landed: decision and result AFTER the
        // event.
        for e in sample_entries().into_iter().skip(3).take(2) {
            s.append(&parent.id, &e).unwrap();
        }

        let child = s.branch(&parent.id, "a1", "resolved child").unwrap();
        let copied = s.entries(&child.id).unwrap();
        assert_eq!(
            copied.len(),
            5,
            "u1, a1, request, decision, result — no event: {copied:?}"
        );
        assert!(
            matches!(copied.last().unwrap(), SessionEntry::Tool { call_id, .. } if call_id == "call_1"),
            "the call's result rode along past the interleaved event"
        );
        assert!(
            copied
                .iter()
                .any(|e| matches!(e, SessionEntry::ApprovalDecision { .. })),
            "the decision rode along too"
        );
    }

    /// Only completed turns are branch points: a turn whose card is still
    /// open (or whose approved call has no result yet) is refused, and the
    /// refusal leaves no trace — no child, no branch_created event. Two
    /// sessions holding the SAME undecided action over the same folders
    /// would falsify each other's cards (live run of 2026-08-23).
    #[test]
    fn branch_at_a_turn_with_unsettled_actions_is_refused() {
        let (_g, s) = store();
        let parent = s
            .create(
                "parent",
                "p",
                PermissionMode::AskEveryTime,
                Some("m"),
                None,
                Vec::new(),
            )
            .unwrap();
        // u1, a1 (calls call_1), its approval request — card open.
        for e in sample_entries().into_iter().take(3) {
            s.append(&parent.id, &e).unwrap();
        }
        assert!(matches!(
            s.branch(&parent.id, "a1", "b"),
            Err(StorageError::BranchUnsettled(_))
        ));

        // Decided but not yet executed (the crash window): the outcome is
        // unknown, so still refused.
        for e in sample_entries().into_iter().skip(3).take(1) {
            s.append(&parent.id, &e).unwrap();
        }
        assert!(matches!(
            s.branch(&parent.id, "a1", "b"),
            Err(StorageError::BranchUnsettled(_))
        ));

        // The refusals left nothing behind.
        assert_eq!(s.list().unwrap().len(), 1, "no child was created");
        assert!(
            !s.entries(&parent.id)
                .unwrap()
                .iter()
                .any(|e| matches!(e, SessionEntry::Event { .. })),
            "no branch_created event was written"
        );

        // The result lands; the same cut now branches.
        for e in sample_entries().into_iter().skip(4).take(1) {
            s.append(&parent.id, &e).unwrap();
        }
        let child = s.branch(&parent.id, "a1", "b").unwrap();
        assert_eq!(s.entries(&child.id).unwrap().len(), 5);
    }

    /// A queued user message logged while a card was parked sits between
    /// the turn and its bookkeeping. It is the parent's next exchange, not
    /// the turn's bookkeeping — and not a barrier: the settled turn must
    /// still branch, without the queued message riding along (first Opus
    /// review round, 2026-08-23).
    #[test]
    fn a_queued_message_neither_blocks_the_branch_nor_rides_along() {
        let (_g, s) = store();
        let parent = s
            .create(
                "parent",
                "p",
                PermissionMode::AskEveryTime,
                Some("m"),
                None,
                Vec::new(),
            )
            .unwrap();
        // u1, a1(call_1), apr1 — the user types while the card is up —
        // then the decision and result land.
        let mut entries = sample_entries();
        entries.insert(
            3,
            SessionEntry::User {
                id: "u2".into(),
                ts: 5,
                content: "also check the drafts".into(),
                queued: true,
                skill_hints: Default::default(),
            },
        );
        for e in entries.into_iter().take(6) {
            s.append(&parent.id, &e).unwrap();
        }

        let child = s.branch(&parent.id, "a1", "b").unwrap();
        let copied = s.entries(&child.id).unwrap();
        assert_eq!(
            copied.len(),
            5,
            "u1, a1, request, decision, result: {copied:?}"
        );
        assert!(
            !copied
                .iter()
                .any(|e| matches!(e, SessionEntry::User { id, .. } if id == "u2")),
            "the queued message belongs to the parent's next exchange"
        );
    }

    /// A message queued while the cut reply STREAMED sits before that
    /// reply in the log, but the reply's marker says its request never
    /// held it. It is the parent's next exchange — copied, the child
    /// would wake with a message its last reply never answered.
    #[test]
    fn a_message_the_cut_reply_never_saw_stays_with_the_parent() {
        let (_g, s) = store();
        let parent = s
            .create(
                "parent",
                "p",
                PermissionMode::AskEveryTime,
                Some("m"),
                None,
                Vec::new(),
            )
            .unwrap();
        s.append(&parent.id, &user_entry("write it")).unwrap();
        let first = s.entries(&parent.id).unwrap();
        let u1 = first[0].id().unwrap().to_string();
        s.append(
            &parent.id,
            &SessionEntry::User {
                id: "u2".into(),
                ts: 2,
                content: "also a title".into(),
                queued: true,
                skill_hints: Default::default(),
            },
        )
        .unwrap();
        s.append(
            &parent.id,
            &SessionEntry::Assistant {
                id: "a1".into(),
                ts: 3,
                content: Some("Written.".into()),
                tool_calls: vec![],
                model: "m".into(),
                usage: None,
                stop: Some(StopReason::EndTurn),
                interrupted: false,
                thinking: None,
                thinking_ms: None,
                answers_through: Some(u1),
            },
        )
        .unwrap();

        let child = s.branch(&parent.id, "a1", "b").unwrap();
        let copied = s.entries(&child.id).unwrap();
        assert_eq!(copied.len(), 2, "u1 and a1 only: {copied:?}");
        assert!(
            !copied
                .iter()
                .any(|e| matches!(e, SessionEntry::User { id, .. } if id == "u2")),
            "the unseen message belongs to the parent's next exchange"
        );
        assert!(
            s.entries(&parent.id)
                .unwrap()
                .iter()
                .any(|e| matches!(e, SessionEntry::User { id, .. } if id == "u2")),
            "the parent keeps it"
        );

        // The same message when the reply's request DID hold it rides
        // along: it is part of the exchange the cut completes.
        let parent2 = s
            .create(
                "parent2",
                "p",
                PermissionMode::AskEveryTime,
                Some("m"),
                None,
                Vec::new(),
            )
            .unwrap();
        s.append(&parent2.id, &user_entry("write it")).unwrap();
        s.append(
            &parent2.id,
            &SessionEntry::User {
                id: "u2".into(),
                ts: 2,
                content: "also a title".into(),
                queued: true,
                skill_hints: Default::default(),
            },
        )
        .unwrap();
        s.append(
            &parent2.id,
            &SessionEntry::Assistant {
                id: "a1".into(),
                ts: 3,
                content: Some("Written, with a title.".into()),
                tool_calls: vec![],
                model: "m".into(),
                usage: None,
                stop: Some(StopReason::EndTurn),
                interrupted: false,
                thinking: None,
                thinking_ms: None,
                answers_through: Some("u2".into()),
            },
        )
        .unwrap();
        let child2 = s.branch(&parent2.id, "a1", "b2").unwrap();
        assert_eq!(s.entries(&child2.id).unwrap().len(), 3, "u1, u2, a1");
    }

    /// A cut at a user message (not offered by the UI, accepted by the
    /// store) keeps every message before it: only a reply has messages it
    /// never saw.
    #[test]
    fn a_cut_at_a_user_message_keeps_the_earlier_unanswered_ones() {
        let (_g, s) = store();
        let parent = s
            .create(
                "parent",
                "p",
                PermissionMode::AskEveryTime,
                Some("m"),
                None,
                Vec::new(),
            )
            .unwrap();
        s.append(&parent.id, &user_entry("write it")).unwrap();
        let u1 = s.entries(&parent.id).unwrap()[0].id().unwrap().to_string();
        s.append(
            &parent.id,
            &SessionEntry::Assistant {
                id: "a1".into(),
                ts: 2,
                content: Some("Written.".into()),
                tool_calls: vec![],
                model: "m".into(),
                usage: None,
                stop: Some(StopReason::EndTurn),
                interrupted: false,
                thinking: None,
                thinking_ms: None,
                answers_through: Some(u1),
            },
        )
        .unwrap();
        for (id, text) in [("u2", "and a title"), ("u3", "and a footer")] {
            s.append(
                &parent.id,
                &SessionEntry::User {
                    id: id.into(),
                    ts: 3,
                    content: text.into(),
                    queued: false,
                    skill_hints: Default::default(),
                },
            )
            .unwrap();
        }
        let child = s.branch(&parent.id, "u3", "b").unwrap();
        let ids: Vec<String> = s
            .entries(&child.id)
            .unwrap()
            .iter()
            .filter_map(|e| e.id().map(String::from))
            .collect();
        assert_eq!(ids[1..], ["a1", "u2", "u3"], "u1, a1, u2, u3: {ids:?}");
    }

    /// Two calls in one turn wearing the same id (models reuse ids) with
    /// only one recorded result: NOT settled. One result must not vouch
    /// for both calls, or the child re-dispatches the unexecuted one.
    #[test]
    fn one_result_does_not_settle_two_calls_wearing_the_same_id() {
        let (_g, s) = store();
        let parent = s
            .create(
                "parent",
                "p",
                PermissionMode::AskEveryTime,
                Some("m"),
                None,
                Vec::new(),
            )
            .unwrap();
        s.append(&parent.id, &sample_entries()[0]).unwrap();
        s.append(
            &parent.id,
            &SessionEntry::Assistant {
                id: "a1".into(),
                ts: 2,
                content: None,
                tool_calls: vec![
                    ToolCall {
                        id: "call_1".into(),
                        name: "list_dir".into(),
                        arguments: json!({"path": "/g/a"}),
                    },
                    ToolCall {
                        id: "call_1".into(),
                        name: "list_dir".into(),
                        arguments: json!({"path": "/g/b"}),
                    },
                ],
                model: "mock-model".into(),
                usage: None,
                stop: Some(StopReason::ToolCalls),
                interrupted: false,
                thinking: None,
                thinking_ms: None,
                answers_through: None,
            },
        )
        .unwrap();
        // One result for the two announced calls.
        s.append(&parent.id, &sample_entries()[4]).unwrap();

        assert!(matches!(
            s.branch(&parent.id, "a1", "b"),
            Err(StorageError::BranchUnsettled(_))
        ));
    }

    /// The settled rule holds for EVERY cut, not just assistant cuts: a
    /// user entry logged while a card is open must not branch either —
    /// the child would end on the same undecided card.
    #[test]
    fn a_cut_at_a_user_entry_inside_an_open_turn_is_refused() {
        let (_g, s) = store();
        let parent = s
            .create(
                "parent",
                "p",
                PermissionMode::AskEveryTime,
                Some("m"),
                None,
                Vec::new(),
            )
            .unwrap();
        for e in sample_entries().into_iter().take(3) {
            s.append(&parent.id, &e).unwrap();
        }
        s.append(
            &parent.id,
            &SessionEntry::User {
                id: "u2".into(),
                ts: 5,
                content: "hold on".into(),
                queued: true,
                skill_hints: Default::default(),
            },
        )
        .unwrap();

        assert!(matches!(
            s.branch(&parent.id, "u2", "b"),
            Err(StorageError::BranchUnsettled(_))
        ));
        // An ordinary user cut — nothing open before it — still branches.
        assert!(s.branch(&parent.id, "u1", "b").is_ok());
    }

    /// A child's log holds ITS history alone: records of the parent's
    /// other cuts (branch_created events before this cut) are not copied.
    /// A sibling's cut record inside the child would claim a branch that
    /// never happened there.
    #[test]
    fn a_siblings_cut_record_is_not_copied_into_a_later_branch() {
        let (_g, s) = store();
        let parent = s
            .create(
                "parent",
                "p",
                PermissionMode::AskEveryTime,
                Some("m"),
                None,
                Vec::new(),
            )
            .unwrap();
        for e in sample_entries().into_iter().take(6) {
            s.append(&parent.id, &e).unwrap();
        }
        let first = s.branch(&parent.id, "a2", "first").unwrap();
        // The parent works on past the cut record.
        s.append(
            &parent.id,
            &SessionEntry::User {
                id: "u9".into(),
                ts: 9,
                content: "keep going".into(),
                queued: false,
                skill_hints: Default::default(),
            },
        )
        .unwrap();
        s.append(
            &parent.id,
            &SessionEntry::Assistant {
                id: "a9".into(),
                ts: 10,
                content: Some("Done.".into()),
                tool_calls: vec![],
                model: "mock-model".into(),
                usage: None,
                stop: None,
                interrupted: false,
                thinking: None,
                thinking_ms: None,
                answers_through: None,
            },
        )
        .unwrap();

        let second = s.branch(&parent.id, "a9", "second").unwrap();
        assert!(
            !s.entries(&second.id)
                .unwrap()
                .iter()
                .any(|e| matches!(e, SessionEntry::Event { .. })),
            "no sibling cut records in the child"
        );
        // The parent still records both cuts, in order.
        let cuts: Vec<serde_json::Value> = s
            .entries(&parent.id)
            .unwrap()
            .into_iter()
            .filter_map(|e| match e {
                SessionEntry::Event { kind, data, .. } if kind == "branch_created" => Some(data),
                _ => None,
            })
            .collect();
        assert_eq!(cuts.len(), 2);
        assert_eq!(cuts[0]["child_id"], first.id.as_str());
        assert_eq!(cuts[1]["child_id"], second.id.as_str());
    }

    /// The backups the copied history references ride along: each
    /// backup_id named by a copied approval gets its unit linked into the
    /// child's backups folder, so "Show file backups" on a branch shows
    /// what its transcript promises and deleting the parent cannot
    /// destroy the child's restore copies (user ruling, 2026-08-23). A
    /// unit the retention GC already removed is skipped, not fatal.
    #[test]
    fn a_branch_carries_the_backups_its_history_references() {
        let (_g, s) = store();
        let parent = s
            .create(
                "parent",
                "p",
                PermissionMode::AskEveryTime,
                Some("m"),
                None,
                Vec::new(),
            )
            .unwrap();
        let unit = s
            .data_root()
            .session_dir(&parent.id)
            .join("backups")
            .join("b-1");
        std::fs::create_dir_all(unit.join("docs")).unwrap();
        std::fs::write(unit.join("docs").join("notes.md"), "original").unwrap();

        let mut entries = sample_entries();
        if let SessionEntry::ApprovalRequest { backup_id, .. } = &mut entries[2] {
            *backup_id = Some("b-1".into());
        }
        for e in entries.into_iter().take(6) {
            s.append(&parent.id, &e).unwrap();
        }

        let child = s.branch(&parent.id, "a2", "b").unwrap();
        let carried = s
            .data_root()
            .session_dir(&child.id)
            .join("backups")
            .join("b-1")
            .join("docs")
            .join("notes.md");
        assert_eq!(std::fs::read_to_string(&carried).unwrap(), "original");

        // A referenced unit that no longer exists on disk: still branches.
        let sparse = s
            .create(
                "sparse",
                "p",
                PermissionMode::AskEveryTime,
                Some("m"),
                None,
                Vec::new(),
            )
            .unwrap();
        let mut entries = sample_entries();
        if let SessionEntry::ApprovalRequest { backup_id, .. } = &mut entries[2] {
            *backup_id = Some("long-gone".into());
        }
        for e in entries.into_iter().take(6) {
            s.append(&sparse.id, &e).unwrap();
        }
        assert!(s.branch(&sparse.id, "a2", "b").is_ok());
    }

    /// The record that says what the backup bytes ARE rides along with
    /// them: the child starts from the parent's backup-index.json, so its
    /// next mutation of an already-baselined file does not mint a fresh
    /// "baseline" from agent-written content, and a proceed-without-backup
    /// record keeps forcing the override card (second Opus round). A
    /// record naming a unit that was not carried degrades exactly like
    /// the already-modeled "backups cleared" state.
    #[test]
    fn a_branch_carries_the_backup_index_beside_the_units() {
        let (_g, s) = store();
        let parent = s
            .create(
                "parent",
                "p",
                PermissionMode::AskEveryTime,
                Some("m"),
                None,
                Vec::new(),
            )
            .unwrap();
        let index = s
            .data_root()
            .session_dir(&parent.id)
            .join("backup-index.json");
        std::fs::write(&index, r#"{"made":"up"}"#).unwrap();
        for e in sample_entries().into_iter().take(6) {
            s.append(&parent.id, &e).unwrap();
        }

        let child = s.branch(&parent.id, "a2", "b").unwrap();
        assert_eq!(
            std::fs::read_to_string(
                s.data_root()
                    .session_dir(&child.id)
                    .join("backup-index.json")
            )
            .unwrap(),
            r#"{"made":"up"}"#
        );
    }

    /// A backup_id is DATA from a log line, joined onto two session paths:
    /// a hostile or corrupted one ("..") must not walk out of the backups
    /// folders. Unchecked, it resolved to the parent's whole session dir
    /// and the copy fallback overwrote the child's fresh meta.json and log
    /// with the parent's (second Opus round).
    #[test]
    fn a_hostile_backup_id_cannot_escape_the_backups_folder() {
        let (_g, s) = store();
        let parent = s
            .create(
                "parent",
                "p",
                PermissionMode::AskEveryTime,
                Some("m"),
                None,
                Vec::new(),
            )
            .unwrap();
        // A real parent with backups has the folder; "backups/.." then
        // resolves to the parent's session dir itself.
        std::fs::create_dir_all(s.data_root().session_dir(&parent.id).join("backups")).unwrap();
        let mut entries = sample_entries();
        if let SessionEntry::ApprovalRequest { backup_id, .. } = &mut entries[2] {
            *backup_id = Some("..".into());
        }
        for e in entries.into_iter().take(6) {
            s.append(&parent.id, &e).unwrap();
        }

        let child = s.branch(&parent.id, "a2", "b").unwrap();
        // The child is still ITSELF — its meta was not clobbered by the
        // parent's own files.
        let child_meta = s.load_meta(&child.id).unwrap();
        assert_eq!(child_meta.id, child.id);
        assert_eq!(
            child_meta.parent_session_id.as_deref(),
            Some(parent.id.as_str())
        );
    }

    #[test]
    fn branch_at_tool_calling_response_carries_call_bookkeeping() {
        let (_g, s) = store();
        let parent = s
            .create(
                "parent",
                "p",
                PermissionMode::AskEveryTime,
                Some("m"),
                None,
                Vec::new(),
            )
            .unwrap();
        for e in sample_entries() {
            s.append(&parent.id, &e).unwrap();
        }
        // Branch at a1 (the assistant entry that called list_dir): the
        // approval request/decision and tool result for call_1 must ride
        // along so replay yields a valid wire history.
        let branch = s.branch(&parent.id, "a1", "b").unwrap();
        let copied = s.entries(&branch.id).unwrap();
        assert_eq!(copied.len(), 5); // u1, a1, apr, decision, tool result
        assert!(
            matches!(copied.last().unwrap(), SessionEntry::Tool { call_id, .. } if call_id == "call_1")
        );
    }

    #[test]
    fn branch_at_unknown_entry_errors() {
        let (_g, s) = store();
        let parent = s
            .create(
                "parent",
                "p",
                PermissionMode::AskEveryTime,
                Some("m"),
                None,
                Vec::new(),
            )
            .unwrap();
        assert!(matches!(
            s.branch(&parent.id, "nope", "b"),
            Err(StorageError::EntryNotFound(_))
        ));
    }

    /// "Unnamed" used to be the literal string "New task", so a user who
    /// deliberately chose that title had it overwritten on their next
    /// message. Naming a session — whatever the name — ends auto-titling.
    #[test]
    fn a_user_title_is_never_auto_replaced() {
        let tmp = TempDir::new().unwrap();
        let store = SessionStore::new(DataRoot::at(tmp.path().into()));
        let meta = store
            .create(
                DEFAULT_TITLE,
                "p1",
                PermissionMode::AskEveryTime,
                Some("m"),
                None,
                Vec::new(),
            )
            .unwrap();
        assert!(meta.auto_titled);

        // Untouched: the first message names it.
        store.auto_title(&meta.id, "Sort my downloads").unwrap();
        assert_eq!(
            store.load_meta(&meta.id).unwrap().title,
            "Sort my downloads"
        );

        // Named by the user — even back to the placeholder text — and it sticks.
        store.rename(&meta.id, DEFAULT_TITLE).unwrap();
        store
            .auto_title(&meta.id, "Something else entirely")
            .unwrap();
        let after = store.load_meta(&meta.id).unwrap();
        assert_eq!(after.title, DEFAULT_TITLE);
        assert!(!after.auto_titled);
    }

    /// Auto-titling names a task from its *first* message. The flag was
    /// never cleared, so every follow-up renamed it: a few turns in, the
    /// sidebar was a column of "yes" and "ok".
    #[test]
    fn auto_title_only_fires_once() {
        let tmp = TempDir::new().unwrap();
        let store = SessionStore::new(DataRoot::at(tmp.path().into()));
        let meta = store
            .create(
                DEFAULT_TITLE,
                "p1",
                PermissionMode::AskEveryTime,
                Some("m"),
                None,
                Vec::new(),
            )
            .unwrap();

        store
            .auto_title(&meta.id, "Sort my downloads folder")
            .unwrap();
        store
            .auto_title(&meta.id, "thanks, now do the desktop too")
            .unwrap();
        store.auto_title(&meta.id, "yes").unwrap();

        assert_eq!(
            store.load_meta(&meta.id).unwrap().title,
            "Sort my downloads folder",
            "only the first message names the task"
        );
    }

    #[test]
    fn derive_title_takes_the_first_useful_line() {
        assert_eq!(
            derive_title("Summarize the Q3 report"),
            "Summarize the Q3 report"
        );
        assert_eq!(
            derive_title("\n\n  Sort my downloads folder  \nby file type"),
            "Sort my downloads folder"
        );
        assert_eq!(derive_title("   \n\t\n"), "");
    }

    #[test]
    fn derive_title_cuts_long_lines_at_a_word_boundary() {
        let title = derive_title(
            "Compare the vendor quotes in these three spreadsheets and tell me which one is cheapest overall",
        );
        assert_eq!(title, "Compare the vendor quotes in these three…");

        // No convenient space: cut mid-word rather than overflow.
        let title = derive_title(&"x".repeat(80));
        assert_eq!(title.chars().count(), 49); // 48 + ellipsis
        assert!(title.ends_with('…'));
    }

    #[test]
    fn derive_title_counts_characters_not_bytes() {
        // Multibyte content must not panic the slice or blow the budget.
        let long = "café ".repeat(20);
        let title = derive_title(&long);
        assert!(title.chars().count() <= 49);
        assert!(title.ends_with('…'));
    }

    /// Comparing `rfind`'s byte offset against a character budget made an
    /// early space look like a late one on non-Latin text, cutting titles to
    /// a word or two while equivalent English got the full 48.
    #[test]
    fn derive_title_does_not_cut_non_latin_text_short() {
        // One space early on, then a long unbroken word: the space sits well
        // inside the front half, so the cut must fall mid-word instead.
        let cyrillic = format!("Проанализируй {}", "финансовыйотчёт".repeat(4));
        let title = derive_title(&cyrillic);
        let chars = title.chars().count();
        assert!(
            chars > 40,
            "expected a full-length title, got {chars} chars: {title}"
        );
        assert!(title.chars().count() <= 49);
    }
}

#[cfg(test)]
mod cut_off_runs {
    use super::tests::{make_unwritable, restore_writable};
    use super::*;
    use crate::permission::PermissionMode;
    use crate::storage::paths::DataRoot;
    use tempfile::TempDir;

    #[test]
    fn a_running_task_reads_as_interrupted_after_launch_without_moving_in_the_list() {
        let tmp = TempDir::new().unwrap();
        let store = SessionStore::new(DataRoot::at(tmp.path().into()));
        let make = |title: &str| {
            store
                .create(
                    title,
                    "p",
                    PermissionMode::AskEveryTime,
                    Some("m"),
                    None,
                    Vec::new(),
                )
                .unwrap()
        };
        let cut = make("cut off");
        let parked = make("parked");
        let idle = make("idle");
        for (id, status) in [
            (&cut.id, SessionStatus::Running),
            (&parked.id, SessionStatus::AwaitingApproval),
        ] {
            store
                .update_meta(id, |m| {
                    m.status = status;
                    true
                })
                .unwrap();
        }
        let stamp = store.load_meta(&cut.id).unwrap().updated_at;

        assert_eq!(store.interrupt_cut_off_runs().unwrap(), 1);

        let after = store.load_meta(&cut.id).unwrap();
        assert_eq!(after.status, SessionStatus::Interrupted);
        assert_eq!(
            after.updated_at, stamp,
            "bookkeeping keeps the row where it was"
        );
        assert_eq!(
            store.load_meta(&parked.id).unwrap().status,
            SessionStatus::AwaitingApproval,
            "a task waiting on the user is still waiting"
        );
        assert_eq!(
            store.load_meta(&idle.id).unwrap().status,
            SessionStatus::Idle
        );
        assert_eq!(
            store.interrupt_cut_off_runs().unwrap(),
            0,
            "nothing left to mark"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_task_that_cannot_be_written_is_skipped_and_the_rest_are_marked() {
        let tmp = TempDir::new().unwrap();
        let store = SessionStore::new(DataRoot::at(tmp.path().into()));
        let make = |title: &str| {
            let meta = store
                .create(
                    title,
                    "p",
                    PermissionMode::AskEveryTime,
                    Some("m"),
                    None,
                    Vec::new(),
                )
                .unwrap();
            store
                .update_meta(&meta.id, |m| {
                    m.status = SessionStatus::Running;
                    true
                })
                .unwrap();
            meta
        };
        let (stuck, other) = (make("stuck"), make("other"));
        let stuck_dir = tmp.path().join("sessions").join(&stuck.id);
        if !make_unwritable(&stuck_dir) {
            return;
        }

        let marked = store.interrupt_cut_off_runs().unwrap();

        restore_writable(&stuck_dir);
        assert_eq!(
            marked, 1,
            "the writable one is marked, the pass does not stop"
        );
        assert_eq!(
            store.load_meta(&other.id).unwrap().status,
            SessionStatus::Interrupted
        );
        assert_eq!(
            store.load_meta(&stuck.id).unwrap().status,
            SessionStatus::Running
        );
    }
}
