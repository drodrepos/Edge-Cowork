//! The session runtime: drives model turns, gates every tool call, parks on
//! approvals/questions, and survives restarts by rebuilding itself from the
//! session log.
//!
//! Ordering invariant (the crash-window contract): an approval decision is
//! persisted BEFORE the approved tool executes. On resume, a decision with
//! no following tool result means "outcome unknown" — read-tier calls re-run
//! silently; anything else re-asks the user.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use serde_json::{Value, json};
use thiserror::Error;
use tokio::sync::mpsc::UnboundedSender;
use tokio_util::sync::CancellationToken;

use crate::agent::changes;
use crate::agent::events::AgentEvent;
use crate::agent::prompt::{self, PromptEnv};
use crate::permission::{GateDecision, PermissionGate, RiskTier, can_remember};
use crate::protocol::{ChatMessage, ChatRequest, ProviderEvent, StopReason, ToolCall, Usage};
use crate::provider::Provider;
use crate::sandbox::backup::RecordSnapshot;
use crate::skills::SkillDirs;
use crate::storage::replay::{self, PendingInteraction, ReplayState};
use crate::storage::sessions::{
    ApprovalOutcome, SessionEntry, SessionMeta, SessionStatus, SessionStore, StorageError,
    ToolResultStatus,
};
use crate::storage::settings::Thinking;
use crate::storage::{new_id, now_ms};
use crate::tools::interaction::{ASK_USER, AskUserArgs, PlanArgs, UPDATE_PLAN};
use crate::tools::trash::{self, TrashDetail};
use crate::tools::{ExecOpts, Tool, ToolCtx, ToolRegistry};

#[derive(Debug, Error)]
pub enum RuntimeError {
    #[error(transparent)]
    Storage(#[from] StorageError),
    #[error("provider error: {0}")]
    Provider(String),
    #[error("invalid state: {0}")]
    InvalidState(String),
}

#[derive(Debug, Clone, Default)]
pub struct RuntimeConfig {
    pub model: String,
    pub temperature: Option<f64>,
    /// Custom instructions from the session's profile, already capped by
    /// [`crate::storage::profiles::Profile::effective_instructions`].
    pub profile_instructions: String,
    /// The session's project instructions, already capped — empty when the
    /// task is in no project or the project was deleted.
    pub project_instructions: String,
    pub model_searches_web: bool,
    pub thinking: Thinking,
    /// Where skills are read from, on every request.
    pub skills: SkillDirs,
}

/// What one step has streamed so far: the reply text, the reasoning
/// beside it, and the time the reasoning took.
#[derive(Debug, Default)]
struct Streamed {
    text: String,
    thinking: String,
    thinking_from: Option<Instant>,
    thinking_ms: u64,
    announced: bool,
}

impl Streamed {
    /// Returns true once per run of thought, on its first non-blank
    /// delta: the moment to announce it.
    fn think(&mut self, delta: &str) -> bool {
        if self.thinking_from.is_none() {
            self.thinking_from = Some(Instant::now());
        }
        self.thinking.push_str(delta);
        if self.announced || delta.trim().is_empty() {
            return false;
        }
        self.announced = true;
        true
    }

    /// The first event after a run of thoughts closes it; the time between
    /// runs is not counted. Returns true when an announced run closed: the
    /// moment to announce its end.
    fn thinking_over(&mut self) -> bool {
        if let Some(from) = self.thinking_from.take() {
            self.thinking_ms += from.elapsed().as_millis() as u64;
        }
        std::mem::take(&mut self.announced)
    }

    fn record(&self) -> (Option<String>, Option<u64>) {
        let thinking = self.thinking.trim();
        if thinking.is_empty() {
            (None, None)
        } else {
            (Some(thinking.to_string()), Some(self.thinking_ms))
        }
    }

    /// The step as the log holds it: the reply, the thinking, and how
    /// long the thinking took.
    ///
    /// Some models write their answer while still thinking and stop
    /// there. When a step ends its turn with thinking and no reply, the
    /// thinking is the only text there is, so it is recorded as the
    /// reply: the user reads it, and the model is sent it back as what it
    /// said. Thinking that leads to a tool call, or comes before a reply,
    /// or was cut off, stays thinking.
    fn said(&self, ends_the_turn: bool) -> (Option<String>, Option<String>, Option<u64>) {
        let (thinking, thinking_ms) = self.record();
        if self.text.trim().is_empty() && ends_the_turn && thinking.is_some() {
            return (thinking, None, None);
        }
        let content = (!self.text.is_empty()).then(|| self.text.clone());
        (content, thinking, thinking_ms)
    }
}

#[derive(Debug, Clone)]
enum Pending {
    Approval {
        request_id: String,
        /// Set on resume when a decision was already persisted but the
        /// outcome is unknown (the crash window).
        prior_decision: Option<PriorDecision>,
        /// The card itself, held whole: parking stores exactly what
        /// park_approval was given, so a field added to the card cannot
        /// be silently dropped by a copy site (seventh round). Boxed: it
        /// carries the call's arguments and the text a save would write.
        card: Box<ApprovalCard>,
    },
    Question {
        call: ToolCall,
        remaining: Vec<ToolCall>,
    },
}

enum DispatchOutcome {
    AllDone,
    Parked(SessionStatus),
}

/// Everything a fresh approval card carries — the input to
/// [`SessionRuntime::park_approval`], the one place cards are made, and
/// the payload [`Pending::Approval`] holds while parked.
#[derive(Debug, Clone)]
struct ApprovalCard {
    call: ToolCall,
    remaining: Vec<ToolCall>,
    paused_after: Option<u32>,
    /// The backup taken for this request, and whether THIS request caused
    /// the clone — a denial discards only a fresh clone, never a baseline
    /// an earlier approved mutation captured.
    backup_id: Option<String>,
    backup_fresh: bool,
    /// The pre-mutation backup failed; approving proceeds without one.
    backup_error: Option<String>,
    /// Beside `backup_error`: approving first re-takes a baseline of the
    /// file's current content. False when nothing will be re-taken.
    backup_rearm: bool,
    /// Approving lifts this boundary (runs the shell unconfined).
    escalation: Option<String>,
    /// The digest of the file this call would replace WHOLE, as it was
    /// when the card was made. Approving checks the file against it: the
    /// log cannot answer whether a file the assistant NEVER read has moved
    /// on, and a card can sit parked across restarts for days while the
    /// user edits it (twentieth round).
    target_digest: Option<String>,
    /// What a destructive card itemises: each entry bound for the Trash
    /// with its kind and size as they were when the card was made, and
    /// the model's stated reason. `None` on every other card.
    trash_detail: Option<TrashDetail>,
    /// The exact text the call would write, as the card showed it.
    preview: Option<String>,
    /// Every path the call names, spelled as the call wrote them: the card
    /// lists them all, the files a call only reads (a picture a new
    /// document places) beside the one it writes.
    paths: Vec<String>,
}

impl ApprovalCard {
    /// Whether this card offers "Always allow" — shown live, and written
    /// on the card's log entry for a card restored after a restart.
    fn can_remember(&self, tier: RiskTier) -> bool {
        can_remember(
            &self.call.name,
            tier,
            self.paused_after,
            self.backup_error.is_some(),
        )
    }
}

/// The question card as the user saw it: the ask_user call id AND the
/// exact question set displayed. Both are the identity an answer must
/// name — see [`SessionRuntime::answer_question`].
#[derive(Debug)]
pub struct AnsweredQuestions<'a> {
    pub call_id: &'a str,
    pub questions: &'a AskUserArgs,
}

/// What one call to [`SessionRuntime::compute_backups`] did. Named rather
/// than a tuple for the same reason as [`BackupDegrade`]: these are the
/// inputs that decide what a denial must undo, and a positional shape put
/// two bools that mean opposite cleanups next to each other.
#[derive(Default)]
struct ComputedBackup {
    /// The clone protecting the target, if there is one.
    id: Option<String>,
    /// THIS computation took that clone.
    fresh: bool,
    /// The backup could not be taken; approving is the explicit override.
    error: Option<String>,
}

impl ComputedBackup {
    /// Become the backup half of a re-presented card. The ONE conversion:
    /// the two approve-time recompute arms differ only in `rearm`, and
    /// hand-copying the rest at both sites is how `created` came to be
    /// dropped by both of them (fourteenth round).
    fn into_degrade(self, rearm: bool) -> BackupDegrade {
        BackupDegrade {
            id: self.id,
            fresh: self.fresh,
            error: self.error,
            rearm,
        }
    }
}

/// What the log already records about a request whose result never
/// landed. Two DIFFERENT questions live here, and answering one with the
/// other cost a round each way: `last` is what the user most recently
/// said, which decides whether a new decision entry is needed;
/// `ever_approved` is whether the tool may have run, which decides
/// whether a copy taken for this request is safe to discard.
#[derive(Debug, Clone, Copy)]
struct PriorDecision {
    last: ApprovalOutcome,
    ever_approved: bool,
}

/// The error type carried by a refused whole-file write. The frontend
/// gives it a human label in `ERROR_LABELS` (src/stores/taskStore.ts);
/// both sides are pinned by tests, because a rename here once silently
/// degraded every refusal to the generic "failed" (eighteenth round).
const STALE_OVERWRITE: &str = "stale_overwrite";

/// What one reading of a call's target says about it.
#[derive(Default)]
struct TargetCheck {
    /// Why the write must not run, if it must not.
    refusal: Option<String>,
    /// The file's digest now. `None` when there was nothing to hash — no
    /// file at the path, or a file that could not be read — which is not
    /// a verdict, just the absence of one. A card carrying `None` is
    /// answered without a card-time comparison; see `check_target`.
    digest: Option<String>,
    /// Whether this call's own output is already at the target — the
    /// crash-window question — as far as the file's BYTES can say. Only a
    /// whole-file write has known output to compare, so this is `None` for
    /// every other tool; the caller then asks
    /// [`SessionRuntime::call_left_no_file`], which answers from existence
    /// instead. Saying a targeted edit could answer here was wrong twice
    /// over: the code that let it had already moved (twenty-fourth round).
    holds_output: Option<bool>,
}

/// What the log says the assistant last saw of one file. `Whole` carries
/// the digest of the content it saw, which is the one fact the
/// read-before-overwrite rule turns on — see [`crate::digest`].
enum LastLook {
    Never,
    Part,
    Whole(String),
}

/// The backup half of an ApprovalCard, named so a re-present site cannot
/// silently transpose two adjacent bools (tenth round).
struct BackupDegrade {
    id: Option<String>,
    fresh: bool,
    error: Option<String>,
    rearm: bool,
}

impl BackupDegrade {
    /// Swap these fields with the card's, returning what the card held.
    /// The ONE place the backup fields cross between the two shapes — a
    /// hand copy that missed a field restored a card mixing new and
    /// stale backup state (eleventh round), and mem::replace moves the
    /// values instead of cloning them. Every field the cleanup rules read
    /// belongs here: `created` was missing, so a re-take that recorded a
    /// creation never reached the card and no denial could take it back
    /// (fourteenth round).
    fn swap(self, card: &mut ApprovalCard) -> BackupDegrade {
        BackupDegrade {
            id: std::mem::replace(&mut card.backup_id, self.id),
            fresh: std::mem::replace(&mut card.backup_fresh, self.fresh),
            error: std::mem::replace(&mut card.backup_error, self.error),
            rearm: std::mem::replace(&mut card.backup_rearm, self.rearm),
        }
    }
}

pub struct SessionRuntime {
    meta: SessionMeta,
    store: SessionStore,
    provider: Arc<dyn Provider>,
    registry: Arc<ToolRegistry>,
    ctx: ToolCtx,
    gate: PermissionGate,
    config: RuntimeConfig,
    events: UnboundedSender<AgentEvent>,
    cancel: CancellationToken,
    status: SessionStatus,
    pending: Option<Pending>,
    /// Calls that were dispatched but never executed before a crash, picked
    /// up on resume so their tool_call_ids do not stay unanswered.
    orphaned_calls: Vec<ToolCall>,
    plan: Option<PlanArgs>,
    /// The files this task has changed, as the log's accepted calls name
    /// them — read from the log at load, kept current as calls run.
    changed: Vec<String>,
    /// How many tool results the log holds: the changed list's version.
    tool_entries: u64,
    run_started: bool,
    run_actions: u32,
    /// Model turns this run has started: with none, and no action, the
    /// run did nothing and earns no receipt (a drive that found nothing
    /// left to do).
    run_turns: u32,
    /// Whether the last finish got its `run_ended` event into the log. A
    /// run whose end is not on record cannot be judged against — nothing
    /// can say what was logged after it — so the host never drives on
    /// from such a run (fail closed; the review found the open version
    /// looping forever against a dead model server with an unwritable
    /// log, Stop unable to break in).
    end_logged: bool,
}

/// Deepest directory containing both paths.
fn common_ancestor(a: &Path, b: &Path) -> PathBuf {
    let mut shared = PathBuf::new();
    for (x, y) in a.components().zip(b.components()) {
        if x != y {
            break;
        }
        shared.push(x);
    }
    shared
}

