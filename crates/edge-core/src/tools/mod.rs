//! The tool layer: trait, registry, and the built-in tool set.
//!
//! Execution discipline: a tool NEVER touches a path that didn't come out of
//! [`PathGuard`]; tool failures become structured error results the model
//! can read — they never abort the run.

pub mod document;
pub mod fs;
pub mod interaction;
pub mod offer;
mod office_file;
pub mod pdf;
pub mod shell;
pub mod skills;
pub mod slides;
pub mod spreadsheet;
pub mod trash;
pub mod web;
pub mod word;

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::Value;
use thiserror::Error;

use crate::office::pdf::Pdf;
use crate::permission::RiskTier;
use crate::protocol::ToolDef;
use crate::sandbox::backup::BackupStore;
use crate::sandbox::{PathGuard, SandboxError, Trasher};

#[derive(Debug, Error)]
pub enum ToolError {
    #[error("invalid arguments: {0}")]
    InvalidArgs(String),
    #[error(transparent)]
    Sandbox(#[from] SandboxError),
    #[error("io error: {0}")]
    Io(String),
    #[error("{0}")]
    Failed(String),
    #[error("{0}")]
    KeyRejected(String),
}

impl ToolError {
    /// Shape a failure as the JSON tool result the model sees.
    pub fn to_result_value(&self) -> Value {
        let kind = match self {
            ToolError::InvalidArgs(_) => "invalid_arguments",
            ToolError::Sandbox(_) => "outside_working_folders",
            ToolError::Io(_) => "io_error",
            ToolError::Failed(_) => "failed",
            ToolError::KeyRejected(_) => "key_rejected",
        };
        serde_json::json!({"error": {"type": kind, "message": self.to_string()}})
    }
}

/// Shared context handed to every tool execution.
pub struct ToolCtx {
    pub guard: PathGuard,
    pub trasher: Arc<dyn Trasher>,
    /// Session-scoped clone-before-first-mutation store. The *runtime*
    /// takes the backup before a mutating call runs or is asked about;
    /// tools never write to it themselves.
    pub backup: Arc<BackupStore>,
    /// App-owned scratch space; shell commands get it as TMPDIR so their
    /// temp files stay inside the sandbox's writable set.
    pub tmp_dir: std::path::PathBuf,
    /// The platform's PDF reader, supplied by the shell; the engine has
    /// no PDF parser of its own.
    pub pdf: Arc<dyn Pdf>,
}

/// Per-execution options the *runtime* decides — never the model.
#[derive(Debug, Clone, Default)]
pub struct ExecOpts {
    /// The user approved an escalation card: run without Seatbelt
    /// confinement. Only ever true on the explicit boundary-lift path;
    /// tools other than the shell ignore it.
    pub unconfined: bool,
}

/// What a successful call leaves behind, for the list of files a task
/// changed: a path now holding content the task wrote (a file created
/// or edited, a move's destination), or a path the task took away (a
/// deletion, a move's source). Raw paths, as the model gave them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileChange {
    Written(String),
    Removed(String),
    /// A rename or move: what the list held under `from` now lives under
    /// `to`, and a thing the task had not written is listed at `to`.
    Moved {
        from: String,
        to: String,
    },
}

