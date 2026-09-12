//! The files a task has changed, as its tools name them: one rule for
//! the list, whether it is built from the log on opening a task or grown
//! one announced change at a time while a run works.

use crate::storage::sessions::{SessionEntry, ToolResultStatus};
use crate::tools::{FileChange, ToolRegistry};

/// Apply one change to the list. A written path joins it once, in the
/// order first touched; a removed path leaves it, with anything beneath.
pub fn apply(list: &mut Vec<String>, change: &FileChange) {
    match change {
        FileChange::Written(path) => {
            if !list.iter().any(|p| p == path) {
                list.push(path.clone());
            }
        }
        FileChange::Removed(path) => {
            let under = format!("{path}/");
            list.retain(|p| p != path && !p.starts_with(&under));
        }
    }
}

/// The list as the log has it: every call the engine recorded as ok, in
/// log order, each matched to its own call within the step that made it —
/// the first unmatched call with that id and name, since models reuse ids.
pub fn from_log(entries: &[SessionEntry], registry: &ToolRegistry) -> Vec<String> {
    let mut list = Vec::new();
    let mut calls: Vec<(String, String, serde_json::Value)> = Vec::new();
    for entry in entries {
        match entry {
            SessionEntry::Assistant { tool_calls, .. } => {
                calls = tool_calls
                    .iter()
                    .map(|c| (c.id.clone(), c.name.clone(), c.arguments.clone()))
                    .collect();
            }
            SessionEntry::Tool {
                call_id,
                name,
                status,
                ..
            } => {
                let Some(at) = calls
                    .iter()
                    .position(|(id, n, _)| id == call_id && n == name)
                else {
                    continue;
                };
                let (_, _, args) = calls.remove(at);
                if *status != ToolResultStatus::Ok {
                    continue;
                }
                if let Some(tool) = registry.get(name) {
                    for change in tool.file_changes(&args) {
                        apply(&mut list, &change);
                    }
                }
            }
            _ => {}
        }
    }
    list
}

/// Whether a path is a folder right now: the list names files only, and a
/// moved folder is the one way a folder's path can reach it.
pub fn is_folder(path: &str) -> bool {
    std::path::Path::new(path).is_dir()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::ToolCall;
    use serde_json::json;

    fn step(id: &str, calls: Vec<(&str, &str, serde_json::Value)>) -> SessionEntry {
        SessionEntry::Assistant {
            id: id.into(),
            ts: 1,
            content: None,
            tool_calls: calls
                .into_iter()
                .map(|(id, name, arguments)| ToolCall {
                    id: id.into(),
                    name: name.into(),
                    arguments,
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

    fn result(call_id: &str, name: &str, status: ToolResultStatus) -> SessionEntry {
        SessionEntry::Tool {
            call_id: call_id.into(),
            ts: 0,
            name: name.into(),
            status,
            result: json!({}),
        }
    }

    #[test]
    fn a_written_path_joins_once_in_first_touched_order_and_a_removed_one_leaves_with_its_children()
    {
        let mut list = Vec::new();
        apply(&mut list, &FileChange::Written("/g/b.md".into()));
        apply(&mut list, &FileChange::Written("/g/a.md".into()));
        apply(&mut list, &FileChange::Written("/g/b.md".into()));
        apply(&mut list, &FileChange::Written("/g/sub/c.md".into()));
        apply(&mut list, &FileChange::Written("/g/subway.md".into()));
        assert_eq!(
            list,
            vec!["/g/b.md", "/g/a.md", "/g/sub/c.md", "/g/subway.md"]
        );
        apply(&mut list, &FileChange::Removed("/g/sub".into()));
        assert_eq!(list, vec!["/g/b.md", "/g/a.md", "/g/subway.md"]);
        apply(&mut list, &FileChange::Removed("/g/b.md".into()));
        assert_eq!(list, vec!["/g/a.md", "/g/subway.md"]);
    }

    #[test]
    fn the_log_yields_the_files_the_accepted_calls_left_changed() {
        let registry = ToolRegistry::standard();
        let entries = vec![
            step(
                "a1",
                vec![
                    (
                        "w1",
                        "write_file",
                        json!({"path": "/g/notes.md", "content": "v1"}),
                    ),
                    (
                        "w2",
                        "write_file",
                        json!({"path": "/g/draft.md", "content": "x"}),
                    ),
                    ("r1", "read_file", json!({"path": "/g/other.md"})),
                ],
            ),
            result("w1", "write_file", ToolResultStatus::Ok),
            result("w2", "write_file", ToolResultStatus::Error),
            result("r1", "read_file", ToolResultStatus::Ok),
            step(
                "a2",
                vec![(
                    "m1",
                    "move_path",
                    json!({"source": "/g/notes.md", "destination": "/g/renamed.md"}),
                )],
            ),
            result("m1", "move_path", ToolResultStatus::Ok),
            step(
                "a3",
                vec![(
                    "e1",
                    "edit_file",
                    json!({"path": "/g/renamed.md", "old_text": "v", "new_text": "w"}),
                )],
            ),
            result("e1", "edit_file", ToolResultStatus::Ok),
        ];
        assert_eq!(from_log(&entries, &registry), vec!["/g/renamed.md"]);

        let mut deleted = entries.clone();
        deleted.push(step(
            "a4",
            vec![(
                "d1",
                "delete_path",
                json!({"paths": ["/g/renamed.md"], "reason": "done"}),
            )],
        ));
        deleted.push(result("d1", "delete_path", ToolResultStatus::Ok));
        assert!(from_log(&deleted, &registry).is_empty());
    }

    #[test]
    fn a_reused_call_id_pairs_each_result_with_its_own_call_in_order() {
        let registry = ToolRegistry::standard();
        let entries = vec![
            step(
                "a1",
                vec![
                    (
                        "c",
                        "write_file",
                        json!({"path": "/g/one.md", "content": "1"}),
                    ),
                    (
                        "c",
                        "write_file",
                        json!({"path": "/g/two.md", "content": "2"}),
                    ),
                ],
            ),
            result("c", "write_file", ToolResultStatus::Error),
            result("c", "write_file", ToolResultStatus::Ok),
        ];
        assert_eq!(from_log(&entries, &registry), vec!["/g/two.md"]);
    }

    #[test]
    fn a_copy_keeps_its_source_and_the_shell_names_nothing() {
        let registry = ToolRegistry::standard();
        let entries = vec![
            step(
                "a1",
                vec![
                    (
                        "w1",
                        "write_file",
                        json!({"path": "/g/a.md", "content": "1"}),
                    ),
                    (
                        "m1",
                        "move_path",
                        json!({"source": "/g/a.md", "destination": "/g/b.md", "copy": true}),
                    ),
                    (
                        "s1",
                        "run_command",
                        json!({"command": "touch /g/c.md", "cwd": "/g"}),
                    ),
                ],
            ),
            result("w1", "write_file", ToolResultStatus::Ok),
            result("m1", "move_path", ToolResultStatus::Ok),
            result("s1", "run_command", ToolResultStatus::Ok),
        ];
        assert_eq!(from_log(&entries, &registry), vec!["/g/a.md", "/g/b.md"]);
    }
}