impl SessionRuntime {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        meta: SessionMeta,
        store: SessionStore,
        provider: Arc<dyn Provider>,
        registry: Arc<ToolRegistry>,
        ctx: ToolCtx,
        gate: PermissionGate,
        config: RuntimeConfig,
        events: UnboundedSender<AgentEvent>,
    ) -> Self {
        Self {
            meta,
            store,
            provider,
            registry,
            ctx,
            gate,
            config,
            events,
            cancel: CancellationToken::new(),
            status: SessionStatus::Idle,
            pending: None,
            orphaned_calls: Vec::new(),
            plan: None,
            changed: Vec::new(),
            tool_entries: 0,
            run_started: false,
            run_actions: 0,
            run_turns: 0,
            end_logged: false,
        }
    }

    /// Rebuild a runtime from disk. All parked state comes from replay; the
    /// in-memory object holds nothing the log doesn't.
    #[allow(clippy::too_many_arguments)]
    pub fn load(
        session_id: &str,
        store: SessionStore,
        provider: Arc<dyn Provider>,
        registry: Arc<ToolRegistry>,
        ctx: ToolCtx,
        gate: PermissionGate,
        config: RuntimeConfig,
        events: UnboundedSender<AgentEvent>,
    ) -> Result<Self, RuntimeError> {
        let meta = store.load_meta(session_id)?;
        let entries = store.entries(session_id)?;
        let replayed = replay::replay(&entries);

        let (pending, status) = match replayed.pending.clone() {
            Some(PendingInteraction::Approval(a)) => (
                Some(Pending::Approval {
                    request_id: a.request_id,
                    prior_decision: a.decided.map(|d| PriorDecision {
                        last: d.decision,
                        ever_approved: d.ever_approved,
                    }),
                    card: Box::new(ApprovalCard {
                        call: a.call,
                        remaining: replayed.unresolved_calls.clone(),
                        paused_after: a.paused_after,
                        // Restored from the log: a denial after restart can
                        // now discard a clone this request exclusively took
                        // (always true for a shell tree clone), instead of
                        // stranding a full-folder copy of a refused command
                        // for 30 days.
                        backup_id: a.backup_id,
                        backup_fresh: a.backup_fresh,
                        backup_error: a.backup_error,
                        backup_rearm: a.backup_rearm,
                        escalation: a.escalation,
                        target_digest: a.target_digest,
                        trash_detail: a.trash_detail,
                        preview: a.preview,
                        paths: a.paths,
                    }),
                }),
                SessionStatus::AwaitingApproval,
            ),
            Some(PendingInteraction::Question { call }) => (
                Some(Pending::Question {
                    call,
                    remaining: replayed.unresolved_calls.clone(),
                }),
                SessionStatus::AwaitingAnswer,
            ),
            None => {
                let status = match meta.status {
                    SessionStatus::Running | SessionStatus::Interrupted => {
                        SessionStatus::Interrupted
                    }
                    SessionStatus::Idle
                    | SessionStatus::AwaitingApproval
                    | SessionStatus::AwaitingAnswer => SessionStatus::Idle,
                };
                (None, status)
            }
        };

        let mut rt = Self::new(meta, store, provider, registry, ctx, gate, config, events);
        let logged = changes::from_log(&entries, &rt.registry);
        (rt.changed, rt.tool_entries) = (logged.list, logged.version);
        rt.status = status;
        rt.pending = pending;
        // Calls dispatched but never executed before a crash. When something
        // is parked they follow it; otherwise they are what resume() picks up
        // — dropping them would leave their tool_call_ids unanswered forever.
        rt.orphaned_calls = if rt.pending.is_some() {
            Vec::new()
        } else {
            replayed.unresolved_calls.clone()
        };
        // "Always allow" is recorded in the log precisely so it can be
        // rebuilt; replay it into the fresh gate.
        for call in &replayed.remembered_calls {
            if let Some(tool) = rt.registry.get(&call.name) {
                let scope = rt.remember_scope(tool.as_ref(), &call.arguments);
                let _ = rt
                    .gate
                    .remember(tool.name(), tool.tier_for(&call.arguments), scope);
            }
        }
        // The blast radius is turn-scoped, but this gate lives for one
        // drive. A run still in flight restores its count and resume flag
        // from the log — denying the pause card must not refill the budget,
        // and "keep approving" must hold across parks and restarts. An idle
        // session starts its next run fresh, exactly as run_ended() would
        // have left it.
        if rt.pending.is_some() || rt.status == SessionStatus::Interrupted {
            let rule_writes = replayed
                .unattended_calls
                .iter()
                .filter(|c| {
                    rt.registry
                        .get(&c.name)
                        .is_some_and(|t| t.tier_for(&c.arguments) == RiskTier::Write)
                })
                .count() as u32;
            rt.gate
                .restore_run_state(rule_writes, replayed.bulk_resumed);
            rt.gate
                .restore_web_state(replayed.web_actions, replayed.web_resumed);
        }
        Ok(rt)
    }

    /// Read-only view of the gate — how tests (and any future inspector UI)
    /// see the restored permission state without a mutation path.
    pub fn gate(&self) -> &PermissionGate {
        &self.gate
    }

    /// The folder an "always allow" rule should cover: the directory holding
    /// the approved paths (their common parent when a call touches several).
    /// `None` means the rule stays unscoped, which the gate treats as
    /// matching any path — so we only fall back to that when a call exposes
    /// no paths at all.
    fn remember_scope(&self, tool: &dyn Tool, args: &Value) -> Option<PathBuf> {
        let resolved: Vec<PathBuf> = tool
            .arg_paths(args)
            .iter()
            .filter_map(|raw| {
                self.ctx
                    .guard
                    .resolve(raw)
                    .or_else(|_| self.ctx.guard.resolve_entry(raw))
                    .ok()
            })
            .collect();
        let mut dirs = resolved
            .iter()
            .map(|p| p.parent().unwrap_or(p).to_path_buf());
        let first = dirs.next()?;
        Some(dirs.fold(first, |acc, d| common_ancestor(&acc, &d)))
    }

    /// The paths a card lists: every path the call names, in its order,
    /// each once, spelled as the call wrote it, the way the card's Trash
    /// list spells its entries, so one entry never shows twice or as the
    /// target of a link.
    fn card_paths(tool: &dyn Tool, args: &Value) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for raw in tool.arg_paths(args) {
            if !out.contains(&raw) {
                out.push(raw);
            }
        }
        out
    }

    pub fn status(&self) -> SessionStatus {
        self.status
    }

    pub fn session_id(&self) -> &str {
        &self.meta.id
    }

    pub fn cancel_token(&self) -> CancellationToken {
        self.cancel.clone()
    }

    pub fn plan(&self) -> Option<&PlanArgs> {
        self.plan.as_ref()
    }

    fn emit(&self, event: AgentEvent) {
        let _ = self.events.send(event);
    }

    /// Put a card back after a resolution failed before its point of no
    /// return. Every such site — the five in this file — goes through
    /// here, so the two things a restore must get right live in one
    /// place:
    ///
    /// 1. In memory: `pending` holds the card again, so a retry answers
    ///    it instead of hearing "already answered".
    /// 2. On disk, the parked status — WITHOUT the status event. Running
    ///    was written at the top of the resolution; the status is the
    ///    sidebar's and the view's word for what the task is doing, and
    ///    the crash marker a rebuilt runtime reads ("running" at load
    ///    means interrupted). Whether a message queues is decided from
    ///    the log, never from this field. No event, because the frontend
    ///    reacts to a parked status with no card by showing its "card
    ///    could not be loaded" affordance; it re-reads the log after the
    ///    error and rebuilds the card from there, which is where it
    ///    belongs.
    ///
    /// A refused status write is reported; the log still holds the card,
    /// and a rebuilt runtime reads the park from there.
    fn restore_card(&mut self, pending: Pending) {
        let status = match &pending {
            Pending::Approval { .. } => SessionStatus::AwaitingApproval,
            Pending::Question { .. } => SessionStatus::AwaitingAnswer,
        };
        self.pending = Some(pending);
        if let Err(e) = self.write_status(status) {
            tracing::error!(session = %self.meta.id, error = %e, "the card is open but its status could not be restored");
        }
    }

    /// Write a status to disk, then memory — no event. Disk first: a
    /// status the disk refused is not the session's status, and the
    /// callers that restore a card on failure rely on this instance still
    /// reading as parked.
    fn write_status(&mut self, status: SessionStatus) -> Result<(), RuntimeError> {
        self.meta = self.store.set_status(&self.meta.id, status)?;
        self.status = status;
        Ok(())
    }

    /// [`Self::write_status`], announced to the frontend. Every status the
    /// engine sets in the course of a run goes through here; only a card
    /// restore ([`Self::restore_card`]) writes without announcing.
    fn set_status(&mut self, status: SessionStatus) -> Result<(), RuntimeError> {
        self.write_status(status)?;
        self.emit(AgentEvent::TaskState { state: status });
        Ok(())
    }

    /// Append a user message — the tests' path; the app appends through
    /// its own appender. The rule is the app's: queued when a card is
    /// open (the app reads that from the log's pending interaction; here
    /// it is this instance's `pending`, the same fact), since a run in
    /// flight cannot be asked — this takes `&mut self`. Anything else, an
    /// interrupted run included, is a fresh message that starts a run.
    pub fn send_message(&mut self, content: &str) -> Result<(), RuntimeError> {
        let queued = self.pending.is_some();
        self.store.append(
            &self.meta.id,
            &SessionEntry::User {
                id: new_id(),
                ts: now_ms(),
                content: content.to_string(),
                queued,
                skill_hints: crate::skills::load(&self.config.skills).hints_for(content),
            },
        )?;
        Ok(())
    }

    /// Drive the loop until the session is idle or parked on an interaction.
    /// Finishes the run itself when the log goes quiet; a host that decides
    /// the end of a run under its own lock uses [`Self::run_until_quiet`].
    pub async fn run_until_blocked(&mut self) -> Result<SessionStatus, RuntimeError> {
        let outcome = self.run_until_quiet().await?;
        self.settle(outcome)
    }

    /// Finish a quiet run; pass an ended one through.
    fn settle(&mut self, outcome: RunOutcome) -> Result<SessionStatus, RuntimeError> {
        match outcome {
            RunOutcome::Quiet => self.finish_run(),
            RunOutcome::Ended(status) => Ok(status),
        }
    }

    /// The common tail of every driving entry point: carry the run on
    /// after dispatch, to a park or to a quiet log.
    async fn carry_on(&mut self, outcome: DispatchOutcome) -> Result<RunOutcome, RuntimeError> {
        match outcome {
            DispatchOutcome::Parked(status) => Ok(RunOutcome::Ended(status)),
            DispatchOutcome::AllDone => self.run_until_quiet().await,
        }
    }

    /// Whether the log holds anything for the model to react to — user
    /// input, or fresh tool results — read afresh from disk. The host's
    /// final check before it finishes a quiet run.
    pub fn needs_turn(&self) -> Result<bool, RuntimeError> {
        let entries = self.store.entries(&self.meta.id)?;
        Ok(turn_needed(&replay::replay(&entries)))
    }

    /// A user message logged after this run's recorded end (the last
    /// `run_ended` event). Such a message was marked queued only because
    /// the run's claim was still listed, so the host drives on for it.
    /// Anything logged before the end — queued while the reply streamed
    /// or a tool ran, or the very message a Stop cut short — waits for the
    /// next send, as a Stop promises. One backward scan of the log.
    ///
    /// Meaningful only on the instance that ran [`Self::finish_run`], and
    /// only when that finish got its event into the log: a fresh runtime,
    /// or one whose end could not be recorded, answers `None` — with no
    /// end of ITS OWN on record, the scan would read the run's starting
    /// message as sent after the end and a failing reply would loop
    /// forever. The host is the one caller, and asks right after the
    /// finish.
    pub fn user_sent_after_finish(&self) -> Result<Option<String>, RuntimeError> {
        if !self.end_logged {
            return Ok(None);
        }
        let tail = self.store.last_entry_matching(&self.meta.id, |e| {
            matches!(e, SessionEntry::User { .. })
                || matches!(e, SessionEntry::Event { kind, .. } if kind == replay::RUN_ENDED)
        })?;
        Ok(match tail {
            Some(SessionEntry::User { id, .. }) => Some(id),
            _ => None,
        })
    }

    /// Install a fresh cancellation token for a run the host drives on
    /// after a Stop, and hand it back so the host's run table holds the
    /// live one.
    pub fn restart_cancel(&mut self) -> CancellationToken {
        self.cancel = CancellationToken::new();
        self.cancel.clone()
    }

    /// Drive the loop until the log has nothing left for the model, or the
    /// session parks or stops. A quiet log is not yet a finished run: a
    /// message can land between the loop's last read and the finish, so
    /// the host re-checks with [`Self::needs_turn`] under the same lock
    /// its message appends take, and only then calls [`Self::finish_run`]
    /// — or drives on. Stops and errors finish inside: a Stop must not run
    /// on into whatever was queued behind it.
    pub async fn run_until_quiet(&mut self) -> Result<RunOutcome, RuntimeError> {
        if self.pending.is_some() {
            return Ok(RunOutcome::Ended(self.status));
        }
        self.run_started = true;
        // A Stop ends the run, wherever it landed. The token is only
        // watched while a reply streams, so a Stop pressed during a tool
        // arrives here, after the tool: the run ends now instead of going
        // on to the next request. The token is never replaced in place —
        // the host's run table holds a clone, and a swap left Stop dead
        // for the rest of the drive (queueing unit review). A new run gets
        // a new runtime, or the host installs a fresh token itself
        // (`restart_cancel`).
        if self.cancel.is_cancelled() {
            return Ok(RunOutcome::Ended(self.finish_run()?));
        }

        // Finish anything a crash left dispatched-but-unexecuted before
        // asking the model for more.
        if !self.orphaned_calls.is_empty() {
            let orphaned = std::mem::take(&mut self.orphaned_calls);
            if let DispatchOutcome::Parked(status) = self.dispatch_calls(orphaned).await? {
                return Ok(RunOutcome::Ended(status));
            }
        }

        loop {
            let entries = self.store.entries(&self.meta.id)?;
            let replayed = replay::replay(&entries);
            if !turn_needed(&replayed) {
                return Ok(RunOutcome::Quiet);
            }

            // A model sending the same failing call again and again would
            // go on until Stop. Read from the log, so a card answered by a
            // rebuilt runtime in between still counts: once one call has
            // failed the same way three times since the user last wrote,
            // the model gets one turn to explain, with no tools.
            if let Some(stuck) = repeated_failure(&entries) {
                return self.explain_and_stop(&entries, &replayed, &stuck).await;
            }

            match self.stream_one_turn(&entries, &replayed, None).await? {
                TurnResult::Text => continue, // loop re-checks; will go quiet
                TurnResult::Calls(calls) => match self.dispatch_calls(calls).await? {
                    DispatchOutcome::AllDone => continue,
                    DispatchOutcome::Parked(status) => return Ok(RunOutcome::Ended(status)),
                },
                TurnResult::Stopped(status) => return Ok(RunOutcome::Ended(status)),
            }
        }
    }

    /// End the run: status idle, the effort receipt, and a fresh budget
    /// for the next one. Public for the host's locked finish (see
    /// [`Self::run_until_quiet`]).
    pub fn finish_run(&mut self) -> Result<SessionStatus, RuntimeError> {
        let receipt = self
            .store
            .entries(&self.meta.id)
            .ok()
            .map(|entries| replay::run_receipt(&entries, now_ms()));
        // The end of the run is recorded in the log before anything else:
        // replay resets the blast-radius state there, and the host asks
        // whether a message was logged after it. Recorded first, a crash
        // between the two writes reads back as an interrupted run whose
        // count the event has already reset — the accurate reading. A
        // failed append is reported, and the log then simply carries no
        // boundary for this run.
        self.end_logged = match self.store.append(
            &self.meta.id,
            &SessionEntry::Event {
                kind: replay::RUN_ENDED.into(),
                ts: now_ms(),
                data: json!({}),
            },
        ) {
            Ok(()) => true,
            Err(e) => {
                tracing::error!(session = %self.meta.id, error = %e, "the run's end could not be recorded");
                // The user has to hear this: a message queued behind this
                // run now waits for their next send (no end on record
                // means nothing can be judged as sent after it).
                self.emit(AgentEvent::Error {
                    message: format!(
                        "The task's log couldn't be written ({e}). The run ended, but a message \
                         queued behind it will go with your next message."
                    ),
                    recoverable: true,
                });
                false
            }
        };
        self.set_status(SessionStatus::Idle)?;
        // A run that started no turn and ran no action did nothing — a
        // drive that found the log already answered — and earns no
        // receipt.
        if std::mem::take(&mut self.run_started)
            && (self.run_turns > 0 || self.run_actions > 0)
            && let Some(receipt) = receipt
        {
            self.emit(AgentEvent::TurnFinished {
                duration_ms: receipt.duration_ms,
                action_count: receipt.rows,
            });
        }
        // The counters reset when a run ends, not when one starts, so work
        // done on the resume path (before the loop is entered) still counts.
        self.run_actions = 0;
        self.run_turns = 0;
        // Same boundary for the blast radius: the next run gets a fresh
        // budget and no standing bulk resume.
        self.gate.run_ended();
        Ok(SessionStatus::Idle)
    }

    /// The turn after a tool failed the same way three times: the model is
    /// told so, asked for text only, and the run ends with what it says.
    /// A call it sends anyway is recorded as not run.
    async fn explain_and_stop(
        &mut self,
        entries: &[SessionEntry],
        replayed: &ReplayState,
        stuck: &Stuck,
    ) -> Result<RunOutcome, RuntimeError> {
        let note = format!(
            "Note from the app: the same call to {} failed {REPEATS} times with the same error ({}). Do not call any tool now. Tell the user in plain words what you were trying to do, what went wrong, and what they could do next.",
            stuck.tool, stuck.message
        );
        match self.stream_one_turn(entries, replayed, Some(&note)).await? {
            TurnResult::Text => {
                // A reply of no words (a model that only thought) leaves
                // the user with nothing; say it here instead.
                let said = self.store.last_entry_matching(&self.meta.id, |e| {
                    matches!(e, SessionEntry::Assistant { .. })
                })?;
                let silent = !matches!(
                    said,
                    Some(SessionEntry::Assistant { content: Some(text), .. }) if !text.trim().is_empty()
                );
                if silent {
                    self.say_stopped(stuck);
                }
                Ok(RunOutcome::Quiet)
            }
            TurnResult::Calls(calls) => {
                for call in &calls {
                    let tool = self.registry.get(&call.name);
                    self.refuse_call(
                        call,
                        self.registry.action_label(call),
                        json!({"error": {"type": "not_run", "message": format!("Not run: {} had failed the same way {REPEATS} times, so the run stopped.", stuck.tool)}}),
                        tool.as_ref().map(|t| t.tier()),
                    )?;
                }
                // The model answered with a call instead of the words the
                // user needed; say it here, since nothing else will.
                self.say_stopped(stuck);
                Ok(RunOutcome::Ended(self.finish_run()?))
            }
            TurnResult::Stopped(status) => Ok(RunOutcome::Ended(status)),
        }
    }

    fn say_stopped(&self, stuck: &Stuck) {
        self.emit(AgentEvent::Error {
            message: format!(
                "The task stopped: the same step failed {REPEATS} times with the same problem ({}). Try asking in a different way, or make the change yourself.",
                stuck.message
            ),
            recoverable: true,
        });
    }

    async fn stream_one_turn(
        &mut self,
        entries: &[SessionEntry],
        replayed: &ReplayState,
        note: Option<&str>,
    ) -> Result<TurnResult, RuntimeError> {
        let today = prompt::today_local();
        let catalog = crate::skills::load(&self.config.skills);
        let skills: &[crate::skills::Skill] =
            if self.registry.get(crate::tools::skills::USE_SKILL).is_some() {
                &catalog.skills
            } else {
                &[]
            };
        let shell = self
            .registry
            .get(crate::tools::shell::RUN_COMMAND)
            .map(|_| crate::tools::shell::shell_tools());
        let system = prompt::assemble(&PromptEnv {
            model_label: &self.config.model,
            today: &today,
            folders: self
                .ctx
                .guard
                .roots()
                .iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect(),
            permission_mode: self.gate.mode(),
            profile_instructions: &self.config.profile_instructions,
            project_instructions: &self.config.project_instructions,
            web: crate::tools::web::access(self.registry.as_ref(), self.config.model_searches_web),
            skills,
            shell: shell.as_ref(),
        });
        let mut messages = vec![ChatMessage::system(system)];
        messages.extend(replayed.messages.clone());
        // The note rides on the newest message, never logged: a system
        // message in the middle of a history is refused by some providers.
        if let Some(note) = note
            && let Some(last) = messages.last_mut()
        {
            let content = last.content.get_or_insert_with(String::new);
            content.push_str("\n\n");
            content.push_str(note);
        }

        let request = ChatRequest {
            model: self.config.model.clone(),
            messages,
            tools: self.registry.offered(entries, skills),
            temperature: self.config.temperature,
            reasoning_effort: self.config.thinking.effort().map(String::from),
            text_only: note.is_some(),
        };

        // What this request contains, by its newest user message: stamped
        // on the step it produces, and announced now so the view can stop
        // calling a queued message queued the moment a request holds it.
        let seen = replayed.last_user_id.clone();
        self.set_status(SessionStatus::Running)?;
        self.run_turns += 1;
        self.emit(AgentEvent::TurnStarted {
            turn_id: new_id(),
            answers_through: seen.clone(),
        });

        // Opening the stream is itself interruptible: a local runtime can sit
        // on an accepted connection for minutes while it loads a model, and
        // Stop has to work during that window too.
        let cancel = self.cancel.clone();
        let opened = tokio::select! {
            _ = cancel.cancelled() => {
                let _ = self.finish_run();
                return Ok(TurnResult::Stopped(SessionStatus::Idle));
            }
            opened = self.provider.chat_stream(&request) => opened,
        };
        let mut stream = match opened {
            Ok(s) => s,
            Err(e) => {
                // Never strand the session showing Running: report the
                // failure and return to Idle so the user can retry.
                self.emit(AgentEvent::Error {
                    message: e.to_string(),
                    recoverable: true,
                });
                let _ = self.finish_run();
                return Ok(TurnResult::Stopped(SessionStatus::Idle));
            }
        };

        let mut streamed = Streamed::default();
        let mut calls: Vec<ToolCall> = Vec::new();
        let mut usage: Option<Usage> = None;
        let stop: StopReason;
        let cancel = self.cancel.clone();

        use futures_util::StreamExt;
        loop {
            tokio::select! {
                _ = cancel.cancelled() => {
                    // Partial output is persisted and marked interrupted;
                    // the session returns to Idle so the user can redirect.
                    self.persist_assistant(&mut streamed, &[], usage, None, true, seen.clone())?;
                    let _ = self.finish_run();
                    return Ok(TurnResult::Stopped(SessionStatus::Idle));
                }
                ev = stream.next() => match ev {
                    Some(ProviderEvent::TextDelta(t)) => {
                        if streamed.thinking_over() {
                            self.emit(AgentEvent::ThinkingEnded);
                        }
                        streamed.text.push_str(&t);
                        self.emit(AgentEvent::TextDelta { delta: t });
                    }
                    Some(ProviderEvent::ThinkingDelta(t)) => {
                        if streamed.think(&t) {
                            self.emit(AgentEvent::ThinkingStarted);
                        }
                    }
                    Some(ProviderEvent::ToolCallsStarted) => {
                        if streamed.thinking_over() {
                            self.emit(AgentEvent::ThinkingEnded);
                        }
                    }
                    Some(ProviderEvent::ToolCallReady(c)) => calls.push(c),
                    Some(ProviderEvent::Usage(u)) => usage = Some(u),
                    Some(ProviderEvent::Done(s)) => { stop = s; break; }
                    Some(ProviderEvent::Error(failure)) => {
                        self.persist_assistant(&mut streamed, &[], usage, None, true, seen.clone())?;
                        self.emit(AgentEvent::Error { message: failure.transcript(), recoverable: true });
                        let _ = self.finish_run();
                        return Ok(TurnResult::Stopped(SessionStatus::Idle));
                    }
                    None => {
                        self.persist_assistant(&mut streamed, &[], usage, None, true, seen.clone())?;
                        self.emit(AgentEvent::Error {
                            message: crate::protocol::StreamFailure::Dropped { detail: None }
                                .transcript(),
                            recoverable: true,
                        });
                        let _ = self.finish_run();
                        return Ok(TurnResult::Stopped(SessionStatus::Idle));
                    }
                }
            }
        }

        self.persist_assistant(&mut streamed, &calls, usage, Some(stop), false, seen)?;

        if calls.is_empty() {
            Ok(TurnResult::Text)
        } else {
            Ok(TurnResult::Calls(calls))
        }
    }

    /// `answers_through` is the newest user message the step's request
    /// contained — recorded so a message queued while the reply streamed
    /// (logged before this entry, never seen by the model) is not read back
    /// as answered. Every path through here stamps it, the interrupted
    /// ones included: a message queued during a stopped reply still waits
    /// for the next run.
    fn persist_assistant(
        &mut self,
        streamed: &mut Streamed,
        calls: &[ToolCall],
        usage: Option<Usage>,
        stop: Option<StopReason>,
        interrupted: bool,
        answers_through: Option<String>,
    ) -> Result<(), RuntimeError> {
        streamed.thinking_over();
        let ends_the_turn =
            calls.is_empty() && !crate::storage::sessions::cut_off(interrupted, stop);
        let (content, thinking, thinking_ms) = streamed.said(ends_the_turn);
        let entry_id = new_id();
        self.store.append(
            &self.meta.id,
            &SessionEntry::Assistant {
                id: entry_id.clone(),
                ts: now_ms(),
                content,
                tool_calls: calls.to_vec(),
                model: self.config.model.clone(),
                usage,
                stop,
                interrupted,
                answers_through,
                thinking,
                thinking_ms,
            },
        )?;
        // Announced here, after the append and before any dispatch: the
        // frontend's re-attach depends on every persisted step being
        // named, on every path through this funnel.
        self.emit(AgentEvent::StepPersisted { entry_id });
        Ok(())
    }

    async fn dispatch_calls(
        &mut self,
        calls: Vec<ToolCall>,
    ) -> Result<DispatchOutcome, RuntimeError> {
        let mut queue = std::collections::VecDeque::from(calls);
        while let Some(call) = queue.pop_front() {
            // -- intercepted: update_plan mutates plan state, never parks
            if call.name == UPDATE_PLAN {
                match PlanArgs::parse(&call.arguments) {
                    Ok(plan) => {
                        self.emit(AgentEvent::Progress {
                            steps: plan.steps.clone(),
                            note: plan.note.clone(),
                        });
                        self.plan = Some(plan);
                        self.record_tool_result(
                            &call.id,
                            &call.name,
                            ToolResultStatus::Ok,
                            json!({"ok": true}),
                        )?;
                    }
                    Err(e) => {
                        self.record_tool_result(
                            &call.id,
                            &call.name,
                            ToolResultStatus::Error,
                            e.to_result_value(),
                        )?;
                    }
                }
                continue;
            }

            // -- intercepted: ask_user parks the run
            if call.name == ASK_USER {
                match AskUserArgs::parse(&call.arguments) {
                    Ok(questions) => {
                        self.pending = Some(Pending::Question {
                            call: call.clone(),
                            remaining: queue.into_iter().collect(),
                        });
                        // Card BEFORE status — the order park_approval uses.
                        // Status-first opened a frame in which the frontend
                        // saw "parked, no card" and flashed its reload
                        // affordance before every question (tenth round).
                        self.emit(AgentEvent::AskUser {
                            call_id: call.id.clone(),
                            questions,
                        });
                        self.set_status(SessionStatus::AwaitingAnswer)?;
                        return Ok(DispatchOutcome::Parked(SessionStatus::AwaitingAnswer));
                    }
                    Err(e) => {
                        self.record_tool_result(
                            &call.id,
                            &call.name,
                            ToolResultStatus::Error,
                            e.to_result_value(),
                        )?;
                        continue;
                    }
                }
            }

            let Some(tool) = self.registry.get(&call.name) else {
                self.record_tool_result(
                    &call.id,
                    &call.name,
                    ToolResultStatus::Error,
                    json!({"error": {"type": "unknown_tool", "message": format!("no tool named '{}'", call.name)}}),
                )?;
                continue;
            };

            // Resolve path args for scope matching; failures just mean the
            // gate sees fewer paths (safe: scoped rules won't match).
            let paths: Vec<PathBuf> = tool
                .arg_paths(&call.arguments)
                .iter()
                .filter_map(|raw| {
                    self.ctx
                        .guard
                        .resolve(raw)
                        .or_else(|_| self.ctx.guard.resolve_entry(raw))
                        .ok()
                })
                .collect();

            // A whole-file overwrite is composed from the assistant's
            // picture of the file, which is only as fresh as its last
            // read. Refuse it when that picture may predate the user's own
            // edits, BEFORE the card: there is nothing to approve, since
            // the write will not run.
            // A call the tool can already tell will fail is refused here,
            // with the tool's own reasons: a card for it would ask the user
            // to approve something that cannot run.
            if let Err(e) = tool.check(&call.arguments, &self.ctx).await {
                self.refuse_call(
                    &call,
                    tool.summarize(&call.arguments),
                    e.to_result_value(),
                    Some(tool.tier()),
                )?;
                continue;
            }

            let target = self.check_target(tool.as_ref(), &call, None).await?;
            if let Some(message) = target.refusal {
                self.refuse_call(
                    &call,
                    tool.summarize(&call.arguments),
                    json!({"error": {"type": STALE_OVERWRITE, "message": message}}),
                    Some(tool.tier()),
                )?;
                continue;
            }

            // Per-call tier: some tools are riskier with certain arguments.
            let tier = tool.tier_for(&call.arguments);

            // Clone-before-first-mutation, before the call runs or is asked
            // about. Success rides the approval entry as backup_id; failure
            // is never a silent skip — even an auto-approved call is forced
            // onto a card, and approving a card that carries the error is
            // the explicit "proceed without backup" override. Lenient about
            // unresolvable targets at card time: an out-of-grant path fails
            // in execute with the sandbox's own, better error.
            let ComputedBackup {
                id: mut backup_id,
                fresh: mut backup_fresh,
                error: mut backup_error,
            } = self.compute_backups(tool.as_ref(), &call.arguments, false, false);

            match self.gate.check(tool.name(), tier, &paths) {
                GateDecision::Allow if backup_error.is_none() => {
                    self.execute_and_record(tool, &call, &ExecOpts::default())
                        .await?;
                }
                decision => {
                    let paused_after = match decision {
                        GateDecision::PauseForReview { auto_approved } => Some(auto_approved),
                        _ => None,
                    };
                    let escalation = tool.preflight(&call.arguments, &self.ctx).await;
                    // Shell children bypass PathGuard; the pre-command tree
                    // clone closes that gap. Fresh always: on deny it is
                    // discarded like any clone the denied request caused. Run
                    // off the async worker — a non-APFS grant is a real
                    // recursive copy, and blocking the executor would freeze
                    // every session, not just this card.
                    if tool.clones_grant_tree() {
                        let backup = self.ctx.backup.clone();
                        let label = new_id();
                        let cloned =
                            tokio::task::spawn_blocking(move || backup.clone_tree(&label)).await;
                        match cloned {
                            Ok(Ok(id)) => {
                                backup_id = Some(id);
                                backup_fresh = true;
                            }
                            Ok(Err(e)) => backup_error = Some(e.to_string()),
                            Err(e) => backup_error = Some(format!("backup task failed: {e}")),
                        }
                    }
                    // A single-file override card promises a re-take on
                    // approval; a tree clone's card never does.
                    let backup_rearm = backup_error.is_some() && !tool.clones_grant_tree();
                    // What the file this call would replace looked like
                    // when the check above read it. Answering the card
                    // compares it again, which is the only cover for a
                    // write to a file the assistant never read: the log has
                    // nothing to say about such a file, and the card can
                    // sit parked across restarts while the user edits it
                    // (twentieth round). Reused rather than re-read — a
                    // second hash here was both a wasted pass over the file
                    // and a gap in which the card could record something
                    // the check never saw (twenty-first round).
                    let target_digest = target.digest;
                    // A destructive card itemises what goes to the Trash —
                    // kind and size of each entry, as it is now — and
                    // carries the model's reason. Stat'd off the async
                    // worker like the tree clone above: a folder walk is
                    // real filesystem work.
                    let trash_detail = self.describe_trash(tool.as_ref(), &call.arguments).await;
                    let preview = tool.preview(&call.arguments);
                    // A fresh park has no prior card to restore; the
                    // returned card (if any) is dropped with the error.
                    let status = self
                        .park_approval(ApprovalCard {
                            call: call.clone(),
                            remaining: queue.into_iter().collect(),
                            paused_after,
                            backup_id,
                            backup_fresh,
                            backup_error,
                            backup_rearm,
                            escalation,
                            target_digest,
                            trash_detail,
                            preview,
                            paths: Self::card_paths(tool.as_ref(), &call.arguments),
                        })
                        .map_err(|(e, _)| e)?;
                    return Ok(DispatchOutcome::Parked(status));
                }
            }
        }
        Ok(DispatchOutcome::AllDone)
    }

    /// The one execution funnel. The created-by-session records for this
    /// call are settled here, because this is where every mutation —
    /// auto-approved or carded — finishes.
    async fn execute_and_record(
        &mut self,
        tool: Arc<dyn Tool>,
        call: &ToolCall,
        opts: &ExecOpts,
    ) -> Result<(), RuntimeError> {
        self.emit(AgentEvent::ToolStarted {
            call_id: call.id.clone(),
            tool: call.name.clone(),
            summary: tool.summarize(&call.arguments),
        });
        let (status, result) = match tool.execute(call.arguments.clone(), &self.ctx, opts).await {
            Ok(v) => (ToolResultStatus::Ok, v),
            Err(e) => (ToolResultStatus::Error, e.to_result_value()),
        };
        self.run_actions += 1;
        let named = if status == ToolResultStatus::Ok {
            tool.file_changes(&call.arguments)
        } else {
            Vec::new()
        };
        self.record_tool_result(&call.id, &call.name, status, result)?;
        self.emit(AgentEvent::ToolFinished {
            call_id: call.id.clone(),
            status,
            summary: tool.summarize(&call.arguments),
            tier: Some(tool.tier()),
        });
        let mut altered = false;
        for change in &named {
            altered |= changes::apply(&mut self.changed, change);
        }
        if altered {
            self.emit(AgentEvent::FileChanged {
                changed: self.changed.clone(),
                version: self.tool_entries,
            });
        }
        Ok(())
    }

    /// Record a call the runtime refused to run at all, and show it.
    ///
    /// The pair of events matters as much as the record: the live action
    /// feed builds a row on ToolStarted and completes it on ToolFinished,
    /// and drops a finish with no row to match. Emitting only the finish
    /// made every refusal invisible while the run was in progress — the
    /// action simply never appeared, and turned up later when the
    /// transcript was rebuilt from the log (eighteenth round).
    fn refuse_call(
        &mut self,
        call: &ToolCall,
        summary: String,
        result: Value,
        tier: Option<RiskTier>,
    ) -> Result<(), RuntimeError> {
        self.emit(AgentEvent::ToolStarted {
            call_id: call.id.clone(),
            tool: call.name.clone(),
            summary: summary.clone(),
        });
        self.record_tool_result(&call.id, &call.name, ToolResultStatus::Error, result)?;
        self.emit(AgentEvent::ToolFinished {
            call_id: call.id.clone(),
            status: ToolResultStatus::Error,
            summary,
            tier,
        });
        Ok(())
    }

    fn record_tool_result(
        &mut self,
        call_id: &str,
        name: &str,
        status: ToolResultStatus,
        result: Value,
    ) -> Result<(), RuntimeError> {
        self.store.append(
            &self.meta.id,
            &SessionEntry::Tool {
                call_id: call_id.to_string(),
                ts: now_ms(),
                name: name.to_string(),
                status,
                result,
            },
        )?;
        self.tool_entries += 1;
        Ok(())
    }

    /// Everything one call needs to know about the file it would change,
    /// answered from one reading of that file.
    ///
    /// ## What a whole-file write is compared against
    ///
    /// Its content is composed from whatever the assistant last saw. If
    /// the file has changed since, writing that content discards the
    /// change — and the backup does not hold it either: the copy is
    /// deliberately the version from before ANY edits (the user's
    /// 2026-08-13 decision). Two things can say the file has changed, and
    /// the caller supplies whichever it has:
    ///
    /// * the LOG — `read_file` and `write_file` record the digest of a
    ///   file they saw ENTIRE, so a truncated or offset read licenses
    ///   nothing and a file the task created is seen like any other;
    /// * the CARD — `expected` is the digest taken when the card was made.
    ///   The log is silent about a file the assistant never read, and that
    ///   blind write still must not land on top of an edit made while its
    ///   card waited.
    ///
    /// The card is asked first: it covers files the log knows nothing
    /// about, and when both speak they agree.
    ///
    /// ## What passes without a refusal
    ///
    /// * the path holds no file — creating one discards nothing;
    /// * the file cannot be read at all — the write is about to meet that
    ///   same error and will report it far better;
    /// * the file already holds exactly what this call would write — the
    ///   write changes nothing, so there is nothing to discard;
    /// * nothing is known about the file — no digest in the log and none
    ///   on the card. A blind write is covered by the card and the
    ///   pre-change copy instead.
    ///
    /// ## The other question
    ///
    /// `holds_output` answers the crash window, where a decision is on
    /// disk and the call's result is not, so the tool may or may not have
    /// run — but only as far as the file's BYTES can say it, which means
    /// only for a whole-file write. Every other mutating tool is answered
    /// from existence instead, by [`SessionRuntime::call_left_no_file`],
    /// at the one site that uses the answer.
    ///
    /// Asking all of this together is what keeps the answers consistent —
    /// they are made about one reading of one file, where three separate
    /// functions hashed it up to four times per approval and could
    /// disagree about what they saw.
    async fn check_target(
        &self,
        tool: &dyn Tool,
        call: &ToolCall,
        expected: Option<&str>,
    ) -> Result<TargetCheck, RuntimeError> {
        let Some(raw) = tool.overwrites_whole_file(&call.arguments) else {
            // Not a whole-file write: nothing to refuse, and no digest for
            // a card. The crash-window question is asked separately, by
            // the one caller that uses the answer — see
            // [`SessionRuntime::call_left_no_file`].
            return Ok(TargetCheck::default());
        };
        let Ok(resolved) = self.ctx.guard.resolve(&raw) else {
            return Ok(TargetCheck::default());
        };
        let hashed = self.digest_off_thread(&resolved).await?;
        let wanted = tool
            .whole_file_content(&call.arguments)
            .map(|c| crate::digest::of_bytes(c.as_bytes()));

        let holds_output = match (&hashed, &wanted) {
            (Ok(now), Some(wanted)) => Some(now == wanted),
            // A path with no file is a definite NO whatever the call's
            // content turns out to be: a write that ran leaves a file
            // behind. Deciding this on the content first meant a malformed
            // call answered "cannot tell", and the caller's conservative
            // reading of that recorded a forfeit against a path the write
            // never touched (twenty-first round).
            (Err(e), _) if e.kind() == std::io::ErrorKind::NotFound => {
                tool.run_leaves_a_file().then_some(false)
            }
            _ => None,
        };
        let mut check = TargetCheck {
            // Only a real digest rides the card. A path that held no file
            // records nothing, deliberately: if one appears while the card
            // waits, approving COPIES it before the write and the user can
            // get it back (sixteenth round). Refusing instead would be
            // tidier and no safer, and it would cost the create flow a
            // second card in the ordinary case where the file appearing is
            // the task's own earlier work (2026-08-13, the user's call).
            digest: hashed.as_ref().ok().cloned(),
            holds_output,
            refusal: None,
        };
        let Ok(now) = &hashed else {
            return Ok(check);
        };
        if holds_output == Some(true) {
            return Ok(check);
        }
        let name = crate::tools::display_name(&raw);
        check.refusal = match expected {
            Some(expected) if expected != now => Some(format!(
                "{name} has changed since this was proposed. Replacing it wholesale would \
                 discard that change. Read it, then either write a replacement based on what is \
                 there now, or use edit_file to change only the part you mean."
            )),
            _ => match self.last_look(&resolved).await? {
                LastLook::Never => None,
                LastLook::Part => Some(format!(
                    "You have not read all of {name}, and a whole-file write replaces \
                     everything — the part you have not read would be deleted. Read it in one \
                     call (read_file takes a limit; total_lines in its result says how many \
                     lines to ask for), or use edit_file to change only the part you mean."
                )),
                LastLook::Whole(seen) if &seen == now => None,
                LastLook::Whole(_) => Some(format!(
                    "{name} is not what you last read — it has changed since. Replacing it \
                     wholesale would discard that change. Read it again, then either write a \
                     replacement based on what is there now, or use edit_file to change only the \
                     part you mean."
                )),
            },
        };
        Ok(check)
    }

    /// Is this call's target empty, for a tool whose successful run always
    /// leaves a file there? True is proof the call never ran.
    ///
    /// False is "cannot say" — the target holds something, the tool makes
    /// no such promise, or the path does not resolve. The caller reads
    /// "cannot say" conservatively.
    async fn call_left_no_file(&self, tool: &dyn Tool, args: &Value) -> Result<bool, RuntimeError> {
        if !tool.run_leaves_a_file() {
            return Ok(false);
        }
        let Some(raw) = tool.mutation_targets(args).into_iter().next() else {
            return Ok(false);
        };
        // One hop, resolve and stat together: the resolve is the part that
        // blocks — the guard walks the path component by component and
        // canonicalises it, so on a sleeping external volume it waits for
        // the spin-up.
        //
        // Moving this off the executor was extended to `check_target` in
        // the twenty-fifth round on the reasoning that it removed a stall
        // there. It did not: the same path is already resolved inline
        // fifteen lines earlier in `dispatch_calls`, and the approve path
        // resolves it inline three more times and copies the whole file
        // inline besides. That change is reverted (2026-08-13) rather than
        // kept for a benefit it does not deliver. Resolving once and
        // passing the result along is the fix, and it belongs with the
        // dispatch path, which has converged.
        //
        // An unresolvable path answers "cannot say": the sandbox will fail
        // the execute with its own, better error, and nothing here should
        // read a path it could not even resolve as evidence about what ran.
        // A pool failure is not an answer either — read as one it could
        // become permission, which is the rule `digest_off_thread` states
        // for the same reason.
        let guard = self.ctx.guard.clone();
        tokio::task::spawn_blocking(move || guard.resolve(&raw).map(|target| !target.exists()))
            .await
            .map_err(|e| RuntimeError::InvalidState(format!("could not check the file: {e}")))
            .map(|resolved| resolved.unwrap_or(false))
    }

    /// The one path a card is about, resolved. Every mutating tool in this
    /// build takes a single target, and `compute_backups` says so; naming
    /// the rule once keeps the sites that ask from drifting apart from it
    /// (twenty-third round).
    fn mutation_target(&self, tool: &dyn Tool, args: &Value) -> Option<PathBuf> {
        tool.mutation_targets(args)
            .first()
            .and_then(|raw| self.ctx.guard.resolve(raw).ok())
    }

    /// Hash a file without blocking the executor. Hashing streams, so the
    /// memory is bounded, but the READ is not — a large file on a slow
    /// volume would otherwise stall every session sharing this runtime,
    /// which is why the tree clone was moved off the executor too
    /// (twentieth round).
    ///
    /// Two failures, kept apart. The INNER result is what the file has to
    /// say (absent, unreadable), which callers turn into a verdict. An
    /// outer error is the blocking pool failing to run the work at all —
    /// nothing to do with the file — and it propagates, because every
    /// caller reads "cannot hash" as "let the write through", and a pool
    /// failure must not quietly become permission (twenty-first round).
    async fn digest_off_thread(
        &self,
        path: &Path,
    ) -> Result<std::io::Result<String>, RuntimeError> {
        let owned = path.to_path_buf();
        tokio::task::spawn_blocking(move || crate::digest::of_file(&owned))
            .await
            .map_err(|e| RuntimeError::InvalidState(format!("could not check the file: {e}")))
    }

    /// What the assistant's last look at `path` was, according to the log.
    ///
    /// Only the tools in [`crate::tools::fs::DIGEST_RECORDING_TOOLS`] are
    /// consulted: a look is a thing a tool opts into recording, not a
    /// shape a result happens to have. Matching on the shape alone made
    /// `list_dir` a look, and would have made every future tool returning
    /// a `path` one too (twentieth round).
    ///
    /// Carrying a digest is what makes a look a WHOLE one, so a truncated
    /// read and a read from an offset both report `Part`.
    ///
    /// A log that cannot be read is an error, not a verdict. Answering
    /// "changed" would refuse every wholesale write with an instruction
    /// the model cannot satisfy — re-reading the target does not make the
    /// LOG readable — and the run would spin until the turn cap
    /// (eighteenth round).
    async fn last_look(&self, path: &Path) -> Result<LastLook, RuntimeError> {
        let target = path.to_string_lossy().into_owned();
        // Off the executor for the same reason the hash is: this reads the
        // whole log, which holds the full text of every file the session
        // has read and is routinely LARGER than the file being hashed
        // beside it. Moving one and not the other left the bigger blocking
        // read on the executor (twenty-second round).
        let store = self.store.clone();
        let id = self.meta.id.clone();
        let newest = tokio::task::spawn_blocking(move || {
            store.last_entry_matching(&id, |entry| {
                matches!(
                    entry,
                    SessionEntry::Tool { name, status: ToolResultStatus::Ok, result, .. }
                        if crate::tools::fs::DIGEST_RECORDING_TOOLS.contains(&name.as_str())
                            && result.get("path").and_then(Value::as_str) == Some(target.as_str())
                )
            })
        })
        .await
        .map_err(|e| {
            RuntimeError::InvalidState(format!("could not read the session log: {e}"))
        })??;
        Ok(match newest {
            None => LastLook::Never,
            Some(SessionEntry::Tool { result, .. }) => {
                match result.get(crate::tools::fs::DIGEST).and_then(Value::as_str) {
                    Some(d) => LastLook::Whole(d.to_string()),
                    None => LastLook::Part,
                }
            }
            // Unreachable: the predicate above matches only Tool entries.
            Some(_) => LastLook::Never,
        })
    }

    /// Compute (or, when `heal`, re-arm) the pre-mutation backups for a
    /// call's targets: the last outcome wins and any failure is carried as
    /// the card error. `unresolvable_is_error` picks the contract for a
    /// target the guard cannot resolve: at card time it is skipped (the
    /// sandbox will fail the execute with a better error), but at approve
    /// time an unverifiable target is a degradation that must re-present
    /// the card, never pass as "healed" (sixth round).
    fn compute_backups(
        &self,
        tool: &dyn Tool,
        args: &Value,
        heal: bool,
        unresolvable_is_error: bool,
    ) -> ComputedBackup {
        let targets = tool.mutation_targets(args);
        // One card carries one backup id. Every tool today mutates at most
        // one path; a second target would silently lose protection
        // tracking (only the last id would ever be re-verified), so refuse
        // loudly and force the card until tracking grows up (sixth round).
        if targets.len() > 1 {
            return ComputedBackup {
                error: Some(
                    "this action changes more than one file, which backups cannot track yet".into(),
                ),
                ..ComputedBackup::default()
            };
        }
        let mut computed = ComputedBackup::default();
        for raw in targets {
            match self.ctx.guard.resolve(&raw) {
                Ok(resolved) => {
                    let outcome = if heal {
                        self.ctx.backup.rearm_backup(&resolved)
                    } else {
                        self.ctx.backup.ensure_backup(&resolved)
                    };
                    match outcome {
                        Ok(Some(b)) => {
                            computed.id = Some(b.id);
                            computed.fresh = b.fresh;
                        }
                        // Nothing there to copy: the card carries no
                        // backup, and the approve-time check below is what
                        // catches a file appearing there in the meantime.
                        Ok(None) => {}
                        Err(e) => computed.error = Some(e.to_string()),
                    }
                }
                Err(e) if unresolvable_is_error => computed.error = Some(e.to_string()),
                Err(_) => {}
            }
        }
        computed
    }

    /// The card's tier and summary, derived once per card so the persisted
    /// entry and the emitted event can never come from separate
    /// derivations (seventh round).
    fn card_shape(&self, call: &ToolCall) -> (RiskTier, String) {
        let tool = self.registry.get(&call.name);
        let tier = tool
            .as_ref()
            .map(|t| t.tier_for(&call.arguments))
            .unwrap_or(RiskTier::Write);
        let summary = tool
            .map(|t| t.summarize(&call.arguments))
            .unwrap_or_else(|| crate::tools::UNKNOWN_ACTION.to_string());
        (tier, summary)
    }

    /// The one PermissionRequest constructor: park_approval uses it for new
    /// cards and resume() to re-show a restored one, so a new card field
    /// cannot land in one emitter and not the other (sixth round: three
    /// hand-mirrored constructions). Tier and summary come from the caller
    /// — one derivation per card.
    fn emit_approval_card(
        &self,
        request_id: String,
        card: &ApprovalCard,
        tier: RiskTier,
        summary: String,
    ) {
        self.emit(AgentEvent::PermissionRequest {
            request_id,
            call_id: card.call.id.clone(),
            tool: card.call.name.clone(),
            tier,
            summary,
            args: card.call.arguments.clone(),
            destructive: tier == RiskTier::Delete,
            can_remember: card.can_remember(tier),
            preview: card.preview.clone(),
            paths: card.paths.clone(),
            paused_after: card.paused_after,
            backup_error: card.backup_error.clone(),
            backup_rearm: card.backup_rearm,
            escalation: card.escalation.clone(),
            trash_detail: card.trash_detail.clone().map(Box::new),
        });
    }

    /// The itemised half of a destructive card, for a call that sends
    /// something to the Trash; `None` for every other call. Runs the stats
    /// off the async worker — a folder walk is real filesystem work, and
    /// blocking the executor would freeze every session, not just this
    /// card. A stat task that dies costs the card its item list, never the
    /// run: the summary and the bare path list still show.
    async fn describe_trash(&self, tool: &dyn Tool, args: &Value) -> Option<TrashDetail> {
        let proposal = tool.trash_proposal(args, &self.ctx.guard)?;
        let guard = self.ctx.guard.clone();
        tokio::task::spawn_blocking(move || trash::describe(&guard, proposal))
            .await
            .ok()
    }

    /// Park the run on a fresh approval card: append the request entry,
    /// emit the event, hold the pending state, set the status. The ONE
    /// place a new card comes into being — dispatch and the approve-time
    /// re-present both go through here, so they cannot drift, and the
    /// pending state holds the card WHOLE rather than copying it
    /// field-by-field (seventh round). A re-present supersedes the
    /// previous request for the same call: no decision is recorded for it,
    /// and replay treats the latest request as the open one.
    /// On an append failure nothing was parked and the card comes back to
    /// the caller (repark_degraded restores it as the still-open
    /// original); on a status-write failure the card IS parked — the log
    /// and pending agree — and the error carries no card. Boxed: the card
    /// holds full call arguments, too big for an Err variant by value.
    fn park_approval(
        &mut self,
        card: ApprovalCard,
    ) -> Result<SessionStatus, (RuntimeError, Option<Box<ApprovalCard>>)> {
        let (tier, summary) = self.card_shape(&card.call);
        let request_id = new_id();
        if let Err(e) = self.store.append(
            &self.meta.id,
            &SessionEntry::ApprovalRequest {
                id: request_id.clone(),
                ts: now_ms(),
                call_id: card.call.id.clone(),
                tool: card.call.name.clone(),
                summary: summary.clone(),
                risk: tier,
                can_remember: card.can_remember(tier),
                preview: card.preview.clone(),
                paths: card.paths.clone(),
                paused_after: card.paused_after,
                backup_id: card.backup_id.clone(),
                backup_fresh: card.backup_fresh,
                backup_error: card.backup_error.clone(),
                backup_rearm: card.backup_rearm,
                escalation: card.escalation.clone(),
                target_digest: card.target_digest.clone(),
                trash_detail: card.trash_detail.clone(),
            },
        ) {
            // The backup state this request created must not outlive the
            // failed park: the log has no entry naming it and no card will
            // ever exist to deny it, so left alone a file snapshot — or a
            // whole tree copy, for shell — would sit until the GC
            // (eleventh round), and a created-by-session record would
            // exempt the path from backups for good (thirteenth).
            // No record RESTORE is needed here: a park-time fresh clone
            // only exists for files that had no prior record (a Forfeit or
            // stale baseline errors into a card before any clone), so
            // discard's record erasure restores exactly the prior state.
            // Coverage note: unreachable end-to-end in the harness — every
            // path to a park appends an assistant or result entry first,
            // and the only fault injection available (log-as-directory)
            // fails all appends alike, so the earlier append dies before
            // any clone is taken. The mirror of this rule at the
            // decision-append site IS reproduced across a reload
            // (a_forfeit_survives_a_failed_approve_and_its_denial).
            // No card ever existed, so nothing this request proposed ran.
            self.undo_card_backup(card.backup_fresh, card.backup_id.as_ref(), true);
            return Err((e.into(), Some(Box::new(card))));
        }
        self.emit_approval_card(request_id.clone(), &card, tier, summary);
        self.pending = Some(Pending::Approval {
            request_id,
            prior_decision: None,
            card: Box::new(card),
        });
        if let Err(e) = self.set_status(SessionStatus::AwaitingApproval) {
            return Err((e, None));
        }
        Ok(SessionStatus::AwaitingApproval)
    }

    /// Resolve a parked approval. `for_request` names the card the caller
    /// is answering: a stale id is rejected, so a click aimed at a card
    /// that was superseded mid-flight can never answer the replacement the
    /// user has not seen (sixth round). Every production caller passes
    /// `Some` — resume() included; `None` bypasses the check and exists
    /// only for tests, which answer whatever card their scripted engine
    /// parked on. Persists the decision FIRST, then executes (or records
    /// the denial), then continues the run.
    pub async fn resolve_approval(
        &mut self,
        for_request: Option<&str>,
        approved: bool,
        message: Option<String>,
        remember: bool,
    ) -> Result<SessionStatus, RuntimeError> {
        let outcome = self
            .resolve_approval_step(for_request, approved, message, remember)
            .await?;
        self.settle(outcome)
    }

    /// [`Self::resolve_approval`] minus the finish — see [`RunOutcome`].
    pub async fn resolve_approval_step(
        &mut self,
        for_request: Option<&str>,
        approved: bool,
        message: Option<String>,
        remember: bool,
    ) -> Result<RunOutcome, RuntimeError> {
        // "Replaced" is only true when a DIFFERENT approval is open; with
        // nothing pending (or a question pending) the accurate answer is
        // the "already answered" message below — telling the user to
        // answer a card that does not exist pointed them at a ghost
        // (seventh round).
        if let Some(want) = for_request
            && let Some(Pending::Approval { request_id, .. }) = &self.pending
            && request_id != want
        {
            return Err(RuntimeError::InvalidState(
                "This card was replaced. Answer the one now on screen.".into(),
            ));
        }
        // A parked question (or nothing at all) is not this method's to
        // consume — take only once an approval is confirmed pending, so
        // the error path below cannot destroy a question the user is
        // still answering (eighth round).
        let held = self
            .pending
            .take_if(|p| matches!(p, Pending::Approval { .. }));
        let Some(Pending::Approval {
            request_id,
            prior_decision,
            card,
        }) = held
        else {
            // Reached when a card is answered that the engine no longer
            // considers open — the user needs the ACCURATE next step: with
            // a question parked, "send a message" only queues, so the
            // guidance must point at the question instead (ninth round).
            return Err(RuntimeError::InvalidState(
                match &self.pending {
                    Some(Pending::Question { .. }) => {
                        "This request was already answered. Answer the question now on screen."
                    }
                    _ => "This request was already answered. Send a message to carry on.",
                }
                .into(),
            ));
        };
        // Running is written here, before the checks and the decision
        // entry: from this point the task is acting on the answer, and
        // the status is what the sidebar and the view say about it (and
        // what a rebuilt runtime reads as "interrupted" when the app died
        // mid-run). Nothing decides from it whether a message queues —
        // that is read from the log. Any failure below hands the card
        // back with its parked status (restore_card); a refused status
        // write hands the card back untouched.
        if let Err(e) = self.set_status(SessionStatus::Running) {
            self.pending = Some(Pending::Approval {
                request_id,
                prior_decision,
                card,
            });
            return Err(e);
        }
        // The one lookup this resolution needs: the degradation checks,
        // the forfeit bookkeeping, and the execution all speak about the
        // same call.
        let tool = self.registry.get(&card.call.name);

        // The read-before-overwrite question is asked HERE too, not only
        // where the call was dispatched. Every whole-file write parks, and
        // a parked card outlives restarts: the user can edit the file
        // themselves in the minutes (or days) before they click Allow, and
        // approving then executed a write composed against the version
        // from before their edits (eighteenth round). Asked before any
        // copy is taken below, so a call that will not run leaves no copy
        // behind.
        // A failure to ANSWER the question leaves the card open, like
        // every other failed resolution here: the log is what says whether
        // the file has been read, and a log that cannot be read is not an
        // answer. Bailing out with `?` instead consumed the card and left
        // the user clicking at a ghost (the ninth round's rule).
        // Carried out of the one check below, so the crash-window question
        // is answered about the same reading of the file the refusal
        // decision was made from. Asking it again separately let the two
        // decide about different file states (twenty-first round).
        let mut holds_output: Option<bool> = None;
        let refusal = match (&tool, approved) {
            (Some(t), true) => match self
                .check_target(t.as_ref(), &card.call, card.target_digest.as_deref())
                .await
            {
                Ok(check) => {
                    holds_output = check.holds_output;
                    check.refusal
                }
                Err(e) => {
                    self.restore_card(Pending::Approval {
                        request_id,
                        prior_decision,
                        card,
                    });
                    return Err(e);
                }
            },
            _ => None,
        };

        // Crash window, create-shaped card: a decision is already on disk
        // and the file that was absent when the card was made is there
        // now, holding exactly what this call would write. The write ran;
        // the app died before its result landed. Nothing here may copy that
        // file — it is the agent's draft, not a version from before this
        // task. What it MUST do is say so in the index, or the next change
        // to that path would clone the draft as the user's original with
        // nothing to warn them (eighteenth round: the skip alone left no
        // copy and no record).
        //
        // "Cannot tell" counts as yes here: a shell command's output is not
        // a known byte string, and taking no copy is the conservative side
        // for the index. The caller records a forfeit rather than executing
        // silently, so nothing is left rebaselinable either way.
        let crash_window_shape = approved
            && prior_decision.is_some_and(|p| p.ever_approved)
            && card.backup_id.is_none()
            && card.backup_error.is_none()
            && tool.as_ref().is_some_and(|t| !t.clones_grant_tree());
        let may_be_agent_output = match (crash_window_shape, holds_output, &tool) {
            (false, _, _) => false,
            (true, Some(known), _) => known,
            // Not a whole-file write, so the file's bytes cannot answer
            // it. Existence can, for a tool that would have left a file:
            // an empty target is proof this call never ran (twenty-second
            // round). Asked HERE, where the answer is used — asked in the
            // shared check it was a blocking stat on every dispatch of
            // every mutating call, thrown away every time (twenty-third
            // round).
            (true, None, Some(t)) => {
                match self
                    .call_left_no_file(t.as_ref(), &card.call.arguments)
                    .await
                {
                    Ok(left_nothing) => !left_nothing,
                    Err(e) => {
                        // Same contract as every other failed resolution:
                        // the card stays open rather than being consumed
                        // by an answer nothing could give (ninth round).
                        self.restore_card(Pending::Approval {
                            request_id,
                            prior_decision,
                            card,
                        });
                        return Err(e);
                    }
                }
            }
            // Unreachable today: `crash_window_shape` above already
            // requires a tool. Spelled out rather than wildcarded on
            // purpose — if that guard is ever relaxed this stops
            // compiling, where a `_` would silently answer "no" and skip
            // the pre-change copy (2026-08-13, reverting the twenty-fifth
            // round's change, whose stated rationale was backwards).
            (true, None, None) => false,
        };

        // What a re-take below changes, remembered so a FAILED resolution
        // can put it all back. Recording it on the in-memory card (tenth
        // round) evaporates at the per-command runtime rebuild production
        // always performs; discarding the clone alone (eleventh round)
        // erased the record with it, silently downgrading a Forfeit to "no
        // record" — and the next mutation would then rebaseline agent
        // content as the user's original (twelfth round).
        //
        // The two halves are tracked SEPARATELY because they do not always
        // occur together: a re-take of a path whose file is gone writes a
        // created-by-session record and takes no clone at all, and gating
        // the record restore on "a clone was taken" left that write
        // standing (thirteenth round).
        //
        // Known limit, accepted 2026-08-12: both halves live only in this
        // call. A crash between a successful re-take and the decision
        // append below leaves the replaced record with no undo — on APFS
        // that window is one clonefile plus one index write, but on a
        // non-APFS volume it is as long as the byte copy takes. Closing it
        // means journaling the prior record (in the index, keyed by
        // request id, rolled back on rebuild when the log shows no
        // decision); revisit when a restore-from-backup UI makes the
        // index's truthfulness something the user reads directly.
        let mut retake_clone: Option<String> = None;
        let mut retake_prior: Option<RecordSnapshot> = None;

        // The card the user answered must still be true when the approval
        // lands (the user's 2026-08-10 rule): an approval executes only with
        // the protection its card displayed, and any degradation discovered
        // now re-presents the card instead of executing. The superseded card
        // keeps no decision — the click is consumed by the honest
        // replacement, and a remember choice made on it is dropped with it
        // (the user's 2026-08-11 decision: the replacement never offers the
        // checkbox, so the intent can be re-expressed on a later card).
        // The re-present sites mutate only the backup fields and park the
        // card otherwise whole — every other field rides along unnamed.
        if approved
            && refusal.is_none()
            && let Some(t) = &tool
        {
            // The snapshot precedes any re-take: the undo must RESTORE the
            // record the re-take replaces, never erase it (twelfth round).
            // A tree clone never re-takes, so only single-target tools need
            // it; an unresolvable target errors in compute_backups below.
            let prior_record = (!t.clones_grant_tree())
                .then(|| {
                    self.mutation_target(t.as_ref(), &card.call.arguments)
                        .map(|p| self.ctx.backup.snapshot_record(&p))
                })
                .flatten();
            // Both degraded shapes build the SAME named struct the
            // re-present site consumes — the twelfth round replaced two
            // drifting hand copies with a shared tail, but spelled the
            // shared value as a bare (Option<String>, bool, Option<String>,
            // bool), putting `fresh` and `rearm` back beside each other
            // where transposing them compiles silently (thirteenth round).
            let recompute = if card.backup_error.is_none()
                && card
                    .backup_id
                    .as_ref()
                    .is_some_and(|id| !self.ctx.backup.contains(id))
            {
                // A baseline recorded at card time vanished while the card
                // sat parked (Clear now, the 30-day GC). Recompute the
                // card's backup state: executing silently would carry less
                // protection than the card showed, and a silent re-arm
                // would let mid-session content become a baseline without
                // the user ever seeing "the original can't be restored".
                Some(if t.clones_grant_tree() {
                    // A tree clone is never re-taken behind the user's
                    // back; the shell card says what approving does.
                    ComputedBackup {
                        error: Some(
                            "the folder backup taken for this command was cleared or \
                             expired, so it would run with no restorable copy"
                                .to_string(),
                        ),
                        ..ComputedBackup::default()
                    }
                    .into_degrade(false)
                } else {
                    self.compute_backups(t.as_ref(), &card.call.arguments, false, true)
                        .into_degrade(true)
                })
            } else if card.backup_id.is_none()
                && card.backup_error.is_none()
                && !t.clones_grant_tree()
                // In the crash window — a decision already on disk, so the
                // tool MAY have run — a file at this path can be the
                // agent's own output, and copying it would record that
                // draft as the version from before this task's changes
                // (seventeenth round). But skipping the copy outright also
                // skipped it in the other half of that window, where the
                // tool never ran and the file is the USER'S: their file was
                // then overwritten with no copy at all (eighteenth round).
                // For a whole-file write the two halves are told apart by
                // reading the file: if it holds exactly the bytes this call
                // would write, the write already ran.
                && !may_be_agent_output
            {
                // The card carries no copy because the path held no file
                // when it was made. If one has appeared there since — the
                // user wrote it themselves while the card sat open, and
                // cards outlive restarts — it must be copied before the
                // approved change overwrites it. Without this the "always
                // copied before it is changed" rule simply did not hold
                // for this card shape, and hours of the user's work went
                // with no copy and no warning (sixteenth round).
                //
                // Lenient about an unresolvable target, like card time: an
                // out-of-grant path fails in execute with the sandbox's
                // own, better error rather than becoming a backup card.
                //
                // KNOWN LIMIT (seventeenth round, not fixed): a copy taken
                // here is not named by the card, which was logged before
                // it. If the process DIES between this copy and the
                // decision append, nothing records it, and a denial on the
                // re-presented card discards nothing — a copy of a file
                // the user refused sits until the 30-day sweep. Closing it
                // means re-presenting the card so the log names the copy,
                // which costs the user a second click on a card whose text
                // has not changed. Left as it is deliberately; the sweep
                // bounds it and no data is lost.
                let c = self.compute_backups(t.as_ref(), &card.call.arguments, false, false);
                // rearm: if this copy cannot be taken, the re-presented
                // card still offers to take one on the second approval —
                // the same offer every other single-file failure carries.
                // Without it the override ran bare and the file that had
                // appeared was overwritten with no copy at all
                // (seventeenth round).
                Some(c.into_degrade(true))
            } else if card.backup_error.is_some() && card.backup_rearm && !t.clones_grant_tree() {
                // The override card promised a re-take of the file's
                // current content; take it before anything runs. A failure
                // must not fall through to the write — the card the user
                // finally approves has to mean what it says, so this comes
                // back as the "nothing restorable" card instead.
                Some(
                    self.compute_backups(t.as_ref(), &card.call.arguments, true, true)
                        .into_degrade(false),
                )
            } else {
                None
            };
            if let Some(degrade) = recompute {
                if degrade.error.is_some() {
                    return self
                        .repark_degraded(request_id, prior_decision, *card, degrade)
                        .map(RunOutcome::Ended);
                }
                // The re-take or heal succeeded, so the index may now say
                // something this resolution wrote. Remember BOTH the clone
                // (when one was taken) and the record it displaced —
                // separately, because a re-take over a vanished file writes
                // a created-by-session record and takes no clone, and
                // hanging the record restore off the clone left that write
                // standing when the append failed (thirteenth round).
                retake_prior = prior_record;
                if degrade.fresh
                    && let Some(id) = degrade.id
                {
                    retake_clone = Some(id);
                }
            }
            // Remaining override shapes — the bare single-file card and a
            // shell tree's card — proceed: the card said nothing is
            // restorable, and approving runs exactly that. The bare card's
            // forfeit bookkeeping happens below, after its decision is on
            // disk.
        }
        // Crash-window replays skip re-writing a decision that's already on
        // disk with the same outcome — UNLESS this answer carries a new
        // "always allow" choice, which only reaches the gate by being
        // logged: the rule is rebuilt from the log on every command, so a
        // suppressed entry drops the user's choice with no sign it did
        // (sixteenth round).
        let already_decided = !remember
            && matches!(
                (prior_decision.map(|p| p.last), approved),
                (Some(ApprovalOutcome::Approved), true) | (Some(ApprovalOutcome::Denied), false)
            );
        if !already_decided
            && let Err(e) = self.store.append(
                &self.meta.id,
                &SessionEntry::ApprovalDecision {
                    request_id: request_id.clone(),
                    ts: now_ms(),
                    decision: if approved {
                        ApprovalOutcome::Approved
                    } else {
                        ApprovalOutcome::Denied
                    },
                    message: message.clone(),
                    remember,
                },
            )
        {
            // The decision never landed, so the card is still the open one
            // — in memory as in the log. Without this, a transient disk
            // error made every retry hear "already answered" while nothing
            // was recorded and nothing ran (ninth round). Any clone this
            // resolution took is undone HERE — BOTH halves: the clone (the
            // log knows nothing of it, so no later runtime could discard
            // it; eleventh round) and the index record the re-take
            // replaced (discard erases it, and a Forfeit downgraded to "no
            // record" silently rebaselines agent content on the next
            // mutation; twelfth round). The retry simply re-takes.
            if let Some(id) = retake_clone {
                self.ctx.backup.discard(&id);
            }
            if let Some(snapshot) = retake_prior
                && let Err(err) = self.ctx.backup.restore_record(snapshot)
            {
                // Nothing here can repair it — the disk just failed a write
                // — but a restore that quietly does nothing leaves exactly
                // the erased record it was called to prevent, and the next
                // mutation of that path would rebaseline agent content as
                // the user's original with no trace of why (thirteenth
                // round).
                tracing::error!(
                    error = %err,
                    "the backup record replaced by a re-take could not be put back after a failed \
                     approval; that path's next change may treat agent content as the original"
                );
            }
            self.restore_card(Pending::Approval {
                request_id,
                prior_decision,
                card,
            });
            return Err(e.into());
        }
        let ApprovalCard {
            call,
            remaining,
            paused_after,
            backup_id,
            backup_fresh,
            backup_error,
            backup_rearm,
            escalation,
            target_digest: _,
            trash_detail: _,
            preview: _,
            paths: _,
        } = *card;

        // Approving the pause card means "keep approving automatically for
        // the rest of this turn" — that is what the card asks, and the
        // promise holds even when this call itself then dies on failed
        // forfeit bookkeeping below (eighth round: the early return there
        // skipped this and every later call carded individually).
        if approved && paused_after.is_some() {
            if crate::tools::web::is_web_action(&call.name) {
                self.gate.resume_web();
            } else {
                self.gate.resume_bulk();
            }
        }

        // The bare card's approval lands on the file's record BEFORE the
        // write runs — without it, the NEXT mutation would silently clone
        // agent-written content as a fresh "original" (sixth round).
        // Recording first is the conservative order: a write that then
        // fails may have partially mutated the file, so the original is
        // never presumed intact (the forfeit message claims only that a
        // change was APPROVED to run bare). A record that cannot be
        // written blocks the execution outright — the record's whole point
        // is to survive the write (seventh round: the swallowed error
        // re-opened the silent-rebaseline hole). The decision is already
        // on disk, so the log reads truthfully: approved, then the
        // bookkeeping error, nothing executed.
        //
        // The crash-window skip above lands here for the same reason: no
        // copy was taken, and only this record stops the path being
        // rebaselined from agent content later in the task.
        if approved
            && refusal.is_none()
            && (may_be_agent_output || (backup_error.is_some() && !backup_rearm))
            && let Some(t) = &tool
            && !t.clones_grant_tree()
        {
            for raw in t.mutation_targets(&call.arguments) {
                // A target the guard cannot resolve is one the write below
                // cannot reach either.
                if let Ok(resolved) = self.ctx.guard.resolve(&raw)
                    && let Err(e) = self.ctx.backup.forfeit_baseline(&resolved)
                {
                    self.record_tool_result(
                        &call.id,
                        &call.name,
                        ToolResultStatus::Error,
                        json!({"error": {"type": "backup_bookkeeping_failed", "message": format!(
                            "Nothing was changed: the approval could not be recorded against future backups ({e}). Try again, or ask the user to check the app's data disk."
                        )}}),
                    )?;
                    self.emit(AgentEvent::ToolFinished {
                        call_id: call.id.clone(),
                        status: ToolResultStatus::Error,
                        summary: call.name.clone(),
                        tier: Some(t.tier()),
                    });
                    let outcome = self.dispatch_calls(remaining).await?;
                    return self.carry_on(outcome).await;
                }
            }
        }

        if approved {
            if remember && let Some(t) = &tool {
                // Scope the rule to the folder the user actually saw on the
                // card; an unscoped rule would silently cover every granted
                // folder.
                let scope = self.remember_scope(t.as_ref(), &call.arguments);
                let _ = self
                    .gate
                    .remember(t.name(), t.tier_for(&call.arguments), scope);
            }
            // The approval stands and any remembered rule with it — what
            // does not stand is this one write, because the file is no
            // longer the one its content was composed against. The model
            // is told why and the queue carries on, exactly as it does
            // when the bookkeeping above fails.
            if let Some(message) = refusal {
                let summary = self.registry.action_label(&call);
                let tier = tool.as_ref().map(|t| t.tier());
                self.refuse_call(
                    &call,
                    summary,
                    json!({"error": {"type": STALE_OVERWRITE, "message": message}}),
                    tier,
                )?;
                let outcome = self.dispatch_calls(remaining).await?;
                return self.carry_on(outcome).await;
            }
            match tool {
                Some(t) => {
                    // An approved escalation card runs without confinement —
                    // the user lifted that boundary for this one command.
                    let opts = ExecOpts {
                        unconfined: escalation.is_some(),
                    };
                    self.execute_and_record(t, &call, &opts).await?
                }
                None => self.record_tool_result(
                    &call.id,
                    &call.name,
                    ToolResultStatus::Error,
                    json!({"error": {"type": "unknown_tool", "message": "tool disappeared"}}),
                )?,
            }
        } else {
            // The denial must not leave behind the backup state this very
            // request caused: retaining a copy of a file the user refused
            // to let the agent touch would be surveillance by accident,
            // and keeping the created-by-session record for a creation
            // that never happened would quietly disarm backups for that
            // path for the rest of the session.
            //
            // But a decision already on disk means this is the crash
            // window: the tool MAY have run, and its backup is then the
            // only copy of the pre-mutation content, not a clone this
            // request exclusively caused. The log is what knows — the
            // guard that used to live in resume() mutated the in-memory
            // card, which production discards on the next command, so a
            // Deny arriving as its own Tauri command never saw it
            // (fourteenth round).
            self.undo_card_backup(
                backup_fresh,
                backup_id.as_ref(),
                // A denial means the tool never ran, whenever it was
                // decided; only an approved decision leaves that unknown.
                !prior_decision.is_some_and(|p| p.ever_approved),
            );
            let msg = message.unwrap_or_else(|| "The user declined this action.".to_string());
            self.record_tool_result(
                &call.id,
                &call.name,
                ToolResultStatus::Denied,
                json!({"error": {"type": "denied_by_user", "message": msg}}),
            )?;
            self.emit(AgentEvent::ToolFinished {
                call_id: call.id.clone(),
                status: ToolResultStatus::Denied,
                summary: call.name.clone(),
                tier: tool.as_ref().map(|t| t.tier()),
            });
        }

        let outcome = self.dispatch_calls(remaining).await?;
        self.carry_on(outcome).await
    }

    /// The orphan rule: a copy taken for a request the user REFUSED must
    /// not outlive it — retaining a copy of a file they refused to let the
    /// agent touch would be surveillance by accident.
    ///
    /// `never_ran` is the caller's answer to "is this request's mutation
    /// known not to have happened?". A denial is unambiguous evidence of
    /// that, whenever it was decided: the decision is always persisted
    /// BEFORE the tool runs, so a Denied entry means the tool never got
    /// its turn. Only an APPROVED decision leaves the outcome unknown —
    /// that is the crash window, and there the copy may have become the
    /// user's only pre-mutation version, so it stays. The fourteenth round
    /// fixed this by asking "is any decision on disk", which also caught
    /// completed denials and kept the refused copy (fifteenth round).
    ///
    /// There is no record half any more. The created-by-session record
    /// this used to take back does not exist: nothing is written down for
    /// a path with no file, so a refused or failed creation leaves nothing
    /// behind to clean up.
    fn undo_card_backup(&self, fresh: bool, id: Option<&String>, never_ran: bool) {
        if never_ran
            && fresh
            && let Some(id) = id
        {
            self.ctx.backup.discard(id);
        }
    }

    /// Park the degraded replacement for a card whose promised protection
    /// failed at approve time. If parking the replacement fails before
    /// anything was parked (its request entry could not land), the
    /// ORIGINAL card stays the open one — memory mirrors the log, which
    /// still shows that request unanswered. Without the restore, the
    /// failure left pending empty and every retry heard "already
    /// answered" (ninth round). Only the four small backup fields are
    /// snapshotted for that rare restore; the card itself — with its full
    /// arguments payload — moves into the replacement and comes back
    /// whole exactly when the restore needs it (tenth round: the old
    /// whole-card clone copied megabytes per degraded click for a path
    /// almost never taken).
    fn repark_degraded(
        &mut self,
        request_id: String,
        prior_decision: Option<PriorDecision>,
        mut card: ApprovalCard,
        degrade: BackupDegrade,
    ) -> Result<SessionStatus, RuntimeError> {
        let prior = degrade.swap(&mut card);
        match self.park_approval(card) {
            Ok(status) => Ok(status),
            Err((e, returned)) => {
                // The card comes back exactly when nothing was parked
                // (the append failed before pending was touched) — that
                // is park_approval's contract, so no second check of
                // pending is needed here. A status-write failure after
                // the entry landed returns no card: the DEGRADED card is
                // pending, and the log agrees.
                if let Some(mut card) = returned {
                    prior.swap(&mut card);
                    // The fifth restore site: Running had landed at the
                    // top of the resolution, so the original card comes
                    // back with its status like the other four.
                    self.restore_card(Pending::Approval {
                        request_id,
                        prior_decision,
                        card,
                    });
                }
                Err(e)
            }
        }
    }

    /// Answer (or skip) a parked ask_user question set. `saw` names the
    /// card being answered — the ask_user call id AND the exact question
    /// set displayed — so a delayed or duplicated submit can never be
    /// recorded as the answer to a later question set the user has not
    /// seen (ninth round; the approval side has carried the naming rule
    /// since the sixth). The id alone is not enough: models REUSE call
    /// ids, unlike the engine-minted approval request ids, so the
    /// question set is the rest of the identity — and it is
    /// log-derivable, so a rebuilt runtime agrees with the frontend
    /// (tenth round). If two consecutive sets are byte-identical the
    /// match is harmless by construction: answering one is
    /// indistinguishable from answering the other. Every production
    /// caller passes `Some`; `None` bypasses the check and exists only
    /// for tests.
    pub async fn answer_question(
        &mut self,
        saw: Option<AnsweredQuestions<'_>>,
        answers: Option<Value>,
    ) -> Result<SessionStatus, RuntimeError> {
        let outcome = self.answer_question_step(saw, answers).await?;
        self.settle(outcome)
    }

    /// [`Self::answer_question`] minus the finish — see [`RunOutcome`].
    pub async fn answer_question_step(
        &mut self,
        saw: Option<AnsweredQuestions<'_>>,
        answers: Option<Value>,
    ) -> Result<RunOutcome, RuntimeError> {
        // Consume pending only when it is the question this submit names:
        // an unguarded take() here destroyed a parked APPROVAL on a stale
        // answer click (ninth round — the mirror of the eighth round's
        // approval-side fix).
        let held = self.pending.take_if(|p| match p {
            Pending::Question { call, .. } => saw.as_ref().is_none_or(|s| {
                call.id == s.call_id
                    && AskUserArgs::parse(&call.arguments).is_ok_and(|q| &q == s.questions)
            }),
            _ => false,
        });
        let Some(Pending::Question { call, remaining }) = held else {
            return Err(RuntimeError::InvalidState(
                match &self.pending {
                    Some(Pending::Approval { .. }) => {
                        "No questions are waiting. Answer the card now on screen."
                    }
                    Some(Pending::Question { .. }) => {
                        "These questions were already answered. Answer the ones now on screen."
                    }
                    None => "These questions were already answered. Send a message to carry on.",
                }
                .into(),
            ));
        };
        let result = match answers {
            Some(a) => json!({"answers": a}),
            None => {
                json!({"skipped": true, "note": "The user skipped these questions. Proceed with sensible defaults."})
            }
        };
        // Running before the answer lands, as at the decision entry in
        // resolve_approval_step: acting on the answer from here. A failed
        // status write leaves the question parked in memory and in the
        // log alike.
        if let Err(e) = self.set_status(SessionStatus::Running) {
            self.pending = Some(Pending::Question { call, remaining });
            return Err(e);
        }
        // The question is consumed only once its answer is on disk: a
        // failed append otherwise destroyed the parked question in this
        // runtime instance while recording nothing (ninth round).
        if let Err(e) = self.record_tool_result(&call.id, &call.name, ToolResultStatus::Ok, result)
        {
            self.restore_card(Pending::Question { call, remaining });
            return Err(e);
        }

        let outcome = self.dispatch_calls(remaining).await?;
        self.carry_on(outcome).await
    }

    /// After [`SessionRuntime::load`], put the session back in motion:
    /// re-emit the pending card, reconcile the crash window, or continue an
    /// interrupted run.
    pub async fn resume(&mut self) -> Result<SessionStatus, RuntimeError> {
        let outcome = self.resume_step().await?;
        self.settle(outcome)
    }

    /// [`Self::resume`] minus the finish — see [`RunOutcome`].
    pub async fn resume_step(&mut self) -> Result<RunOutcome, RuntimeError> {
        match self.pending.clone() {
            Some(Pending::Question { call, remaining }) => {
                // Handed back to dispatch, which owns the ask_user rule in
                // both directions: a call it can parse re-parks — card
                // before status, the same card and remaining list — and
                // one it cannot is answered with its error, never parked
                // (a park nobody can answer is a task that never replies
                // again; reached when a crash fell between the step and
                // its dispatch). One rule, one place.
                self.pending = None;
                let calls: Vec<ToolCall> = std::iter::once(call).chain(remaining).collect();
                let outcome = self.dispatch_calls(calls).await?;
                self.carry_on(outcome).await
            }
            Some(Pending::Approval {
                request_id,
                prior_decision,
                card,
            }) => {
                // Per-arguments tier, exactly as dispatch computed it: the
                // static tier() would restore an argument-escalated call
                // (an overwriting move is a deletion) as an ordinary write.
                let (tier, summary) = self.card_shape(&card.call);
                match prior_decision.map(|p| p.last) {
                    // Approved read that never recorded a result: safe to
                    // re-run without asking again.
                    Some(ApprovalOutcome::Approved) if tier == RiskTier::Read => {
                        self.resolve_approval_step(Some(&request_id), true, None, false)
                            .await
                    }
                    // Denied but the denial result never landed: complete it.
                    Some(ApprovalOutcome::Denied) => {
                        self.resolve_approval_step(Some(&request_id), false, None, false)
                            .await
                    }
                    // Approved write/delete/shell with unknown outcome, or
                    // undecided: (re-)ask the user.
                    _ => {
                        // No in-memory adjustment here. The rule that a
                        // crash-window decline must not discard the copy
                        // (it may be the user's only pre-mutation version)
                        // now lives in resolve_approval, read off the LOG —
                        // which is the only place it can live, since
                        // production answers every card in a runtime
                        // rebuilt from that log. Zeroing fields on this
                        // instance instead is what made the guard look
                        // effective for twelve rounds while production
                        // deleted the user's original, and clearing
                        // prior_decision here would now erase the very
                        // signal the real guard reads (fifteenth round).
                        self.emit_approval_card(request_id, &card, tier, summary);
                        self.set_status(SessionStatus::AwaitingApproval)?;
                        Ok(RunOutcome::Ended(SessionStatus::AwaitingApproval))
                    }
                }
            }
            None => self.run_until_quiet().await,
        }
    }
}

