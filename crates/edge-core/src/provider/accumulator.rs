//! Tolerant tool-call delta accumulator.
//!
//! Local OpenAI-compatible servers stream tool calls with real quirks:
//! missing `index`, ids only on the first fragment, `arguments` split
//! mid-JSON-token, multiple calls interleaved by index. This accumulator
//! merges fragments into slots and only finalizes calls whose arguments
//! parse as JSON.

use crate::protocol::ToolCall;

/// One incoming fragment (already deserialized from the wire chunk).
#[derive(Debug, Clone, Default)]
pub struct DeltaToolCall {
    pub index: Option<u32>,
    pub id: Option<String>,
    pub name: Option<String>,
    pub arguments: Option<String>,
}

#[derive(Debug, Default)]
struct Slot {
    index: Option<u32>,
    id: Option<String>,
    name: Option<String>,
    args: String,
}

#[derive(Debug, Default)]
pub struct ToolCallAccumulator {
    slots: Vec<Slot>,
}

impl ToolCallAccumulator {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    pub fn push(&mut self, delta: DeltaToolCall) {
        let slot = self.slot_for(&delta);
        if let Some(id) = delta.id {
            // Some servers resend the id; last non-empty one wins.
            if !id.is_empty() {
                slot.id = Some(id);
            }
        }
        if let Some(name) = delta.name
            && !name.is_empty()
        {
            match &mut slot.name {
                // Rare quirk: names streamed in pieces. Append only if
                // this fragment isn't a resend of the full name.
                Some(existing) if existing != &name => existing.push_str(&name),
                Some(_) => {}
                None => slot.name = Some(name),
            }
        }
        if let Some(args) = delta.arguments {
            slot.args.push_str(&args);
        }
    }

    fn slot_for(&mut self, delta: &DeltaToolCall) -> &mut Slot {
        match delta.index {
            Some(idx) => {
                if let Some(pos) = self.slots.iter().position(|s| s.index == Some(idx)) {
                    &mut self.slots[pos]
                } else {
                    self.slots.push(Slot {
                        index: Some(idx),
                        ..Slot::default()
                    });
                    self.slots.last_mut().expect("just pushed")
                }
            }
            None => {
                // No index: an id we have already seen continues THAT call
                // (servers do resend ids), an unseen id starts a new one, and
                // an id-less fragment continues the most recent slot.
                match &delta.id {
                    Some(id) if !id.is_empty() => {
                        match self
                            .slots
                            .iter()
                            .position(|s| s.id.as_deref() == Some(id.as_str()))
                        {
                            Some(pos) => &mut self.slots[pos],
                            None => {
                                self.slots.push(Slot::default());
                                self.slots.last_mut().expect("just pushed")
                            }
                        }
                    }
                    _ => {
                        if self.slots.is_empty() {
                            self.slots.push(Slot::default());
                        }
                        self.slots.last_mut().expect("at least one slot")
                    }
                }
            }
        }
    }

