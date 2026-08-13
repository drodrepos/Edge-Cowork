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

use crate::agent::events::AgentEvent;
use crate::agent::prompt::{self, PromptEnv};
use crate::permission::{GateDecision, PermissionGate, RiskTier, can_remember};
use crate::protocol::{ChatMessage, ChatRequest, ProviderEvent, StopReason, ToolCall, Usage};
use crate::provider::Provider;
use crate::sandbox::backup::{Backed, RecordSnapshot};
use crate::storage::replay::{self, PendingInteraction, ReplayState};
use crate::storage::sessions::{
    ApprovalOutcome, SessionEntry, SessionMeta, SessionStatus, SessionStore, StorageError,
    ToolResultStatus,
};
use crate::storage::{new_id, now_ms};
use crate::tools::interaction::{ASK_USER, AskUserArgs, PlanArgs, UPDATE_PLAN};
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
}

#[derive(Debug, Clone)]
enum Pending {
    Approval {
        request_id: String,
        /// Set on resume when a decision was already persisted but the
        /// outcome is unknown (the crash window).
        prior_decision: Option<ApprovalOutcome>,
        /// The card itself, held whole: parking stores exactly what
        /// park_approval was given, so a field added to the card cannot
        /// be silently dropped by a copy site (seventh round).
        card: ApprovalCard,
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
    /// This card is the blast-radius pause; approving it resumes
    /// automatic rule approvals for the rest of the run.
    paused_after: Option<u32>,
    /// The backup taken for this request, and whether THIS request caused
    /// the clone — a denial discards only a fresh clone, never a baseline
    /// an earlier approved mutation captured.
    backup_id: Option<String>,
    backup_fresh: bool,
    /// The resolved path whose "session created this path" record THIS
    /// request's backup computation wrote, when it wrote one. Left behind
    /// for a creation that never happened, that record exempts the path
    /// from every later backup and card, so a file the user puts there
    /// afterwards is overwritten unprotected (thirteenth round). Only this
    /// request's own write is undone — a record an earlier approved
    /// creation wrote is that request's truth.
    ///
    /// The PATH, not a flag: recomputing the target at cleanup time meant
    /// re-resolving it through the guard, which silently gave up when the
    /// grant had been revoked or the folder moved while the card sat
    /// parked — and gave up on the cleanup with it (fourteenth round).
    backup_created: Option<String>,
    /// The pre-mutation backup failed; approving proceeds without one.
    backup_error: Option<String>,
    /// Beside `backup_error`: approving first re-takes a baseline of the
    /// file's current content. False when nothing will be re-taken.
    backup_rearm: bool,
    /// Approving lifts this boundary (runs the shell unconfined).
    escalation: Option<String>,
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
    /// The resolved path THIS computation recorded as created by the
    /// session, if it recorded one.
    created: Option<String>,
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
            created: self.created,
            error: self.error,
            rearm,
        }
    }
}