/// How many times one call may fail the same way before the model is
/// stopped and asked to explain.
const REPEATS: usize = 3;

/// A call failing the same way over and over.
#[derive(Debug, PartialEq)]
struct Stuck {
    tool: String,
    message: String,
}

/// The call that has failed [`REPEATS`] times since the user last wrote
/// (or the last run ended): the same tool, the same arguments, the same
/// error. Other calls between the attempts do not hide it, alternating
/// between two failing calls does not either, and calls with different
/// arguments — three pages that cannot be read — never add up. A success
/// from the tool clears its count; a card the user declined is neither.
fn repeated_failure(entries: &[SessionEntry]) -> Option<Stuck> {
    let since = entries
        .iter()
        .rposition(|e| {
            matches!(e, SessionEntry::User { .. })
                || matches!(e, SessionEntry::Event { kind, .. } if kind == replay::RUN_ENDED)
        })
        .map_or(0, |i| i + 1);
    let scope = &entries[since..];
    let arguments: std::collections::HashMap<&str, &Value> = scope
        .iter()
        .filter_map(|e| match e {
            SessionEntry::Assistant { tool_calls, .. } => Some(tool_calls),
            _ => None,
        })
        .flatten()
        .map(|c| (c.id.as_str(), &c.arguments))
        .collect();
    let mut counts: Vec<(&str, Option<&Value>, &Value, usize)> = Vec::new();
    for entry in scope {
        let SessionEntry::Tool {
            call_id,
            name,
            status,
            result,
            ..
        } = entry
        else {
            continue;
        };
        match status {
            ToolResultStatus::Ok => counts.retain(|(tool, ..)| tool != name),
            ToolResultStatus::Denied => {}
            ToolResultStatus::Error => {
                let Some(error) = result.get("error") else {
                    continue;
                };
                let args = arguments.get(call_id.as_str()).copied();
                let count = match counts
                    .iter_mut()
                    .find(|(tool, a, e, _)| tool == name && same_request(*a, args) && *e == error)
                {
                    Some(found) => {
                        found.3 += 1;
                        found.3
                    }
                    None => {
                        counts.push((name.as_str(), args, error, 1));
                        1
                    }
                };
                if count >= REPEATS {
                    return Some(Stuck {
                        tool: name.clone(),
                        message: first_reason(
                            &error
                                .get("message")
                                .and_then(Value::as_str)
                                .map(str::to_string)
                                .unwrap_or_else(|| error.to_string()),
                        ),
                    });
                }
            }
        }
    }
    None
}

