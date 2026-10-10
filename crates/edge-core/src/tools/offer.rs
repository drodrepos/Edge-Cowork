//! Which tools a request carries. The tools that make and change Word
//! documents, workbooks, slide decks, and PDFs are most of the tool list
//! by size, so each format's tools are sent only once the task has
//! turned to that format. What says so is in the log, so a restart or a
//! branch sends the same tools.

use std::path::Path;

use serde_json::Value;

use super::document::READ_DOCUMENT;
use super::skills::USE_SKILL;
use crate::storage::sessions::SessionEntry;

/// Each is a file extension, the name of the bundled skill for it, and
/// what [`super::Tool::format`] answers.
pub const FORMATS: [&str; 4] = ["docx", "xlsx", "pptx", "pdf"];

/// The format a path's extension names, if it is one of [`FORMATS`].
pub fn format_of(path: &str) -> Option<&'static str> {
    let extension = Path::new(path).extension()?.to_str()?;
    FORMATS
        .into_iter()
        .find(|f| f.eq_ignore_ascii_case(extension))
}

/// The formats this task has turned to: the user's message named the
/// format's skill or mentioned its keywords, the model loaded the skill,
/// read a file of that format, or called one of the format's own tools
/// (`format_of_tool` answers [`super::Tool::format`] for a tool's name).
/// The last is a model acting on a refusal that named the tool: it gets
/// the definition it called without.
pub fn formats_in_use(
    entries: &[SessionEntry],
    format_of_tool: impl Fn(&str) -> Option<&'static str>,
) -> Vec<&'static str> {
    FORMATS
        .into_iter()
        .filter(|format| entries.iter().any(|e| turns_to(e, format, &format_of_tool)))
        .collect()
}

fn turns_to(
    entry: &SessionEntry,
    format: &str,
    format_of_tool: &impl Fn(&str) -> Option<&'static str>,
) -> bool {
    match entry {
        SessionEntry::User { skill_hints, .. } => skill_hints
            .named
            .iter()
            .chain(&skill_hints.mentioned)
            .any(|name| name == format),
        SessionEntry::Assistant { tool_calls, .. } => tool_calls.iter().any(|call| {
            let arg = |key: &str| call.arguments.get(key).and_then(Value::as_str);
            match call.name.as_str() {
                USE_SKILL => arg("name") == Some(format),
                READ_DOCUMENT => arg("path").and_then(format_of) == Some(format),
                name => format_of_tool(name) == Some(format),
            }
        }),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::ToolCall;
    use crate::storage::sessions::SkillHints;

    fn user(named: &[&str], mentioned: &[&str]) -> SessionEntry {
        let names = |n: &[&str]| n.iter().map(|s| s.to_string()).collect();
        SessionEntry::User {
            id: "u".into(),
            ts: 0,
            content: "hello".into(),
            queued: false,
            skill_hints: SkillHints {
                named: names(named),
                mentioned: names(mentioned),
            },
        }
    }

    fn calls(name: &str, arguments: Value) -> SessionEntry {
        SessionEntry::Assistant {
            id: "a".into(),
            ts: 0,
            content: None,
            tool_calls: vec![ToolCall {
                id: "c".into(),
                name: name.into(),
                arguments,
            }],
            model: "m".into(),
            usage: None,
            stop: None,
            interrupted: false,
            answers_through: None,
            thinking: None,
            thinking_ms: None,
        }
    }

    fn own(tool: &str) -> Option<&'static str> {
        crate::tools::ToolRegistry::standard()
            .get(tool)
            .and_then(|t| t.format())
    }

    /// Review of 2026-10-10: write_file on costs.xlsx is refused naming
    /// create_xlsx, the model calls it without its definition and fails,
    /// and the next request must carry the definition.
    #[test]
    fn calling_a_formats_own_tool_brings_it_in() {
        let log = [
            user(&[], &[]),
            calls("create_xlsx", serde_json::json!({"path": "/w/costs.xlsx"})),
        ];
        assert_eq!(formats_in_use(&log, own), ["xlsx"]);
        let log = [calls("combine_pdf", serde_json::json!({}))];
        assert_eq!(formats_in_use(&log, own), ["pdf"]);
    }

    #[test]
    fn a_task_that_never_turns_to_a_format_has_none_in_use() {
        let log = [
            user(&[], &["create-skill"]),
            calls("read_file", serde_json::json!({"path": "/w/notes.md"})),
            calls(READ_DOCUMENT, serde_json::json!({"path": "/w/figures.csv"})),
            calls(USE_SKILL, serde_json::json!({"name": "weekly-report"})),
        ];
        assert!(formats_in_use(&log, own).is_empty());
    }

    #[test]
    fn the_users_words_bring_a_format_in() {
        assert_eq!(formats_in_use(&[user(&[], &["xlsx"])], own), ["xlsx"]);
        assert_eq!(formats_in_use(&[user(&["pdf"], &[])], own), ["pdf"]);
    }

    #[test]
    fn loading_a_formats_skill_brings_it_in() {
        let log = [
            user(&[], &[]),
            calls(USE_SKILL, serde_json::json!({"name": "pptx"})),
        ];
        assert_eq!(formats_in_use(&log, own), ["pptx"]);
    }

    /// "Update the budget in my folder": the message names no format, and
    /// the model finds budget.xlsx by looking.
    #[test]
    fn reading_a_file_of_a_format_brings_it_in() {
        let log = [
            user(&[], &[]),
            calls(READ_DOCUMENT, serde_json::json!({"path": "/w/Budget.XLSX"})),
        ];
        assert_eq!(formats_in_use(&log, own), ["xlsx"]);
    }

    #[test]
    fn several_formats_come_in_a_fixed_order() {
        let log = [
            user(&[], &["pdf"]),
            calls(READ_DOCUMENT, serde_json::json!({"path": "/w/a.docx"})),
        ];
        assert_eq!(formats_in_use(&log, own), ["docx", "pdf"]);
    }
}
