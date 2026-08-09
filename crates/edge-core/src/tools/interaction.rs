//! Harness-intercepted tools: `ask_user` and `update_plan`.
//!
//! These are advertised to the model like any other tool, but the agent
//! loop intercepts them before dispatch — ask_user parks the run for the
//! user's answers; update_plan mutates the session's plan state (the
//! Progress widget). Their `execute` is therefore unreachable in the real
//! loop and returns an error if something calls it directly.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::permission::RiskTier;
use crate::protocol::ToolDef;
use crate::tools::{ExecOpts, Tool, ToolCtx, ToolError};

pub const ASK_USER: &str = "ask_user";
pub const UPDATE_PLAN: &str = "update_plan";

// ------------------------------------------------------------------ ask_user

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, ts_rs::TS)]
#[ts(export, export_to = "../../../src/ipc/generated/")]
pub struct AskOption {
    pub label: String,
    pub description: String,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, ts_rs::TS)]
#[ts(export, export_to = "../../../src/ipc/generated/")]
pub struct AskQuestion {
    pub question: String,
    pub header: String,
    pub options: Vec<AskOption>,
    #[serde(default)]
    pub multi_select: bool,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, ts_rs::TS)]
#[ts(export, export_to = "../../../src/ipc/generated/")]
pub struct AskUserArgs {
    pub questions: Vec<AskQuestion>,
}

impl AskUserArgs {
    pub fn parse(args: &Value) -> Result<Self, ToolError> {
        let parsed: Self = serde_json::from_value(args.clone())
            .map_err(|e| ToolError::InvalidArgs(format!("ask_user: {e}")))?;
        parsed.validate()?;
        Ok(parsed)
    }

    pub fn validate(&self) -> Result<(), ToolError> {
        if self.questions.is_empty() || self.questions.len() > 4 {
            return Err(ToolError::InvalidArgs(
                "ask_user requires 1-4 questions".into(),
            ));
        }
        for q in &self.questions {
            if q.question.trim().is_empty() {
                return Err(ToolError::InvalidArgs("each question needs text".into()));
            }
            if q.header.chars().count() > 12 {
                return Err(ToolError::InvalidArgs(format!(
                    "header '{}' exceeds 12 characters",
                    q.header
                )));
            }
            if q.options.len() < 2 || q.options.len() > 4 {
                return Err(ToolError::InvalidArgs(format!(
                    "question '{}' needs 2-4 options",
                    q.header
                )));
            }
        }
        Ok(())
    }
}

pub struct AskUser;

#[async_trait]
impl Tool for AskUser {
    fn name(&self) -> &'static str {
        ASK_USER
    }
    fn tier(&self) -> RiskTier {
        RiskTier::Interaction
    }
    fn def(&self) -> ToolDef {
        ToolDef {
            name: ASK_USER.into(),
            description: "Ask the user structured clarifying questions before starting multi-step work. Renders as an interactive card. 1-4 questions; each offers 2-4 options with a label and a short description; mark a sensible default by appending ' (Recommended)' to its label. The user can also answer in their own words or skip.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "questions": {
                        "type": "array", "minItems": 1, "maxItems": 4,
                        "items": {
                            "type": "object",
                            "properties": {
                                "question": {"type": "string", "description": "Full question text, ending with ?"},
                                "header": {"type": "string", "maxLength": 12, "description": "Short chip label"},
                                "options": {
                                    "type": "array", "minItems": 2, "maxItems": 4,
                                    "items": {
                                        "type": "object",
                                        "properties": {
                                            "label": {"type": "string"},
                                            "description": {"type": "string"}
                                        },
                                        "required": ["label", "description"]
                                    }
                                },
                                "multi_select": {"type": "boolean", "description": "Allow choosing several options (default false)"}
                            },
                            "required": ["question", "header", "options"]
                        }
                    }
                },
                "required": ["questions"]
            }),
        }
    }
    fn summarize(&self, args: &Value) -> String {
        let n = args
            .get("questions")
            .and_then(Value::as_array)
            .map(|a| a.len())
            .unwrap_or(0);
        format!("Ask you {n} question{}", if n == 1 { "" } else { "s" })
    }
    async fn execute(
        &self,
        _args: Value,
        _ctx: &ToolCtx,
        _opts: &ExecOpts,
    ) -> Result<Value, ToolError> {
        Err(ToolError::Failed(
            "ask_user is handled by the app, not executed directly".into(),
        ))
    }
}

// --------------------------------------------------------------- update_plan

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, ts_rs::TS)]
#[ts(export, export_to = "../../../src/ipc/generated/")]
#[serde(rename_all = "snake_case")]
pub enum StepStatus {
    Pending,
    Active,
    Done,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, ts_rs::TS)]