/// Whether two calls ask for the same thing. The sentence for the user is
/// not part of the request: a model rewording it is still repeating itself.
fn same_request(a: Option<&Value>, b: Option<&Value>) -> bool {
    let bare = |v: Option<&Value>| {
        v.map(|v| {
            let mut v = v.clone();
            if let Some(args) = v.as_object_mut() {
                args.remove(crate::tools::REASON);
            }
            v
        })
    };
    bare(a) == bare(b)
}

/// The first reason a tool's error gives, without the call-again
/// instructions a whole-call refusal opens with: said to the model when
/// it may call no tool, and to the user.
fn first_reason(message: &str) -> String {
    let mut lines = message.lines().map(str::trim).filter(|l| !l.is_empty());
    let first = lines.next().unwrap_or_default();
    let reason = if first.starts_with("Nothing was written.") {
        lines.next().unwrap_or(first)
    } else {
        first
    };
    reason.trim_start_matches("- ").to_string()
}

/// Anything left for the model to react to? User input, or fresh tool
/// results — i.e. the last wire message isn't the model's.
fn turn_needed(replayed: &ReplayState) -> bool {
    matches!(
        replayed.messages.last().map(|m| m.role),
        Some(crate::protocol::Role::User) | Some(crate::protocol::Role::Tool)
    )
}

