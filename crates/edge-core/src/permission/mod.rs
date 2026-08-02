//! The permission gate: every tool call passes through [`PermissionGate::check`]
//! before dispatch — there is no bypass path. The gate is pure policy; the
//! agent loop enforces its decisions (parking the run for approval).
//!
//! Invariants that hold regardless of mode or remembered rules:
//! - `Delete` and `Shell` always require approval and can never be remembered.
//! - `Interaction` tools (ask_user, update_plan) are never gated.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// User-facing supervision modes ("Ask every time" / "Ask to make changes").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ts_rs::TS)]
#[serde(rename_all = "snake_case")]
#[ts(export, export_to = "../../../src/ipc/generated/")]
pub enum PermissionMode {
    /// Every action shows an approval card before it runs.
    AskEveryTime,
    /// Read-only actions run automatically; writes/deletes/shell still ask.
    AskToMakeChanges,
}

/// Risk classification carried by every tool.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ts_rs::TS)]
#[serde(rename_all = "snake_case")]
#[ts(export, export_to = "../../../src/ipc/generated/")]
pub enum RiskTier {
    Read,
    Write,
    Delete,
    Shell,
    Network,
    /// ask_user / update_plan — never gated.
    Interaction,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GateDecision {
    Allow,
    RequireApproval,
}

#[derive(Debug, Error, PartialEq)]
pub enum PermissionError {
    #[error("'{0}' actions always require approval and cannot be remembered")]
    RememberNotAllowed(String),
}

/// A session-scoped "Always allow" grant for one tool, optionally limited to
/// calls whose paths all fall under a folder.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RememberedRule {
    pub tool: String,
    pub scope: Option<PathBuf>,
}

#[derive(Debug, Clone)]
pub struct PermissionGate {
    mode: PermissionMode,
    rules: Vec<RememberedRule>,
}

impl PermissionGate {
    pub fn new(mode: PermissionMode) -> Self {
        Self {
            mode,
            rules: Vec::new(),
        }
    }

    pub fn mode(&self) -> PermissionMode {
        self.mode
    }

    /// Modes are switchable mid-task from the composer chip.
    pub fn set_mode(&mut self, mode: PermissionMode) {
        self.mode = mode;
    }

    pub fn rules(&self) -> &[RememberedRule] {
        &self.rules
    }

    /// Record an "Always allow" decision. Refused for tiers where approval
    /// is unconditional.
    pub fn remember(
        &mut self,
        tool: &str,
        tier: RiskTier,
        scope: Option<PathBuf>,
    ) -> Result<(), PermissionError> {
        match tier {
            RiskTier::Delete | RiskTier::Shell => {
                Err(PermissionError::RememberNotAllowed(tool.to_string()))
            }
            _ => {
                let rule = RememberedRule {
                    tool: tool.to_string(),
                    scope,
                };
                if !self.rules.contains(&rule) {
                    self.rules.push(rule);
                }
                Ok(())
            }
        }
    }

    /// The gate. `paths` are the (already sandbox-resolved) paths the call
    /// touches; used only for scope-matching remembered rules.
    pub fn check(&self, tool: &str, tier: RiskTier, paths: &[PathBuf]) -> GateDecision {
        match tier {
            RiskTier::Interaction => GateDecision::Allow,
            RiskTier::Delete | RiskTier::Shell => GateDecision::RequireApproval,
            RiskTier::Read | RiskTier::Network => match self.mode {
                PermissionMode::AskToMakeChanges => GateDecision::Allow,
                PermissionMode::AskEveryTime => self.remembered(tool, paths),
            },
            RiskTier::Write => self.remembered(tool, paths),
        }
    }

    fn remembered(&self, tool: &str, paths: &[PathBuf]) -> GateDecision {
        let hit = self.rules.iter().any(|r| {
            r.tool == tool
                && match &r.scope {
                    None => true,
                    Some(scope) => {
                        !paths.is_empty() && paths.iter().all(|p| p.starts_with(scope as &Path))
                    }
                }
        });
        if hit {
            GateDecision::Allow
        } else {
            GateDecision::RequireApproval
        }
    }
}

#[cfg(test)]
mod tests {
    use super::GateDecision::{Allow, RequireApproval};
    use super::PermissionMode::{AskEveryTime, AskToMakeChanges};
    use super::*;

