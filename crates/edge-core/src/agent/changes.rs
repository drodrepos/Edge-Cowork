//! The files a task has changed, as its tools name them: one rule for
//! the list, whether it is built from the log on opening a task or grown
//! one announced change at a time while a run works.

use crate::storage::sessions::{SessionEntry, ToolResultStatus};
use crate::tools::{FileChange, ToolRegistry};

/// Apply one change to the list, and say whether the list changed. A
/// written path joins it once, in the order first touched; a removed
/// path leaves it, with anything beneath; a rename or move re-addresses
/// what the list held at or under the old path, and lists the new path
/// when nothing was — the task moved something it had not written.
/// Paths meet without their trailing slashes, so a folder removed as
/// "drafts/" takes "drafts/a.md" with it.
pub fn apply(list: &mut Vec<String>, change: &FileChange) -> bool {
    match change {
        FileChange::Written(path) => {
            let path = trimmed(path);
            if list.iter().any(|p| p == path) {
                return false;
            }
            list.push(path.to_string());
            true
        }
        FileChange::Removed(path) => {
            let path = trimmed(path);
            let under = format!("{path}/");
            let before = list.len();
            list.retain(|p| p != path && !p.starts_with(&under));
            list.len() != before
        }
        FileChange::Moved { from, to } => {
            let (from, to) = (trimmed(from), trimmed(to));
            let under = format!("{from}/");
            let mut moved = false;
            for p in list.iter_mut() {
                if p == from {
                    *p = to.to_string();
                    moved = true;
                } else if let Some(rest) = p.strip_prefix(&under) {
                    *p = format!("{to}/{rest}");
                    moved = true;
                }
            }
            if moved {
                let mut seen = std::collections::HashSet::new();
                list.retain(|p| seen.insert(p.clone()));
                true
            } else if list.iter().any(|p| p == to) {
                false
            } else {
                list.push(to.to_string());
                true
            }
        }
    }
}

/// A path without its trailing slashes; the root alone keeps its one.
fn trimmed(path: &str) -> &str {
    let t = path.trim_end_matches('/');
    if t.is_empty() { "/" } else { t }
}

/// What a log says its task changed.
#[derive(Debug, Default, PartialEq)]
pub struct LogChanges {
    /// Every file the task has left changed, first touched first.
    pub list: Vec<String>,
    /// The count of tool results in the log: the version a run stamps on
    /// each announcement of the list, so a view can tell a read taken
    /// before an announcement from one taken after.
    pub version: u64,
    /// Each finished reply that followed changes, by entry id, with the
    /// files changed since the finished reply before it.
    pub by_reply: Vec<(String, Vec<ReplyFile>)>,
}

/// One file a finished reply's turn left changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplyFile {
    pub path: String,
    /// Changed in an earlier turn that ended with no finished reply
    /// (stopped, or failed), and not again since: the user's next message
    /// began a new turn, and this reply is that turn's.
    pub earlier: bool,
}

/// True for the reply that closes a turn: one that makes no calls and
/// was not cut off, whether or not it has words (some models end a turn
/// silent). A step with calls is mid-turn.
fn finishes_turn(
    calls: &[crate::protocol::ToolCall],
    interrupted: bool,
    stop: Option<crate::protocol::StopReason>,
) -> bool {
    calls.is_empty() && !crate::storage::sessions::cut_off(interrupted, stop)
}