/// How a driving call left the session, for a host that finishes runs
/// itself. `Quiet` means the log had nothing left for the model at the
/// last read — not that the run is over: a message appended after that
/// read is marked queued behind this run and would be stranded if the
/// run ended without it. The host holds the lock its appends take, asks
/// [`SessionRuntime::needs_turn`], and either drives on or calls
/// [`SessionRuntime::finish_run`] and releases its claim in the same
/// critical section. `Ended` carries a status already on disk: a park, or
/// a run a Stop or an error finished inside.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunOutcome {
    Quiet,
    Ended(SessionStatus),
}

enum TurnResult {
    Text,
    Calls(Vec<ToolCall>),
    Stopped(SessionStatus),
}

#[cfg(test)]
mod streamed_tests {
    use super::Streamed;
    use std::thread::sleep;
    use std::time::Duration;

    /// Live check, 2026-10-10: a small model ended six of eleven turns
    /// with its answer in its thinking and no reply, so the user saw a
    /// blank and the model was later told it had said nothing.
    #[test]
    fn thinking_that_ends_a_turn_with_no_reply_is_the_reply() {
        let thought = |text: &str, thinking: &str| Streamed {
            text: text.into(),
            thinking: thinking.into(),
            thinking_ms: 3000,
            ..Default::default()
        };
        let done = thought("", " Done. I wrote hello.md. ");
        assert_eq!(
            done.said(true),
            (Some("Done. I wrote hello.md.".into()), None, None)
        );
        assert_eq!(
            thought(" \n", "Done.").said(true).0.as_deref(),
            Some("Done.")
        );
        // Leading to a tool call, or stopped or cut off: still thinking.
        assert_eq!(
            done.said(false),
            (None, Some("Done. I wrote hello.md.".into()), Some(3000))
        );
        // Before a reply: both kept as they came.
        assert_eq!(
            thought("It is done.", "Let me say so.").said(true),
            (
                Some("It is done.".into()),
                Some("Let me say so.".into()),
                Some(3000)
            )
        );
        assert_eq!(thought("", "  ").said(true), (None, None, None));
    }