    #[test]
    fn matrix_without_remembered_rules() {
        // (mode, tier) -> expected decision, per the plan's permission matrix.
        let cases = [
            (AskEveryTime, RiskTier::Read, RequireApproval),
            (AskEveryTime, RiskTier::Write, RequireApproval),
            (AskEveryTime, RiskTier::Delete, RequireApproval),
            (AskEveryTime, RiskTier::Shell, RequireApproval),
            (AskEveryTime, RiskTier::Network, RequireApproval),
            (AskEveryTime, RiskTier::Interaction, Allow),
            (AskToMakeChanges, RiskTier::Read, Allow),
            (AskToMakeChanges, RiskTier::Write, RequireApproval),
            (AskToMakeChanges, RiskTier::Delete, RequireApproval),
            (AskToMakeChanges, RiskTier::Shell, RequireApproval),
            (AskToMakeChanges, RiskTier::Network, Allow),
            (AskToMakeChanges, RiskTier::Interaction, Allow),
        ];
        for (mode, tier, expected) in cases {
            let gate = PermissionGate::new(mode);
            assert_eq!(
                gate.check("some_tool", tier, &[]),
                expected,
                "mode={mode:?} tier={tier:?}"
            );
        }
    }

    #[test]
    fn remembered_write_rule_with_folder_scope() {
        let mut gate = PermissionGate::new(AskToMakeChanges);
        gate.remember(
            "write_file",
            RiskTier::Write,
            Some(PathBuf::from("/granted/reports")),
        )
        .unwrap();

        let inside = [PathBuf::from("/granted/reports/q3/summary.md")];
        let outside = [PathBuf::from("/granted/other/notes.md")];
        let mixed = [
            PathBuf::from("/granted/reports/a.md"),
            PathBuf::from("/granted/other/b.md"),
        ];

        assert_eq!(gate.check("write_file", RiskTier::Write, &inside), Allow);
        assert_eq!(
            gate.check("write_file", RiskTier::Write, &outside),
            RequireApproval
        );
        // Every touched path must be in scope.
        assert_eq!(
            gate.check("write_file", RiskTier::Write, &mixed),
            RequireApproval
        );
        // Different tool, same paths: not covered.
        assert_eq!(
            gate.check("edit_file", RiskTier::Write, &inside),
            RequireApproval
        );
        // Scoped rule never matches a call with no paths to judge.
        assert_eq!(
            gate.check("write_file", RiskTier::Write, &[]),
            RequireApproval
        );
    }

    #[test]
    fn remembered_unscoped_read_rule_in_ask_every_time() {
        let mut gate = PermissionGate::new(AskEveryTime);
        gate.remember("read_file", RiskTier::Read, None).unwrap();
        assert_eq!(
            gate.check("read_file", RiskTier::Read, &[PathBuf::from("/g/a.txt")]),
            Allow
        );
        assert_eq!(
            gate.check("list_dir", RiskTier::Read, &[PathBuf::from("/g")]),
            RequireApproval
        );
    }

    #[test]
    fn delete_and_shell_can_never_be_remembered() {
        let mut gate = PermissionGate::new(AskToMakeChanges);
        assert_eq!(
            gate.remember("delete_path", RiskTier::Delete, None),
            Err(PermissionError::RememberNotAllowed("delete_path".into()))
        );
        assert_eq!(
            gate.remember("run_command", RiskTier::Shell, None),
            Err(PermissionError::RememberNotAllowed("run_command".into()))
        );
        // And even a bogus rule inserted for the same tool name would not
        // change the tier decision:
        gate.remember("delete_path", RiskTier::Write, None).unwrap(); // wrong-tier rule
        assert_eq!(
            gate.check("delete_path", RiskTier::Delete, &[]),
            RequireApproval
        );
        assert_eq!(
            gate.check("run_command", RiskTier::Shell, &[]),
            RequireApproval
        );
    }

    #[test]
    fn mode_switch_mid_session_applies_immediately() {
        let mut gate = PermissionGate::new(AskEveryTime);
        let paths = [PathBuf::from("/g/a.txt")];
        assert_eq!(
            gate.check("read_file", RiskTier::Read, &paths),
            RequireApproval
        );
        gate.set_mode(AskToMakeChanges);
        assert_eq!(gate.check("read_file", RiskTier::Read, &paths), Allow);
        // Writes still ask after the switch.
        assert_eq!(
            gate.check("write_file", RiskTier::Write, &paths),
            RequireApproval
        );
    }

    #[test]
    fn duplicate_rules_are_deduped() {
        let mut gate = PermissionGate::new(AskEveryTime);
        gate.remember("read_file", RiskTier::Read, None).unwrap();
        gate.remember("read_file", RiskTier::Read, None).unwrap();
        assert_eq!(gate.rules().len(), 1);
    }
}