/// The changes as the log has them. The lists hold every call the engine
/// recorded as ok, in log order, each matched to its own call within the
/// step that made it — the first unmatched call with that id and name,
/// since models reuse ids.
pub fn from_log(entries: &[SessionEntry], registry: &ToolRegistry) -> LogChanges {
    let mut list = Vec::new();
    let mut version = 0;
    let mut by_reply = Vec::new();
    let mut since_reply = Vec::new();
    // Of `since_reply`, the files last changed before the newest message
    // that began a turn.
    let mut earlier: Vec<String> = Vec::new();
    let mut calls: Vec<&crate::protocol::ToolCall> = Vec::new();
    for entry in entries {
        match entry {
            SessionEntry::Assistant {
                id,
                tool_calls,
                interrupted,
                stop,
                ..
            } => {
                calls = tool_calls.iter().collect();
                if finishes_turn(tool_calls, *interrupted, *stop) && !since_reply.is_empty() {
                    let files = std::mem::take(&mut since_reply)
                        .into_iter()
                        .map(|path| ReplyFile {
                            earlier: earlier.contains(&path),
                            path,
                        })
                        .collect();
                    earlier.clear();
                    by_reply.push((id.clone(), files));
                }
            }
            // A message sent while nothing was running begins a turn; a
            // queued one joins the turn in flight.
            SessionEntry::User { queued: false, .. } => {
                earlier = since_reply.clone();
            }
            SessionEntry::Tool {
                call_id,
                name,
                status,
                ..
            } => {
                version += 1;
                let Some(at) = calls
                    .iter()
                    .position(|c| &c.id == call_id && &c.name == name)
                else {
                    continue;
                };
                let call = calls.remove(at);
                if *status != ToolResultStatus::Ok {
                    continue;
                }
                if let Some(tool) = registry.get(name) {
                    for change in tool.file_changes(&call.arguments) {
                        apply(&mut list, &change);
                        apply(&mut since_reply, &change);
                        // Whatever this turn touches is this turn's.
                        let touched = match &change {
                            FileChange::Written(p) | FileChange::Removed(p) => vec![p],
                            FileChange::Moved { from, to } => vec![from, to],
                        };
                        for path in touched {
                            let path = trimmed(path);
                            let under = format!("{path}/");
                            earlier.retain(|p| p != path && !p.starts_with(&under));
                        }
                    }
                }
            }
            _ => {}
        }
    }
    LogChanges {
        list,
        version,
        by_reply,
    }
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
        assert!(apply(&mut list, &FileChange::Written("/g/b.md".into())));
        apply(&mut list, &FileChange::Written("/g/a.md".into()));
        assert!(
            !apply(&mut list, &FileChange::Written("/g/b.md".into())),
            "a repeat write changes nothing"
        );
        assert!(
            !apply(&mut list, &FileChange::Removed("/g/never.md".into())),
            "removing what was never listed changes nothing"
        );
        apply(&mut list, &FileChange::Written("/g/sub/c.md".into()));
        apply(&mut list, &FileChange::Written("/g/subway.md".into()));
        assert_eq!(
            list,
            vec!["/g/b.md", "/g/a.md", "/g/sub/c.md", "/g/subway.md"]
        );
        assert!(apply(&mut list, &FileChange::Removed("/g/sub/".into())));
        assert_eq!(
            list,
            vec!["/g/b.md", "/g/a.md", "/g/subway.md"],
            "a folder removed with a trailing slash takes its files"
        );
        apply(&mut list, &FileChange::Written("/g/sub/d.md".into()));
        apply(&mut list, &FileChange::Removed("/g/sub".into()));
        assert_eq!(
            list,
            vec!["/g/b.md", "/g/a.md", "/g/subway.md"],
            "and so does one removed without it"
        );
        apply(&mut list, &FileChange::Written("/g/a.md/".into()));
        assert_eq!(list.len(), 3, "the spellings meet");
        apply(&mut list, &FileChange::Removed("/g/b.md".into()));
        assert_eq!(list, vec!["/g/a.md", "/g/subway.md"]);
        apply(&mut list, &FileChange::Written("/g/drafts/idea.md".into()));
        assert!(apply(
            &mut list,
            &FileChange::Moved {
                from: "/g/drafts".into(),
                to: "/g/notes".into(),
            },
        ));
        assert_eq!(
            list,
            vec!["/g/a.md", "/g/subway.md", "/g/notes/idea.md"],
            "a renamed folder re-addresses the file the task wrote under it"
        );
        apply(
            &mut list,
            &FileChange::Moved {
                from: "/g/notes/idea.md".into(),
                to: "/g/final.md".into(),
            },
        );
        assert_eq!(list, vec!["/g/a.md", "/g/subway.md", "/g/final.md"]);
        assert!(
            !apply(
                &mut list,
                &FileChange::Moved {
                    from: "/g/unlisted.md".into(),
                    to: "/g/final.md".into(),
                },
            ),
            "moving something unlisted onto a listed file changes nothing"
        );
        assert_eq!(list, vec!["/g/a.md", "/g/subway.md", "/g/final.md"]);
        assert!(apply(
            &mut list,
            &FileChange::Moved {
                from: "/g/old-folder/".into(),
                to: "/g/new-folder".into(),
            },
        ));
        assert_eq!(
            list.last().map(String::as_str),
            Some("/g/new-folder"),
            "moving something the task had not written lists the destination"
        );
        assert!(apply(
            &mut list,
            &FileChange::Moved {
                from: "/g/a.md".into(),
                to: "/g/subway.md".into(),
            },
        ));
        assert_eq!(
            list,
            vec!["/g/subway.md", "/g/final.md", "/g/new-folder"],
            "a move onto a listed file leaves it listed once"
        );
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
        let LogChanges { list, version, .. } = from_log(&entries, &registry);
        assert_eq!(list, vec!["/g/renamed.md"]);
        assert_eq!(version, 5, "every tool result counts, ok or not");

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
        let LogChanges { list, version, .. } = from_log(&deleted, &registry);
        assert!(list.is_empty());
        assert_eq!(version, 6);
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
        let LogChanges { list, version, .. } = from_log(&entries, &registry);
        assert_eq!(list, vec!["/g/two.md"]);
        assert_eq!(version, 2);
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
        let LogChanges { list, version, .. } = from_log(&entries, &registry);
        assert_eq!(list, vec!["/g/a.md", "/g/b.md"]);
        assert_eq!(version, 3);
    }

    fn reply(id: &str, text: &str) -> SessionEntry {
        let SessionEntry::Assistant {
            ts,
            tool_calls,
            model,
            usage,
            stop,
            interrupted,
            answers_through,
            thinking,
            thinking_ms,
            ..
        } = step(id, vec![])
        else {
            unreachable!()
        };
        SessionEntry::Assistant {
            id: id.into(),
            ts,
            content: (!text.is_empty()).then(|| text.to_string()),
            tool_calls,
            model,
            usage,
            stop,
            interrupted,
            answers_through,
            thinking,
            thinking_ms,
        }
    }

    fn files(paths: &[&str]) -> Vec<ReplyFile> {
        paths
            .iter()
            .map(|p| ReplyFile {
                path: p.to_string(),
                earlier: false,
            })
            .collect()
    }

    fn user(id: &str, queued: bool) -> SessionEntry {
        SessionEntry::User {
            id: id.into(),
            ts: 1,
            content: "a message".into(),
            queued,
            skill_hints: Default::default(),
        }
    }

    fn cut_off(id: &str, text: &str) -> SessionEntry {
        let mut entry = reply(id, text);
        if let SessionEntry::Assistant { interrupted, .. } = &mut entry {
            *interrupted = true;
        }
        entry
    }

    fn at_length_limit(id: &str, text: &str) -> SessionEntry {
        let mut entry = reply(id, text);
        if let SessionEntry::Assistant { stop, .. } = &mut entry {
            *stop = Some(crate::protocol::StopReason::Length);
        }
        entry
    }

    fn write(id: &str, call: &str, path: &str) -> [SessionEntry; 2] {
        [
            step(
                id,
                vec![(call, "write_file", json!({"path": path, "content": "x"}))],
            ),
            result(call, "write_file", ToolResultStatus::Ok),
        ]
    }

    #[test]
    fn each_finished_reply_takes_the_files_changed_since_the_one_before() {
        let registry = ToolRegistry::standard();
        let mut entries = Vec::new();
        entries.extend(write("a1", "w1", "/g/plan.md"));
        entries.extend(write("a2", "w2", "/g/budget.csv"));
        entries.extend(write("a3", "w3", "/g/plan.md"));
        entries.push(step(
            "a4",
            vec![(
                "m1",
                "move_path",
                json!({"source": "/g/budget.csv", "destination": "/g/costs.csv"}),
            )],
        ));
        entries.push(result("m1", "move_path", ToolResultStatus::Ok));
        entries.push(reply("r1", "Both files are ready."));
        entries.push(reply("r2", "Anything else?"));
        entries.extend(write("a5", "w4", "/g/plan.md"));
        entries.extend(write("a6", "w5", "/g/scrap.md"));
        entries.push(step(
            "a7",
            vec![(
                "d1",
                "delete_path",
                json!({"paths": ["/g/scrap.md"], "reason": "done"}),
            )],
        ));
        entries.push(result("d1", "delete_path", ToolResultStatus::Ok));

        let before = from_log(&entries, &registry);
        assert_eq!(
            before.by_reply,
            vec![("r1".to_string(), files(&["/g/plan.md", "/g/costs.csv"]))],
            "one entry per file, under its newest name; a reply after no change has none"
        );

        // A run that ended with no reply, a fragment cut off by Stop or a
        // dropped stream, and a reply the provider stopped at its length
        // limit (with words or without) leave the files for the next
        // finished reply.
        entries.push(cut_off("c1", "Now I'll update the bud"));
        entries.push(at_length_limit("c2", "The plan now covers every bed and"));
        entries.push(at_length_limit("c3", ""));
        assert_eq!(from_log(&entries, &registry).by_reply.len(), 1);
        entries.push(reply("r4", "Updated the plan."));
        let after = from_log(&entries, &registry);
        assert_eq!(after.by_reply.len(), 2);
        assert_eq!(
            after.by_reply[1],
            ("r4".to_string(), files(&["/g/plan.md"])),
            "a file changed again in a later turn is on that turn's reply too"
        );
    }

    #[test]
    fn a_turn_that_ends_without_words_still_closes_and_takes_its_files() {
        let registry = ToolRegistry::standard();
        let mut entries = vec![user("u1", false)];
        entries.extend(write("a1", "w1", "/g/plan.docx"));
        entries.push(reply("r1", ""));
        entries.push(user("u2", false));
        entries.extend(write("a2", "w2", "/g/budget.md"));
        entries.push(reply("r2", "The budget is ready."));
        assert_eq!(
            from_log(&entries, &registry).by_reply,
            vec![
                ("r1".to_string(), files(&["/g/plan.docx"])),
                ("r2".to_string(), files(&["/g/budget.md"])),
            ],
            "the silent turn finished: its file is its own, and not the next turn's"
        );
    }

    #[test]
    fn a_file_moved_onto_an_earlier_turns_path_is_the_new_turns() {
        let registry = ToolRegistry::standard();
        let mut entries = vec![user("u1", false)];
        entries.extend(write("a1", "w1", "/g/b.md"));
        entries.push(cut_off("c1", "Now the"));
        entries.push(user("u2", false));
        entries.extend(write("a2", "w2", "/g/a.md"));
        entries.push(step(
            "a3",
            vec![(
                "m1",
                "move_path",
                json!({"source": "/g/a.md", "destination": "/g/b.md", "overwrite": true}),
            )],
        ));
        entries.push(result("m1", "move_path", ToolResultStatus::Ok));
        entries.push(reply("r1", "Replaced."));
        assert_eq!(
            from_log(&entries, &registry).by_reply[0].1,
            files(&["/g/b.md"])
        );
    }

    #[test]
    fn a_file_from_a_turn_that_did_not_finish_is_marked_on_the_next_turns_reply() {
        let registry = ToolRegistry::standard();
        let earlier = |path: &str, earlier: bool| ReplyFile {
            path: path.into(),
            earlier,
        };

        // Stopped while the story was being written; the next message is
        // about something else.
        let mut entries = vec![user("u1", false)];
        entries.extend(write("a1", "w1", "/g/notes-a.md"));
        entries.extend(write("a2", "w2", "/g/draft.md"));
        entries.push(cut_off("c1", "Once upon a time, in a gard"));
        entries.push(user("u2", false));
        entries.extend(write("a3", "w3", "/g/draft.md"));
        entries.extend(write("a4", "w4", "/g/paris.md"));
        entries.push(reply("r1", "Paris."));
        assert_eq!(
            from_log(&entries, &registry).by_reply,
            vec![(
                "r1".to_string(),
                vec![
                    earlier("/g/notes-a.md", true),
                    earlier("/g/draft.md", false),
                    earlier("/g/paris.md", false),
                ]
            )],
            "a file the new turn changed again is the new turn's"
        );

        // The mark does not outlive the reply that showed it.
        entries.push(user("u3", false));
        entries.extend(write("a5", "w5", "/g/more.md"));
        entries.push(reply("r2", "Done."));
        assert_eq!(
            from_log(&entries, &registry).by_reply[1].1,
            vec![earlier("/g/more.md", false)]
        );

        // A message queued while the turn works joins that turn, and a
        // turn continued after a stop has no new message at all.
        let mut one_turn = vec![user("u1", false)];
        one_turn.extend(write("a1", "w1", "/g/plan.md"));
        one_turn.push(user("u2", true));
        one_turn.push(cut_off("c1", "Now the bud"));
        one_turn.extend(write("a2", "w2", "/g/budget.md"));
        one_turn.push(reply("r1", "Both are ready."));
        assert_eq!(
            from_log(&one_turn, &registry).by_reply[0].1,
            files(&["/g/plan.md", "/g/budget.md"])
        );
    }
}