    #[test]
    fn runs_of_thought_add_up_and_the_time_between_them_does_not_count() {
        let began = std::time::Instant::now();
        let mut s = Streamed::default();
        assert!(s.think("a"), "the first thought is announced");
        assert!(!s.think("b"), "later thoughts in the run are not");
        sleep(Duration::from_millis(20));
        assert!(
            s.thinking_over(),
            "an announced run ends with an announcement"
        );
        let first = s.thinking_ms;
        assert!(first >= 20, "{first}");
        assert!(!s.thinking_over(), "nothing to end twice");
        assert_eq!(s.thinking_ms, first, "a later event does not stretch it");
        sleep(Duration::from_millis(60));
        assert!(s.think("c"), "a second run is announced again");
        sleep(Duration::from_millis(20));
        assert!(s.thinking_over());
        let total = s.thinking_ms;
        assert!(total >= first + 20, "the second run counts: {total}");
        // A sleep can run long on a loaded machine and never short, so
        // the bound is against this test's own clock: everything since
        // the start, less the gap, which lasted at least its 60. Counted
        // whole milliseconds may lose one to rounding.
        let whole = began.elapsed().as_millis() as u64;
        assert!(
            total + 60 <= whole + 1,
            "the gap between runs does not: {total} of {whole}"
        );
        assert_eq!(s.record(), (Some("abc".into()), Some(total)));
    }

