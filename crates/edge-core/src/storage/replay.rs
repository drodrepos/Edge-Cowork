//! Replay: rebuild wire history and pending runtime state from a session
//! log. This is the resume path — after an app restart (or crash) the
//! runtime is reconstructed exclusively from what [`replay`] returns.

use std::collections::{HashMap, HashSet};

use crate::permission::RiskTier;
use crate::protocol::{ChatMessage, StopReason, ToolCall};
use crate::storage::sessions::{ApprovalOutcome, SessionEntry, SkillHints, ToolResultStatus};
use crate::tools::interaction::{ASK_USER, UPDATE_PLAN};
use crate::tools::trash::TrashDetail;

/// The ask_user tool is intercepted by the loop, never dispatched.
pub const ASK_USER_TOOL: &str = "ask_user";

/// The event the engine appends when a run ends — idle after a quiet log,
/// a Stop, or an error; never when the app crashes out of a run. It is
/// the one fact both readers of "where did the run end" need: replay
/// resets the blast-radius state there, and the host asks whether a user
/// message was logged after the last one. Recorded by the engine at the
/// finish, never reconstructed from log position or kept in memory
/// (queueing unit, third round: both reconstructions had holes).
pub const RUN_ENDED: &str = "run_ended";

/// Appended, on the wire only, to a reply the log marks interrupted — cut
/// by the user's Stop or a dropped stream. Replayed bare, the truncated
/// text read as a finished answer: asked to go on, a model put a title on
/// it and copied it to the same mid-sentence end (live run, 2026-09-01).
/// The system prompt explains the note; it never says what to do next —
/// the user's following messages do.
pub const CUT_OFF_NOTE: &str = "[This reply was cut off here.]";

/// The same for a reply the provider stopped at the model's length limit:
/// a call the limit cut leaves nothing in the log, so this is the only way
/// the model learns that an action it was writing never ran.
pub const LENGTH_LIMIT_NOTE: &str = "[This reply reached your length limit and was cut off here. Any action you were still writing did not run.]";

/// Sent, on the wire only, for a finished reply that held nothing: no
/// text and no calls.
pub const EMPTY_NOTE: &str = "[This reply was empty.]";

/// The note a user message carries to the model when it asks for skills
/// by name or mentions their keywords — see [`SkillHints`]. Empty for
/// none.
pub fn skill_note(hints: &SkillHints) -> String {
    let mut parts = Vec::new();
    if let Some((skills, them)) = listed(&hints.named) {
        parts.push(format!(
            "the user asked for {skills} by name. Load {them} with use_skill before you start."
        ));
    }
    if let Some((skills, them)) = listed(&hints.mentioned) {
        let lead = if parts.is_empty() {
            "this message mentions"
        } else {
            "This message also mentions"
        };
        parts.push(format!(
            "{lead} {skills}. Load {them} with use_skill when you reach that part of the work, \
             if you have not already."
        ));
    }
    if parts.is_empty() {
        return String::new();
    }
    format!("\n\n[Note from the app: {}]", parts.join(" "))
}

/// "the a skill" / "the a and b skills" / "the a, b, and c skills", and
/// the pronoun that goes with it.
fn listed(names: &[String]) -> Option<(String, &'static str)> {
    Some(match names {
        [] => return None,
        [one] => (format!("the {one} skill"), "it"),
        [first, second] => (format!("the {first} and {second} skills"), "them"),
        [rest @ .., last] => (
            format!("the {}, and {last} skills", rest.join(", ")),
            "them",
        ),
    })
}

