//! Replay: rebuild wire history and pending runtime state from a session
//! log. This is the resume path — after an app restart (or crash) the
//! runtime is reconstructed exclusively from what [`replay`] returns.

use std::collections::{HashMap, HashSet};

use crate::permission::RiskTier;
use crate::protocol::{ChatMessage, ToolCall};
use crate::storage::sessions::{ApprovalOutcome, SessionEntry, ToolResultStatus};
use crate::tools::trash::TrashDetail;

/// The ask_user tool is intercepted by the loop, never dispatched.
pub const ASK_USER_TOOL: &str = "ask_user";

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
    call: Option<ToolCall>,
    /// A later request re-claimed this one's call (the runtime re-presented
    /// its card): the card was withdrawn, so nothing about it — including a
    /// persisted decision — may act on the session (sixth round: a
    /// superseded crash-window approval kept rebuilding its gate rule).
    superseded: bool,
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
    let mut has_user_tail = false;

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

    // A user message typed while calls are still outstanding is held back:
    // the wire protocol requires every announced tool_call to be answered
    // before another user turn appears.
    let mut deferred_users: Vec<String> = Vec::new();

    // Blast-radius state for the run in flight. A non-queued user message
    // is a run boundary (queued ones are consumed mid-run); the gate resets
    // there, so the replayed state must too.
    let mut unattended_calls: Vec<ToolCall> = Vec::new();
    let mut bulk_resumed = false;

    for entry in entries {
        match entry {
            SessionEntry::User {
                content, queued, ..
            } => {
                if resolved.len() == turn_calls.len() {
                    messages.push(ChatMessage::user(content.clone()));
                } else {
                    deferred_users.push(content.clone());
                }
                has_user_tail = true;
                if !queued {
                    unattended_calls.clear();
                    bulk_resumed = false;
                }
            }
            SessionEntry::Assistant {
                content,
                tool_calls,
                ..
            } => {
                // A new assistant turn closes the previous one; anything
                // still deferred belongs before it.
                for c in deferred_users.drain(..) {
                    messages.push(ChatMessage::user(c));
                }
                messages.push(ChatMessage::assistant(content.clone(), tool_calls.clone()));

                // Reset every per-turn derivation together.
                resolved.clear();
                claimed.clear();
                turn_requests_from = requests.len();
                turn_calls = tool_calls.clone();
                has_user_tail = false;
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
                        unattended_calls.push(turn_calls[i].clone());
                    }
                }
                if resolved.len() == turn_calls.len() {
                    for c in deferred_users.drain(..) {
                        messages.push(ChatMessage::user(c));
                    }
                }
            }
            SessionEntry::ApprovalRequest {
                id,
                ts: _,
                call_id,
                tool,
                summary,
                risk,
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
                                // with it (at most one pause card exists
                                // per run, so unwinding cannot clobber a
                                // different card's resume).
                                if r.paused_after.is_some()
                                    && decisions
                                        .get(&r.id)
                                        .is_some_and(|d| d.decision == ApprovalOutcome::Approved)
                                {
                                    bulk_resumed = false;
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
                    && requests
                        .iter()
                        .rev()
                        .find(|r| r.id == *request_id)
                        .is_some_and(|r| r.paused_after.is_some())
                {
                    bulk_resumed = true;
                }
            }
            SessionEntry::Event { .. } => {}
        }
    }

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
        remembered_calls,
        unattended_calls,
        bulk_resumed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::permission::PermissionMode;
    use crate::protocol::{Role, StopReason, Usage};
    use crate::storage::sessions::{SessionEntry, SessionStore, ToolResultStatus};
    use serde_json::json;

    fn user(id: &str, content: &str) -> SessionEntry {
        SessionEntry::User {
            id: id.into(),
            ts: 0,
            content: content.into(),
            queued: false,
        }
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
                "m",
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
}