#[async_trait]
pub trait Tool: Send + Sync {
    fn name(&self) -> &'static str;
    fn def(&self) -> ToolDef;
    /// The tool's baseline risk tier.
    fn tier(&self) -> RiskTier;
    /// The tier for one specific call. A few tools are riskier with certain
    /// arguments (a `move_path` that replaces an existing file destroys data
    /// and so must be gated like a deletion); the gate and the approval card
    /// both use this, never the baseline.
    fn tier_for(&self, _args: &Value) -> RiskTier {
        self.tier()
    }
    /// Raw path-like argument values, for permission-scope matching and the
    /// approval card. Best effort; unresolved paths just don't match scoped
    /// remember-rules (safe default: approval required).
    fn arg_paths(&self, _args: &Value) -> Vec<String> {
        Vec::new()
    }
    /// Raw paths whose *current content* this call would replace — what the
    /// runtime must back up before execution. Distinct from `arg_paths`:
    /// reads and creations appear there but must never trigger a backup.
    /// (Deletion is absent by design — `delete_path` goes to the Trash,
    /// which is already the recovery copy.)
    fn mutation_targets(&self, _args: &Value) -> Vec<String> {
        Vec::new()
    }
    /// What a successful call of this tool leaves changed, in the order
    /// it changes them, for the list of what the task changed. By default
    /// the paths it would overwrite ([`Tool::mutation_targets`]), written;
    /// a tool that moves or removes says so itself. Tools that cannot say
    /// which files they touched — the shell — declare no targets and so
    /// name none: the list holds only what the engine can vouch for.
    fn file_changes(&self, args: &Value) -> Vec<FileChange> {
        self.mutation_targets(args)
            .into_iter()
            .map(FileChange::Written)
            .collect()
    }
    /// What this call would send to the Trash — raw paths plus the model's
    /// stated reason — for the destructive card to itemise. `None` for
    /// tools that trash nothing, and for a call that proposes nothing (an
    /// overwriting move onto a destination that is not there). The runtime
    /// resolves and stats the paths off the async worker when it makes
    /// the card ([`trash::describe`]), so the card can say "file · 12 KB"
    /// or "folder · 38 items" instead of a bare path. `guard` is for the
    /// one existence look a tool may need; this runs on the caller's
    /// thread, so keep it to a stat.
    fn trash_proposal(&self, _args: &Value, _guard: &PathGuard) -> Option<trash::TrashProposal> {
        None
    }
    /// The raw path whose ENTIRE contents this call would replace with
    /// content the model composed, rather than with a change derived from
    /// the file as it is now. `None` for everything else, including
    /// targeted edits: those match against the live text and fail loudly
    /// when it has moved on, so they need no help.
    ///
    /// The runtime refuses such a call when the file on disk is no longer
    /// the one the assistant last saw whole — see [`crate::digest`].
    ///
    /// Keyed on the PATH argument alone, deliberately: a call whose other
    /// arguments are malformed is still a call at this path, and narrowing
    /// the rule to well-formed calls would let a malformed one past every
    /// check on its way to being rejected (nineteenth round).
    fn overwrites_whole_file(&self, _args: &Value) -> Option<String> {
        None
    }
    /// The exact bytes [`Tool::overwrites_whole_file`] would put there,
    /// when the call is well-formed enough to say. Borrowed from the
    /// arguments: the three sites that ask only read it, and the body can
    /// be megabytes.
    ///
    /// Used to recognise a write that has ALREADY happened — after a crash
    /// between an approval and its result, a file holding exactly these
    /// bytes is this call's own output, not something to protect from it.
    fn whole_file_content<'a>(&self, _args: &'a Value) -> Option<&'a str> {
        None
    }
    /// True when a successful run of this call always leaves a file at its
    /// mutation target.
    ///
    /// Asked in ONE place: the crash window, where a decision is on disk
    /// and the call's result is not, so the tool may or may not have run.
    /// A target that holds no file is then proof this call did not run —
    /// but only for a tool that would have left one. `false` is the
    /// "cannot say" answer: a shell command may do anything, including
    /// nothing.
    ///
    /// It lives on the trait because the question is about the TOOL, not
    /// about the shape of its arguments. Answering it inside a
    /// whole-file-write-only check left every other mutating tool
    /// recording a permanent "no backup was taken here" against a path it
    /// had never touched (twenty-second round).
    fn run_leaves_a_file(&self) -> bool {
        false
    }
    /// True when the runtime must clone the granted folder subtrees before
    /// this call runs — shell children bypass PathGuard, and the tree clone
    /// is what closes that gap.
    fn clones_grant_tree(&self) -> bool {
        false
    }
    /// The file format this tool makes or changes, one of
    /// [`offer::FORMATS`]. Such a tool is sent to the model only once the
    /// task has turned to its format; `None` is sent on every request.
    fn format(&self) -> Option<&'static str> {
        None
    }
    /// One human line for the approval card ("Edit budget.xlsx").
    fn summarize(&self, args: &Value) -> String;
    /// The exact text this call would write, for the card to show whole,
    /// when the tool composes it itself rather than taking it verbatim from
    /// the arguments. `None` for everything else, and for a call too
    /// malformed to compose.
    fn preview(&self, _args: &Value) -> Option<String> {
        None
    }
    /// Why this call would certainly fail, found BEFORE any card or backup:
    /// arguments the tool refuses, a file it will not replace. The runtime
    /// records the error as the call's result and asks nothing, so a user
    /// never approves a call that cannot run. Everything checked here is
    /// checked again when the call runs.
    async fn check(&self, _args: &Value, _ctx: &ToolCtx) -> Result<(), ToolError> {
        Ok(())
    }
    /// A boundary this call cannot honor, discovered BEFORE the card is
    /// shown: `Some(reason)` routes the request to the escalation card,
    /// where approving lifts the boundary explicitly. `None` for tools
    /// with nothing to check.
    async fn preflight(&self, _args: &Value, _ctx: &ToolCtx) -> Option<String> {
        None
    }
    async fn execute(
        &self,
        args: Value,
        ctx: &ToolCtx,
        opts: &ExecOpts,
    ) -> Result<Value, ToolError>;
}

/// The argument carrying the model's sentence to the user on a card.
pub const REASON: &str = "reason";

