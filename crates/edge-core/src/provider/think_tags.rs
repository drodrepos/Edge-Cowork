//! Inline `<think>` blocks in streamed content, split into reasoning and
//! prose. A block is recognised only at the start of a step; a tag may
//! arrive split across deltas; a block may never close.

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Piece {
    Text(String),
    Thinking(String),
}

const OPEN: &str = "<think>";
const CLOSE: &str = "</think>";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Start,
    Inside,
    Prose { closer_open: bool },
}

#[derive(Debug)]
pub struct ThinkTags {
    phase: Phase,
    held: String,
    after_block: Option<String>,
}

impl Default for ThinkTags {
    fn default() -> Self {
        Self {
            phase: Phase::Start,
            held: String::new(),
            after_block: None,
        }
    }
}

impl ThinkTags {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn feed(&mut self, delta: &str) -> Vec<Piece> {
        let mut out = Vec::new();
        let mut buf = std::mem::take(&mut self.held);
        buf.push_str(delta);
        loop {
            match self.phase {
                Phase::Start => {
                    let body = buf.trim_start();
                    if body.is_empty() || (body.len() < OPEN.len() && OPEN.starts_with(body)) {
                        self.held = buf;
                        return out;
                    }
                    if let Some(rest) = body.strip_prefix(OPEN) {
                        buf = rest.to_string();
                        self.phase = Phase::Inside;
                    } else {
                        self.phase = Phase::Prose { closer_open: true };
                    }
                }
                Phase::Inside => match buf.find(CLOSE) {
                    Some(at) => {
                        self.push_thinking(&mut out, &buf[..at]);
                        buf.drain(..at + CLOSE.len());
                        self.phase = Phase::Prose { closer_open: false };
                        self.after_block = Some(String::new());
                    }
                    None => {
                        let cut = buf.len() - partial_tag_len(&buf, CLOSE);
                        self.push_thinking(&mut out, &buf[..cut]);
                        self.held = buf[cut..].to_string();
                        return out;
                    }
                },
                Phase::Prose { closer_open: true } => match (buf.find(OPEN), buf.find(CLOSE)) {
                    (Some(o), c) if c.is_none_or(|c| o < c) => {
                        self.phase = Phase::Prose { closer_open: false };
                    }
                    (_, Some(at)) => {
                        self.push_text(&mut out, &buf[..at]);
                        buf.drain(..at + CLOSE.len());
                        self.phase = Phase::Prose { closer_open: false };
                    }
                    _ => {
                        let cut = buf.len()
                            - partial_tag_len(&buf, OPEN).max(partial_tag_len(&buf, CLOSE));
                        self.push_text(&mut out, &buf[..cut]);
                        self.held = buf[cut..].to_string();
                        return out;
                    }
                },
                Phase::Prose { closer_open: false } => {
                    self.push_text(&mut out, &buf);
                    return out;
                }
            }
        }
    }

    /// End of stream: whatever was held back is reasoning inside a block
    /// that never closed, and text anywhere else.
    pub fn flush(&mut self) -> Vec<Piece> {
        let held = std::mem::take(&mut self.held);
        let mut out = Vec::new();
        match self.phase {
            Phase::Inside => self.push_thinking(&mut out, &held),
            Phase::Start | Phase::Prose { .. } => {
                self.phase = Phase::Prose { closer_open: false };
                self.push_text(&mut out, &held);
            }
        }
        out
    }

    fn push_text(&mut self, out: &mut Vec<Piece>, text: &str) {
        let text = match self.after_block.take() {
            None => text.to_string(),
            Some(mut pending) => {
                pending.push_str(text);
                match pending.find(|c: char| !c.is_whitespace()) {
                    None => {
                        self.after_block = Some(pending);
                        return;
                    }
                    Some(at) => {
                        let cut = pending[..at].rfind('\n').map_or(0, |n| n + 1);
                        pending[cut..].to_string()
                    }
                }
            }
        };
        if !text.is_empty() {
            out.push(Piece::Text(text));
        }
    }

    fn push_thinking(&mut self, out: &mut Vec<Piece>, text: &str) {
        if !text.is_empty() {
            out.push(Piece::Thinking(text.to_string()));
        }
    }
}