#[derive(Debug, Clone, PartialEq)]
pub struct DecidedUnexecuted {
    pub decision: ApprovalOutcome,
    pub message: Option<String>,
    pub remember: bool,
    /// An Approved decision was recorded for this request at SOME point,
    /// even if a later entry decided otherwise. The tool may therefore
    /// have run — decisions are persisted before execution — so a copy
    /// taken for this request may be the user's only pre-mutation version
    /// and must not be discarded on a denial. `decision` alone answers
    /// "what did the user last say", which is a different question
    /// (sixteenth round: a deny after a crash-window approve read as
    /// "never ran" and deleted that copy).
    pub ever_approved: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PendingApproval {
    pub request_id: String,
    pub call: ToolCall,
    pub summary: String,
    pub risk: RiskTier,
    /// Carried from the logged request: this card is the blast-radius pause.
    pub paused_after: Option<u32>,
    /// Carried from the logged request: the pre-mutation backup failed and
    /// approving means proceeding without one.
    pub backup_error: Option<String>,
    /// Carried from the logged request: approving first re-takes a baseline
    /// of the file's current content.
    pub backup_rearm: bool,
    /// Carried from the logged request: approving lifts this boundary.
    pub escalation: Option<String>,
    /// Carried from the logged request: the target file's digest when the
    /// card was made, so approving can check the file has not moved on.
    pub target_digest: Option<String>,
    /// Carried from the logged request: the clone this request took, and
    /// whether it took it exclusively — so a deny after restart can discard.
    pub backup_id: Option<String>,
    pub backup_fresh: bool,
    /// Carried from the logged request: what the destructive card itemised
    /// when it was made, re-shown as-is after a restart.
    pub trash_detail: Option<TrashDetail>,
    /// Carried from the logged request: the text the card showed as what
    /// the call would write, re-shown as-is after a restart.
    pub preview: Option<String>,
    /// Carried from the logged request: the paths the card listed.
    pub paths: Vec<String>,
    /// `Some` when a decision was persisted but no tool result followed —
    /// the crash window. Reads may re-run silently; writes must re-confirm.
    pub decided: Option<DecidedUnexecuted>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum PendingInteraction {
    /// Boxed: the approval carries the whole card (its itemised Trash
    /// list included), several times the size of a question.
    Approval(Box<PendingApproval>),
    /// An ask_user call awaiting the user's answers.
    Question { call: ToolCall },
}

#[derive(Debug, Clone, Default)]
pub struct ReplayState {
    /// Wire history for the next model request.
    pub messages: Vec<ChatMessage>,
    /// The unresolved interaction at the log tail, if any.
    pub pending: Option<PendingInteraction>,
    /// Tool calls from the last assistant entry that have no result and no
    /// pending interaction — in original call order. The runtime continues
    /// with these after the pending interaction resolves.
    pub unresolved_calls: Vec<ToolCall>,
    /// True if user messages arrived after the last assistant entry (the
    /// next turn has input waiting).
    pub has_user_tail: bool,
    /// The newest user message in `messages`, by entry id — what a step
    /// built from this state records as `answers_through`.
    pub last_user_id: Option<String>,
    /// User messages no step's request has contained yet, in log order:
    /// those placed after the last assistant message, plus any still held
    /// behind outstanding calls. The transcript marks these as queued; a
    /// branch cut leaves them with the parent.
    pub unanswered_users: Vec<String>,
    /// Which step answered each user message (user entry id → assistant
    /// entry id), for every message some step's request has contained.
    /// The transcript draws a queued message right before the step that
    /// answered it; this is the engine's own answer, so the screen never
    /// re-derives placement from the markers.
    pub answered: HashMap<String, String>,
    /// Calls the user approved with "always allow", so the gate can be
    /// rebuilt after a restart.
    pub remembered_calls: Vec<ToolCall>,
    /// Calls the current run executed without an approval card (mode- or
    /// rule-approved), since the run's starting (non-queued) user message.
    /// The runtime filters these by tier to restore the blast-radius count.
    pub unattended_calls: Vec<ToolCall>,
    /// True when this run's blast-radius pause card was approved — "keep
    /// approving for the rest of this turn" must survive drive rebuilds.
    pub bulk_resumed: bool,
    /// Web actions the current run made with no card, since its fresh
    /// message: a branch copies no recorded end, and a run the app never
    /// finished recorded none, and neither one's count belongs to this run.
    pub web_actions: u32,
    /// True when this run's web check-in was approved.
    pub web_resumed: bool,
}

/// What the run in progress comes to, read from the log so that a card
/// answered in between, which rebuilds the engine, loses nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RunReceipt {
    /// From the run's first entry to `now`, less the time spent waiting on
    /// the user's answer to a card.
    pub duration_ms: u64,
    /// The action rows the run leaves in the transcript: every call, the
    /// declined and failed ones too, except a plan update that took.
    pub rows: u32,
}

/// Read before the run's end is recorded. The run starts at its fresh
/// message, or after the last recorded end when it has none: a branch copies
/// no end, and a run the app never finished recorded none.
pub fn run_receipt(entries: &[SessionEntry], now: u64) -> RunReceipt {
    let since = entries
        .iter()
        .enumerate()
        .rev()
        .find_map(|(i, e)| match e {
            SessionEntry::User { queued: false, .. } => Some(i),
            SessionEntry::Event { kind, .. } if kind == RUN_ENDED => Some(i + 1),
            _ => None,
        })
        .unwrap_or(0);
    let mut scope = entries[since..]
        .iter()
        .filter(|e| !matches!(e, SessionEntry::Event { .. }))
        .peekable();
    let Some(start) = scope.peek().map(|e| entry_ts(e)) else {
        return RunReceipt::default();
    };
    let mut rows: u32 = 0;
    let mut waited: u64 = 0;
    // Calls run one at a time, so at most one card is open; a card shown
    // again goes on from the first showing.
    let mut card_since: Option<u64> = None;
    let mut last_step = start;
    for entry in scope {
        match entry {
            SessionEntry::User { .. } => continue,
            SessionEntry::Assistant { tool_calls, .. } => rows += tool_calls.len() as u32,
            SessionEntry::ApprovalRequest { ts, .. } => {
                card_since.get_or_insert(*ts);
            }
            SessionEntry::ApprovalDecision { ts, .. } => {
                if let Some(from) = card_since.take() {
                    waited += ts.saturating_sub(from);
                }
            }
            SessionEntry::Tool {
                name, status, ts, ..
            } => {
                if name == UPDATE_PLAN && *status == ToolResultStatus::Ok {
                    rows = rows.saturating_sub(1);
                }
                if name == ASK_USER {
                    waited += ts.saturating_sub(last_step);
                }
            }
            SessionEntry::Event { .. } => {}
        }
        last_step = entry_ts(entry);
    }
    if let Some(from) = card_since {
        waited += now.saturating_sub(from);
    }
    RunReceipt {
        duration_ms: now.saturating_sub(start).saturating_sub(waited),
        rows,
    }
}

fn entry_ts(entry: &SessionEntry) -> u64 {
    match entry {
        SessionEntry::User { ts, .. }
        | SessionEntry::Assistant { ts, .. }
        | SessionEntry::Tool { ts, .. }
        | SessionEntry::ApprovalRequest { ts, .. }
        | SessionEntry::ApprovalDecision { ts, .. }
        | SessionEntry::Event { ts, .. } => *ts,
    }
}

/// One logged approval request, with the call it referred to captured at
/// the moment it was made. Resolving the call by id afterwards is what let a
/// later same-id call stand in for the one the user actually saw.
struct Request {
    id: String,
    /// Position of the call in its turn — the only stable identity, since
    /// ids repeat. `None` when the log names a call the turn never announced.
    call_index: Option<usize>,
    summary: String,
    risk: RiskTier,
    paused_after: Option<u32>,
    backup_error: Option<String>,
    backup_rearm: bool,
    escalation: Option<String>,
    target_digest: Option<String>,
    backup_id: Option<String>,
    backup_fresh: bool,
    trash_detail: Option<TrashDetail>,
    preview: Option<String>,
    paths: Vec<String>,
    call: Option<ToolCall>,
    /// A later request re-claimed this one's call (the runtime re-presented
    /// its card): the card was withdrawn, so nothing about it — including a
    /// persisted decision — may act on the session (sixth round: a
    /// superseded crash-window approval kept rebuilding its gate rule).
    superseded: bool,
}

impl Request {
    fn is_web_action(&self) -> bool {
        self.call
            .as_ref()
            .is_some_and(|c| crate::tools::web::is_web_action(&c.name))
    }
}

/// Rebuild wire history and pending state from a session log.
///
/// Every derivation here is **positional**: state is scoped to the assistant
/// turn it belongs to, and nothing is resolved by searching the whole log for
/// a matching tool-call id. Models reuse those ids across turns, so a global
/// lookup lets an older call's result answer a newer call — which silently
/// deadens sessions and rebuilds "always allow" rules from the wrong
/// arguments.
///
/// Only the last assistant turn can carry unfinished work: an unanswered
/// tool call earlier in the log would have made every later model request
/// invalid, so no later assistant entry could exist.
pub fn replay(entries: &[SessionEntry]) -> ReplayState {
    let mut messages = Vec::new();
    let mut decisions: HashMap<String, DecidedUnexecuted> = HashMap::new();

    // Every approval request in the log, in order. `turn_requests_from`
    // marks where the current turn's requests begin.
    let mut requests: Vec<Request> = Vec::new();
    let mut turn_requests_from = 0usize;

    // State for the assistant turn being walked; reset at each assistant
    // entry so nothing leaks between turns.
    //
    // Identity within a turn is the call's *position*, never its id. A model
    // may announce the same id twice in one turn, and every id-keyed set here
    // previously collapsed those two calls into one: a single result marked
    // both answered, the second was never re-dispatched, and a queued message
    // was flushed into the middle of an unfinished tool sequence.
    let mut turn_calls: Vec<ToolCall> = Vec::new();
    // Indices whose result has landed.
    let mut resolved: HashSet<usize> = HashSet::new();
    // Indices already claimed by an approval request.
    let mut claimed: HashSet<usize> = HashSet::new();

    // User messages not yet placed on the wire. A message typed while
    // calls are still outstanding is held back: the wire protocol requires
    // every announced tool_call to be answered before another user turn
    // appears. A QUEUED message is held until the next step says whether
    // its request contained it (`answers_through`): one typed while the
    // reply streamed sits before that reply in the log but was never seen
    // by the model, and placing it by log order read it as answered.
    let mut held: Vec<HeldUser> = Vec::new();
    // Where placed messages are recorded: the newest, and those placed
    // since the last step (the ones no request has contained yet).
    let mut placed = Placed::default();
    let mut answered: HashMap<String, String> = HashMap::new();

    // Blast-radius state for the run in flight. The gate resets where the
    // engine recorded that a run ended (`RUN_ENDED`), so a run the app
    // crashed out of — no event — keeps its spent count for the pause
    // card it still owes. "Keep approving" is the one thing a crashed run
    // must NOT lend to the user's next request, so it also ends at any
    // fresh (non-queued) message, which only reaches a crashed session.
    let mut unattended_calls: Vec<ToolCall> = Vec::new();
    let mut bulk_resumed = false;
    let mut web_actions: u32 = 0;
    let mut web_resumed = false;

    for entry in entries {
        match entry {
            SessionEntry::User {
                id,
                content,
                queued,
                skill_hints,
                ..
            } => {
                let content = format!("{content}{}", skill_note(skill_hints));
                if *queued || resolved.len() != turn_calls.len() {
                    held.push(HeldUser {
                        id: id.clone(),
                        content,
                    });
                } else {
                    // Log order is wire order: anything held (a queued
                    // message a finished step did not see) goes first.
                    flush_held(&mut held, &mut messages, &mut placed);
                    placed.push(&mut messages, id, &content);
                }
                if !queued {
                    bulk_resumed = false;
                    web_actions = 0;
                    web_resumed = false;
                }
            }
            SessionEntry::Event { kind, .. } if kind == RUN_ENDED => {
                unattended_calls.clear();
                bulk_resumed = false;
                web_actions = 0;
                web_resumed = false;
            }
            SessionEntry::Assistant {
                id: step_id,
                content,
                tool_calls,
                interrupted,
                answers_through,
                stop,
                ..
            } => {
                // Which held messages this step's request contained: with
                // a marker, those up to and including the entry it names
                // (none, when it names an earlier message already placed);
                // without one — logs from before the marker existed —
                // everything logged before the step.
                let seen = match answers_through {
                    Some(mark) => held.iter().position(|h| h.id == *mark).map_or(0, |i| i + 1),
                    None => held.len(),
                };
                let unseen = held.split_off(seen);
                // A new assistant turn closes the previous one; what it saw
                // belongs before it.
                flush_held(&mut held, &mut messages, &mut placed);
                let cut_off = super::sessions::cut_off(*interrupted, *stop);
                let wire_content = if cut_off {
                    let note = if *stop == Some(StopReason::Length) {
                        LENGTH_LIMIT_NOTE
                    } else {
                        CUT_OFF_NOTE
                    };
                    Some(match content.as_deref().map(str::trim_end) {
                        Some(text) if !text.is_empty() => format!("{text}\n\n{note}"),
                        _ => note.to_string(),
                    })
                } else {
                    content.clone()
                };
                // A finished reply with nothing in it, no text and no
                // calls (a model that only thought), goes as a marker:
                // some providers refuse an empty assistant message on
                // every later request, and leaving it out would make the
                // user's message the last again, owing the model a turn.
                let empty = wire_content.as_deref().is_none_or(|t| t.trim().is_empty())
                    && tool_calls.is_empty();
                let wire_content = if empty {
                    Some(EMPTY_NOTE.to_string())
                } else {
                    wire_content
                };
                messages.push(ChatMessage::assistant(wire_content, tool_calls.clone()));

                // Everything placed since the last step was in this one's
                // request: answered by it.
                for user_id in placed.since_step.drain(..) {
                    answered.insert(user_id, step_id.clone());
                }

                // Reset every per-turn derivation together.
                resolved.clear();
                claimed.clear();
                turn_requests_from = requests.len();
                turn_calls = tool_calls.clone();

                // What the step did not see follows it — at once when it
                // has no calls to wait for, else once their results land.
                held = unseen;
                if turn_calls.is_empty() {
                    flush_held(&mut held, &mut messages, &mut placed);
                }
            }
            SessionEntry::Tool {
                call_id,
                result,
                status,
                ..
            } => {
                let content = match status {
                    ToolResultStatus::Ok => result.to_string(),
                    // Denied/errored results are already shaped as
                    // {"error": {...}} by the loop; serialize as-is.
                    ToolResultStatus::Denied | ToolResultStatus::Error => result.to_string(),
                };
                messages.push(ChatMessage::tool_result(call_id.clone(), content));
                // One result answers one call: the earliest still-unanswered
                // call carrying this id.
                if let Some(i) = (0..turn_calls.len())
                    .find(|i| turn_calls[*i].id == *call_id && !resolved.contains(i))
                {
                    resolved.insert(i);
                    // A result with no approval card claiming the call means
                    // it ran unattended (by mode or by a remembered rule).
                    if !claimed.contains(&i) {
                        if crate::tools::web::is_web_action(&turn_calls[i].name) {
                            web_actions += 1;
                        }
                        unattended_calls.push(turn_calls[i].clone());
                    }
                }
                if resolved.len() == turn_calls.len() {
                    flush_held(&mut held, &mut messages, &mut placed);
                }
            }
            SessionEntry::ApprovalRequest {
                id,
                ts: _,
                call_id,
                tool,
                summary,
                risk,
                // The engine asks the card itself when it shows it again.
                can_remember: _,
                preview,
                paths,
                paused_after,
                backup_id,
                backup_fresh,
                backup_error,
                backup_rearm,
                escalation,
                target_digest,
                trash_detail,
            } => {
                // Which announced call this card is about. Only some calls
                // are gated, so "first one with this id" is wrong whenever an
                // earlier same-id call ran unattended — the card would then
                // describe one action and approving it would execute another.
                // The log records the gated tool's name; match on it, and
                // skip calls already answered. A call an earlier request
                // claimed but that has no result stays matchable: dispatch is
                // serial, so a second request for the same still-open call
                // can only be the runtime re-presenting its card (a swept
                // baseline, a failed re-take), and the latest request wins
                // the pending selection below. No id-only fallback: a name
                // mismatch is an inconsistent log, and stranding is safe —
                // the call stays unresolved and the runtime re-gates it with
                // a fresh card — while binding it to a differently named
                // call would execute an action the user never saw.
                let index = (0..turn_calls.len()).find(|i| {
                    turn_calls[*i].id == *call_id
                        && turn_calls[*i].name == *tool
                        && !resolved.contains(i)
                });
                if let Some(i) = index {
                    if claimed.contains(&i) {
                        // A re-claim within the turn is the runtime
                        // re-presenting the card: every earlier request for
                        // this call is withdrawn, decisions and all.
                        for r in requests[turn_requests_from..].iter_mut() {
                            if r.call_index == Some(i) {
                                r.superseded = true;
                                // A pause approval it carried is withdrawn
                                // with it.
                                if r.paused_after.is_some()
                                    && decisions
                                        .get(&r.id)
                                        .is_some_and(|d| d.decision == ApprovalOutcome::Approved)
                                {
                                    if r.is_web_action() {
                                        web_resumed = false;
                                    } else {
                                        bulk_resumed = false;
                                    }
                                }
                            }
                        }
                    }
                    claimed.insert(i);
                }
                requests.push(Request {
                    id: id.clone(),
                    call_index: index,
                    summary: summary.clone(),
                    risk: *risk,
                    paused_after: *paused_after,
                    backup_error: backup_error.clone(),
                    backup_rearm: *backup_rearm,
                    target_digest: target_digest.clone(),
                    escalation: escalation.clone(),
                    backup_id: backup_id.clone(),
                    backup_fresh: *backup_fresh,
                    trash_detail: trash_detail.clone(),
                    preview: preview.clone(),
                    paths: paths.clone(),
                    call: index.map(|i| turn_calls[i].clone()),
                    superseded: false,
                });
            }
            SessionEntry::ApprovalDecision {
                request_id,
                ts: _,
                decision,
                message,
                remember,
            } => {
                let ever_approved = *decision == ApprovalOutcome::Approved
                    || decisions
                        .get(request_id)
                        .is_some_and(|d: &DecidedUnexecuted| d.ever_approved);
                decisions.insert(
                    request_id.clone(),
                    DecidedUnexecuted {
                        decision: *decision,
                        message: message.clone(),
                        remember: *remember,
                        ever_approved,
                    },
                );
                // Approving the pause card resumes bulk work for the rest
                // of the run; the flag must outlive the drive that set it.
                if *decision == ApprovalOutcome::Approved
                    && let Some(pause) = requests
                        .iter()
                        .rev()
                        .find(|r| r.id == *request_id)
                        .filter(|r| r.paused_after.is_some())
                {
                    if pause.is_web_action() {
                        web_resumed = true;
                    } else {
                        bulk_resumed = true;
                    }
                }
            }
            SessionEntry::Event { .. } => {}
        }
    }

    // The log tail: whatever is still held lands once the turn's calls are
    // all answered. What is held behind an open call stays out of the wire
    // history (the results must come first) but is still input waiting.
    if resolved.len() == turn_calls.len() {
        flush_held(&mut held, &mut messages, &mut placed);
    }
    let has_user_tail = !placed.since_step.is_empty() || !held.is_empty();
    let mut unanswered_users = placed.since_step.clone();
    unanswered_users.extend(held.iter().map(|h| h.id.clone()));

    // Pending approval: the last request of this turn whose call still has
    // no result.
    let awaiting = requests[turn_requests_from..]
        .iter()
        .rev()
        .find(|r| r.call_index.is_some_and(|i| !resolved.contains(&i)));
    let pending_index = awaiting.and_then(|r| r.call_index);
    let pending_approval = awaiting.and_then(|r| {
        r.call.clone().map(|call| {
            PendingInteraction::Approval(Box::new(PendingApproval {
                request_id: r.id.clone(),
                call,
                summary: r.summary.clone(),
                risk: r.risk,
                paused_after: r.paused_after,
                backup_error: r.backup_error.clone(),
                backup_rearm: r.backup_rearm,
                escalation: r.escalation.clone(),
                target_digest: r.target_digest.clone(),
                backup_id: r.backup_id.clone(),
                backup_fresh: r.backup_fresh,
                trash_detail: r.trash_detail.clone(),
                preview: r.preview.clone(),
                paths: r.paths.clone(),
                decided: decisions.get(&r.id).cloned(),
            }))
        })
    });

    // Pending question: an ask_user call on this turn with no answer yet.
    let question_index = (0..turn_calls.len())
        .find(|i| turn_calls[*i].name == ASK_USER_TOOL && !resolved.contains(i));

    // Precedence is decided exactly once: an approval outranks a question,
    // and whichever wins also names the blocked call — deciding those
    // separately let the pending card and unresolved_calls disagree about
    // which call was blocked.
    let (pending, blocked_index) = if pending_approval.is_some() {
        (pending_approval, pending_index)
    } else {
        (
            question_index.map(|i| PendingInteraction::Question {
                call: turn_calls[i].clone(),
            }),
            question_index,
        )
    };

    // Remaining calls to process after the pending interaction (or after a
    // crash mid-dispatch), in original order.
    let unresolved_calls = (0..turn_calls.len())
        .filter(|i| !resolved.contains(i) && Some(*i) != blocked_index)
        .map(|i| turn_calls[i].clone())
        .collect();

    // Approvals the user chose to remember, so the gate survives a restart.
    // Each rule is rebuilt from the call captured with its own request — and
    // never from a superseded one: its card was withdrawn before the action
    // ran, so a decision it carries must not arm anything.
    let remembered_calls = requests
        .iter()
        .filter(|r| !r.superseded)
        .filter_map(|r| {
            let decided = decisions.get(&r.id)?;
            (decided.remember && decided.decision == ApprovalOutcome::Approved)
                .then(|| r.call.clone())
                .flatten()
        })
        .collect();

    ReplayState {
        messages,
        pending,
        unresolved_calls,
        has_user_tail,
        last_user_id: placed.last,
        unanswered_users,
        answered,
        remembered_calls,
        unattended_calls,
        bulk_resumed,
        web_actions,
        web_resumed,
    }
}

/// A user message not yet placed on the wire (see `held` in [`replay`]).
struct HeldUser {
    id: String,
    content: String,
}

/// Bookkeeping for user messages placed on the wire.
#[derive(Default)]
struct Placed {
    /// The newest placed message's entry id.
    last: Option<String>,
    /// Entry ids placed since the last assistant message — the messages
    /// no request has contained yet.
    since_step: Vec<String>,
}

impl Placed {
    fn push(&mut self, messages: &mut Vec<ChatMessage>, id: &str, content: &str) {
        messages.push(ChatMessage::user(content.to_string()));
        self.last = Some(id.to_string());
        self.since_step.push(id.to_string());
    }
}

/// Place every held message, in log order.
fn flush_held(held: &mut Vec<HeldUser>, messages: &mut Vec<ChatMessage>, placed: &mut Placed) {
    for h in held.drain(..) {
        placed.push(messages, &h.id, &h.content);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::permission::PermissionMode;
    use crate::protocol::{Role, Usage};
    use crate::storage::sessions::{SessionEntry, SessionStore, ToolResultStatus};
    use serde_json::json;

    fn user(id: &str, content: &str) -> SessionEntry {
        SessionEntry::User {
            id: id.into(),
            ts: 0,
            content: content.into(),
            queued: false,
            skill_hints: Default::default(),
        }
    }

    /// A message that mentioned skills' keywords reaches the model with
    /// the note naming them — placed at once or held behind a step — and
    /// the log keeps the message as typed. A line from before the field
    /// existed reads as naming none.
    #[test]
    fn a_message_naming_skills_carries_the_note_to_the_model_only() {
        let hinted = |id: &str, content: &str, queued: bool, names: &[&str]| SessionEntry::User {
            id: id.into(),
            ts: 0,
            content: content.into(),
            queued,
            skill_hints: SkillHints {
                named: vec![],
                mentioned: names.iter().map(|n| n.to_string()).collect(),
            },
        };
        let entries = vec![
            hinted("u1", "make a skill", false, &["create-skill"]),
            assistant_calls("a1", vec![call("c1", "read_file")]),
            hinted("u2", "and a report", true, &["report", "notes"]),
            tool_ok("c1", "read_file"),
            assistant_text("a2", "done"),
        ];
        let wire: Vec<String> = replay(&entries)
            .messages
            .iter()
            .filter(|m| m.role == Role::User)
            .map(|m| m.content.clone().unwrap_or_default())
            .collect();
        assert_eq!(
            wire,
            vec![
                format!("make a skill{}", skill_note(&mentioned(&["create-skill"]))),
                format!(
                    "and a report{}",
                    skill_note(&mentioned(&["report", "notes"]))
                ),
            ]
        );
        assert!(wire[0].ends_with(
            "[Note from the app: this message mentions the create-skill skill. Load it with \
             use_skill when you reach that part of the work, if you have not already.]"
        ));

        let old: SessionEntry =
            serde_json::from_str(r#"{"t":"user","id":"u","ts":1,"content":"hi","queued":false}"#)
                .unwrap();
        assert!(matches!(&old, SessionEntry::User { skill_hints, .. } if skill_hints.is_empty()));
        assert!(
            !serde_json::to_string(&user("u", "hi"))
                .unwrap()
                .contains("skill_hints")
        );
    }

    fn mentioned(names: &[&str]) -> SkillHints {
        SkillHints {
            named: vec![],
            mentioned: names.iter().map(|s| s.to_string()).collect(),
        }
    }

    #[test]
    fn the_skill_note_names_skills_asked_for_and_mentioned_in_plain_english() {
        let names = |n: &[&str]| n.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(skill_note(&SkillHints::default()), "");
        assert!(skill_note(&mentioned(&["a", "b"])).contains("the a and b skills. Load them with"));
        assert!(
            skill_note(&mentioned(&["a", "b", "c"]))
                .contains("the a, b, and c skills. Load them with")
        );
        assert_eq!(
            skill_note(&SkillHints {
                named: names(&["meeting-notes"]),
                mentioned: vec![],
            }),
            "\n\n[Note from the app: the user asked for the meeting-notes skill by name. Load it \
             with use_skill before you start.]"
        );
        assert_eq!(
            skill_note(&SkillHints {
                named: names(&["a"]),
                mentioned: names(&["b"]),
            }),
            "\n\n[Note from the app: the user asked for the a skill by name. Load it with use_skill \
             before you start. This message also mentions the b skill. Load it with use_skill when \
             you reach that part of the work, if you have not already.]"
        );
    }

    fn assistant_text(id: &str, content: &str) -> SessionEntry {
        SessionEntry::Assistant {
            id: id.into(),
            ts: 0,
            content: Some(content.into()),
            tool_calls: vec![],
            model: "m".into(),
            usage: None,
            stop: Some(StopReason::EndTurn),
            interrupted: false,
            thinking: None,
            thinking_ms: None,
            answers_through: None,
        }
    }

    fn assistant_calls(id: &str, calls: Vec<ToolCall>) -> SessionEntry {
        SessionEntry::Assistant {
            id: id.into(),
            ts: 0,
            content: None,
            tool_calls: calls,
            model: "m".into(),
            usage: Some(Usage::default()),
            stop: Some(StopReason::ToolCalls),
            interrupted: false,
            thinking: None,
            thinking_ms: None,
            answers_through: None,
        }
    }

    /// A step stamped with the newest user message its request held.
    fn through(mut entry: SessionEntry, mark: &str) -> SessionEntry {
        if let SessionEntry::Assistant {
            answers_through, ..
        } = &mut entry
        {
            *answers_through = Some(mark.into());
        }
        entry
    }

    fn queued(id: &str, content: &str) -> SessionEntry {
        SessionEntry::User {
            id: id.into(),
            ts: 0,
            content: content.into(),
            queued: true,
            skill_hints: Default::default(),
        }
    }

    fn call(id: &str, name: &str) -> ToolCall {
        ToolCall {
            id: id.into(),
            name: name.into(),
            arguments: json!({"path": "/g/a.txt"}),
        }
    }

    fn tool_ok(call_id: &str, name: &str) -> SessionEntry {
        SessionEntry::Tool {
            call_id: call_id.into(),
            ts: 0,
            name: name.into(),
            status: ToolResultStatus::Ok,
            result: json!({"ok": true}),
        }
    }

    fn request(id: &str, call_id: &str) -> SessionEntry {
        request_for(id, call_id, "write_file")
    }

    /// The log records which tool a request gated; scenarios with two calls
    /// sharing an id need to say which one the card was about.
    fn request_for(id: &str, call_id: &str, tool: &str) -> SessionEntry {
        SessionEntry::ApprovalRequest {
            id: id.into(),
            ts: 0,
            call_id: call_id.into(),
            tool: tool.into(),
            summary: format!("Run {tool}"),
            risk: RiskTier::Write,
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
        }
    }

    /// Every decision field except the message, which only one scenario
    /// carries and spells out in full.
    fn decision(request_id: &str, outcome: ApprovalOutcome, remember: bool) -> SessionEntry {
        SessionEntry::ApprovalDecision {
            request_id: request_id.into(),
            ts: 0,
            decision: outcome,
            message: None,
            remember,
        }
    }

    #[test]
    fn completed_history_produces_clean_wire_messages() {
        let entries = vec![
            user("u1", "hello"),
            assistant_calls("a1", vec![call("c1", "read_file")]),
            tool_ok("c1", "read_file"),
            assistant_text("a2", "done"),
        ];
        let state = replay(&entries);
        assert_eq!(state.messages.len(), 4);
        assert_eq!(state.messages[0].role, Role::User);
        assert_eq!(state.messages[1].tool_calls.len(), 1);
        assert_eq!(state.messages[2].role, Role::Tool);
        assert_eq!(state.messages[2].tool_call_id.as_deref(), Some("c1"));
        assert!(state.pending.is_none());
        assert!(state.unresolved_calls.is_empty());
        assert!(!state.has_user_tail);
    }

    #[test]
    fn undecided_approval_is_pending() {
        let entries = vec![
            user("u1", "write it"),
            assistant_calls("a1", vec![call("c1", "write_file")]),
            request("r1", "c1"),
        ];
        let state = replay(&entries);
        match state.pending {
            Some(PendingInteraction::Approval(a)) => {
                assert_eq!(a.request_id, "r1");
                assert_eq!(a.call.id, "c1");
                assert!(a.decided.is_none());
            }
            other => panic!("expected pending approval, got {other:?}"),
        }
    }

    #[test]
    fn decision_without_result_is_the_crash_window() {
        let entries = vec![
            user("u1", "write it"),
            assistant_calls("a1", vec![call("c1", "write_file")]),
            request("r1", "c1"),
            decision("r1", ApprovalOutcome::Approved, false),
        ];
        let state = replay(&entries);
        match state.pending {
            Some(PendingInteraction::Approval(a)) => {
                let d = a.decided.expect("decision should be visible");
                assert_eq!(d.decision, ApprovalOutcome::Approved);
            }
            other => panic!("expected decided-but-unexecuted approval, got {other:?}"),
        }
    }

    /// Models reuse tool-call ids across turns. When they do, an older
    /// call's result must not answer a newer approval request: the card
    /// disappeared while the engine still held an undecided request, so
    /// answering it failed and the task could never be resumed.
    #[test]
    fn a_reused_call_id_does_not_resolve_the_next_request() {
        let entries = vec![
            user("u1", "write it"),
            assistant_calls("a1", vec![call("c1", "write_file")]),
            request("r1", "c1"),
            decision("r1", ApprovalOutcome::Approved, false),
            tool_ok("c1", "write_file"),
            // Second turn, same call id as the first.
            user("u2", "again"),
            assistant_calls("a2", vec![call("c1", "write_file")]),
            request("r2", "c1"),
        ];
        let state = replay(&entries);
        match state.pending.expect("second request must still be pending") {
            PendingInteraction::Approval(a) => {
                assert_eq!(a.request_id, "r2");
                assert!(a.decided.is_none());
            }
            other => panic!("expected pending approval, got {other:?}"),
        }
    }

    /// A crash before a re-announced call's result must leave that call
    /// re-dispatchable. Resolving through the whole log instead treated the
    /// earlier call's result as this one's: nothing re-ran, the wire history
    /// kept an unanswered tool_call forever, and every later message was
    /// deferred out of the request — a session that accepts input and never
    /// replies.
    #[test]
    fn a_reused_call_id_is_still_unresolved_after_a_crash() {
        let entries = vec![
            user("u1", "read a"),
            assistant_calls("a1", vec![call("c1", "read_file")]),
            tool_ok("c1", "read_file"),
            user("u2", "read b"),
            // Same id, no result: quit/crash before it landed.
            assistant_calls("a2", vec![call("c1", "read_file")]),
        ];
        let state = replay(&entries);
        assert_eq!(
            state
                .unresolved_calls
                .iter()
                .map(|c| c.id.as_str())
                .collect::<Vec<_>>(),
            vec!["c1"],
            "the re-announced call must be re-dispatched"
        );

        // And a message typed after the crash must not be stranded: once the
        // orphan is re-run the user's turn has to reach the model.
        let mut with_message = entries.clone();
        with_message.push(tool_ok("c1", "read_file"));
        with_message.push(user("u3", "anything"));
        let state = replay(&with_message);
        assert_eq!(
            state.messages.last().map(|m| m.role),
            Some(Role::User),
            "the new message must be in the wire history, not deferred"
        );
    }

    /// The gate is rebuilt from the log at startup. Looking the call up by
    /// id afterwards let a later same-id call supply the arguments, so an
    /// "always allow" rule could end up scoped to a folder the user never
    /// approved.
    #[test]
    fn remembered_rule_uses_the_call_the_user_approved() {
        let approved = ToolCall {
            id: "c1".into(),
            name: "write_file".into(),
            arguments: json!({"path": "/Docs/notes.md"}),
        };
        let later_same_id = ToolCall {
            id: "c1".into(),
            name: "write_file".into(),
            arguments: json!({"path": "/Desktop/x.md"}),
        };
        let entries = vec![
            user("u1", "write it"),
            assistant_calls("a1", vec![approved.clone()]),
            request("r1", "c1"),
            decision("r1", ApprovalOutcome::Approved, true),
            tool_ok("c1", "write_file"),
            user("u2", "and again"),
            assistant_calls("a2", vec![later_same_id]),
            tool_ok("c1", "write_file"),
        ];
        let state = replay(&entries);
        assert_eq!(state.remembered_calls.len(), 1);
        assert_eq!(
            state.remembered_calls[0].arguments["path"], "/Docs/notes.md",
            "the rule must come from the approved call, not a later namesake"
        );
    }

    /// Only *some* calls are gated, so pairing a request with the first
    /// unclaimed same-id call picks the wrong one whenever an earlier call
    /// with that id ran unattended: the card then describes the gated action
    /// while approving it executes the ungated one.
    #[test]
    fn a_request_pairs_with_the_call_that_was_actually_gated() {
        let read = ToolCall {
            id: "c1".into(),
            name: "read_file".into(),
            arguments: json!({"path": "/Docs/a.md"}),
        };
        let write = ToolCall {
            id: "c1".into(),
            name: "write_file".into(),
            arguments: json!({"path": "/Desktop/x.md"}),
        };
        let entries = vec![
            user("u1", "read then write"),
            assistant_calls("a1", vec![read, write]),
            // Only the write is gated; the read needed no request at all.
            request("r1", "c1"),
        ];
        match replay(&entries).pending {
            Some(PendingInteraction::Approval(a)) => {
                assert_eq!(
                    a.call.name, "write_file",
                    "approving the card must execute the gated write, not the read"
                );
                assert_eq!(a.call.arguments["path"], "/Desktop/x.md");
            }
            other => panic!("expected the write to be pending, got {other:?}"),
        }
    }

    /// One result must answer one call. Keyed by id, the first result marked
    /// both same-id calls resolved, so the second was never re-dispatched and
    /// its tool_call_id stayed unanswered — every later request rejected.
    #[test]
    fn one_result_resolves_only_one_of_two_same_id_calls() {
        let entries = vec![
            user("u1", "read then write"),
            assistant_calls(
                "a1",
                vec![call("c1", "read_file"), call("c1", "write_file")],
            ),
            tool_ok("c1", "read_file"),
        ];
        let state = replay(&entries);
        assert_eq!(
            state
                .unresolved_calls
                .iter()
                .map(|c| c.name.as_str())
                .collect::<Vec<_>>(),
            vec!["write_file"],
            "the unanswered second call must still be re-dispatchable"
        );
    }

    /// A message typed while a card is up is held back until the turn's tool
    /// results have all landed. Keyed by id, the first result emptied the
    /// outstanding set and flushed it into the middle of the sequence, which
    /// is invalid on the wire.
    #[test]
    fn a_queued_message_waits_for_every_call_in_the_turn() {
        let entries = vec![
            user("u1", "read then write"),
            assistant_calls(
                "a1",
                vec![call("c1", "read_file"), call("c1", "write_file")],
            ),
            request("r1", "c1"),
            user("u2", "typed while the card was up"),
            tool_ok("c1", "read_file"),
        ];
        let roles: Vec<Role> = replay(&entries).messages.iter().map(|m| m.role).collect();
        assert_eq!(
            roles,
            vec![Role::User, Role::Assistant, Role::Tool],
            "the queued message must not land before the turn's calls are answered"
        );
    }

    /// Two calls sharing an id *within one turn* must map to distinct
    /// requests. Taking any match by id meant the card described one action
    /// and approving it executed the other — the model then being told the
    /// action it never ran had succeeded.
    #[test]
    fn duplicate_ids_in_one_turn_pair_with_their_own_requests() {
        let read = ToolCall {
            id: "c1".into(),
            name: "read_file".into(),
            arguments: json!({"path": "/Docs/a.md"}),
        };
        let write = ToolCall {
            id: "c1".into(),
            name: "write_file".into(),
            arguments: json!({"path": "/Desktop/x.md"}),
        };
        // "Ask every time": both calls are gated, so each gets its own
        // request. The read is approved and runs; the write then parks.
        let entries = vec![
            user("u1", "do both"),
            assistant_calls("a1", vec![read, write]),
            request_for("r1", "c1", "read_file"),
            tool_ok("c1", "read_file"),
            request_for("r2", "c1", "write_file"),
        ];
        match replay(&entries).pending {
            Some(PendingInteraction::Approval(a)) => {
                assert_eq!(a.request_id, "r2");
                assert_eq!(
                    a.call.name, "write_file",
                    "the parked call must be the write the second request was about"
                );
                assert_eq!(a.call.arguments["path"], "/Desktop/x.md");
            }
            other => panic!("expected the write to be pending, got {other:?}"),
        }
    }

    /// A request naming a tool the turn never announced under that id is an
    /// inconsistent log — the engine always records the gated call's own
    /// name. Falling back to id alone bound the request to a *differently
    /// named* call: the card said "Write report.md" and approving it
    /// dispatched something else. Strand it instead; the call stays
    /// unresolved and the runtime re-gates it with a fresh, correct card.
    #[test]
    fn an_inconsistent_request_strands_rather_than_mispairs() {
        let entries = vec![
            user("u1", "write it"),
            assistant_calls("a1", vec![call("c1", "write_file")]),
            request_for("r1", "c1", "read_file"),
        ];
        let state = replay(&entries);
        assert!(
            state.pending.is_none(),
            "a mismatched request must not become a card, got {:?}",
            state.pending
        );
        assert_eq!(
            state
                .unresolved_calls
                .iter()
                .map(|c| c.name.as_str())
                .collect::<Vec<_>>(),
            vec!["write_file"],
            "the announced call must stay re-dispatchable"
        );
    }

    /// Fifth round: the runtime re-presents a card when its protection
    /// degrades at approve time (a swept baseline, a failed re-take). The
    /// later request for the same still-open call supersedes the earlier
    /// one, and its warning copy is what a restart must restore — not the
    /// stale, clean-looking original card.
    #[test]
    fn a_represented_request_supersedes_the_original_card() {
        let entries = vec![
            user("u1", "write it"),
            assistant_calls("a1", vec![call("c1", "write_file")]),
            request("r1", "c1"),
            SessionEntry::ApprovalRequest {
                id: "r2".into(),
                ts: 0,
                call_id: "c1".into(),
                tool: "write_file".into(),
                summary: "Run write_file".into(),
                risk: RiskTier::Write,
                paused_after: None,
                backup_id: None,
                backup_fresh: false,
                backup_error: Some("its earlier backup was cleared or expired".into()),
                backup_rearm: true,
                escalation: None,
                target_digest: None,
                trash_detail: None,
                can_remember: false,
                preview: None,
                paths: Vec::new(),
            },
        ];
        match replay(&entries).pending {
            Some(PendingInteraction::Approval(a)) => {
                assert_eq!(a.request_id, "r2", "the re-presented card wins");
                assert!(a.backup_error.is_some(), "its warning survives the restart");
                assert!(a.backup_rearm);
                assert!(a.decided.is_none());
            }
            other => panic!("expected the re-presented card, got {other:?}"),
        }
    }

    /// Sixth round: a superseded request's persisted decision must not act
    /// on the session. Crash-window shape — approve-with-remember lands on
    /// disk, the app dies before the result, and the re-asked card is
    /// re-presented (swept baseline): the old decision must not rebuild
    /// the "always allow" rule while the honest card sits undecided. A
    /// decision on the LATEST request still arms normally.
    #[test]
    fn a_superseded_decision_arms_nothing() {
        let represent = |id: &str| SessionEntry::ApprovalRequest {
            id: id.into(),
            ts: 0,
            call_id: "c1".into(),
            tool: "write_file".into(),
            summary: "Run write_file".into(),
            risk: RiskTier::Write,
            paused_after: None,
            backup_id: None,
            backup_fresh: false,
            backup_error: Some("its earlier backup was cleared or expired".into()),
            backup_rearm: true,
            escalation: None,
            target_digest: None,
            trash_detail: None,
            can_remember: false,
            preview: None,
            paths: Vec::new(),
        };
        let entries = vec![
            user("u1", "write it"),
            assistant_calls("a1", vec![call("c1", "write_file")]),
            request("r1", "c1"),
            decision("r1", ApprovalOutcome::Approved, true),
            represent("r2"),
        ];
        let state = replay(&entries);
        assert!(
            state.remembered_calls.is_empty(),
            "a withdrawn card's decision must not arm a rule"
        );
        match state.pending {
            Some(PendingInteraction::Approval(a)) => {
                assert_eq!(a.request_id, "r2");
                assert!(a.decided.is_none(), "the honest card is undecided");
            }
            other => panic!("expected the re-presented card, got {other:?}"),
        }

        // The final card's own approved decision carries the intent.
        let mut settled = entries;
        settled.push(decision("r2", ApprovalOutcome::Approved, true));
        settled.push(tool_ok("c1", "write_file"));
        assert_eq!(
            replay(&settled).remembered_calls.len(),
            1,
            "the rule arms from the card that actually ran"
        );
    }

    /// Pre-release log policy (2026-08-11): an absent backup_rearm reads
    /// as plain false — the conservative side (approving runs bare, and
    /// protection re-arms behind the NEXT card). No meaning is inferred
    /// for entries from unreleased dev builds; from v1.0 on, format
    /// changes key on SessionMeta::format_version with captured fixtures.
    #[test]
    fn an_absent_rearm_flag_reads_as_the_conservative_false() {
        let old: SessionEntry = serde_json::from_str(
            r#"{"t":"approval_request","id":"r1","call_id":"c1","tool":"write_file","summary":"s","risk":"write","backup_error":"could not back up"}"#,
        )
        .unwrap();
        let entries = vec![
            user("u1", "write it"),
            assistant_calls("a1", vec![call("c1", "write_file")]),
            old,
        ];
        match replay(&entries).pending {
            Some(PendingInteraction::Approval(a)) => {
                assert!(!a.backup_rearm, "absent is false, never a guess")
            }
            other => panic!("expected a pending approval, got {other:?}"),
        }
    }

    /// Same class, question side: a parked ask_user whose id repeats an
    /// answered one must still restore its card.
    #[test]
    fn a_reused_ask_user_id_still_parks_for_an_answer() {
        let entries = vec![
            user("u1", "help"),
            assistant_calls("a1", vec![call("c1", ASK_USER_TOOL)]),
            tool_ok("c1", ASK_USER_TOOL),
            user("u2", "more help"),
            assistant_calls("a2", vec![call("c1", ASK_USER_TOOL)]),
        ];
        match replay(&entries).pending {
            Some(PendingInteraction::Question { call }) => assert_eq!(call.id, "c1"),
            other => panic!("expected a pending question, got {other:?}"),
        }
    }

    #[test]
    fn resolved_approval_is_not_pending() {
        let entries = vec![
            user("u1", "write it"),
            assistant_calls("a1", vec![call("c1", "write_file")]),
            request("r1", "c1"),
            decision("r1", ApprovalOutcome::Approved, false),
            tool_ok("c1", "write_file"),
        ];
        let state = replay(&entries);
        assert!(state.pending.is_none());
        assert!(state.unresolved_calls.is_empty());
    }

    #[test]
    fn unanswered_ask_user_is_a_pending_question() {
        let entries = vec![
            user("u1", "make a deck"),
            assistant_calls(
                "a1",
                vec![ToolCall {
                    id: "q1".into(),
                    name: ASK_USER_TOOL.into(),
                    arguments: json!({"questions": []}),
                }],
            ),
        ];
        let state = replay(&entries);
        assert!(matches!(
            state.pending,
            Some(PendingInteraction::Question { ref call }) if call.id == "q1"
        ));
    }

    #[test]
    fn multi_call_turn_tracks_remaining_calls() {
        let entries = vec![
            user("u1", "do three things"),
            assistant_calls(
                "a1",
                vec![
                    call("c1", "read_file"),
                    call("c2", "write_file"),
                    call("c3", "write_file"),
                ],
            ),
            tool_ok("c1", "read_file"),
            request("r2", "c2"),
        ];
        let state = replay(&entries);
        assert!(matches!(
            &state.pending,
            Some(PendingInteraction::Approval(a)) if a.call.id == "c2"
        ));
        assert_eq!(state.unresolved_calls.len(), 1);
        assert_eq!(state.unresolved_calls[0].id, "c3");
    }

    #[test]
    fn user_tail_signals_waiting_input() {
        let entries = vec![
            user("u1", "hello"),
            assistant_text("a1", "hi"),
            user("u2", "and now this"),
        ];
        let state = replay(&entries);
        assert!(state.has_user_tail);
        assert!(state.pending.is_none());
    }

    /// M1 requirement: replaying any prefix of a log yields a consistent
    /// state — never a panic, and never a tool message whose call_id wasn't
    /// introduced by an earlier assistant message.
    #[test]
    fn every_prefix_replays_consistently() {
        let entries = vec![
            user("u1", "organize"),
            assistant_calls("a1", vec![call("c1", "list_dir")]),
            request("r1", "c1"),
            decision("r1", ApprovalOutcome::Approved, false),
            tool_ok("c1", "list_dir"),
            assistant_calls(
                "a2",
                vec![call("c2", "write_file"), call("c3", "write_file")],
            ),
            request("r2", "c2"),
            SessionEntry::ApprovalDecision {
                request_id: "r2".into(),
                ts: 0,
                decision: ApprovalOutcome::Denied,
                message: Some("not that one".into()),
                remember: false,
            },
            SessionEntry::Tool {
                call_id: "c2".into(),
                ts: 0,
                name: "write_file".into(),
                status: ToolResultStatus::Denied,
                result: json!({"error": {"type": "denied_by_user", "message": "not that one"}}),
            },
            tool_ok("c3", "write_file"),
            assistant_text("a3", "done"),
            user("u3", "thanks; one more"),
        ];

        for n in 0..=entries.len() {
            let state = replay(&entries[..n]);
            let mut seen_calls: HashSet<String> = HashSet::new();
            for m in &state.messages {
                for c in &m.tool_calls {
                    seen_calls.insert(c.id.clone());
                }
                if m.role == Role::Tool {
                    let id = m.tool_call_id.as_ref().expect("tool msg has call id");
                    assert!(
                        seen_calls.contains(id),
                        "prefix {n}: dangling tool result {id}"
                    );
                }
            }
            // Pending call, if any, must come from a seen assistant call.
            if let Some(PendingInteraction::Approval(a)) = &state.pending {
                assert!(
                    seen_calls.contains(&a.call.id),
                    "prefix {n}: pending unknown call"
                );
            }
        }
    }

    /// The step's reasoning is the log's to keep; the wire never sees it.
    #[test]
    fn a_step_s_reasoning_stays_out_of_the_messages() {
        let mut step = assistant_text("a1", "Here.");
        if let SessionEntry::Assistant {
            thinking,
            thinking_ms,
            ..
        } = &mut step
        {
            *thinking = Some("Let me weigh the options.".into());
            *thinking_ms = Some(1200);
        }
        let state = replay(&[user("u1", "go"), step]);
        let wire = serde_json::to_string(&state.messages).unwrap();
        assert!(!wire.contains("weigh the options"), "{wire}");
        assert_eq!(
            state.messages.last().unwrap().content.as_deref(),
            Some("Here.")
        );
    }

    /// Review of the PDF unit: a finished reply with no text and no calls
    /// (a model that only thought) went back to the model as an empty
    /// assistant message on every later request, which some providers
    /// refuse outright, so the task could not go on. It goes as a marker,
    /// so turns still alternate and the reply is not owed again.
    #[test]
    fn a_finished_reply_with_nothing_in_it_goes_as_a_marker() {
        let finished = |id: &str, content: Option<&str>, through: &str| SessionEntry::Assistant {
            id: id.into(),
            ts: 0,
            content: content.map(Into::into),
            tool_calls: vec![],
            model: "m".into(),
            usage: None,
            stop: None,
            interrupted: false,
            thinking: Some("Let me think.".into()),
            thinking_ms: Some(10),
            answers_through: Some(through.into()),
        };
        let empty = finished("a1", None, "u1");
        let blank = finished("a2", Some("  \n"), "u2");
        let state = replay(&[
            user("u1", "hello"),
            empty,
            user("u2", "are you there?"),
            blank,
            user("u3", "one more"),
            assistant_text("a3", "Yes."),
        ]);
        let roles: Vec<(Role, &str)> = state
            .messages
            .iter()
            .filter(|m| m.role != Role::System)
            .map(|m| (m.role, m.content.as_deref().unwrap_or("")))
            .collect();
        assert_eq!(
            roles,
            [
                (Role::User, "hello"),
                (Role::Assistant, EMPTY_NOTE),
                (Role::User, "are you there?"),
                (Role::Assistant, EMPTY_NOTE),
                (Role::User, "one more"),
                (Role::Assistant, "Yes."),
            ]
        );
    }

    /// High review of the second fix round: a reply the provider stopped
    /// at its length limit while the model was still thinking went back as
    /// empty. It was cut off, and goes with the cut-off note.
    #[test]
    fn a_reply_stopped_at_the_length_limit_says_so_and_is_not_empty() {
        let state = replay(&[
            user("u1", "write the report"),
            SessionEntry::Assistant {
                id: "a1".into(),
                ts: 0,
                content: None,
                tool_calls: vec![],
                model: "m".into(),
                usage: None,
                stop: Some(StopReason::Length),
                interrupted: false,
                thinking: Some("Planning the sections...".into()),
                thinking_ms: Some(10),
                answers_through: Some("u1".into()),
            },
        ]);
        let last = state.messages.last().unwrap();
        assert_eq!(last.role, Role::Assistant);
        assert_eq!(last.content.as_deref(), Some(LENGTH_LIMIT_NOTE));
    }

    /// A reply the log marks interrupted goes to the model with the note;
    /// a finished one goes as it was. The log itself is untouched — the
    /// note is a wire-only reading of the entry's own flag.
    #[test]
    fn a_cut_off_reply_carries_the_note_on_the_wire_and_a_finished_one_does_not() {
        let cut = |id: &str, content: Option<&str>| SessionEntry::Assistant {
            id: id.into(),
            ts: 0,
            content: content.map(Into::into),
            tool_calls: vec![],
            model: "m".into(),
            usage: None,
            stop: None,
            interrupted: true,
            thinking: None,
            thinking_ms: None,
            answers_through: Some("u1".into()),
        };
        let state = replay(&[
            user("u1", "write it"),
            cut("a1", Some("Retrieval Augmented Generation is  ")),
            user("u2", "instead, three bullets"),
            assistant_text("a2", "- one\n- two\n- three"),
            user("u3", "and again"),
            cut("a3", None),
        ]);
        let contents: Vec<&str> = state
            .messages
            .iter()
            .filter(|m| m.role == Role::Assistant)
            .map(|m| m.content.as_deref().unwrap_or(""))
            .collect();
        assert_eq!(
            contents,
            vec![
                "Retrieval Augmented Generation is\n\n[This reply was cut off here.]",
                "- one\n- two\n- three",
                "[This reply was cut off here.]",
            ]
        );
    }

    fn run_ended() -> SessionEntry {
        SessionEntry::Event {
            kind: RUN_ENDED.into(),
            ts: 0,
            data: serde_json::json!({}),
        }
    }

    /// The blast-radius state resets where the engine recorded that a run
    /// ended. A run the app crashed out of recorded nothing, so its spent
    /// count carries into the resume — the pause card it owes still comes
    /// up — while "keep approving" ends at the user's fresh message.
    #[test]
    fn the_run_ended_event_is_the_boundary_and_a_crash_keeps_the_count_but_not_the_resume() {
        let pause = |id: &str, call_id: &str| {
            let mut r = request(id, call_id);
            if let SessionEntry::ApprovalRequest { paused_after, .. } = &mut r {
                *paused_after = Some(20);
            }
            r
        };
        let run = vec![
            user("u1", "tidy the folder"),
            through(
                assistant_calls(
                    "a1",
                    vec![call("c1", "write_file"), call("c2", "write_file")],
                ),
                "u1",
            ),
            tool_ok("c1", "write_file"),
            pause("r2", "c2"),
            decision("r2", ApprovalOutcome::Approved, false),
            tool_ok("c2", "write_file"),
        ];
        let mid_run = replay(&run);
        assert!(mid_run.bulk_resumed);
        assert_eq!(mid_run.unattended_calls.len(), 1);

        // Crashed out, then the user's next message: count kept, resume gone.
        let mut crashed = run.clone();
        crashed.push(user("u2", "now clean out the drafts"));
        let state = replay(&crashed);
        assert_eq!(
            state.unattended_calls.len(),
            1,
            "the owed pause card still counts"
        );
        assert!(
            !state.bulk_resumed,
            "the next request gets its pause card back"
        );

        // Ended properly: the event resets both, before anything follows —
        // a message the host drove on for after a Stop included, though
        // that one is logged queued.
        let mut ended = run.clone();
        ended.push(run_ended());
        ended.push(queued("u2", "sent right after the stop"));
        let state = replay(&ended);
        assert!(state.unattended_calls.is_empty());
        assert!(!state.bulk_resumed);
    }

    /// The review's reproduction: a branch copies a 25-search run's reply and
    /// not the end recorded after it, and a run the app never finished
    /// recorded none. The web count is this run's, from its fresh message; a
    /// message queued during the run does not reset it.
    #[test]
    fn the_web_count_starts_at_the_run_s_fresh_message() {
        let searched = vec![
            user("u1", "research this"),
            through(
                assistant_calls(
                    "a1",
                    vec![
                        call("c1", "web_search"),
                        call("c2", "web_fetch"),
                        call("c3", "read_file"),
                    ],
                ),
                "u1",
            ),
            tool_ok("c1", "web_search"),
            tool_ok("c2", "web_fetch"),
            tool_ok("c3", "read_file"),
        ];
        assert_eq!(replay(&searched).web_actions, 2);

        let mut queued_meanwhile = searched.clone();
        queued_meanwhile.push(queued("u2", "and this too"));
        assert_eq!(replay(&queued_meanwhile).web_actions, 2);

        let mut next = searched.clone();
        next.push(user("u2", "now something else"));
        assert_eq!(replay(&next).web_actions, 0);

        let mut ended = searched.clone();
        ended.push(run_ended());
        assert_eq!(replay(&ended).web_actions, 0);

        // The new run's own web actions count from nothing.
        next.push(through(
            assistant_calls("a2", vec![call("c4", "web_search")]),
            "u2",
        ));
        next.push(tool_ok("c4", "web_search"));
        assert_eq!(replay(&next).web_actions, 1);
    }

    /// Approving the web check-in holds for the run, across a rebuilt
    /// engine, and says nothing about the pause for file changes.
    #[test]
    fn an_approved_web_check_in_lasts_the_run_and_lifts_only_itself() {
        let pause = |id: &str, call_id: &str, tool: &str| {
            let mut entry = request_for(id, call_id, tool);
            if let SessionEntry::ApprovalRequest { paused_after, .. } = &mut entry {
                *paused_after = Some(20);
            }
            entry
        };
        let run = vec![
            user("u1", "research this"),
            through(
                assistant_calls(
                    "a1",
                    vec![call("c1", "web_search"), call("c2", "web_search")],
                ),
                "u1",
            ),
            tool_ok("c1", "web_search"),
            pause("r2", "c2", "web_search"),
            decision("r2", ApprovalOutcome::Approved, false),
            tool_ok("c2", "web_search"),
        ];
        let mid_run = replay(&run);
        assert!(mid_run.web_resumed);
        assert!(!mid_run.bulk_resumed);
        assert_eq!(mid_run.unattended_calls.len(), 1);

        let mut ended = run.clone();
        ended.push(run_ended());
        assert!(!replay(&ended).web_resumed);

        let mut next = run.clone();
        next.push(user("u2", "something else"));
        assert!(!replay(&next).web_resumed);

        // The pause for file changes lifts only itself in turn.
        let writes = vec![
            user("u1", "tidy"),
            through(assistant_calls("a1", vec![call("c1", "write_file")]), "u1"),
            pause("r1", "c1", "write_file"),
            decision("r1", ApprovalOutcome::Approved, false),
        ];
        let state = replay(&writes);
        assert!(state.bulk_resumed);
        assert!(!state.web_resumed);
    }

    /// The engine's own account of which step answered each message —
    /// what the transcript draws from.
    #[test]
    fn answered_names_the_step_that_took_each_message() {
        let state = replay(&[
            user("u1", "write it"),
            queued("u2", "also a title"),
            through(assistant_text("a1", "Written."), "u1"),
            queued("u3", "and a footer"),
            through(assistant_text("a2", "Title and footer added."), "u3"),
            user("u4", "thanks"),
        ]);
        let mut pairs: Vec<(String, String)> = state.answered.into_iter().collect();
        pairs.sort();
        assert_eq!(
            pairs,
            vec![
                ("u1".to_string(), "a1".to_string()),
                ("u2".to_string(), "a2".to_string()),
                ("u3".to_string(), "a2".to_string()),
            ]
        );
        assert_eq!(state.unanswered_users, vec!["u4".to_string()]);
    }

    /// A message queued while the reply streamed is logged BEFORE that
    /// reply, which never saw it. Placed by log order it read as answered:
    /// the run ended and the model was never asked. The step's marker says
    /// what its request held, and the message follows the step.
    #[test]
    fn a_message_queued_while_the_reply_streamed_follows_the_step_that_never_saw_it() {
        let entries = vec![
            user("u1", "write it"),
            queued("u2", "also add a title"),
            through(assistant_text("a1", "Written."), "u1"),
        ];
        let state = replay(&entries);
        let roles: Vec<Role> = state.messages.iter().map(|m| m.role).collect();
        assert_eq!(roles, vec![Role::User, Role::Assistant, Role::User]);
        assert_eq!(
            state.messages.last().unwrap().content.as_deref(),
            Some("also add a title"),
            "the unseen message is what the next turn answers"
        );
        assert_eq!(state.unanswered_users, vec!["u2".to_string()]);
        assert_eq!(state.last_user_id.as_deref(), Some("u2"));
        assert!(state.has_user_tail);
    }

    /// The same message when the step's request DID contain it (typed while
    /// a card was up; the resumed turn read it): before the step, answered.
    #[test]
    fn a_queued_message_the_step_saw_stays_before_it() {
        let entries = vec![
            user("u1", "write it"),
            queued("u2", "also add a title"),
            through(assistant_text("a1", "Written, with a title."), "u2"),
        ];
        let state = replay(&entries);
        let roles: Vec<Role> = state.messages.iter().map(|m| m.role).collect();
        assert_eq!(roles, vec![Role::User, Role::User, Role::Assistant]);
        assert!(state.unanswered_users.is_empty());
        assert!(!state.has_user_tail, "nothing is waiting for the model");
    }

    /// Logs from before the marker existed: a step is taken to have seen
    /// everything logged before it — exactly what those logs meant.
    #[test]
    fn a_step_without_a_marker_is_read_as_having_seen_everything_before_it() {
        let entries = vec![
            user("u1", "write it"),
            queued("u2", "also add a title"),
            assistant_text("a1", "Written."),
        ];
        let state = replay(&entries);
        let roles: Vec<Role> = state.messages.iter().map(|m| m.role).collect();
        assert_eq!(roles, vec![Role::User, Role::User, Role::Assistant]);
        assert!(state.unanswered_users.is_empty());
    }

    /// An unseen message behind a step WITH calls waits for their results
    /// too: the wire protocol still wants every announced call answered
    /// before the next user turn.
    #[test]
    fn an_unseen_queued_message_waits_for_the_step_s_results() {
        let mut entries = vec![
            user("u1", "write it"),
            queued("u2", "also add a title"),
            through(assistant_calls("a1", vec![call("c1", "write_file")]), "u1"),
        ];
        let parked = replay(&entries);
        let roles: Vec<Role> = parked.messages.iter().map(|m| m.role).collect();
        assert_eq!(
            roles,
            vec![Role::User, Role::Assistant],
            "held behind the open call"
        );
        assert_eq!(
            parked.unanswered_users,
            vec!["u2".to_string()],
            "held is still waiting"
        );
        assert!(parked.has_user_tail);

        entries.push(tool_ok("c1", "write_file"));
        let state = replay(&entries);
        let roles: Vec<Role> = state.messages.iter().map(|m| m.role).collect();
        assert_eq!(
            roles,
            vec![Role::User, Role::Assistant, Role::Tool, Role::User],
            "after the result, and before the next step"
        );
    }

    /// A marker naming a message placed long before the held ones (the
    /// request held nothing new — it was the tool results that prompted
    /// it): every held message is unseen.
    #[test]
    fn a_marker_naming_an_earlier_message_leaves_every_held_message_unseen() {
        let entries = vec![
            user("u1", "write it"),
            through(assistant_calls("a1", vec![call("c1", "write_file")]), "u1"),
            tool_ok("c1", "write_file"),
            queued("u2", "and a title"),
            queued("u3", "and a footer"),
            through(assistant_text("a2", "Written."), "u1"),
        ];
        let state = replay(&entries);
        let roles: Vec<Role> = state.messages.iter().map(|m| m.role).collect();
        assert_eq!(
            roles,
            vec![
                Role::User,
                Role::Assistant,
                Role::Tool,
                Role::Assistant,
                Role::User,
                Role::User
            ]
        );
        assert_eq!(
            state.unanswered_users,
            vec!["u2".to_string(), "u3".to_string()],
            "both wait, in log order"
        );
    }

    /// A message sent after a Stop is not queued; what was queued behind
    /// the stopped reply goes first, in log order.
    #[test]
    fn a_fresh_message_after_a_stop_follows_what_was_queued_behind_it() {
        let stopped = SessionEntry::Assistant {
            id: "a1".into(),
            ts: 0,
            content: Some("Writ".into()),
            tool_calls: vec![],
            model: "m".into(),
            usage: None,
            stop: None,
            interrupted: true,
            thinking: None,
            thinking_ms: None,
            answers_through: Some("u1".into()),
        };
        let entries = vec![
            user("u1", "write it"),
            queued("u2", "also a title"),
            stopped,
            user("u3", "never mind the title"),
        ];
        let state = replay(&entries);
        let texts: Vec<&str> = state
            .messages
            .iter()
            .map(|m| m.content.as_deref().unwrap_or(""))
            .collect();
        assert_eq!(
            texts,
            vec![
                "write it",
                "Writ\n\n[This reply was cut off here.]",
                "also a title",
                "never mind the title"
            ]
        );
        assert_eq!(
            state.unanswered_users,
            vec!["u2".to_string(), "u3".to_string()]
        );
    }

    /// A message typed while an approval card was up must not land between
    /// the assistant tool_calls message and its tool result — strict servers
    /// reject that ordering, and it would be baked into the log forever.
    #[test]
    fn queued_user_message_is_held_until_tool_results_land() {
        let entries = vec![
            user("u1", "write it"),
            assistant_calls("a1", vec![call("c1", "write_file")]),
            request("r1", "c1"),
            // User keeps typing while parked.
            SessionEntry::User {
                id: "u2".into(),
                ts: 3,
                content: "also add a title".into(),
                queued: true,
                skill_hints: Default::default(),
            },
        ];

        // While the call is unanswered the queued text is held back.
        let parked = replay(&entries);
        let roles: Vec<Role> = parked.messages.iter().map(|m| m.role).collect();
        assert_eq!(roles, vec![Role::User, Role::Assistant]);

        // Once the result lands it takes its place after the tool message.
        let mut resolved = entries.clone();
        resolved.push(decision("r1", ApprovalOutcome::Approved, false));
        resolved.push(tool_ok("c1", "write_file"));
        let state = replay(&resolved);
        let roles: Vec<Role> = state.messages.iter().map(|m| m.role).collect();
        assert_eq!(
            roles,
            vec![Role::User, Role::Assistant, Role::Tool, Role::User],
            "tool result must directly follow the assistant tool_calls message"
        );
        assert_eq!(
            state.messages.last().unwrap().content.as_deref(),
            Some("also add a title")
        );
    }

    /// The wire history must never place a non-tool message between an
    /// assistant tool_calls message and its results, for any log prefix.
    #[test]
    fn no_prefix_produces_interrupted_tool_results() {
        let entries = [
            user("u1", "go"),
            assistant_calls(
                "a1",
                vec![call("c1", "write_file"), call("c2", "read_file")],
            ),
            request("r1", "c1"),
            SessionEntry::User {
                id: "u2".into(),
                ts: 3,
                content: "queued while parked".into(),
                queued: true,
                skill_hints: Default::default(),
            },
            decision("r1", ApprovalOutcome::Approved, false),
            tool_ok("c1", "write_file"),
            tool_ok("c2", "read_file"),
            assistant_text("a2", "done"),
        ];

        for n in 0..=entries.len() {
            let state = replay(&entries[..n]);
            let mut awaiting = 0usize;
            for m in &state.messages {
                match m.role {
                    Role::Assistant => awaiting = m.tool_calls.len(),
                    Role::Tool => {
                        assert!(awaiting > 0, "prefix {n}: unexpected tool message");
                        awaiting -= 1;
                    }
                    _ => assert_eq!(awaiting, 0, "prefix {n}: message interrupts tool results"),
                }
            }
        }
    }

    #[test]
    fn remembered_approvals_are_surfaced_for_gate_rebuild() {
        let entries = vec![
            user("u1", "write two files"),
            assistant_calls("a1", vec![call("c1", "write_file")]),
            request("r1", "c1"),
            decision("r1", ApprovalOutcome::Approved, true),
            tool_ok("c1", "write_file"),
            assistant_calls("a2", vec![call("c2", "write_file")]),
            request("r2", "c2"),
            decision("r2", ApprovalOutcome::Approved, false),
            tool_ok("c2", "write_file"),
        ];
        let state = replay(&entries);
        assert_eq!(state.remembered_calls.len(), 1);
        assert_eq!(state.remembered_calls[0].id, "c1");

        // A denial marked remember must not create a grant.
        let denied = vec![
            user("u1", "x"),
            assistant_calls("a1", vec![call("c1", "write_file")]),
            request("r1", "c1"),
            decision("r1", ApprovalOutcome::Denied, true),
        ];
        assert!(replay(&denied).remembered_calls.is_empty());
    }

    /// Round-trip through the real store: what we persist is what we replay.
    #[test]
    fn replay_through_store_round_trip() {
        let tmp = tempfile::TempDir::new().unwrap();
        let store = SessionStore::new(crate::storage::paths::DataRoot::at(tmp.path().into()));
        let meta = store
            .create(
                "t",
                "p",
                PermissionMode::AskToMakeChanges,
                Some("m"),
                None,
                Vec::new(),
            )
            .unwrap();
        let entries = vec![
            user("u1", "write it"),
            assistant_calls("a1", vec![call("c1", "write_file")]),
            request("r1", "c1"),
        ];
        for e in &entries {
            store.append(&meta.id, e).unwrap();
        }
        let state = replay(&store.entries(&meta.id).unwrap());
        assert!(matches!(
            state.pending,
            Some(PendingInteraction::Approval(_))
        ));
        assert_eq!(state.messages.len(), 2);
    }

    mod receipt {
        use super::*;
        use crate::protocol::ToolCall;

        fn fresh(ts: u64) -> SessionEntry {
            SessionEntry::User {
                id: format!("u{ts}"),
                ts,
                content: "go".into(),
                queued: false,
                skill_hints: Default::default(),
            }
        }

        fn step(ts: u64, names: &[&str]) -> SessionEntry {
            SessionEntry::Assistant {
                id: format!("a{ts}"),
                ts,
                content: None,
                tool_calls: names
                    .iter()
                    .map(|name| ToolCall {
                        id: format!("c{ts}"),
                        name: (*name).into(),
                        arguments: serde_json::json!({}),
                    })
                    .collect(),
                model: "m".into(),
                usage: None,
                stop: None,
                interrupted: false,
                answers_through: None,
                thinking: None,
                thinking_ms: None,
            }
        }

        fn result(ts: u64, name: &str, status: ToolResultStatus) -> SessionEntry {
            SessionEntry::Tool {
                ts,
                call_id: "c".into(),
                name: name.into(),
                status,
                result: serde_json::json!({}),
            }
        }

        fn card(ts: u64, id: &str) -> SessionEntry {
            let mut entry = request_for(id, "c", "write_file");
            if let SessionEntry::ApprovalRequest { ts: at, .. } = &mut entry {
                *at = ts;
            }
            entry
        }

        fn answer(ts: u64, id: &str) -> SessionEntry {
            SessionEntry::ApprovalDecision {
                request_id: id.into(),
                ts,
                decision: ApprovalOutcome::Approved,
                message: None,
                remember: false,
            }
        }

        fn ended(ts: u64) -> SessionEntry {
            SessionEntry::Event {
                kind: RUN_ENDED.into(),
                ts,
                data: serde_json::json!({}),
            }
        }

        /// The live run behind the note: a run that parked on four cards
        /// ended with "Worked for 3s · 1 action" over four rows.
        #[test]
        fn four_cards_leave_four_actions_and_only_the_time_spent_working() {
            let mut log = vec![fresh(1_000)];
            let mut at = 1_000;
            for id in ["r1", "r2", "r3", "r4"] {
                log.push(step(at + 1_000, &["write_file"]));
                log.push(card(at + 2_000, id));
                log.push(answer(at + 62_000, id));
                log.push(result(at + 63_000, "write_file", ToolResultStatus::Ok));
                at += 63_000;
            }
            let now = at + 1_000;
            assert_eq!(
                run_receipt(&log, now),
                RunReceipt {
                    duration_ms: now - 1_000 - 4 * 60_000,
                    rows: 4,
                }
            );
        }

        #[test]
        fn declined_and_failed_calls_are_rows_and_a_plan_update_that_took_is_not() {
            let log = vec![
                fresh(0),
                step(
                    1,
                    &["write_file", "read_file", "update_plan", "update_plan"],
                ),
                result(2, "write_file", ToolResultStatus::Denied),
                result(3, "read_file", ToolResultStatus::Error),
                result(4, "update_plan", ToolResultStatus::Ok),
                result(5, "update_plan", ToolResultStatus::Error),
            ];
            assert_eq!(run_receipt(&log, 10).rows, 3);
        }

        #[test]
        fn only_the_run_in_progress_counts() {
            let log = vec![
                fresh(0),
                step(1, &["read_file"]),
                result(2, "read_file", ToolResultStatus::Ok),
                ended(3),
                SessionEntry::Event {
                    kind: "model_changed".into(),
                    ts: 50,
                    data: serde_json::json!({}),
                },
                fresh(100),
                step(110, &["read_file", "list_dir"]),
            ];
            assert_eq!(
                run_receipt(&log, 120),
                RunReceipt {
                    duration_ms: 20,
                    rows: 2,
                }
            );
        }

        /// The review's reproduction: a branch copies the parent's reply and
        /// not the end recorded after it. Three days later, one message and
        /// ten seconds of work read "Worked for 3 days · 2 actions".
        #[test]
        fn a_branch_s_first_run_starts_at_its_own_message() {
            const DAY: u64 = 86_400_000;
            let log = vec![
                fresh(0),
                step(1, &["read_file", "list_dir"]),
                result(2, "read_file", ToolResultStatus::Ok),
                result(3, "list_dir", ToolResultStatus::Ok),
                step(4, &[]),
                fresh(3 * DAY),
            ];
            assert_eq!(
                run_receipt(&log, 3 * DAY + 10_000),
                RunReceipt {
                    duration_ms: 10_000,
                    rows: 0,
                }
            );
        }

        /// The review's reproduction: closing the window mid-run records no
        /// end, and the message sent 20 hours later starts a new run.
        #[test]
        fn a_new_message_after_a_run_the_app_never_finished_starts_afresh() {
            const HOUR: u64 = 3_600_000;
            let log = vec![
                fresh(0),
                step(1, &["read_file", "list_dir"]),
                result(2, "read_file", ToolResultStatus::Ok),
                fresh(20 * HOUR),
            ];
            assert_eq!(
                run_receipt(&log, 20 * HOUR + 10_000),
                RunReceipt {
                    duration_ms: 10_000,
                    rows: 0,
                }
            );
        }

        #[test]
        fn a_message_queued_during_a_run_stays_in_that_run() {
            let mut queued = fresh(50);
            if let SessionEntry::User { queued: q, .. } = &mut queued {
                *q = true;
            }
            let log = vec![
                fresh(0),
                step(10, &["read_file"]),
                queued,
                result(60, "read_file", ToolResultStatus::Ok),
                step(70, &["list_dir"]),
            ];
            assert_eq!(
                run_receipt(&log, 100),
                RunReceipt {
                    duration_ms: 100,
                    rows: 2,
                }
            );
        }

        #[test]
        fn a_question_waits_on_the_user_too() {
            let mut queued = fresh(500);
            if let SessionEntry::User { queued: q, .. } = &mut queued {
                *q = true;
            }
            let log = vec![
                fresh(0),
                step(10, &["ask_user"]),
                queued,
                result(1_000, "ask_user", ToolResultStatus::Ok),
            ];
            assert_eq!(run_receipt(&log, 1_010).duration_ms, 20);
        }

        #[test]
        fn a_card_shown_again_or_left_open_is_waiting_all_the_same() {
            let shown_again = vec![
                fresh(0),
                step(10, &["write_file"]),
                card(20, "r1"),
                card(25, "r2"),
                answer(1_020, "r2"),
            ];
            assert_eq!(run_receipt(&shown_again, 1_030).duration_ms, 30);
            let left_open = vec![fresh(0), step(10, &["write_file"]), card(20, "r1")];
            assert_eq!(run_receipt(&left_open, 1_000).duration_ms, 20);
        }

        #[test]
        fn a_log_with_no_run_in_it_comes_to_nothing() {
            assert_eq!(run_receipt(&[], 5), RunReceipt::default());
            assert_eq!(run_receipt(&[ended(1)], 5), RunReceipt::default());
        }
    }
}
