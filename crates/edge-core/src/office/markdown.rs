//! The markdown a model writes for a new Word document, read into the
//! blocks the document engine builds: headings, paragraphs with bold,
//! italic, struck, code, and linked text, bullet and numbered lists,
//! quotes, code blocks, tables, pictures, rules, and page breaks. What
//! the document cannot hold — HTML, footnotes, a link to anything but a
//! web or mail address — is refused with the reason, before anything is
//! built.

use pulldown_cmark::{Alignment, Event, HeadingLevel, Options, Parser, Tag, TagEnd};

/// A line on its own that starts a new page.
pub const PAGE_BREAK: &str = "\\newpage";
/// Word's deepest list level.
const MAX_LIST_LEVEL: usize = 8;
const TAB: &str = "    ";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Style {
    Normal,
    Heading(u8),
    Quote,
    Code,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Run {
    Text {
        text: String,
        bold: bool,
        italic: bool,
        strike: bool,
        code: bool,
        link: Option<String>,
    },
    Break,
    /// A picture by the path the model gave, and its description.
    Image {
        src: String,
        alt: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ListItem {
    /// Which list, counted from 0 in the order lists open; every list,
    /// nested ones too, numbers on its own.
    pub list: usize,
    pub level: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Para {
    pub style: Style,
    pub item: Option<ListItem>,
    /// For a list item's second and later paragraphs: the level they
    /// line up under.
    pub indent: usize,
    pub runs: Vec<Run>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Block {
    Para(Para),
    Table {
        align: Vec<Option<&'static str>>,
        /// Rows of cells, each cell its runs; the first row is the header.
        rows: Vec<Vec<Vec<Run>>>,
    },
    PageBreak,
    Rule,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct List {
    pub ordered: bool,
    pub start: u64,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Doc {
    pub blocks: Vec<Block>,
    pub lists: Vec<List>,
}

impl Run {
    /// What the run reads back as.
    pub fn text(&self) -> &str {
        match self {
            Run::Text { text, .. } => text,
            Run::Break => "\n",
            Run::Image { .. } => "",
        }
    }
}

/// The text a run list reads back as.
pub fn runs_text(runs: &[Run]) -> String {
    runs.iter().map(Run::text).collect()
}

#[derive(Default)]
struct Format {
    bold: usize,
    italic: usize,
    strike: usize,
    link: Option<String>,
}

struct Table {
    align: Vec<Option<&'static str>>,
    rows: Vec<Vec<Vec<Run>>>,
    cell: Option<Vec<Run>>,
}

struct Open {
    list: usize,
    /// The item's first paragraph has been given its marker.
    marked: bool,
}

struct Reader {
    doc: Doc,
    problems: Vec<String>,
    cur: Option<Para>,
    heading: Option<u8>,
    format: Format,
    lists: Vec<Open>,
    quote: usize,
    table: Option<Table>,
    code: Option<String>,
    image: Option<(String, String)>,
}

fn problem_once(problems: &mut Vec<String>, text: String) {
    if !problems.contains(&text) {
        problems.push(text);
    }
}

fn web_link(url: &str) -> bool {
    let lower = url.trim().to_ascii_lowercase();
    ["http://", "https://", "mailto:"]
        .iter()
        .any(|p| lower.starts_with(p) && lower.len() > p.len())
}

fn is_line_break_html(html: &str) -> bool {
    let compact: String = html
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect::<String>()
        .to_ascii_lowercase();
    matches!(compact.as_str(), "<br>" | "<br/>")
}

impl Reader {
    fn new() -> Self {
        Self {
            doc: Doc::default(),
            problems: Vec::new(),
            cur: None,
            heading: None,
            format: Format::default(),
            lists: Vec::new(),
            quote: 0,
            table: None,
            code: None,
            image: None,
        }
    }

    fn problem(&mut self, text: impl Into<String>) {
        problem_once(&mut self.problems, text.into());
    }

    /// The paragraph inline content goes into, opened as its place in
    /// the document says: a heading, a list item's first paragraph, a
    /// later one lined up under it, or a quote.
    fn para(&mut self) -> &mut Para {
        if self.cur.is_none() {
            let level = self.lists.len().saturating_sub(1).min(MAX_LIST_LEVEL);
            let (item, indent) = match self.lists.last_mut() {
                Some(open) if self.heading.is_none() => {
                    if open.marked {
                        (None, level + 1)
                    } else {
                        open.marked = true;
                        (
                            Some(ListItem {
                                list: open.list,
                                level,
                            }),
                            0,
                        )
                    }
                }
                _ => (None, 0),
            };
            let style = match self.heading {
                Some(level) => Style::Heading(level),
                None if self.quote > 0 => Style::Quote,
                None => Style::Normal,
            };
            self.cur = Some(Para {
                style,
                item,
                indent,
                runs: Vec::new(),
            });
        }
        self.cur.as_mut().expect("opened above")
    }

    fn close_para(&mut self) {
        let Some(para) = self.cur.take() else {
            return;
        };
        let only_break = matches!(
            para.runs.as_slice(),
            [Run::Text { text, .. }] if text.trim() == PAGE_BREAK
        );
        if only_break && para.item.is_none() {
            self.doc.blocks.push(Block::PageBreak);
        } else {
            self.doc.blocks.push(Block::Para(para));
        }
    }

    fn push(&mut self, run: Run) {
        if let Some((_, alt)) = &mut self.image {
            alt.push_str(run.text());
            return;
        }
        let target = match &mut self.table {
            Some(Table {
                cell: Some(cell), ..
            }) => cell,
            _ => &mut self.para().runs,
        };
        if let (
            Some(Run::Text {
                text,
                bold,
                italic,
                strike,
                code,
                link,
            }),
            Run::Text {
                text: more,
                bold: b,
                italic: i,
                strike: s,
                code: c,
                link: l,
            },
        ) = (target.last_mut(), &run)
            && (*bold, *italic, *strike, *code, link.as_deref()) == (*b, *i, *s, *c, l.as_deref())
        {
            text.push_str(more);
            return;
        }
        target.push(run);
    }

    fn text(&mut self, text: &str, code: bool) {
        if let Some(block) = &mut self.code {
            block.push_str(text);
            return;
        }
        if text
            .chars()
            .any(|c| (c as u32) < 0x20 && !matches!(c, '\t' | '\n' | '\r'))
        {
            self.problem("the content holds a control character, which a document cannot hold");
            return;
        }
        let run = Run::Text {
            text: text.replace('\t', TAB).replace(['\r', '\n'], " "),
            bold: self.format.bold > 0,
            italic: self.format.italic > 0,
            strike: self.format.strike > 0,
            code,
            link: self.format.link.clone(),
        };
        self.push(run);
    }

    fn start(&mut self, tag: Tag) {
        match tag {
            Tag::Paragraph => {}
            Tag::Heading { level, .. } => {
                self.close_para();
                self.heading = Some(match level {
                    HeadingLevel::H1 => 1,
                    HeadingLevel::H2 => 2,
                    HeadingLevel::H3 => 3,
                    HeadingLevel::H4 => 4,
                    HeadingLevel::H5 => 5,
                    HeadingLevel::H6 => 6,
                });
            }
            Tag::BlockQuote(_) => {
                self.close_para();
                self.quote += 1;
            }
            Tag::CodeBlock(_) => {
                self.close_para();
                self.code = Some(String::new());
            }
            Tag::List(start) => {
                self.close_para();
                self.doc.lists.push(List {
                    ordered: start.is_some(),
                    start: start.unwrap_or(1).min(32_767),
                });
                self.lists.push(Open {
                    list: self.doc.lists.len() - 1,
                    marked: true,
                });
            }
            Tag::Item => {
                self.close_para();
                if let Some(open) = self.lists.last_mut() {
                    open.marked = false;
                }
            }
            Tag::Table(align) => {
                self.close_para();
                self.table = Some(Table {
                    align: align
                        .iter()
                        .map(|a| match a {
                            Alignment::None => None,
                            Alignment::Left => Some("left"),
                            Alignment::Center => Some("center"),
                            Alignment::Right => Some("right"),
                        })
                        .collect(),
                    rows: Vec::new(),
                    cell: None,
                });
            }
            Tag::TableHead | Tag::TableRow => {
                if let Some(t) = &mut self.table {
                    t.rows.push(Vec::new());
                }
            }
            Tag::TableCell => {
                if let Some(t) = &mut self.table {
                    t.cell = Some(Vec::new());
                }
            }
            Tag::Emphasis => self.format.italic += 1,
            Tag::Strong => self.format.bold += 1,
            Tag::Strikethrough => self.format.strike += 1,
            Tag::Link { dest_url, .. } => {
                if web_link(&dest_url) {
                    self.format.link = Some(dest_url.trim().to_string());
                } else {
                    self.problem(format!(
                        "the link to \"{dest_url}\": a link goes to a web address (https://…) or an email address (mailto:…); write other references as text"
                    ));
                }
            }
            Tag::Image { dest_url, .. } => {
                self.image = Some((percent_decoded(&dest_url), String::new()));
            }
            Tag::HtmlBlock => self.problem("HTML is not supported; write the content as markdown"),
            Tag::FootnoteDefinition(_) => self.problem(
                "footnotes are not supported; put the note in the text, or in a list at the end",
            ),
            _ => self.problem("the content uses markdown this document cannot hold"),
        }
    }

    fn end(&mut self, tag: TagEnd) {
        match tag {
            TagEnd::Paragraph => self.close_para(),
            TagEnd::Heading(_) => {
                // An empty heading still takes its place.
                self.para();
                self.close_para();
                self.heading = None;
            }
            TagEnd::BlockQuote(_) => {
                self.close_para();
                self.quote = self.quote.saturating_sub(1);
            }
            TagEnd::CodeBlock => {
                if let Some(code) = self.code.take() {
                    let mut runs = Vec::new();
                    for (i, line) in code.trim_end_matches('\n').split('\n').enumerate() {
                        if i > 0 {
                            runs.push(Run::Break);
                        }
                        if line
                            .chars()
                            .any(|c| (c as u32) < 0x20 && c != '\t' && c != '\r')
                        {
                            self.problem("the content holds a control character, which a document cannot hold");
                        }
                        let line = line.replace('\t', TAB).replace('\r', "");
                        if !line.is_empty() {
                            runs.push(Run::Text {
                                text: line,
                                bold: false,
                                italic: false,
                                strike: false,
                                code: true,
                                link: None,
                            });
                        }
                    }
                    self.doc.blocks.push(Block::Para(Para {
                        style: Style::Code,
                        item: None,
                        indent: self.lists.len().min(MAX_LIST_LEVEL + 1),
                        runs,
                    }));
                }
            }
            TagEnd::List(_) => {
                self.close_para();
                self.lists.pop();
            }
            TagEnd::Item => {
                // An item with nothing in it is still an item.
                if self.lists.last().is_some_and(|o| !o.marked) {
                    self.para();
                }
                self.close_para();
            }
            TagEnd::Table => {
                if let Some(t) = self.table.take() {
                    self.doc.blocks.push(Block::Table {
                        align: t.align,
                        rows: t.rows,
                    });
                }
            }
            TagEnd::TableCell => {
                if let Some(t) = &mut self.table
                    && let Some(cell) = t.cell.take()
                    && let Some(row) = t.rows.last_mut()
                {
                    row.push(cell);
                }
            }
            TagEnd::Emphasis => self.format.italic = self.format.italic.saturating_sub(1),
            TagEnd::Strong => self.format.bold = self.format.bold.saturating_sub(1),
            TagEnd::Strikethrough => self.format.strike = self.format.strike.saturating_sub(1),
            TagEnd::Link => self.format.link = None,
            TagEnd::Image => {
                if let Some((src, alt)) = self.image.take() {
                    self.push(Run::Image { src, alt });
                }
            }
            _ => {}
        }
    }
}

/// A picture's path as the model wrote it, with `%20` and the like
/// decoded; left as written when the decoded bytes are not text.
fn percent_decoded(src: &str) -> String {
    let bytes = src.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = |b: u8| (b as char).to_digit(16);
        match (
            bytes[i],
            bytes.get(i + 1).copied().and_then(hex),
            bytes.get(i + 2).copied().and_then(hex),
        ) {
            (b'%', Some(hi), Some(lo)) => {
                out.push((hi * 16 + lo) as u8);
                i += 3;
            }
            (b, _, _) => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8(out).unwrap_or_else(|_| src.to_string())
}

/// The text of every paragraph and table cell, code left out, where
/// markdown the parser did not take would show as written.
fn plain_texts(doc: &Doc) -> Vec<String> {
    let plain = |runs: &[Run]| -> String {
        runs.iter()
            .map(|r| match r {
                Run::Text { code: true, .. } => " ",
                r => r.text(),
            })
            .collect()
    };
    let mut out = Vec::new();
    for block in &doc.blocks {
        match block {
            Block::Para(p) if p.style != Style::Code => out.push(plain(&p.runs)),
            Block::Table { rows, .. } => out.extend(rows.iter().flatten().map(|c| plain(c))),
            _ => {}
        }
    }
    out
}

/// Markdown that would land in the document as its own characters: a
/// picture CommonMark did not take — a file name with spaces, or with
/// parentheses that do not pair up, needs angle brackets — and a page
/// break joined to a line of text.
fn left_as_text(text: &str, problems: &mut Vec<String>) {
    static OPENING: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"!\[([^\]]*)\]\(").expect("a fixed pattern")
    });
    for found in OPENING.captures_iter(text) {
        let whole = found.get(0).expect("the match");
        // The path runs to the parenthesis that closes the opening one,
        // pairs inside it counted, or to the end of the text.
        let rest = &text[whole.end()..];
        let mut depth = 0usize;
        let end = rest
            .char_indices()
            .find(|(_, c)| match c {
                '(' => {
                    depth += 1;
                    false
                }
                ')' if depth == 0 => true,
                ')' => {
                    depth -= 1;
                    false
                }
                _ => false,
            })
            .map_or(rest.len(), |(i, _)| i);
        let path = rest[..end].trim();
        let shown = &text[whole.start()..(whole.end() + end + 1).min(text.len())];
        problem_once(
            problems,
            format!(
                "the picture {shown} was not taken as a picture: put its file name in angle brackets, as ![{}](<{path}>)",
                &found[1]
            ),
        );
    }
    if text.contains(PAGE_BREAK) {
        problem_once(
            problems,
            format!(
                "{PAGE_BREAK} starts a new page only on a line of its own, with a blank line before and after it"
            ),
        );
    }
}

/// The document the markdown describes, or every reason it cannot be
/// built.
pub fn parse(markdown: &str) -> Result<Doc, Vec<String>> {
    let options =
        Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_FOOTNOTES;
    let mut r = Reader::new();
    for event in Parser::new_ext(markdown, options) {
        match event {
            Event::Start(tag) => r.start(tag),
            Event::End(tag) => r.end(tag),
            Event::Text(text) => r.text(&text, false),
            Event::Code(text) => r.text(&text, true),
            Event::SoftBreak => r.text(" ", false),
            Event::HardBreak => r.push(Run::Break),
            Event::Rule => {
                r.close_para();
                r.doc.blocks.push(Block::Rule);
            }
            Event::InlineHtml(html) | Event::Html(html) => {
                if is_line_break_html(&html) {
                    r.push(Run::Break);
                } else {
                    r.problem("HTML is not supported; write the content as markdown");
                }
            }
            Event::FootnoteReference(_) => r.problem(
                "footnotes are not supported; put the note in the text, or in a list at the end",
            ),
            _ => r.problem("the content uses markdown this document cannot hold"),
        }
    }
    r.close_para();
    for text in plain_texts(&r.doc) {
        left_as_text(&text, &mut r.problems);
    }
    if r.problems.is_empty() {
        Ok(r.doc)
    } else {
        Err(r.problems)
    }
}

/// A line of slide text: bold, italic, struck, code, and linked words,
/// with the text kept as written — a leading `1.`, `-`, `#`, or `>`
/// stays text, since the line is never a list, heading, or quote. Line
/// breaks in `text` become breaks. Pictures are refused: they go where
/// the caller places them.
pub fn inline(text: &str) -> Result<Vec<Run>, Vec<String>> {
    static BLOCK_START: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"^(#{1,6}(\s|$)|>|[-+*](\s|$)|\d{1,9}[.)](\s|$)|```|~~~|=+\s*$)")
            .expect("a fixed pattern")
    });
    static RULE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"^([-*_])(\s*[-*_]){2,}\s*$").expect("a fixed pattern")
    });
    let mut runs = Vec::new();
    let mut problems = Vec::new();
    for (i, line) in text.split('\n').enumerate() {
        let line = line.trim_end_matches('\r').trim_start();
        if i > 0 {
            runs.push(Run::Break);
        }
        if line.is_empty() {
            continue;
        }
        let digits = line.bytes().take_while(u8::is_ascii_digit).count();
        let escaped = if RULE.is_match(line) || BLOCK_START.is_match(line) {
            // A number's marker is escaped after its digits, the only
            // place markdown takes the escape.
            format!("{}\\{}", &line[..digits], &line[digits..])
        } else {
            line.to_string()
        };
        match parse(&escaped) {
            Ok(doc) => {
                for block in doc.blocks {
                    match block {
                        Block::Para(p) => {
                            for run in p.runs {
                                match run {
                                    Run::Image { src, .. } => problem_once(
                                        &mut problems,
                                        format!(
                                            "the picture {src}: a picture goes on a picture slide, not in text"
                                        ),
                                    ),
                                    run => runs.push(run),
                                }
                            }
                        }
                        _ => {
                            problem_once(&mut problems, format!("\"{line}\" is not a line of text"))
                        }
                    }
                }
            }
            Err(found) => {
                for p in found {
                    problem_once(&mut problems, p);
                }
            }
        }
    }
    if problems.is_empty() {
        Ok(runs)
    } else {
        Err(problems)
    }
}

#[cfg(test)]
mod tests;
