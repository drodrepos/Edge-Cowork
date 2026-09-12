//! Events the runtime emits toward the UI (the future Tauri channel).
//! Serializable now so the M2 bridge is a passthrough.

use serde::Serialize;
use serde_json::Value;

use crate::permission::RiskTier;
use crate::storage::sessions::{SessionStatus, ToolResultStatus};
use crate::tools::FileChangeKind;
use crate::tools::interaction::{AskUserArgs, PlanStep};
use crate::tools::trash::TrashDetail;

/// Both rename attributes matter: `rename_all` renames the variants,
/// `rename_all_fields` renames the payload fields. With only the first, the
/// tag is camelCase while the fields stay snake_case, and every multi-word
/// field silently reads as undefined in the frontend.
#[derive(Debug, Clone, Serialize, PartialEq, ts_rs::TS)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
#[ts(export, export_to = "../../../src/ipc/generated/")]
pub enum AgentEvent {
    TurnStarted {
        turn_id: String,
        /// The newest user message this turn's request contains, by entry
        /// id — the same marker the step it produces will carry. A queued
        /// message at or before it is with the model now; one after it is
        /// still waiting.
        #[serde(skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        answers_through: Option<String>,
    },
    TextDelta {
        delta: String,
    },
    /// A run of reasoning has begun; the text itself lands on the
    /// persisted step, not on this channel.
    ThinkingStarted,
    /// The run of reasoning gave way to prose or a tool call.
    ThinkingEnded,
    /// An assistant step is in the log, under this entry id — emitted from
    /// the one persist funnel, so no path can skip it, and on the same
    /// channel as the deltas, so it is ordered with them. The frontend
    /// re-attaches a reopened view to a run by these: what the log already
    /// shows of a run in flight is a lookup, never a guess.
    StepPersisted {
        entry_id: String,
    },
    ToolStarted {
        call_id: String,
        tool: String,
        summary: String,
    },
    ToolFinished {
        call_id: String,
        status: ToolResultStatus,
        summary: String,
        /// The call's risk tier — what kind of thing it could have done.
        /// Absent only for a call whose tool is no longer registered.
        #[serde(skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        tier: Option<RiskTier>,
    },
    /// A file the task changed, as the tool that changed it names it:
    /// the rail's list of files this task changed grows or shrinks by
    /// these while the run works, and is read back from the log on open.
    FileChanged {
        path: String,
        change: FileChangeKind,
        /// The path a rename or move left; absent for the other kinds.
        #[serde(skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        from: Option<String>,
    },
    PermissionRequest {
        request_id: String,
        call_id: String,
        tool: String,
        tier: RiskTier,
        summary: String,
        #[ts(type = "unknown")]
        args: Value,
        destructive: bool,
        can_remember: bool,
        /// Set when this is the blast-radius pause card: mutations a
        /// remembered rule auto-approved this run before the gate stopped
        /// to check in.
        #[serde(skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        paused_after: Option<u32>,
        /// Set when the pre-mutation backup failed: approving this card is
        /// the explicit "proceed without backup" override.
        #[serde(skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        backup_error: Option<String>,
        /// Beside `backup_error`: approving first re-takes a baseline of
        /// the file's current content. False when nothing will be re-taken
        /// (shell trees; a re-take that already failed).
        backup_rearm: bool,
        /// The boundary this call would lift (fail-closed confinement):
        /// approving runs without it, explicitly.
        #[serde(skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        escalation: Option<String>,
        /// Set on destructive cards: each entry bound for the Trash with
        /// its kind and size, and the model's stated reason. The card
        /// itemises from this rather than from bare `args` paths.
        #[serde(skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        trash_detail: Option<TrashDetail>,
    },
    AskUser {
        call_id: String,
        questions: AskUserArgs,
    },
    Progress {
        steps: Vec<PlanStep>,
        // Omitted from the wire when None, so the TS side sees it as absent
        // rather than null.
        #[serde(skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        note: Option<String>,
    },
    TaskState {
        state: SessionStatus,
    },
    TurnFinished {
        #[ts(type = "number")]
        duration_ms: u64,
        action_count: u32,
    },
    Error {
        message: String,
        recoverable: bool,
    },
}