/// The backup half of an ApprovalCard, named so a re-present site cannot
/// silently transpose two adjacent bools (tenth round).
struct BackupDegrade {
    id: Option<String>,
    fresh: bool,
    created: Option<String>,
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
            created: std::mem::replace(&mut card.backup_created, self.created),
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
    run_start: Option<Instant>,
    run_actions: u32,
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
            run_start: None,
            run_actions: 0,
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
                    prior_decision: a.decided.map(|d| d.decision),
                    card: ApprovalCard {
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
                        // Likewise restored: a denial after restart takes
                        // back the created-by-session record this request
                        // wrote, instead of leaving the path exempt from
                        // every later backup (thirteenth round).
                        backup_created: a.backup_created.clone(),
                        backup_error: a.backup_error,
                        backup_rearm: a.backup_rearm,
                        escalation: a.escalation,
                    },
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
                // A meta stuck at Running means we crashed mid-stream.
                let status = if meta.status == SessionStatus::Running {
                    SessionStatus::Interrupted
                } else {
                    SessionStatus::Idle
                };
                (None, status)
            }
        };

        let mut rt = Self::new(meta, store, provider, registry, ctx, gate, config, events);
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

    fn set_status(&mut self, status: SessionStatus) -> Result<(), RuntimeError> {
        self.status = status;
        self.meta = self.store.set_status(&self.meta.id, status)?;
        self.emit(AgentEvent::TaskState { state: status });
        Ok(())
    }

    /// Append a user message. Queued if a run is in flight or parked; the
    /// message joins the next model turn either way (the log tail IS the
    /// queue — it survives restarts).
    pub fn send_message(&mut self, content: &str) -> Result<(), RuntimeError> {
        let queued = self.status != SessionStatus::Idle;
        self.store.append(
            &self.meta.id,
            &SessionEntry::User {
                id: new_id(),
                ts: now_ms(),
                content: content.to_string(),
                queued,
            },
        )?;
        Ok(())
    }

    /// Drive the loop until the session is idle or parked on an interaction.
    pub async fn run_until_blocked(&mut self) -> Result<SessionStatus, RuntimeError> {
        if self.pending.is_some() {
            return Ok(self.status);
        }
        // Only the clock starts here. The action counter must NOT reset:
        // resolve_approval executes the approved call before entering this
        // loop, and zeroing the counter here erased that work from the
        // "Worked for … · N actions" receipt.
        if self.run_start.is_none() {
            self.run_start = Some(Instant::now());
        }
        // A Stop only ends the run it interrupted; the next one starts with a
        // live token, or every later turn would abort before reading a byte.
        if self.cancel.is_cancelled() {
            self.cancel = CancellationToken::new();
        }

        // Finish anything a crash left dispatched-but-unexecuted before
        // asking the model for more.
        if !self.orphaned_calls.is_empty() {
            let orphaned = std::mem::take(&mut self.orphaned_calls);
            if let DispatchOutcome::Parked(status) = self.dispatch_calls(orphaned).await? {
                return Ok(status);
            }
        }

        loop {
            let entries = self.store.entries(&self.meta.id)?;
            let replayed = replay::replay(&entries);

            // Anything left for the model to react to? (User input or fresh
            // tool results — i.e. the last wire message isn't the model's.)
            let needs_turn = matches!(
                replayed.messages.last().map(|m| m.role),
                Some(crate::protocol::Role::User) | Some(crate::protocol::Role::Tool)
            );
            if !needs_turn {
                return self.finish_run();
            }

            match self.stream_one_turn(&replayed).await? {
                TurnResult::Text => continue, // loop re-checks; will go idle
                TurnResult::Calls(calls) => match self.dispatch_calls(calls).await? {
                    DispatchOutcome::AllDone => continue,
                    DispatchOutcome::Parked(status) => return Ok(status),
                },
                TurnResult::Stopped(status) => return Ok(status),
            }
        }
    }

    fn finish_run(&mut self) -> Result<SessionStatus, RuntimeError> {
        self.set_status(SessionStatus::Idle)?;
        if let Some(start) = self.run_start.take() {
            self.emit(AgentEvent::TurnFinished {
                duration_ms: start.elapsed().as_millis() as u64,
                action_count: self.run_actions,
            });
        }
        // The counter resets when a run ends, not when one starts, so work
        // done on the resume path (before the loop is entered) still counts.
        self.run_actions = 0;
        // Same boundary for the blast radius: the next run gets a fresh
        // budget and no standing bulk resume.
        self.gate.run_ended();
        Ok(SessionStatus::Idle)
    }

    async fn stream_one_turn(
        &mut self,
        replayed: &ReplayState,
    ) -> Result<TurnResult, RuntimeError> {
        let system = prompt::assemble(&PromptEnv {
            model_label: &self.config.model,
            folders: self
                .ctx
                .guard
                .roots()
                .iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect(),
            permission_mode: self.gate.mode(),
            profile_instructions: &self.config.profile_instructions,
        });
        let mut messages = vec![ChatMessage::system(system)];
        messages.extend(replayed.messages.clone());

        let request = ChatRequest {
            model: self.config.model.clone(),
            messages,
            tools: self.registry.defs(),
            temperature: self.config.temperature,
            context_window: None,
        };

        self.set_status(SessionStatus::Running)?;
        self.emit(AgentEvent::TurnStarted { turn_id: new_id() });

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

        let mut text = String::new();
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
                    self.persist_assistant(&text, &[], usage, None, true)?;
                    let _ = self.finish_run();
                    return Ok(TurnResult::Stopped(SessionStatus::Idle));
                }
                ev = stream.next() => match ev {
                    Some(ProviderEvent::TextDelta(t)) => {
                        text.push_str(&t);
                        self.emit(AgentEvent::TextDelta { delta: t });
                    }
                    Some(ProviderEvent::ToolCallReady(c)) => calls.push(c),
                    Some(ProviderEvent::Usage(u)) => usage = Some(u),
                    Some(ProviderEvent::Done(s)) => { stop = s; break; }
                    Some(ProviderEvent::Error(message)) => {
                        self.persist_assistant(&text, &[], usage, None, true)?;
                        self.emit(AgentEvent::Error { message, recoverable: true });
                        let _ = self.finish_run();
                        return Ok(TurnResult::Stopped(SessionStatus::Idle));
                    }
                    None => {
                        self.persist_assistant(&text, &[], usage, None, true)?;
                        self.emit(AgentEvent::Error {
                            message: "model stream ended unexpectedly".into(),
                            recoverable: true,
                        });
                        let _ = self.finish_run();
                        return Ok(TurnResult::Stopped(SessionStatus::Idle));
                    }
                }
            }
        }

        self.persist_assistant(&text, &calls, usage, Some(stop), false)?;

        if calls.is_empty() {
            Ok(TurnResult::Text)
        } else {
            Ok(TurnResult::Calls(calls))
        }
    }

    fn persist_assistant(
        &mut self,
        text: &str,
        calls: &[ToolCall],
        usage: Option<Usage>,
        stop: Option<StopReason>,
        interrupted: bool,
    ) -> Result<(), RuntimeError> {
        self.store.append(
            &self.meta.id,
            &SessionEntry::Assistant {
                id: new_id(),
                ts: now_ms(),
                content: if text.is_empty() {
                    None
                } else {
                    Some(text.to_string())
                },
                tool_calls: calls.to_vec(),
                model: self.config.model.clone(),
                usage,
                stop,
                interrupted,
            },
        )?;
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
                created: backup_created,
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
                    // A fresh park has no prior card to restore; the
                    // returned card (if any) is dropped with the error.
                    let status = self
                        .park_approval(ApprovalCard {
                            call: call.clone(),
                            remaining: queue.into_iter().collect(),
                            paused_after,
                            backup_id,
                            backup_fresh,
                            backup_created,
                            backup_error,
                            backup_rearm,
                            escalation,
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
        // Before the result is recorded, so a failed append cannot skip it:
        // a creation that produced no file leaves a record claiming one.
        self.settle_created_records(call);
        self.record_tool_result(&call.id, &call.name, status, result)?;
        self.emit(AgentEvent::ToolFinished {
            call_id: call.id.clone(),
            status,
            summary: tool.summarize(&call.arguments),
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
        Ok(())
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
                        Ok(Backed::Clone(b)) => {
                            computed.id = Some(b.id);
                            computed.fresh = b.fresh;
                        }
                        Ok(Backed::Created { fresh }) => {
                            if fresh {
                                computed.created =
                                    Some(resolved.to_string_lossy().into_owned());
                            }
                        }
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
            .unwrap_or_else(|| call.name.clone());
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
            can_remember: can_remember(tier, card.paused_after, card.backup_error.is_some()),
            paused_after: card.paused_after,
            backup_error: card.backup_error.clone(),
            backup_rearm: card.backup_rearm,
            escalation: card.escalation.clone(),
        });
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
                paused_after: card.paused_after,
                backup_id: card.backup_id.clone(),
                backup_fresh: card.backup_fresh,
                backup_created: card.backup_created.clone(),
                backup_error: card.backup_error.clone(),
                backup_rearm: card.backup_rearm,
                escalation: card.escalation.clone(),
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
            self.undo_card_backup(
                &card.call,
                card.backup_fresh,
                card.backup_id.as_ref(),
                card.backup_created.as_deref(),
                // No card ever existed, so nothing this request proposed
                // can have run.
                true,
            );
            return Err((e.into(), Some(Box::new(card))));
        }
        self.emit_approval_card(request_id.clone(), &card, tier, summary);
        self.pending = Some(Pending::Approval {
            request_id,
            prior_decision: None,
            card,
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
            mut card,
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
        // The one lookup this resolution needs: the degradation checks,
        // the forfeit bookkeeping, and the execution all speak about the
        // same call.
        let tool = self.registry.get(&card.call.name);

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
        if approved && let Some(t) = &tool {
            // The snapshot precedes any re-take: the undo must RESTORE the
            // record the re-take replaces, never erase it (twelfth round).
            // A tree clone never re-takes, so only single-target tools need
            // it; an unresolvable target errors in compute_backups below.
            let prior_record = (!t.clones_grant_tree())
                .then(|| {
                    t.mutation_targets(&card.call.arguments)
                        .first()
                        .and_then(|raw| self.ctx.guard.resolve(raw).ok())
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
            } else if card.backup_error.is_some() && card.backup_rearm && !t.clones_grant_tree()
            {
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
                    return self.repark_degraded(request_id, prior_decision, card, degrade);
                }
                // The re-take or heal succeeded, so the index may now say
                // something this resolution wrote. Remember BOTH the clone
                // (when one was taken) and the record it displaced —
                // separately, because a re-take over a vanished file writes
                // a created-by-session record and takes no clone, and
                // hanging the record restore off the clone left that write
                // standing when the append failed (thirteenth round).
                retake_prior = prior_record;
                if degrade.fresh && let Some(id) = degrade.id {
                    retake_clone = Some(id);
                }
                // A re-take over a path whose file is gone records the
                // creation. That record belongs to THIS request now, so
                // the card must carry it or nothing downstream can take it
                // back — the crash-window re-ask can still end in a deny
                // (fourteenth round; the thirteenth reasoned there was no
                // deny after an approve and was simply wrong).
                if let Some(created) = degrade.created {
                    card.backup_created = Some(created);
                }
            }
            // Remaining override shapes — the bare single-file card and a
            // shell tree's card — proceed: the card said nothing is
            // restorable, and approving runs exactly that. The bare card's
            // forfeit bookkeeping happens below, after its decision is on
            // disk.
        }
        // Crash-window replays skip re-writing a decision that's already on
        // disk with the same outcome.
        let already_decided = matches!(
            (&prior_decision, approved),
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
            self.pending = Some(Pending::Approval {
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
            backup_created,
            backup_error,
            backup_rearm,
            escalation,
        } = card;

        // Approving the pause card means "keep approving automatically for
        // the rest of this turn" — that is what the card asks, and the
        // promise holds even when this call itself then dies on failed
        // forfeit bookkeeping below (eighth round: the early return there
        // skipped this and every later call carded individually).
        if approved && paused_after.is_some() {
            self.gate.resume_bulk();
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
        if approved
            && backup_error.is_some()
            && !backup_rearm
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
                    });
                    return match self.dispatch_calls(remaining).await? {
                        DispatchOutcome::Parked(status) => Ok(status),
                        DispatchOutcome::AllDone => self.run_until_blocked().await,
                    };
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
                &call,
                backup_fresh,
                backup_id.as_ref(),
                backup_created.as_deref(),
                prior_decision.is_none(),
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
            });
        }

        match self.dispatch_calls(remaining).await? {
            DispatchOutcome::Parked(status) => Ok(status),
            DispatchOutcome::AllDone => self.run_until_blocked().await,
        }
    }

    /// The orphan rule in one place: the backup state a request's OWN
    /// computation created must not outlive that request — but only when
    /// the request's mutation never happened. Those are different
    /// conditions, and conflating them ("the user denied" ⇒ "undo") is
    /// what the fourteenth round found: in the crash window a decision is
    /// already on disk and the tool MAY have run, so a Deny there was
    /// deleting the clone that had become the only copy of the user's
    /// pre-mutation content.
    ///
    /// `never_ran` is the caller's answer to "is this request's mutation
    /// known NOT to have happened?" — true for a denial of an undecided
    /// request and for a card that never got parked, false in the crash
    /// window, where nothing but the filesystem can say.
    ///
    /// Two halves:
    /// - the clone, discarded only when the mutation is KNOWN not to have
    ///   run: retaining a copy of a file the user refused would be
    ///   surveillance by accident, but deleting the baseline of a write
    ///   that already executed destroys the user's only original.
    /// - the created-by-session record, taken back when the mutation is
    ///   known not to have run OR the file is simply not there — a path
    ///   that does not exist was not created, whoever decided what. Left
    ///   standing it exempts the path from every later backup and card.
    fn undo_card_backup(
        &self,
        call: &ToolCall,
        fresh: bool,
        id: Option<&String>,
        created: Option<&str>,
        never_ran: bool,
    ) {
        if never_ran && fresh && let Some(id) = id {
            self.ctx.backup.discard(id);
        }
        // This request's own record, when its mutation certainly did not
        // run — true even if a file is there now, because the user may
        // have created one while the card sat parked, and that file is
        // theirs to protect.
        if never_ran && let Some(path) = created {
            self.forget_created_record(path);
        }
        // And the derived half, which needs no flag at all.
        self.settle_created_records(call);
    }

    /// Settle the created-by-session records for a call: a record for a
    /// path with NO FILE is a lie whoever wrote it, so it goes.
    ///
    /// The record is written BEFORE the mutation on purpose, so a crash
    /// cannot leave agent content looking like a user original — which
    /// means a mutation that never produced a file leaves a record
    /// claiming a creation that did not happen, exempting the path from
    /// every later backup for the rest of the session (fourteenth round:
    /// the rule was applied on denial only, so a failed or interrupted
    /// execution kept the lie). The file itself is the evidence, and it
    /// answers for records this session cannot otherwise account for.
    ///
    /// Derived from the call rather than from a remembered path, because
    /// the record is not always one the log knows about: an approve-time
    /// re-take can write it, and a crash before the tool result leaves
    /// only the index and the call itself as evidence (fourteenth round).
    fn settle_created_records(&self, call: &ToolCall) {
        let Some(tool) = self.registry.get(&call.name) else {
            return;
        };
        for raw in tool.mutation_targets(&call.arguments) {
            match self.ctx.guard.resolve(&raw) {
                Ok(resolved) if !resolved.exists() => {
                    self.forget_created_record(&resolved.to_string_lossy())
                }
                Ok(_) => {}
                // A target that no longer resolves (its grant revoked, its
                // folder moved) may still carry a record. Say so rather
                // than skipping in silence, which is how the deny-side
                // cleanup came to give up unnoticed (fourteenth round).
                Err(e) => tracing::warn!(
                    target = raw,
                    error = %e,
                    "could not check a mutation target for a stale created-by-session record"
                ),
            }
        }
    }

    /// Take back one created-by-session record, saying so if it cannot.
    /// The path is the one that was RECORDED, not one re-derived from the
    /// call — re-resolving through the guard silently gave up whenever the
    /// grant had been revoked or the folder moved while the card sat
    /// parked, and gave up on the cleanup with it (fourteenth round).
    fn forget_created_record(&self, path: &str) {
        if let Err(e) = self.ctx.backup.forget_created(Path::new(path)) {
            // Cleanup must never fail the decision itself, but it must not
            // vanish either: the path stays exempt from backups and only
            // this line says why.
            tracing::warn!(
                file = path,
                error = %e,
                "could not take back the created-by-session record for a change that never happened"
            );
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
        prior_decision: Option<ApprovalOutcome>,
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
                if let Some(returned) = returned {
                    let mut card = *returned;
                    prior.swap(&mut card);
                    self.pending = Some(Pending::Approval {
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
        // The question is consumed only once its answer is on disk: a
        // failed append otherwise destroyed the parked question in this
        // runtime instance while recording nothing (ninth round).
        if let Err(e) =
            self.record_tool_result(&call.id, &call.name, ToolResultStatus::Ok, result)
        {
            self.pending = Some(Pending::Question { call, remaining });
            return Err(e);
        }

        match self.dispatch_calls(remaining).await? {
            DispatchOutcome::Parked(status) => Ok(status),
            DispatchOutcome::AllDone => self.run_until_blocked().await,
        }
    }

    /// After [`SessionRuntime::load`], put the session back in motion:
    /// re-emit the pending card, reconcile the crash window, or continue an
    /// interrupted run.
    pub async fn resume(&mut self) -> Result<SessionStatus, RuntimeError> {
        match self.pending.clone() {
            Some(Pending::Question { call, .. }) => {
                if let Ok(questions) = AskUserArgs::parse(&call.arguments) {
                    self.emit(AgentEvent::AskUser {
                        call_id: call.id.clone(),
                        questions,
                    });
                }
                self.set_status(SessionStatus::AwaitingAnswer)?;
                Ok(SessionStatus::AwaitingAnswer)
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
                match prior_decision {
                    // Approved read that never recorded a result: safe to
                    // re-run without asking again.
                    Some(ApprovalOutcome::Approved) if tier == RiskTier::Read => {
                        self.resolve_approval(Some(&request_id), true, None, false)
                            .await
                    }
                    // Denied but the denial result never landed: complete it.
                    Some(ApprovalOutcome::Denied) => {
                        self.resolve_approval(Some(&request_id), false, None, false)
                            .await
                    }
                    // Approved write/delete/shell with unknown outcome, or
                    // undecided: (re-)ask the user.
                    _ => {
                        if let Some(Pending::Approval {
                            prior_decision: pd,
                            card: held,
                            ..
                        }) = &mut self.pending
                        {
                            // A decision was already on disk, so the tool may
                            // already have run. Its backup is then the only
                            // copy of the pre-mutation content, not a clone
                            // this still-open request exclusively caused —
                            // declining must not discard it.
                            if pd.is_some() {
                                held.backup_fresh = false;
                            }
                            *pd = None; // a fresh decision will be recorded
                        }
                        self.emit_approval_card(request_id, &card, tier, summary);
                        self.set_status(SessionStatus::AwaitingApproval)?;
                        Ok(SessionStatus::AwaitingApproval)
                    }
                }
            }
            None => self.run_until_blocked().await,
        }
    }
}

enum TurnResult {
    Text,
    Calls(Vec<ToolCall>),
    Stopped(SessionStatus),
}