    /// Finalize: every slot must have a name and JSON-parseable arguments
    /// (empty arguments count as `{}`). Missing ids are synthesized.
    pub fn finish(self) -> Result<Vec<ToolCall>, String> {
        let mut out = Vec::with_capacity(self.slots.len());
        for (i, slot) in self.slots.into_iter().enumerate() {
            let name = slot
                .name
                .filter(|n| !n.is_empty())
                .ok_or_else(|| format!("tool call #{i} has no function name"))?;
            let arguments: serde_json::Value = if slot.args.trim().is_empty() {
                serde_json::json!({})
            } else {
                serde_json::from_str(&slot.args).map_err(|e| {
                    format!(
                        "tool call '{name}' has unparseable arguments ({e}): {}",
                        slot.args
                    )
                })?
            };
            // A synthesized id must be unique for the whole session, not just
            // this turn: replay keys tool results by call id across the entire
            // log, so a per-turn counter would make turn 2's `call_0` look
            // already-answered by turn 1's.
            let id = slot
                .id
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| format!("call_{}_{i}", ulid::Ulid::new()));
            out.push(ToolCall {
                id,
                name,
                arguments,
            });
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn d(
        index: Option<u32>,
        id: Option<&str>,
        name: Option<&str>,
        args: Option<&str>,
    ) -> DeltaToolCall {
        DeltaToolCall {
            index,
            id: id.map(String::from),
            name: name.map(String::from),
            arguments: args.map(String::from),
        }
    }

    #[test]
    fn well_formed_split_arguments() {
        let mut acc = ToolCallAccumulator::new();
        acc.push(d(
            Some(0),
            Some("call_1"),
            Some("write_file"),
            Some("{\"path\":\"/g/a"),
        ));
        acc.push(d(Some(0), None, None, Some(".txt\",\"content\":\"hi\"}")));
        let calls = acc.finish().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].id, "call_1");
        assert_eq!(calls[0].name, "write_file");
        assert_eq!(
            calls[0].arguments,
            json!({"path": "/g/a.txt", "content": "hi"})
        );
    }

    #[test]
    fn quirky_no_index_id_first_only_three_way_split() {
        let mut acc = ToolCallAccumulator::new();
        acc.push(d(None, Some("abc"), Some("read_file"), Some("{\"pa")));
        acc.push(d(None, None, None, Some("th\":\"/g/repo")));
        acc.push(d(None, None, None, Some("rt.md\"}")));
        let calls = acc.finish().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].id, "abc");
        assert_eq!(calls[0].arguments, json!({"path": "/g/report.md"}));
    }

    #[test]
    fn two_calls_interleaved_by_index() {
        let mut acc = ToolCallAccumulator::new();
        acc.push(d(Some(0), Some("a"), Some("read_file"), Some("")));
        acc.push(d(Some(1), Some("b"), Some("list_dir"), Some("")));
        acc.push(d(Some(0), None, None, Some("{\"path\":\"/g/x\"}")));
        acc.push(d(Some(1), None, None, Some("{\"path\":\"/g\"}")));
        let calls = acc.finish().unwrap();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].name, "read_file");
        assert_eq!(calls[1].name, "list_dir");
        assert_eq!(calls[1].arguments, json!({"path": "/g"}));
    }

    #[test]
    fn two_calls_without_index_separated_by_fresh_ids() {
        let mut acc = ToolCallAccumulator::new();
        acc.push(d(
            None,
            Some("a"),
            Some("read_file"),
            Some("{\"path\":\"/g/1\"}"),
        ));
        acc.push(d(
            None,
            Some("b"),
            Some("read_file"),
            Some("{\"path\":\"/g/2\"}"),
        ));
        let calls = acc.finish().unwrap();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].arguments, json!({"path": "/g/1"}));
        assert_eq!(calls[1].arguments, json!({"path": "/g/2"}));
    }

    #[test]
    fn missing_id_is_synthesized_and_empty_args_become_object() {
        let mut acc = ToolCallAccumulator::new();
        acc.push(d(Some(0), None, Some("list_dir"), None));
        let calls = acc.finish().unwrap();
        assert!(calls[0].id.starts_with("call_"));
        assert_eq!(calls[0].arguments, json!({}));
    }

    /// Synthesized ids must not repeat across turns: replay keys tool
    /// results by call id over the whole session log, so a reused id makes a
    /// later pending call look already-answered.
    #[test]
    fn synthesized_ids_are_unique_across_turns() {
        let mut ids = std::collections::HashSet::new();
        for _ in 0..50 {
            let mut acc = ToolCallAccumulator::new();
            acc.push(d(Some(0), None, Some("list_dir"), Some("{}")));
            acc.push(d(Some(1), None, Some("read_file"), Some("{}")));
            for c in acc.finish().unwrap() {
                assert!(
                    ids.insert(c.id.clone()),
                    "duplicate synthesized id: {}",
                    c.id
                );
            }
        }
    }

    /// A fragment that resends an EARLIER call's id continues that call, not
    /// whichever slot happens to be last.
    #[test]
    fn resent_id_without_index_routes_to_its_own_slot() {
        let mut acc = ToolCallAccumulator::new();
        acc.push(d(
            None,
            Some("a"),
            Some("write_file"),
            Some("{\"path\":\"/g/a\""),
        ));
        acc.push(d(
            None,
            Some("b"),
            Some("list_dir"),
            Some("{\"path\":\"/g\"}"),
        ));
        // Continuation of call "a", arriving after "b" started.
        acc.push(d(None, Some("a"), None, Some(",\"content\":\"hi\"}")));
        let calls = acc.finish().unwrap();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].id, "a");
        assert_eq!(calls[0].arguments, json!({"path": "/g/a", "content": "hi"}));
        assert_eq!(calls[1].id, "b");
        assert_eq!(calls[1].arguments, json!({"path": "/g"}));
    }

    #[test]
    fn unparseable_arguments_error_names_the_tool() {
        let mut acc = ToolCallAccumulator::new();
        acc.push(d(
            Some(0),
            Some("x"),
            Some("write_file"),
            Some("{\"path\": /not/json"),
        ));
        let err = acc.finish().unwrap_err();
        assert!(err.contains("write_file"));
    }

    #[test]
    fn missing_name_errors() {
        let mut acc = ToolCallAccumulator::new();
        acc.push(d(Some(0), Some("x"), None, Some("{}")));
        assert!(acc.finish().is_err());
    }
}