/// How many trailing bytes of `buf` could be the start of `tag`.
fn partial_tag_len(buf: &str, tag: &str) -> usize {
    (1..tag.len())
        .rev()
        .filter(|n| buf.len() >= *n && buf.is_char_boundary(buf.len() - n))
        .find(|n| tag.starts_with(&buf[buf.len() - n..]))
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(deltas: &[&str]) -> Vec<Piece> {
        let mut tags = ThinkTags::new();
        let mut out: Vec<Piece> = deltas.iter().flat_map(|d| tags.feed(d)).collect();
        out.extend(tags.flush());
        out
    }

    fn joined(pieces: &[Piece]) -> (String, String) {
        let mut thinking = String::new();
        let mut text = String::new();
        for p in pieces {
            match p {
                Piece::Thinking(t) => thinking.push_str(t),
                Piece::Text(t) => text.push_str(t),
            }
        }
        (thinking, text)
    }

    #[test]
    fn plain_text_passes_through_including_bare_angle_brackets() {
        assert_eq!(
            joined(&run(&["a < b, ", "c <", " d"])),
            (String::new(), "a < b, c < d".into())
        );
    }

    #[test]
    fn a_block_splits_the_same_way_wherever_the_deltas_cut() {
        let whole = "<think>Plan it — twice.</think>\n\nHere you go.";
        for cut in 0..=whole.len() {
            if !whole.is_char_boundary(cut) {
                continue;
            }
            let (a, b) = whole.split_at(cut);
            assert_eq!(
                joined(&run(&[a, b])),
                ("Plan it — twice.".into(), "Here you go.".into()),
                "cut at {cut}"
            );
        }
    }

    #[test]
    fn whitespace_before_the_opening_tag_still_starts_the_block() {
        assert_eq!(
            joined(&run(&[" \n", "<thi", "nk>x</think>y"])),
            ("x".into(), "y".into())
        );
    }

    #[test]
    fn a_block_that_never_closes_is_all_thinking() {
        assert_eq!(
            joined(&run(&["<think>still ", "going"])),
            ("still going".into(), String::new())
        );
    }

    #[test]
    fn an_opening_tag_after_prose_is_text() {
        assert_eq!(
            joined(&run(&[
                "You look for the opening <think> marker ",
                "and drop the rest."
            ])),
            (
                String::new(),
                "You look for the opening <think> marker and drop the rest.".into()
            )
        );
    }

    #[test]
    fn prose_that_opens_a_literal_tag_keeps_its_closer() {
        let whole = "the text between <think> and </think> is the reasoning.";
        for cut in 0..=whole.len() {
            let (a, b) = whole.split_at(cut);
            assert_eq!(
                joined(&run(&[a, b])),
                (String::new(), whole.into()),
                "cut at {cut}"
            );
        }
    }

    #[test]
    fn a_second_block_in_the_same_step_is_text() {
        assert_eq!(
            joined(&run(&["<think>one</think>A<think>two</think>B"])),
            ("one".into(), "A<think>two</think>B".into())
        );
    }

    #[test]
    fn a_closing_tag_with_no_opening_is_dropped_and_its_paragraph_break_kept() {
        assert_eq!(
            joined(&run(&[
                "so the answer is 42.</thi",
                "nk>\n\nHere is the answer."
            ])),
            (
                String::new(),
                "so the answer is 42.\n\nHere is the answer.".into()
            )
        );
    }

    #[test]
    fn an_empty_block_leaves_no_text_and_only_whitespace_thinking() {
        let (thinking, text) = joined(&run(&["<think>\n\n</think>\n\nHi"]));
        assert_eq!(text, "Hi");
        assert!(thinking.trim().is_empty(), "{thinking:?}");
    }

    #[test]
    fn blank_lines_after_a_block_go_but_indentation_stays() {
        assert_eq!(
            joined(&run(&[
                "<think>x</think>\n",
                "\n  ",
                "  npm run build\n    npm test"
            ])),
            ("x".into(), "    npm run build\n    npm test".into())
        );
        assert_eq!(
            joined(&run(&["<think>x</think> Done."])),
            ("x".into(), " Done.".into())
        );
    }

    #[test]
    fn a_partial_tag_at_the_end_of_the_stream_is_text() {
        assert_eq!(joined(&run(&["a <th"])), (String::new(), "a <th".into()));
        assert_eq!(joined(&run(&["a </th"])), (String::new(), "a </th".into()));
    }

    #[test]
    fn a_stream_cut_inside_a_closing_tag_keeps_it_as_thinking() {
        assert_eq!(
            joined(&run(&["<think>x</thi"])),
            ("x</thi".into(), String::new())
        );
    }

    #[test]
    fn whitespace_inside_thinking_is_kept_between_deltas() {
        assert_eq!(
            joined(&run(&["<think>still", " ", "going</think>ok"])),
            ("still going".into(), "ok".into())
        );
    }

    #[test]
    fn nothing_is_held_back_once_the_block_has_closed() {
        let mut tags = ThinkTags::new();
        let mut out = tags.feed("<think>x</think>done <");
        out.extend(tags.feed("/th"));
        assert_eq!(joined(&out), ("x".into(), "done </th".into()));
    }
}
