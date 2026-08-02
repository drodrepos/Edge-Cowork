//! Replay: rebuild wire history and pending runtime state from a session
//! log. This is the resume path — after an app restart (or crash) the
//! runtime is reconstructed exclusively from what [`replay`] returns.

use std::collections::{HashMap, HashSet};

use crate::permission::RiskTier;
use crate::protocol::{ChatMessage, ToolCall};
use crate::storage::sessions::{ApprovalOutcome, SessionEntry, ToolResultStatus};

/// The ask_user tool is intercepted by the loop, never dispatched.
pub const ASK_USER_TOOL: &str = "ask_user";

#[derive(Debug, Clone, PartialEq)]
pub struct DecidedUnexecuted {
    pub decision: ApprovalOutcome,
    pub message: Option<String>,
    pub remember: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PendingApproval {
    pub request_id: String,
    pub call: ToolCall,
    pub summary: String,
    pub risk: RiskTier,
    /// `Some` when a decision was persisted but no tool result followed —
    /// the crash window. Reads may re-run silently; writes must re-confirm.
    pub decided: Option<DecidedUnexecuted>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum PendingInteraction {
    Approval(PendingApproval),
    /// An ask_user call awaiting the user's answers.
    Question {
        call: ToolCall,
    },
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
}

/// One logged approval request, with the call it referred to captured at
/// the moment it was made. Resolving the call by id afterwards is what let a
/// later same-id call stand in for the one the user actually saw.
struct Request {
    id: String,
    call_id: String,
    summary: String,
    risk: RiskTier,
    call: Option<ToolCall>,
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
    let mut turn_calls: Vec<ToolCall> = Vec::new();
    let mut turn_resulted: HashSet<String> = HashSet::new();
    // Indices in `turn_calls` already claimed by an approval request, so
    // two calls sharing an id in one turn map to distinct requests.
    let mut consumed: HashSet<usize> = HashSet::new();

    // Calls announced by the current assistant message that have not yet
    // produced a result. While any are outstanding, the wire protocol
    // requires tool messages to follow the assistant message directly, so
    // user messages that arrive in that window (typed while an approval card
    // was up) are held back and flushed once the results have landed.
    let mut outstanding: HashSet<String> = HashSet::new();
    let mut deferred_users: Vec<String> = Vec::new();

    for entry in entries {
        match entry {
            SessionEntry::User { content, .. } => {
                if outstanding.is_empty() {
                    messages.push(ChatMessage::user(content.clone()));
                } else {
                    deferred_users.push(content.clone());
                }
                has_user_tail = true;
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
                outstanding.clear();
                turn_resulted.clear();
                consumed.clear();
                turn_requests_from = requests.len();
                turn_calls = tool_calls.clone();
                for c in tool_calls {
                    // Outstanding until a result follows *this* turn.
                    outstanding.insert(c.id.clone());
                }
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
                turn_resulted.insert(call_id.clone());
                outstanding.remove(call_id);
                if outstanding.is_empty() {
                    for c in deferred_users.drain(..) {
                        messages.push(ChatMessage::user(c));
                    }
                }
            }
            SessionEntry::ApprovalRequest {
                id,
                call_id,
                summary,
                risk,
                ..
            } => {
                // Answered only by a result that comes *after* this request
                // — even within a turn, should a model announce one id twice.
                turn_resulted.remove(call_id);
                // Snapshot the call this request is about. Calls are gated in
                // announcement order, so the one being asked about is the
                // first with this id that has not been consumed yet; taking
                // any match would describe one call on the card and execute
                // another.
                let call = turn_calls
                    .iter()
                    .enumerate()
                    .find(|(i, c)| &c.id == call_id && !consumed.contains(i))
                    .map(|(i, c)| {
                        consumed.insert(i);
                        c.clone()
                    });
                requests.push(Request {
                    id: id.clone(),
                    call_id: call_id.clone(),
                    summary: summary.clone(),
                    risk: *risk,
                    call,
                });
            }
            SessionEntry::ApprovalDecision {
                request_id,
                decision,
                message,
                remember,
            } => {
                decisions.insert(
                    request_id.clone(),
                    DecidedUnexecuted {
                        decision: *decision,
                        message: message.clone(),
                        remember: *remember,
                    },
                );
            }
            SessionEntry::Event { .. } => {}
        }
    }

    // Pending approval: the last request *of this turn* whose call has not
    // produced a result since the request was made.
    let pending_approval = requests[turn_requests_from..]
        .iter()
        .rev()
        .find(|r| !turn_resulted.contains(&r.call_id))
        .and_then(|r| {
            r.call.clone().map(|call| {
                PendingInteraction::Approval(PendingApproval {
                    request_id: r.id.clone(),
                    call,
                    summary: r.summary.clone(),
                    risk: r.risk,
                    decided: decisions.get(&r.id).cloned(),
                })
            })
        });

    // Pending question: an ask_user call on this turn with no answer yet.
    let pending_question = turn_calls
        .iter()
        .find(|c| c.name == ASK_USER_TOOL && !turn_resulted.contains(&c.id))
        .map(|c| PendingInteraction::Question { call: c.clone() });

    let pending = pending_approval.or(pending_question);

    // Remaining calls to process after the pending interaction (or after a
    // crash mid-dispatch), in original order.
    let pending_call_id = match &pending {
        Some(PendingInteraction::Approval(a)) => Some(a.call.id.as_str()),
        Some(PendingInteraction::Question { call }) => Some(call.id.as_str()),
        None => None,
    };
    let unresolved_calls = turn_calls
        .iter()
        .filter(|c| !turn_resulted.contains(&c.id) && Some(c.id.as_str()) != pending_call_id)
        .cloned()
        .collect();

    // Approvals the user chose to remember, so the gate survives a restart.
    // Each rule is rebuilt from the call captured with its own request.
    let remembered_calls = requests
        .iter()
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
            name: name.into(),
            status: ToolResultStatus::Ok,
            result: json!({"ok": true}),
        }
    }

