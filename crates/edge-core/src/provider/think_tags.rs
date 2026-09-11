//! Inline `<think>` blocks in streamed content, split into reasoning and
//! prose. A tag may arrive split across deltas; a block may never close.

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Piece {
    Text(String),
    Thinking(String),
}

const OPEN: &str = "<think>";
const CLOSE: &str = "</think>";

#[derive(Debug, Default)]
pub struct ThinkTags {
    inside: bool,
    held: String,
    skip_ws: bool,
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
            if self.inside {
                match buf.find(CLOSE) {
                    Some(at) => {
                        self.push_thinking(&mut out, &buf[..at]);
                        buf.drain(..at + CLOSE.len());
                        self.inside = false;
                        self.skip_ws = true;
                    }
                    None => {
                        let cut = buf.len() - partial_tag_len(&buf, &[CLOSE]);
                        self.push_thinking(&mut out, &buf[..cut]);
                        self.held = buf[cut..].to_string();
                        return out;
                    }
                }
            } else {
                let open = buf.find(OPEN);
                let close = buf.find(CLOSE);
                match (open, close) {
                    (Some(o), c) if c.is_none_or(|c| o < c) => {
                        self.push_text(&mut out, &buf[..o]);
                        buf.drain(..o + OPEN.len());
                        self.inside = true;
                    }
                    (_, Some(c)) => {
                        self.push_text(&mut out, &buf[..c]);
                        buf.drain(..c + CLOSE.len());
                        self.skip_ws = true;
                    }
                    _ => {
                        let cut = buf.len() - partial_tag_len(&buf, &[OPEN, CLOSE]);
                        self.push_text(&mut out, &buf[..cut]);
                        self.held = buf[cut..].to_string();
                        return out;
                    }
                }
            }
        }
    }

    /// End of stream: whatever was held back is text or reasoning by the
    /// state it was held in.
    pub fn flush(&mut self) -> Vec<Piece> {
        let held = std::mem::take(&mut self.held);
        let mut out = Vec::new();
        if self.inside {
            self.push_thinking(&mut out, &held);
        } else {
            self.push_text(&mut out, &held);
        }
        out
    }

    fn push_text(&mut self, out: &mut Vec<Piece>, text: &str) {
        let text = if self.skip_ws {
            text.trim_start()
        } else {
            text
        };
        if text.is_empty() {
            return;
        }
        self.skip_ws = false;
        out.push(Piece::Text(text.to_string()));
    }

    fn push_thinking(&mut self, out: &mut Vec<Piece>, text: &str) {
        if !text.is_empty() {
            out.push(Piece::Thinking(text.to_string()));
        }
    }
}

/// How many trailing bytes of `buf` could be the start of one of `tags`.
fn partial_tag_len(buf: &str, tags: &[&str]) -> usize {
    let longest = tags.iter().map(|t| t.len()).max().unwrap_or(0);
    (1..longest)
        .rev()
        .filter(|n| buf.len() >= *n && buf.is_char_boundary(buf.len() - n))
        .find(|n| {
            let tail = &buf[buf.len() - n..];
            tags.iter().any(|t| t.starts_with(tail))
        })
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
    fn a_block_that_never_closes_is_all_thinking() {
        assert_eq!(
            joined(&run(&["<think>still ", "going"])),
            ("still going".into(), String::new())
        );
    }

    #[test]
    fn text_before_the_block_stays_text() {
        assert_eq!(
            joined(&run(&["Sure. <think>hmm</think> Done."])),
            ("hmm".into(), "Sure. Done.".into())
        );
    }

    #[test]
    fn two_blocks_both_route_to_thinking() {
        assert_eq!(
            joined(&run(&["<think>one</think>A<think>two</think>B"])),
            ("onetwo".into(), "AB".into())
        );
    }

    #[test]
    fn a_closing_tag_with_no_opening_is_dropped() {
        assert_eq!(
            joined(&run(&["thoughts</think>\n\nanswer"])),
            (String::new(), "thoughtsanswer".into())
        );
    }

    #[test]
    fn an_empty_block_leaves_no_text_and_only_whitespace_thinking() {
        let (thinking, text) = joined(&run(&["<think>\n\n</think>\n\nHi"]));
        assert_eq!(text, "Hi");
        assert!(thinking.trim().is_empty(), "{thinking:?}");
    }

    #[test]
    fn a_partial_tag_at_the_end_of_the_stream_is_text() {
        assert_eq!(
            run(&["a <th"]),
            vec![Piece::Text("a ".into()), Piece::Text("<th".into())]
        );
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
}
