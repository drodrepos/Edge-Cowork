//! Events the runtime emits toward the UI (the future Tauri channel).
//! Serializable now so the M2 bridge is a passthrough.

use serde::Serialize;
use serde_json::Value;

use crate::permission::RiskTier;
use crate::storage::sessions::{SessionStatus, ToolResultStatus};
use crate::tools::interaction::{AskUserArgs, PlanStep};

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum AgentEvent {
    TurnStarted {
        turn_id: String,
    },
    TextDelta {
        delta: String,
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
    },
    PermissionRequest {
        request_id: String,
        call_id: String,
        tool: String,
        tier: RiskTier,
        summary: String,
        args: Value,
        destructive: bool,
        can_remember: bool,
    },
    AskUser {
        call_id: String,
        questions: AskUserArgs,
    },
    Progress {
        steps: Vec<PlanStep>,
        #[serde(skip_serializing_if = "Option::is_none")]
        note: Option<String>,
    },
    TaskState {
        state: SessionStatus,
    },
    TurnFinished {
        duration_ms: u64,
        action_count: u32,
    },
    Error {
        message: String,
        recoverable: bool,
    },
}

pub type EventSink = tokio::sync::mpsc::UnboundedSender<AgentEvent>;