#[ts(export, export_to = "../../../src/ipc/generated/")]
pub struct PlanStep {
    pub title: String,
    pub status: StepStatus,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
pub struct PlanArgs {
    pub steps: Vec<PlanStep>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

impl PlanArgs {
    pub fn parse(args: &Value) -> Result<Self, ToolError> {
        let parsed: Self = serde_json::from_value(args.clone())
            .map_err(|e| ToolError::InvalidArgs(format!("update_plan: {e}")))?;
        parsed.validate()?;
        Ok(parsed)
    }

    pub fn validate(&self) -> Result<(), ToolError> {
        if self.steps.len() < 2 || self.steps.len() > 10 {
            return Err(ToolError::InvalidArgs(
                "update_plan requires 2-10 steps".into(),
            ));
        }
        let active = self
            .steps
            .iter()
            .filter(|s| s.status == StepStatus::Active)
            .count();
        if active > 1 {
            return Err(ToolError::InvalidArgs(format!(
                "at most one step may be active (got {active})"
            )));
        }
        if self
            .steps
            .iter()
            .any(|s| s.title.trim().is_empty() || s.title.chars().count() > 80)
        {
            return Err(ToolError::InvalidArgs(
                "step titles must be 1-80 characters".into(),
            ));
        }
        Ok(())
    }
}

pub struct UpdatePlan;

#[async_trait]
impl Tool for UpdatePlan {
    fn name(&self) -> &'static str {
        UPDATE_PLAN
    }
    fn tier(&self) -> RiskTier {
        RiskTier::Interaction
    }
    fn def(&self) -> ToolDef {
        ToolDef {
            name: UPDATE_PLAN.into(),
            description: "Create or update the task plan the user watches as a progress checklist. Send the COMPLETE list of steps every time (it replaces the previous plan). Exactly zero or one step may be 'active'. The final step should always be verifying your own work.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "steps": {
                        "type": "array", "minItems": 2, "maxItems": 10,
                        "items": {
                            "type": "object",
                            "properties": {
                                "title": {"type": "string", "maxLength": 80},
                                "status": {"type": "string", "enum": ["pending", "active", "done"]}
                            },
                            "required": ["title", "status"]
                        }
                    },
                    "note": {"type": "string", "description": "Optional one-line status shown under the checklist"}
                },
                "required": ["steps"]
            }),
        }
    }
    fn summarize(&self, args: &Value) -> String {
        let n = args
            .get("steps")
            .and_then(Value::as_array)
            .map(|a| a.len())
            .unwrap_or(0);
        format!("Update the plan ({n} steps)")
    }
    async fn execute(
        &self,
        _args: Value,
        _ctx: &ToolCtx,
        _opts: &ExecOpts,
    ) -> Result<Value, ToolError> {
        Err(ToolError::Failed(
            "update_plan is handled by the app, not executed directly".into(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn ask_user_args_validation() {
        let ok = json!({"questions": [{
            "question": "How long should the report be?",
            "header": "Length",
            "options": [
                {"label": "One page (Recommended)", "description": "Executive summary only"},
                {"label": "Full detail", "description": "Everything, with appendices"}
            ]
        }]});
        assert!(AskUserArgs::parse(&ok).is_ok());

        let too_long_header = json!({"questions": [{
            "question": "?", "header": "ThisHeaderIsWayTooLong",
            "options": [{"label": "a", "description": "a"}, {"label": "b", "description": "b"}]
        }]});
        assert!(AskUserArgs::parse(&too_long_header).is_err());

        let one_option = json!({"questions": [{
            "question": "?", "header": "H",
            "options": [{"label": "only", "description": "one"}]
        }]});
        assert!(AskUserArgs::parse(&one_option).is_err());

        assert!(AskUserArgs::parse(&json!({"questions": []})).is_err());
    }

    #[test]
    fn plan_args_validation() {
        let ok = json!({"steps": [
            {"title": "Read the folder", "status": "done"},
            {"title": "Draft the summary", "status": "active"},
            {"title": "Verify the output", "status": "pending"}
        ]});
        assert!(PlanArgs::parse(&ok).is_ok());

        let two_active = json!({"steps": [
            {"title": "a", "status": "active"},
            {"title": "b", "status": "active"}
        ]});
        assert!(PlanArgs::parse(&two_active).is_err());

        let one_step = json!({"steps": [{"title": "only", "status": "pending"}]});
        assert!(PlanArgs::parse(&one_step).is_err());
    }
}
