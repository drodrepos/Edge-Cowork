//! The permission gate: every tool call passes through [`PermissionGate::check`]
//! before dispatch — there is no bypass path. The gate is pure policy; the
//! agent loop enforces its decisions (parking the run for approval).
//!
//! Invariants that hold regardless of mode or remembered rules:
//! - `Delete` and `Shell` always require approval and can never be remembered.
//! - `Interaction` tools (ask_user, update_plan, use_skill) are never gated.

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
    /// ask_user / update_plan / use_skill — never gated.
    Interaction,
}

/// Auto-approvals a remembered rule may grant per run before pausing.
/// Deliberately matches the system prompt's "about twenty files" so the
/// taught number and the enforced number agree.
pub const BULK_PAUSE_THRESHOLD: u32 = 20;

/// Web searches and page reads a run may make with no card before it stops
/// to check in. A run left to itself can go on reading until someone
/// presses Stop.
pub const WEB_PAUSE_THRESHOLD: u32 = 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GateDecision {
    Allow,
    RequireApproval,
    /// This call would run with no card, but enough already have this run
    /// ([`BULK_PAUSE_THRESHOLD`] file changes, [`WEB_PAUSE_THRESHOLD`] web
    /// actions). The runaway case (a prompt-injected or confused model) is
    /// caught here; one approval resumes deliberate work of that kind.
    PauseForReview {
        /// Calls of this kind that ran with no card so far this run.
        auto_approved: u32,
    },
}

/// Whether an approval card may offer "Always allow". One place owns this:
/// unconditional-approval tiers never remember; the blast-radius pause
/// card's rule already exists; and a backup-error card may exist *because*
/// a rule already allowed the call — remembering there is a visible no-op
/// that cannot stop the cards. (`taskStore.ts` re-derives this for cards
/// restored from old logs; keep the two in step.)
pub fn can_remember(
    tool: &str,
    tier: RiskTier,
    paused_after: Option<u32>,
    backup_error: bool,
) -> bool {
    !never_remembered(tool)
        && !matches!(tier, RiskTier::Delete | RiskTier::Shell)
        && paused_after.is_none()
        && !backup_error
}

/// A page read, and a saved skill: a skill is read into every later
/// task, so each save is a decision of its own.
fn never_remembered(tool: &str) -> bool {
    tool == crate::tools::web::WEB_FETCH || tool == crate::tools::skills::SAVE_SKILL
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
    /// Write-tier calls a remembered rule auto-approved this run. Explicit
    /// clicks never count — the user was present for those.
    rule_mutations: u32,
    /// Set when the user answered the pause card with "keep going": rules
    /// approve freely for the rest of the run.
    bulk_resumed: bool,
    /// Web actions that ran with no card this run.
    web_actions: u32,
    /// Set when the user answered the web check-in with "keep going". It
    /// says nothing about file changes, which have their own pause.
    web_resumed: bool,
}