    fn request(id: &str, call_id: &str) -> SessionEntry {
        SessionEntry::ApprovalRequest {
            id: id.into(),
            call_id: call_id.into(),
            tool: "write_file".into(),
            summary: "Write a.txt".into(),
            risk: RiskTier::Write,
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
            SessionEntry::ApprovalDecision {
                request_id: "r1".into(),
                decision: ApprovalOutcome::Approved,
                message: None,
                remember: false,
            },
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
            SessionEntry::ApprovalDecision {
                request_id: "r1".into(),
                decision: ApprovalOutcome::Approved,
                message: None,
                remember: false,
            },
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
            SessionEntry::ApprovalDecision {
                request_id: "r1".into(),
                decision: ApprovalOutcome::Approved,
                message: None,
                remember: true,
            },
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
        let entries = vec![
            user("u1", "do both"),
            assistant_calls("a1", vec![read, write]),
            // The read ran unattended; the write parked for approval.
            request("r1", "c1"),
            tool_ok("c1", "read_file"),
            request("r2", "c1"),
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
            SessionEntry::ApprovalDecision {
                request_id: "r1".into(),
                decision: ApprovalOutcome::Approved,
                message: None,
                remember: false,
            },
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
            SessionEntry::ApprovalDecision {
                request_id: "r1".into(),
                decision: ApprovalOutcome::Approved,
                message: None,
                remember: false,
            },
            tool_ok("c1", "list_dir"),
            assistant_calls(
                "a2",
                vec![call("c2", "write_file"), call("c3", "write_file")],
            ),
            request("r2", "c2"),
            SessionEntry::ApprovalDecision {
                request_id: "r2".into(),
                decision: ApprovalOutcome::Denied,
                message: Some("not that one".into()),
                remember: false,
            },
            SessionEntry::Tool {
                call_id: "c2".into(),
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
        resolved.push(SessionEntry::ApprovalDecision {
            request_id: "r1".into(),
            decision: ApprovalOutcome::Approved,
            message: None,
            remember: false,
        });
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
            SessionEntry::ApprovalDecision {
                request_id: "r1".into(),
                decision: ApprovalOutcome::Approved,
                message: None,
                remember: false,
            },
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
            SessionEntry::ApprovalDecision {
                request_id: "r1".into(),
                decision: ApprovalOutcome::Approved,
                message: None,
                remember: true,
            },
            tool_ok("c1", "write_file"),
            assistant_calls("a2", vec![call("c2", "write_file")]),
            request("r2", "c2"),
            SessionEntry::ApprovalDecision {
                request_id: "r2".into(),
                decision: ApprovalOutcome::Approved,
                message: None,
                remember: false,
            },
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
            SessionEntry::ApprovalDecision {
                request_id: "r1".into(),
                decision: ApprovalOutcome::Denied,
                message: None,
                remember: true,
            },
        ];
        assert!(replay(&denied).remembered_calls.is_empty());
    }

    /// Round-trip through the real store: what we persist is what we replay.
    #[test]
    fn replay_through_store_round_trip() {
        let tmp = tempfile::TempDir::new().unwrap();
        let store = SessionStore::new(crate::storage::paths::DataRoot::at(tmp.path().into()));
        let meta = store
            .create("t", "p", PermissionMode::AskToMakeChanges, "m", None)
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