    #[test]
    fn a_blank_run_is_neither_announced_nor_ended() {
        let mut s = Streamed::default();
        assert!(!s.think("\n\n"), "a blank thought announces nothing");
        assert!(!s.thinking_over(), "and has no end to announce");
        assert_eq!(s.record(), (None, None));
        assert!(!s.think("\n"), "a run stays blank until real text");
        assert!(
            s.think("real"),
            "announced on the run's first non-blank delta"
        );
        assert!(!s.think(" more"));
        assert!(s.thinking_over());
    }

    #[test]
    fn a_step_without_thoughts_records_none() {
        let mut s = Streamed::default();
        s.text.push_str("hi");
        s.thinking_over();
        assert_eq!(s.record(), (None, None));
    }
}

#[cfg(test)]
mod repeated_failure_tests {
    use super::*;

    const ERR: ToolResultStatus = ToolResultStatus::Error;
    const OK: ToolResultStatus = ToolResultStatus::Ok;

    /// One call and its result, as the log holds them.
    fn call(name: &str, args: Value, status: ToolResultStatus, message: &str) -> [SessionEntry; 2] {
        let id = new_id();
        [
            SessionEntry::Assistant {
                id: new_id(),
                ts: 0,
                content: None,
                tool_calls: vec![ToolCall {
                    id: id.clone(),
                    name: name.into(),
                    arguments: args,
                }],
                model: "m".into(),
                usage: None,
                stop: None,
                interrupted: false,
                answers_through: None,
                thinking: None,
                thinking_ms: None,
            },
            SessionEntry::Tool {
                call_id: id,
                ts: 0,
                name: name.into(),
                status,
                result: match status {
                    ToolResultStatus::Ok => json!({"ok": true}),
                    _ => json!({"error": {"type": "failed", "message": message}}),
                },
            },
        ]
    }