/// A call's row when the app has no tool by that name: the name came from
/// the model and can be anything.
pub const UNKNOWN_ACTION: &str = "An action this app doesn't have";

/// A tool as the model is told of it. An action the user may be asked to
/// approve also takes the sentence that card shows; a call without one
/// still runs.
fn announced(tool: &dyn Tool) -> ToolDef {
    let mut def = tool.def();
    if matches!(
        tool.tier(),
        RiskTier::Write | RiskTier::Shell | RiskTier::Delete
    ) {
        if let Some(properties) = def.parameters["properties"].as_object_mut() {
            properties.insert(
                REASON.into(),
                serde_json::json!({
                    "type": "string",
                    "description": "One short sentence for the user, in plain words with no jargon, saying why this is needed. Example: Checking the word count of slow.md",
                }),
            );
        }
        if let Some(required) = def.parameters["required"].as_array_mut() {
            required.push(REASON.into());
        }
    }
    def
}

#[derive(Default)]
pub struct ToolRegistry {
    tools: HashMap<&'static str, Arc<dyn Tool>>,
    order: Vec<&'static str>,
}

impl ToolRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// The M1 core set: fs tools + the harness-intercepted interaction defs.
    pub fn standard() -> Self {
        let mut r = Self::new();
        r.register(Arc::new(fs::ReadFile));
        r.register(Arc::new(document::ReadDocument::default()));
        r.register(Arc::new(spreadsheet::CreateXlsx { engine: None }));
        r.register(Arc::new(spreadsheet::EditXlsx));
        r.register(Arc::new(word::CreateDocx { engine: None }));
        r.register(Arc::new(word::EditDocx));
        r.register(Arc::new(slides::CreatePptx { engine: None }));
        r.register(Arc::new(slides::EditPptx));
        r.register(Arc::new(pdf::CreatePdf));
        r.register(Arc::new(pdf::EditPdf));
        r.register(Arc::new(pdf::CombinePdf));
        r.register(Arc::new(fs::WriteFile));
        r.register(Arc::new(fs::EditFile));
        r.register(Arc::new(fs::ListDir));
        r.register(Arc::new(fs::GlobFiles));
        r.register(Arc::new(fs::SearchFiles));
        r.register(Arc::new(fs::MovePath));
        r.register(Arc::new(fs::DeletePath));
        r.register(Arc::new(shell::RunCommand));
        r.register(Arc::new(interaction::AskUser));
        r.register(Arc::new(interaction::UpdatePlan));
        r
    }

    pub fn register(&mut self, tool: Arc<dyn Tool>) {
        let name = tool.name();
        if self.tools.insert(name, tool).is_none() {
            self.order.push(name);
        }
    }

    pub fn get(&self, name: &str) -> Option<Arc<dyn Tool>> {
        self.tools.get(name).cloned()
    }

    /// Definitions in registration order (stable prompt/tool-array layout).
    pub fn defs(&self) -> Vec<ToolDef> {
        self.order
            .iter()
            .filter_map(|n| self.tools.get(n))
            .map(|t| announced(t.as_ref()))
            .collect()
    }

    /// Definitions for one request, in registration order. A tool with a
    /// [`Tool::format`] is held back until the log shows the task has
    /// turned to that format, and only while the format's skill is among
    /// `skills`, the ones this request lists for the model: with no such
    /// skill to load, nothing would tell the model how to get the tool.
    pub fn offered(
        &self,
        entries: &[crate::storage::sessions::SessionEntry],
        skills: &[crate::skills::Skill],
    ) -> Vec<ToolDef> {
        let in_use = offer::formats_in_use(entries, |name| {
            self.tools.get(name).and_then(|t| t.format())
        });
        self.order
            .iter()
            .filter_map(|n| self.tools.get(n))
            .filter(|t| {
                t.format().is_none_or(|format| {
                    in_use.contains(&format) || !skills.iter().any(|s| s.name == format)
                })
            })
            .map(|t| announced(t.as_ref()))
            .collect()
    }

    /// Every tool a task's log can name, for wording its calls. Nothing in
    /// this registry ever runs.
    pub fn wording() -> Self {
        Self::standard()
            .with_skills(crate::skills::SkillDirs::default())
            .with_web(Arc::new(web::NoSearch))
    }

    /// What a call's row says.
    pub fn action_label(&self, call: &crate::protocol::ToolCall) -> String {
        self.get(&call.name).map_or_else(
            || UNKNOWN_ACTION.to_string(),
            |tool| tool.summarize(&call.arguments),
        )
    }

    /// Every step's row labels, by the step's id and the call's position:
    /// models reuse call ids, so an id cannot name a row.
    pub fn action_labels(
        &self,
        entries: &[crate::storage::sessions::SessionEntry],
    ) -> HashMap<String, Vec<String>> {
        entries
            .iter()
            .filter_map(|entry| match entry {
                crate::storage::sessions::SessionEntry::Assistant { id, tool_calls, .. }
                    if !tool_calls.is_empty() =>
                {
                    let labels = tool_calls.iter().map(|c| self.action_label(c)).collect();
                    Some((id.clone(), labels))
                }
                _ => None,
            })
            .collect()
    }

    pub fn names(&self) -> Vec<&'static str> {
        self.order.clone()
    }
}