impl PermissionGate {
    pub fn new(mode: PermissionMode) -> Self {
        Self {
            mode,
            rules: Vec::new(),
            rule_mutations: 0,
            bulk_resumed: false,
            web_actions: 0,
            web_resumed: false,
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
            _ if never_remembered(tool) => {
                Err(PermissionError::RememberNotAllowed(tool.to_string()))
            }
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
    /// touches; used only for scope-matching remembered rules. Takes `&mut
    /// self` because a rule-granted mutation is counted against the
    /// blast-radius pause.
    pub fn check(&mut self, tool: &str, tier: RiskTier, paths: &[PathBuf]) -> GateDecision {
        match tier {
            RiskTier::Interaction => GateDecision::Allow,
            RiskTier::Delete | RiskTier::Shell => GateDecision::RequireApproval,
            RiskTier::Read | RiskTier::Network => {
                if self.mode == PermissionMode::AskEveryTime && !self.remembered(tool, paths) {
                    return GateDecision::RequireApproval;
                }
                if tier == RiskTier::Network && !self.web_resumed {
                    if self.web_actions >= WEB_PAUSE_THRESHOLD {
                        return GateDecision::PauseForReview {
                            auto_approved: self.web_actions,
                        };
                    }
                    self.web_actions += 1;
                }
                GateDecision::Allow
            }
            RiskTier::Write => {
                if !self.remembered(tool, paths) {
                    return GateDecision::RequireApproval;
                }
                if self.bulk_resumed {
                    return GateDecision::Allow;
                }
                if self.rule_mutations >= BULK_PAUSE_THRESHOLD {
                    return GateDecision::PauseForReview {
                        auto_approved: self.rule_mutations,
                    };
                }
                self.rule_mutations += 1;
                GateDecision::Allow
            }
        }
    }

    /// The user answered the pause card with "keep approving": remembered
    /// rules flow freely for the rest of this run.
    pub fn resume_bulk(&mut self) {
        self.bulk_resumed = true;
    }

    /// Rebuild the turn-scoped state after a drive rebuild or restart. The
    /// gate object lives for one drive; the session log is what survives —
    /// without this, denying the pause card handed the model a fresh budget
    /// and an approved "keep approving" was forgotten at the next park.
    pub fn restore_run_state(&mut self, rule_mutations: u32, bulk_resumed: bool) {
        self.rule_mutations = rule_mutations;
        self.bulk_resumed = bulk_resumed;
    }

    pub fn rule_mutations(&self) -> u32 {
        self.rule_mutations
    }

    pub fn is_bulk_resumed(&self) -> bool {
        self.bulk_resumed
    }

    /// The user answered the web check-in with "keep going": web actions
    /// flow freely for the rest of this run.
    pub fn resume_web(&mut self) {
        self.web_resumed = true;
    }

    /// The web half of [`Self::restore_run_state`].
    pub fn restore_web_state(&mut self, web_actions: u32, web_resumed: bool) {
        self.web_actions = web_actions;
        self.web_resumed = web_resumed;
    }

    pub fn web_actions(&self) -> u32 {
        self.web_actions
    }

    pub fn is_web_resumed(&self) -> bool {
        self.web_resumed
    }

    /// A run settled. The next run starts with a fresh blast radius and no
    /// standing bulk resume — "the rest of this turn" means exactly that.
    pub fn run_ended(&mut self) {
        self.rule_mutations = 0;
        self.bulk_resumed = false;
        self.web_actions = 0;
        self.web_resumed = false;
    }

    fn remembered(&self, tool: &str, paths: &[PathBuf]) -> bool {
        self.rules.iter().any(|r| {
            r.tool == tool
                && match &r.scope {
                    None => true,
                    Some(scope) => {
                        !paths.is_empty() && paths.iter().all(|p| p.starts_with(scope as &Path))
                    }
                }
        })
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
            let mut gate = PermissionGate::new(mode);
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
    fn a_skill_save_always_asks_and_is_never_remembered() {
        use crate::tools::skills::SAVE_SKILL;
        for mode in [AskEveryTime, AskToMakeChanges] {
            let mut gate = PermissionGate::new(mode);
            assert_eq!(
                gate.remember(SAVE_SKILL, RiskTier::Write, None),
                Err(PermissionError::RememberNotAllowed(SAVE_SKILL.into()))
            );
            assert_eq!(
                gate.check(SAVE_SKILL, RiskTier::Write, &[]),
                RequireApproval
            );
            assert!(!can_remember(SAVE_SKILL, RiskTier::Write, None, false));
            assert_eq!(gate.check("use_skill", RiskTier::Interaction, &[]), Allow);
        }
    }

    #[test]
    fn a_page_read_is_never_remembered_but_a_search_is() {
        let mut gate = PermissionGate::new(AskEveryTime);
        assert_eq!(
            gate.remember("web_fetch", RiskTier::Network, None),
            Err(PermissionError::RememberNotAllowed("web_fetch".into()))
        );
        assert_eq!(
            gate.check("web_fetch", RiskTier::Network, &[]),
            GateDecision::RequireApproval
        );
        assert!(!can_remember("web_fetch", RiskTier::Network, None, false));
        assert!(can_remember("web_search", RiskTier::Network, None, false));
        gate.remember("web_search", RiskTier::Network, None)
            .unwrap();
        assert_eq!(
            gate.check("web_search", RiskTier::Network, &[]),
            GateDecision::Allow
        );
        assert_eq!(
            gate.check("web_fetch", RiskTier::Network, &[]),
            GateDecision::RequireApproval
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
    fn blast_radius_pauses_after_the_threshold_and_resumes_on_approval() {
        let mut gate = PermissionGate::new(AskToMakeChanges);
        gate.remember("write_file", RiskTier::Write, None).unwrap();
        let paths = [PathBuf::from("/g/a.txt")];

        for i in 0..BULK_PAUSE_THRESHOLD {
            assert_eq!(
                gate.check("write_file", RiskTier::Write, &paths),
                Allow,
                "mutation {i} is inside the budget"
            );
        }
        // The next mutation pauses, carrying the batch size for the card.
        let paused = GateDecision::PauseForReview {
            auto_approved: BULK_PAUSE_THRESHOLD,
        };
        assert_eq!(gate.check("write_file", RiskTier::Write, &paths), paused);
        // Asking again does not advance the count — a pause is not a leak.
        assert_eq!(gate.check("write_file", RiskTier::Write, &paths), paused);

        // One click resumes the rest of the run…
        gate.resume_bulk();
        assert_eq!(gate.check("write_file", RiskTier::Write, &paths), Allow);

        // …and the next run starts with a fresh budget, not a standing pass.
        gate.run_ended();
        for _ in 0..BULK_PAUSE_THRESHOLD {
            assert_eq!(gate.check("write_file", RiskTier::Write, &paths), Allow);
        }
        assert_eq!(gate.check("write_file", RiskTier::Write, &paths), paused);
    }

    #[test]
    fn reads_and_explicit_approvals_never_count_toward_the_pause() {
        let mut gate = PermissionGate::new(AskEveryTime);
        gate.remember("read_file", RiskTier::Read, None).unwrap();
        gate.remember("write_file", RiskTier::Write, None).unwrap();
        let paths = [PathBuf::from("/g/a.txt")];

        // Rule-covered reads are not mutations: no budget spent.
        for _ in 0..(BULK_PAUSE_THRESHOLD * 2) {
            assert_eq!(gate.check("read_file", RiskTier::Read, &paths), Allow);
        }
        // Un-remembered tools ask; the asking itself spends nothing.
        for _ in 0..(BULK_PAUSE_THRESHOLD * 2) {
            assert_eq!(
                gate.check("edit_file", RiskTier::Write, &paths),
                RequireApproval
            );
        }
        // The write rule still has its full budget after all of that.
        for _ in 0..BULK_PAUSE_THRESHOLD {
            assert_eq!(gate.check("write_file", RiskTier::Write, &paths), Allow);
        }
        assert_eq!(
            gate.check("write_file", RiskTier::Write, &paths),
            GateDecision::PauseForReview {
                auto_approved: BULK_PAUSE_THRESHOLD
            }
        );
    }

    #[test]
    fn web_actions_pause_after_the_threshold_and_resume_on_approval() {
        let mut gate = PermissionGate::new(AskToMakeChanges);
        for i in 0..WEB_PAUSE_THRESHOLD {
            assert_eq!(
                gate.check("web_search", RiskTier::Network, &[]),
                Allow,
                "web action {i} is inside the budget"
            );
        }
        let paused = GateDecision::PauseForReview {
            auto_approved: WEB_PAUSE_THRESHOLD,
        };
        assert_eq!(gate.check("web_fetch", RiskTier::Network, &[]), paused);
        // A declined card leaves the count where it is, so no call slips by.
        assert_eq!(gate.check("web_search", RiskTier::Network, &[]), paused);

        gate.resume_web();
        for _ in 0..(WEB_PAUSE_THRESHOLD * 2) {
            assert_eq!(gate.check("web_search", RiskTier::Network, &[]), Allow);
        }

        gate.run_ended();
        for _ in 0..WEB_PAUSE_THRESHOLD {
            assert_eq!(gate.check("web_search", RiskTier::Network, &[]), Allow);
        }
        assert_eq!(gate.check("web_search", RiskTier::Network, &[]), paused);
    }

    /// Approving more reading must not let remembered file changes run
    /// unchecked, and the other way round.
    #[test]
    fn approving_one_pause_never_lifts_the_other() {
        let paths = [PathBuf::from("/g/a.txt")];
        let exhausted = || {
            let mut gate = PermissionGate::new(AskToMakeChanges);
            gate.remember("write_file", RiskTier::Write, None).unwrap();
            for _ in 0..BULK_PAUSE_THRESHOLD {
                gate.check("write_file", RiskTier::Write, &paths);
            }
            for _ in 0..WEB_PAUSE_THRESHOLD {
                gate.check("web_search", RiskTier::Network, &[]);
            }
            gate
        };
        let web_paused = GateDecision::PauseForReview {
            auto_approved: WEB_PAUSE_THRESHOLD,
        };
        let writes_paused = GateDecision::PauseForReview {
            auto_approved: BULK_PAUSE_THRESHOLD,
        };

        let mut gate = exhausted();
        gate.resume_web();
        assert_eq!(gate.check("web_search", RiskTier::Network, &[]), Allow);
        assert_eq!(
            gate.check("write_file", RiskTier::Write, &paths),
            writes_paused
        );

        let mut gate = exhausted();
        gate.resume_bulk();
        assert_eq!(gate.check("write_file", RiskTier::Write, &paths), Allow);
        assert_eq!(gate.check("web_search", RiskTier::Network, &[]), web_paused);
    }

    #[test]
    fn a_web_action_the_user_is_asked_about_spends_nothing() {
        let mut gate = PermissionGate::new(AskEveryTime);
        for _ in 0..(WEB_PAUSE_THRESHOLD * 2) {
            assert_eq!(
                gate.check("web_search", RiskTier::Network, &[]),
                RequireApproval
            );
        }
        assert_eq!(gate.web_actions(), 0);
        // A search the user chose to always allow runs with no card, so it
        // does count.
        gate.remember("web_search", RiskTier::Network, None)
            .unwrap();
        for _ in 0..WEB_PAUSE_THRESHOLD {
            assert_eq!(gate.check("web_search", RiskTier::Network, &[]), Allow);
        }
        assert_eq!(
            gate.check("web_search", RiskTier::Network, &[]),
            GateDecision::PauseForReview {
                auto_approved: WEB_PAUSE_THRESHOLD
            }
        );
    }

    #[test]
    fn file_reads_never_count_as_web_actions() {
        let mut gate = PermissionGate::new(AskToMakeChanges);
        for _ in 0..(WEB_PAUSE_THRESHOLD * 2) {
            assert_eq!(gate.check("read_file", RiskTier::Read, &[]), Allow);
        }
        assert_eq!(gate.web_actions(), 0);
    }

    #[test]
    fn duplicate_rules_are_deduped() {
        let mut gate = PermissionGate::new(AskEveryTime);
        gate.remember("read_file", RiskTier::Read, None).unwrap();
        gate.remember("read_file", RiskTier::Read, None).unwrap();
        assert_eq!(gate.rules().len(), 1);
    }
}