    fn user() -> SessionEntry {
        SessionEntry::User {
            id: new_id(),
            ts: 0,
            content: "go".into(),
            queued: false,
            skill_hints: Default::default(),
        }
    }

    fn log(calls: Vec<[SessionEntry; 2]>) -> Vec<SessionEntry> {
        std::iter::once(user())
            .chain(calls.into_iter().flatten())
            .collect()
    }

    fn edit(table: i64) -> [SessionEntry; 2] {
        call("edit_docx", json!({"table": table}), ERR, "no table 0")
    }

    #[test]
    fn rewording_the_sentence_for_the_user_does_not_make_a_new_call() {
        let attempt = |reason: &str| {
            call(
                "edit_docx",
                json!({"table": 0, "reason": reason}),
                ERR,
                "no table 0",
            )
        };
        let reworded = log(vec![
            attempt("Fixing the table"),
            attempt("Correcting the table"),
            attempt("Trying the table again"),
        ]);
        assert_eq!(
            repeated_failure(&reworded),
            Some(Stuck {
                tool: "edit_docx".into(),
                message: "no table 0".into(),
            })
        );
        // Asking for something else is still a different call.
        let different = log(vec![
            call(
                "edit_docx",
                json!({"table": 0, "reason": "a"}),
                ERR,
                "no table 0",
            ),
            call(
                "edit_docx",
                json!({"table": 1, "reason": "a"}),
                ERR,
                "no table 0",
            ),
            call(
                "edit_docx",
                json!({"table": 2, "reason": "a"}),
                ERR,
                "no table 0",
            ),
        ]);
        assert_eq!(repeated_failure(&different), None);
    }

    #[test]
    fn one_call_failing_three_times_is_stuck_whatever_ran_between() {
        let stuck = Some(Stuck {
            tool: "edit_docx".into(),
            message: "no table 0".into(),
        });
        let reads = log(vec![
            edit(0),
            call("read_document", json!({}), OK, ""),
            edit(0),
            edit(0),
        ]);
        assert_eq!(repeated_failure(&reads), stuck);
        assert_eq!(repeated_failure(&reads[..7]), None, "two are not three");
        // The review's reproduction: every failing edit paired with a plan
        // update in the same turn, so the newest result is never the edit.
        let paired = log(vec![
            edit(0),
            call("update_plan", json!({}), OK, ""),
            edit(0),
            call("update_plan", json!({}), OK, ""),
            edit(0),
            call("update_plan", json!({}), OK, ""),
        ]);
        assert_eq!(repeated_failure(&paired), stuck);
        // Alternating between two failing forms of the call.
        let alternating = log(vec![edit(0), edit(-1), edit(0), edit(-1), edit(0)]);
        assert_eq!(repeated_failure(&alternating), stuck);
    }

    /// The review's reproduction: a whole-call refusal opens with
    /// instructions to send the call again, which the no-tools note and the
    /// user's message must not repeat.
    #[test]
    fn only_the_first_reason_of_a_refusal_is_quoted() {
        let refusal = "Nothing was written. Fix these and send the whole call again:\n- paragraph 4 does not hold what was expected\n- change 2: give paragraph";
        let log = log(vec![
            call("edit_docx", json!({"a": 1}), ERR, refusal),
            call("edit_docx", json!({"a": 1}), ERR, refusal),
            call("edit_docx", json!({"a": 1}), ERR, refusal),
        ]);
        assert_eq!(
            repeated_failure(&log).unwrap().message,
            "paragraph 4 does not hold what was expected"
        );
        assert_eq!(first_reason("no such file"), "no such file");
    }

    #[test]
    fn different_targets_failing_alike_never_add_up() {
        // The review's reproduction: three pages that cannot be read, the
        // error naming none of them.
        let pages = log(["a", "b", "c", "d"]
            .iter()
            .map(|u| {
                call(
                    "web_fetch",
                    json!({"url": format!("https://example.com/{u}")}),
                    ERR,
                    "the page could not be read: CRAWL_NOT_FOUND (HTTP 404)",
                )
            })
            .collect());
        assert_eq!(repeated_failure(&pages), None);
    }

    #[test]
    fn a_success_or_a_new_message_starts_over_and_a_declined_card_is_neither() {
        let ok = call("edit_docx", json!({"table": 1}), OK, "");
        assert_eq!(
            repeated_failure(&log(vec![edit(0), edit(0), ok, edit(0)])),
            None
        );
        let mut split = log(vec![edit(0), edit(0)]);
        split.push(user());
        split.extend(edit(0));
        assert_eq!(repeated_failure(&split), None);
        let declined = call(
            "edit_docx",
            json!({"table": 0}),
            ToolResultStatus::Denied,
            "no",
        );
        assert!(repeated_failure(&log(vec![edit(0), declined, edit(0), edit(0)])).is_some());
        let other = call("edit_docx", json!({"table": 0}), ERR, "no paragraph 9");
        assert_eq!(repeated_failure(&log(vec![edit(0), other, edit(0)])), None);
    }
}