/// Argument-extraction helpers shared by tool impls.
pub(crate) fn req_str<'a>(args: &'a Value, key: &str) -> Result<&'a str, ToolError> {
    args.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| ToolError::InvalidArgs(format!("'{key}' (string) is required")))
}

pub(crate) fn opt_u64(args: &Value, key: &str) -> Option<u64> {
    args.get(key).and_then(Value::as_u64)
}

pub(crate) fn opt_bool(args: &Value, key: &str, default: bool) -> bool {
    args.get(key).and_then(Value::as_bool).unwrap_or(default)
}

pub(crate) fn opt_str<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key).and_then(Value::as_str)
}

/// Added to an error about a list argument when the list came inside
/// quotes, as one piece of text. Small models send that, and an error
/// that only names the list reads as if nothing had been sent.
pub(crate) fn sent_as_text(arg: Option<&Value>) -> &'static str {
    match arg {
        Some(Value::String(_)) => {
            " It arrived as text: send the list itself, without quotes around it."
        }
        _ => "",
    }
}

/// Short display name for a path (approval card copy).
pub(crate) fn display_name(path: &str) -> &str {
    std::path::Path::new(path)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(path)
}

#[cfg(test)]
mod wording_tests {
    use super::*;
    use crate::protocol::{ToolCall, ToolDef};
    use crate::storage::sessions::SessionEntry;
    use serde_json::json;

    fn labelled(name: &str, arguments: Value) -> String {
        ToolRegistry::wording().action_label(&ToolCall {
            id: "c1".into(),
            name: name.into(),
            arguments,
        })
    }

    #[test]
    fn a_row_never_reads_as_a_tool_name_whichever_tools_the_task_had() {
        for name in ToolRegistry::wording().names() {
            let label = labelled(name, json!({}));
            assert_ne!(label, name, "{name}");
            assert!(!label.is_empty(), "{name}");
        }
        for (name, args, label) in [
            ("list_dir", json!({"path": "/g/reports"}), "List reports"),
            (
                "web_search",
                json!({"query": "tides"}),
                "Search the web for “tides”",
            ),
            (
                "web_fetch",
                json!({"url": "https://example.com"}),
                "Read https://example.com",
            ),
            ("use_skill", json!({"name": "pdf"}), "Load the pdf skill"),
        ] {
            assert_eq!(labelled(name, args), label);
        }
        assert_eq!(labelled("made_up", json!({})), UNKNOWN_ACTION);
    }

    #[test]
    fn each_step_s_labels_follow_its_calls_by_position_even_when_ids_repeat() {
        let call = |name: &str, path: &str| ToolCall {
            id: "same".into(),
            name: name.into(),
            arguments: json!({"path": path}),
        };
        let step = |id: &str, tool_calls: Vec<ToolCall>| SessionEntry::Assistant {
            id: id.into(),
            ts: 0,
            content: None,
            tool_calls,
            model: "m".into(),
            usage: None,
            stop: None,
            interrupted: false,
            answers_through: None,
            thinking: None,
            thinking_ms: None,
        };
        let labels = ToolRegistry::wording().action_labels(&[
            step(
                "a1",
                vec![call("read_file", "/g/a.md"), call("list_dir", "/g/b")],
            ),
            step("a2", Vec::new()),
        ]);
        assert_eq!(labels["a1"], ["Read a.md", "List b"]);
        assert!(!labels.contains_key("a2"));
    }

    #[test]
    fn only_actions_that_change_things_are_told_to_give_a_reason() {
        let registry = ToolRegistry::wording();
        let asks = |def: &ToolDef| {
            def.parameters["properties"].get(REASON).is_some()
                && def.parameters["required"]
                    .as_array()
                    .is_some_and(|r| r.iter().any(|f| f == REASON))
        };
        let defs = registry.defs();
        assert!(defs.iter().any(|d| d.name == "run_command" && asks(d)));
        assert!(defs.iter().any(|d| d.name == "delete_path" && asks(d)));
        for def in defs {
            let tier = registry.get(&def.name).unwrap().tier();
            let changes = matches!(tier, RiskTier::Write | RiskTier::Shell | RiskTier::Delete);
            assert_eq!(asks(&def), changes, "{}", def.name);
        }
    }
}