pub type EventSink = tokio::sync::mpsc::UnboundedSender<AgentEvent>;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::interaction::StepStatus;

    /// The frontend reads these fields by name, so the wire shape is a
    /// contract rather than an implementation detail. Renaming variants
    /// without renaming their fields once left every multi-word field
    /// undefined in the UI; these assertions make that impossible to repeat.
    #[test]
    fn every_variant_serializes_camel_case() {
        let cases: Vec<(AgentEvent, &str)> = vec![
            (
                AgentEvent::TurnStarted {
                    turn_id: "t1".into(),
                    answers_through: Some("u1".into()),
                },
                r#"{"type":"turnStarted","turnId":"t1","answersThrough":"u1"}"#,
            ),
            (
                AgentEvent::TextDelta { delta: "hi".into() },
                r#"{"type":"textDelta","delta":"hi"}"#,
            ),
            (AgentEvent::ThinkingStarted, r#"{"type":"thinkingStarted"}"#),
            (AgentEvent::ThinkingEnded, r#"{"type":"thinkingEnded"}"#),
            (
                AgentEvent::ToolStarted {
                    call_id: "c1".into(),
                    tool: "read_file".into(),
                    summary: "Read a.txt".into(),
                },
                r#"{"type":"toolStarted","callId":"c1","tool":"read_file","summary":"Read a.txt"}"#,
            ),
            (
                AgentEvent::ToolFinished {
                    call_id: "c1".into(),
                    status: ToolResultStatus::Ok,
                    summary: "Read a.txt".into(),
                    tier: Some(RiskTier::Read),
                },
                r#"{"type":"toolFinished","callId":"c1","status":"ok","summary":"Read a.txt","tier":"read"}"#,
            ),
            (
                AgentEvent::FileChanged {
                    path: "/g/notes.md".into(),
                    change: FileChangeKind::Written,
                    from: None,
                },
                r#"{"type":"fileChanged","path":"/g/notes.md","change":"written"}"#,
            ),
            (
                AgentEvent::FileChanged {
                    path: "/g/old.md".into(),
                    change: FileChangeKind::Removed,
                    from: None,
                },
                r#"{"type":"fileChanged","path":"/g/old.md","change":"removed"}"#,
            ),
            (
                AgentEvent::FileChanged {
                    path: "/g/notes".into(),
                    change: FileChangeKind::Moved,
                    from: Some("/g/drafts".into()),
                },
                r#"{"type":"fileChanged","path":"/g/notes","change":"moved","from":"/g/drafts"}"#,
            ),
            (
                AgentEvent::TaskState {
                    state: SessionStatus::AwaitingApproval,
                },
                r#"{"type":"taskState","state":"awaiting_approval"}"#,
            ),
            (
                AgentEvent::TurnFinished {
                    duration_ms: 1234,
                    action_count: 2,
                },
                r#"{"type":"turnFinished","durationMs":1234,"actionCount":2}"#,
            ),
            (
                AgentEvent::Error {
                    message: "nope".into(),
                    recoverable: true,
                },
                r#"{"type":"error","message":"nope","recoverable":true}"#,
            ),
        ];
        for (event, expected) in cases {
            assert_eq!(serde_json::to_string(&event).unwrap(), expected);
        }
    }

    #[test]
    fn permission_request_uses_camel_case_fields() {
        let json = serde_json::to_string(&AgentEvent::PermissionRequest {
            request_id: "r1".into(),
            call_id: "c1".into(),
            tool: "write_file".into(),
            tier: RiskTier::Write,
            summary: "Write a.txt".into(),
            args: serde_json::json!({"path": "/g/a.txt"}),
            destructive: false,
            can_remember: true,
            paused_after: None,
            backup_error: None,
            backup_rearm: false,
            escalation: None,
            trash_detail: None,
        })
        .unwrap();
        for key in ["requestId", "callId", "canRemember", "destructive", "tier"] {
            assert!(
                json.contains(&format!("\"{key}\"")),
                "missing {key} in {json}"
            );
        }
        assert!(!json.contains("request_id"), "snake_case leaked: {json}");
    }

    #[test]
    fn ask_user_and_progress_serialize_for_their_widgets() {
        let ask = serde_json::to_string(&AgentEvent::AskUser {
            call_id: "q1".into(),
            questions: AskUserArgs { questions: vec![] },
        })
        .unwrap();
        assert!(ask.contains("\"callId\":\"q1\""), "got {ask}");

        let progress = serde_json::to_string(&AgentEvent::Progress {
            steps: vec![PlanStep {
                title: "Read the folder".into(),
                status: StepStatus::Active,
            }],
            note: Some("scanning".into()),
        })
        .unwrap();
        assert_eq!(
            progress,
            r#"{"type":"progress","steps":[{"title":"Read the folder","status":"active"}],"note":"scanning"}"#
        );
    }
}
