//! Targeted changes to a Word document: a paragraph's text rewritten, a
//! phrase in it replaced, a paragraph deleted, new paragraphs put before
//! or after one, a table cell's text set. Paragraphs and tables are
//! addressed by the numbers the reader gives them. Only the text runs that
//! change are rebuilt, each in its own look; every other byte of the
//! document, and every other part of the package, is written back as it
//! was. A document with tracked changes, with Track Changes on, or
//! protected against editing is refused, since a change made here would
//! be neither tracked nor allowed.

use std::collections::BTreeMap;
use std::ops::Range;

use roxmltree::Node;

use super::docx::{self, Block, numbered_nodes};
use super::xlsx_edit::EditError;
use super::{
    OfficeError, Package, attr, cell_lines, child, children, elements, escape, parse_xml,
    prefix_of, qname, start_tag_end, table_cell,
};

pub const MAX_CHANGES: usize = 200;
pub const MAX_TEXT_CHARS: usize = 100_000;

/// Elements that only appear when the document carries tracked changes.
const REVISIONS: &[&str] = &[
    "ins",
    "del",
    "moveFrom",
    "moveTo",
    "rPrChange",
    "pPrChange",
    "sectPrChange",
    "tblPrChange",
    "trPrChange",
    "tcPrChange",
    "tblGridChange",
    "numberingChange",
    "cellIns",
    "cellDel",
    "cellMerge",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Op {
    /// The paragraph's whole text, in the look of its first run.
    Text(String),
    /// One phrase in the paragraph, in the look of the run it starts in.
    Replace {
        find: String,
        with: String,
    },
    Delete,
    /// New paragraphs before or after this one: in its look, or in a
    /// paragraph style the document has, named as the reader shows it.
    Insert {
        after: bool,
        paragraphs: Vec<String>,
        style: Option<String>,
    },
    /// A table cell's whole text; `row` and `col` count from 1.
    Cell {
        row: usize,
        col: usize,
        text: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    /// The paragraph or table, numbered as the reader numbers them.
    pub n: usize,
    /// What the paragraph or cell holds now, as the reader showed it.
    pub expect: Option<String>,
    pub op: Op,
}

/// A block of the changed document as the reader must find it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Expected {
    Para(String),
    Table(Vec<Vec<String>>),
}

#[derive(Debug)]
pub struct Edited {
    /// The changed package; empty when it was not asked to be written.
    pub bytes: Vec<u8>,
    pub applied: usize,
    pub expected: Vec<Expected>,
}

fn refused(line: impl Into<String>) -> EditError {
    EditError::Refused(vec![line.into()])
}

fn opening(text: &str) -> String {
    let flat = text.replace('\n', " ");
    let mut out: String = flat.chars().take(120).collect();
    if flat.chars().count() > 120 {
        out.push('…');
    }
    out
}

/// A paragraph style's name compared the way people write it.
fn style_key(name: &str) -> String {
    name.chars()
        .filter(|c| !c.is_whitespace())
        .collect::<String>()
        .to_lowercase()
}

struct Styles {
    /// id, name, is the default
    paragraph: Vec<(String, String, bool)>,
}

impl Styles {
    fn load(pkg: &mut Package, dir: &str) -> Result<Self, OfficeError> {
        let mut paragraph = Vec::new();
        if let Some(text) = pkg.part(&format!("{dir}/styles.xml"))? {
            let doc = parse_xml(&text)?;
            for s in elements(doc.root_element()).filter(|s| s.tag_name().name() == "style") {
                if attr(s, "type") != Some("paragraph") {
                    continue;
                }
                let Some(id) = attr(s, "styleId") else {
                    continue;
                };
                let name = child(s, "name").and_then(|n| attr(n, "val")).unwrap_or(id);
                let default = attr(s, "default").is_some_and(|d| d == "1" || d == "true");
                paragraph.push((id.to_string(), name.to_string(), default));
            }
        }
        Ok(Self { paragraph })
    }

    /// The style id to write for a named style, `None` for the default
    /// style (written as no style at all), or why not.
    fn resolve(&self, name: &str) -> Result<Option<String>, String> {
        let key = style_key(name);
        if let Some((id, _, default)) = self
            .paragraph
            .iter()
            .find(|(id, n, _)| style_key(n) == key || style_key(id) == key)
        {
            return Ok((!default).then(|| id.clone()));
        }
        if key == "normal" {
            return Ok(None);
        }
        let names: Vec<&str> = self
            .paragraph
            .iter()
            .map(|(_, n, _)| n.as_str())
            .take(20)
            .collect();
        Err(format!(
            "the document has no paragraph style named \"{name}\"; its paragraph styles include: {}",
            names.join(", ")
        ))
    }
}

/// Track Changes on, or editing restricted: a change made here would slip
/// past what the document asks of its editors.
fn refuse_by_settings(pkg: &mut Package, dir: &str) -> Result<(), EditError> {
    let Some(text) = pkg.part(&format!("{dir}/settings.xml"))? else {
        return Ok(());
    };
    let doc = parse_xml(&text)?;
    let on = |n: Node| !matches!(attr(n, "val"), Some("0" | "false" | "off"));
    let root = doc.root_element();
    if child(root, "trackRevisions").is_some_and(on) {
        return Err(refused(
            "Track Changes is on in this document, and a change made here would not be tracked. Ask the user to turn Track Changes off in their word processor, or to make the change themselves.",
        ));
    }
    if child(root, "documentProtection")
        .is_some_and(|p| matches!(attr(p, "enforcement"), Some("1" | "true" | "on")))
    {
        return Err(refused(
            "This document is protected against editing. Ask the user to remove the protection in their word processor, or to make the change themselves.",
        ));
    }
    Ok(())
}

/// One text run of a paragraph as the reader reads it: where its text
/// starts in the paragraph's text, and whether it can be rewritten.
struct TextRun<'a, 'i> {
    node: Node<'a, 'i>,
    start: usize,
    text: String,
    /// Holds nothing but its look and plain text, tabs, and line breaks.
    simple: bool,
    in_field: bool,
}

fn simple_run(run: Node) -> bool {
    elements(run).all(|c| match c.tag_name().name() {
        "rPr" | "t" | "tab" | "cr" | "lastRenderedPageBreak" | "softHyphen" => true,
        "br" => attr(c, "type").is_none_or(|t| t == "textWrapping"),
        _ => false,
    })
}

/// The paragraph's runs in the reader's order, with their text.
fn text_runs<'a, 'i>(p: Node<'a, 'i>) -> Vec<TextRun<'a, 'i>> {
    fn visit<'a, 'i>(
        node: Node<'a, 'i>,
        in_simple_field: bool,
        depth: &mut usize,
        at: &mut usize,
        out: &mut Vec<TextRun<'a, 'i>>,
    ) {
        for c in elements(node) {
            match c.tag_name().name() {
                "r" => {
                    let mut text = String::new();
                    for part in elements(c) {
                        match part.tag_name().name() {
                            "t" => text.push_str(part.text().unwrap_or("")),
                            "tab" => text.push('\t'),
                            "br" | "cr" => text.push('\n'),
                            "noBreakHyphen" => text.push('-'),
                            _ => {}
                        }
                    }
                    let in_field = in_simple_field || *depth > 0;
                    for part in elements(c).filter(|p| p.tag_name().name() == "fldChar") {
                        match attr(part, "fldCharType") {
                            Some("begin") => *depth += 1,
                            Some("end") => *depth = depth.saturating_sub(1),
                            _ => {}
                        }
                    }
                    let len = text.chars().count();
                    out.push(TextRun {
                        node: c,
                        start: *at,
                        text,
                        simple: simple_run(c),
                        in_field,
                    });
                    *at += len;
                }
                "fldSimple" => visit(c, true, depth, at, out),
                "ins" | "moveTo" | "hyperlink" | "smartTag" | "customXml" | "sdt"
                | "sdtContent" | "dir" | "bdo" => visit(c, in_simple_field, depth, at, out),
                _ => {}
            }
        }
    }
    let mut out = Vec::new();
    visit(p, false, &mut 0, &mut 0, &mut out);
    out
}

/// Text as run content: tabs and line breaks as their elements.
fn text_xml(text: &str, w: &str) -> String {
    let mut out = String::new();
    let mut plain = String::new();
    let flush = |plain: &mut String, out: &mut String| {
        if !plain.is_empty() {
            out.push_str(&format!(
                "<{w}t xml:space=\"preserve\">{}</{w}t>",
                escape(plain)
            ));
            plain.clear();
        }
    };
    for c in text.chars() {
        match c {
            '\t' => {
                flush(&mut plain, &mut out);
                out.push_str(&format!("<{w}tab/>"));
            }
            '\n' => {
                flush(&mut plain, &mut out);
                out.push_str(&format!("<{w}br/>"));
            }
            '\r' => {}
            c => plain.push(c),
        }
    }
    flush(&mut plain, &mut out);
    out
}

fn source<'t>(text: &'t str, node: Node) -> &'t str {
    &text[node.range()]
}

/// The `w:` prefix the document writes its elements with.
fn w_prefix<'t>(text: &'t str, node: Node) -> &'t str {
    prefix_of(qname(text, node))
}

/// A paragraph with the spans of its text replaced, each replacement in
/// the look of the run the span starts in. Runs whose text does not
/// change are left as they are, byte for byte.
fn rebuild_paragraph(
    text: &str,
    p: Node,
    label: &str,
    spans: &[(usize, usize, String)],
) -> Result<String, String> {
    let w = w_prefix(text, p);
    let runs = text_runs(p);
    let total: usize = runs.iter().map(|r| r.text.chars().count()).sum();
    let base = p.range().start;
    let mut own = source(text, p).to_string();
    if total == 0 {
        // An empty paragraph: the new text goes in a run of its own, in
        // the look of the paragraph mark.
        let Some((_, _, with)) = spans.first() else {
            return Ok(own);
        };
        if with.is_empty() {
            return Ok(own);
        }
        let look = child(p, "pPr")
            .and_then(|pr| child(pr, "rPr"))
            .map(|r| source(text, r))
            .unwrap_or("");
        let run = format!("<{w}r>{look}{}</{w}r>", text_xml(with, w));
        return Ok(if own.ends_with("/>") {
            format!("{}>{run}</{w}p>", own[..own.len() - 2].trim_end())
        } else {
            let close = own.rfind("</").unwrap_or(own.len());
            own.insert_str(close, &run);
            own
        });
    }
    let mut edits: Vec<(Range<usize>, String)> = Vec::new();
    for run in &runs {
        let mut next = String::new();
        for (i, c) in run.text.chars().enumerate() {
            let at = run.start + i;
            if let Some((_, _, with)) = spans.iter().find(|(s, _, _)| *s == at) {
                next.push_str(with);
            }
            if !spans.iter().any(|(s, e, _)| (*s..*e).contains(&at)) {
                next.push(c);
            }
        }
        if next == run.text {
            continue;
        }
        if run.in_field {
            return Err(format!(
                "{label}: the text to change is inside a field (such as a date, a page number, or a cross-reference), which the word processor fills in itself; leave it, or ask the user to change it"
            ));
        }
        if !run.simple {
            return Err(format!(
                "{label}: the text to change shares a run with a picture, a note mark, or a special character that the change would remove; change a phrase that avoids it, or ask the user to make this change"
            ));
        }
        let r = run.node.range();
        let replacement = if next.is_empty() {
            String::new()
        } else {
            let open_end = start_tag_end(text, r.start);
            let look = child(run.node, "rPr")
                .map(|x| source(text, x))
                .unwrap_or("");
            let rw = w_prefix(text, run.node);
            format!(
                "{}{look}{}</{rw}r>",
                &text[r.start..open_end],
                text_xml(&next, rw)
            )
        };
        edits.push((r.start - base..r.end - base, replacement));
    }
    edits.sort_by_key(|(r, _)| std::cmp::Reverse(r.start));
    for (range, with) in edits {
        own.replace_range(range, &with);
    }
    Ok(own)
}

/// A new paragraph's start: its properties, and its runs' look.
struct Look {
    ppr: String,
    rpr: String,
}

fn anchor_look(text: &str, p: Node) -> Look {
    let ppr = match child(p, "pPr") {
        None => String::new(),
        Some(pr) => {
            let mut own = source(text, pr).to_string();
            // A section break belongs to the paragraph that ends the
            // section, never to a copy of it.
            if let Some(sect) = child(pr, "sectPr") {
                let base = pr.range().start;
                own.replace_range(sect.range().start - base..sect.range().end - base, "");
            }
            own
        }
    };
    // The first words' look; the paragraph mark's only when there are no
    // words, since a mark can carry formatting its text does not show.
    let rpr = match text_runs(p).into_iter().find(|r| !r.text.is_empty()) {
        Some(run) => child(run.node, "rPr"),
        None => child(p, "pPr").and_then(|pr| child(pr, "rPr")),
    }
    .map(|x| source(text, x).to_string())
    .unwrap_or_default();
    Look { ppr, rpr }
}

/// Holds something a text change cannot carry over: a picture, a field,
/// a note or comment mark, an equation.
fn holds_more_than_text(p: Node) -> bool {
    p.descendants().any(|d| {
        d.is_element()
            && matches!(
                d.tag_name().name(),
                "drawing"
                    | "pict"
                    | "object"
                    | "fldChar"
                    | "fldSimple"
                    | "instrText"
                    | "footnoteReference"
                    | "endnoteReference"
                    | "commentReference"
                    | "oMath"
            )
    })
}

fn new_paragraph(text: &str, look: &Look, w: &str) -> String {
    let runs = if text.is_empty() {
        String::new()
    } else {
        format!("<{w}r>{}{}</{w}r>", look.rpr, text_xml(text, w))
    };
    format!("<{w}p>{}{runs}</{w}p>", look.ppr)
}

fn check_text(label: &str, text: &str) -> Result<(), String> {
    if text.chars().count() > MAX_TEXT_CHARS {
        return Err(format!(
            "{label}: the text is longer than {MAX_TEXT_CHARS} characters"
        ));
    }
    if text
        .chars()
        .any(|c| (c as u32) < 0x20 && !matches!(c, '\t' | '\n' | '\r'))
    {
        return Err(format!(
            "{label}: the text holds a control character, which a document cannot hold"
        ));
    }
    Ok(())
}

/// Does `expect` name what the reader shows: the text itself, or its
/// markdown line (`## Heading`, `- item`)?
fn matches(expect: &str, text: &str, markdown: &str) -> bool {
    let e = loose(expect);
    e == loose(text) || e == loose(markdown)
}

/// Does `expect` name a cell's text: as it is, or as read_document's
/// table shows it, line breaks as `<br>` and `|` as `\|`?
fn cell_matches(expect: &str, now: &str) -> bool {
    let e = loose(expect);
    e == loose(now) || e == loose(&table_cell(now))
}

/// Text as `expect` is compared: typography folded, and every run of
/// spaces and line breaks one space, so a paragraph quoted in a refusal
/// on one line still matches when it is copied back.
fn loose(text: &str) -> String {
    fold(text).split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Text with Word's typographic characters as their plain forms: curly
/// quotes and apostrophes, non-breaking and narrow spaces, dashes. One
/// character for one, so a position in the folded text is the same
/// position in the text.
fn fold(text: &str) -> String {
    text.chars()
        .map(|c| match c {
            '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}' | '\u{2032}' => '\'',
            '\u{201C}' | '\u{201D}' | '\u{201E}' | '\u{201F}' | '\u{2033}' => '"',
            '\u{00A0}' | '\u{2007}' | '\u{202F}' => ' ',
            '\u{2010}' | '\u{2011}' | '\u{2012}' | '\u{2013}' | '\u{2014}' | '\u{2212}' => '-',
            c => c,
        })
        .collect()
}

#[derive(Default)]
struct Planned {
    before: Vec<String>,
    after: Vec<String>,
    delete: bool,
    /// Char spans of the paragraph's text and what replaces each.
    spans: Vec<(usize, usize, String)>,
    whole: bool,
    cells: Vec<(usize, usize, String)>,
}

fn label_of(block: &Block) -> String {
    match block {
        Block::Paragraph(p) => format!("paragraph {}", p.n),
        Block::Table(t) => format!("table {}", t.n),
    }
}

/// The changes made to the document's main part, as bytes when `write`,
/// and the document as the reader must find it afterwards.
pub fn apply(
    pkg: &mut Package,
    main: &str,
    changes: &[Change],
    write: bool,
) -> Result<Edited, EditError> {
    if changes.len() > MAX_CHANGES {
        return Err(refused(format!(
            "at most {MAX_CHANGES} changes in one call"
        )));
    }
    let dir = main.rsplit_once('/').map(|(d, _)| d).unwrap_or("word");
    refuse_by_settings(pkg, dir)?;
    let read = docx::read(pkg, main)?;
    let styles = Styles::load(pkg, dir)?;
    let text = pkg
        .part(main)?
        .ok_or_else(|| OfficeError::Unreadable(format!("the part {main} is missing")))?;
    let doc = parse_xml(&text)?;
    let body = child(doc.root_element(), "body")
        .ok_or_else(|| OfficeError::Unreadable("the document has no body".into()))?;
    if body
        .descendants()
        .any(|n| n.is_element() && REVISIONS.contains(&n.tag_name().name()))
    {
        return Err(refused(
            "This document has tracked changes. Ask the user to accept or reject them in their word processor first, then try again.",
        ));
    }
    let nodes = numbered_nodes(body);
    let count = nodes.len();

    let mut problems: Vec<String> = Vec::new();
    let mut plans: BTreeMap<usize, Planned> = BTreeMap::new();
    for change in changes {
        let n = change.n;
        let Some(block) = n.checked_sub(1).and_then(|k| read.blocks.get(k)) else {
            problems.push(format!(
                "there is no paragraph or table {n}; the document has {count}, numbered as read_document shows them"
            ));
            continue;
        };
        let label = label_of(block);
        let plan = plans.entry(n).or_default();
        match (&change.op, block) {
            (Op::Cell { row, col, text }, Block::Table(t)) => {
                let cell_label = format!("table {n}, row {row}, column {col}");
                let Some(now) = row
                    .checked_sub(1)
                    .and_then(|r| t.rows.get(r))
                    .and_then(|cells| col.checked_sub(1).and_then(|c| cells.get(c)))
                else {
                    problems.push(format!(
                        "{cell_label}: the table has no such cell; it has {} rows",
                        t.rows.len()
                    ));
                    continue;
                };
                if let Some(expect) = &change.expect
                    && !cell_matches(expect, now)
                {
                    problems.push(format!(
                        "{cell_label} does not hold what was expected; it holds \"{}\". Read the document again: it may have changed.",
                        opening(&table_cell(now))
                    ));
                    continue;
                }
                if let Err(e) = check_text(&cell_label, text) {
                    problems.push(e);
                    continue;
                }
                if plan.cells.iter().any(|(r, c, _)| (r, c) == (row, col)) {
                    problems.push(format!("{cell_label} is changed twice in this call"));
                    continue;
                }
                plan.cells.push((*row, *col, text.clone()));
            }
            (Op::Cell { .. }, Block::Paragraph(_)) => problems.push(format!(
                "{label} is a paragraph, not a table; change it with rewrite or replace"
            )),
            (_, Block::Table(_)) => problems.push(format!(
                "{label} is a table: change its text with cells, and insert new paragraphs beside a paragraph"
            )),
            (op, Block::Paragraph(p)) => {
                if let Some(expect) = &change.expect
                    && !matches(expect, &p.text, &block.markdown())
                {
                    problems.push(format!(
                        "{label} does not hold what was expected; it holds \"{}\". Read the document again: it may have changed.",
                        opening(&p.text)
                    ));
                    continue;
                }
                match op {
                    Op::Text(new) => {
                        if let Err(e) = check_text(&label, new) {
                            problems.push(e);
                        } else if plan.whole || plan.delete || !plan.spans.is_empty() {
                            problems.push(format!("{label} is changed twice in this call"));
                        } else {
                            plan.whole = true;
                            plan.spans
                                .push((0, p.text.chars().count(), new.clone()));
                        }
                    }
                    Op::Replace { find, with } => {
                        if let Err(e) = check_text(&label, with) {
                            problems.push(e);
                            continue;
                        }
                        let folded = fold(&p.text);
                        let found: Vec<usize> = folded
                            .match_indices(fold(find).as_str())
                            .map(|(b, _)| b)
                            .collect();
                        match (find.is_empty(), found.as_slice()) {
                            (true, _) => problems.push(format!("{label}: find is empty")),
                            (false, []) => problems.push(format!(
                                "{label} does not contain \"{find}\"; it holds \"{}\"",
                                opening(&p.text)
                            )),
                            (false, [byte]) => {
                                let s = folded[..*byte].chars().count();
                                let e = s + find.chars().count();
                                if plan.whole || plan.delete {
                                    problems
                                        .push(format!("{label} is changed twice in this call"));
                                } else if plan.spans.iter().any(|(a, b, _)| s < *b && *a < e) {
                                    problems.push(format!(
                                        "{label}: two phrases to change overlap at \"{find}\""
                                    ));
                                } else {
                                    plan.spans.push((s, e, with.clone()));
                                }
                            }
                            (false, many) => problems.push(format!(
                                "{label}: \"{find}\" appears {} times; give more of the sentence so it appears once",
                                many.len()
                            )),
                        }
                    }
                    Op::Delete => {
                        let node = nodes[n - 1];
                        if plan.whole || plan.delete || !plan.spans.is_empty() {
                            problems.push(format!("{label} is changed twice in this call"));
                        } else if child(node, "pPr").and_then(|pr| child(pr, "sectPr")).is_some()
                        {
                            problems.push(format!(
                                "{label} ends a section of the document, where the page layout changes; deleting it would merge two sections. Ask the user to delete it in their word processor."
                            ));
                        } else if node.parent_element().is_some_and(|parent| {
                            parent.tag_name().name() != "body"
                                && elements(parent)
                                    .filter(|c| matches!(c.tag_name().name(), "p" | "tbl"))
                                    .count()
                                    == 1
                        }) {
                            problems.push(format!(
                                "{label} is the only paragraph in a content control, which needs one; change its text instead"
                            ));
                        } else {
                            plan.delete = true;
                        }
                    }
                    Op::Insert {
                        paragraphs, style, ..
                    } => {
                        for t in paragraphs {
                            if let Err(e) = check_text(&label, t) {
                                problems.push(e);
                            }
                        }
                        if let Some(name) = style
                            && let Err(e) = styles.resolve(name)
                        {
                            problems.push(format!("{label}: {e}"));
                        }
                    }
                    Op::Cell { .. } => unreachable!("matched above"),
                }
            }
        }
    }
    if !problems.is_empty() {
        return Err(EditError::Refused(problems));
    }

    // Build every block's new XML from the one parse; blocks never nest,
    // so their byte ranges never overlap.
    let mut splices: Vec<(Range<usize>, String)> = Vec::new();
    for (n, plan) in &mut plans {
        let node = nodes[*n - 1];
        let label = label_of(&read.blocks[*n - 1]);
        let w = w_prefix(&text, node).to_string();
        for change in changes.iter().filter(|c| c.n == *n) {
            if let Op::Insert {
                after,
                paragraphs,
                style,
            } = &change.op
            {
                let look = match style {
                    None => anchor_look(&text, node),
                    Some(name) => Look {
                        ppr: match styles.resolve(name).map_err(refused)? {
                            None => String::new(),
                            Some(id) => {
                                format!("<{w}pPr><{w}pStyle {w}val=\"{}\"/></{w}pPr>", escape(&id))
                            }
                        },
                        rpr: String::new(),
                    },
                };
                let xml: String = paragraphs
                    .iter()
                    .map(|t| new_paragraph(t, &look, &w))
                    .collect();
                if *after {
                    plan.after.push(xml);
                } else {
                    plan.before.push(xml);
                }
            }
        }
        let middle = if plan.delete {
            String::new()
        } else if !plan.spans.is_empty() {
            plan.spans.sort_by_key(|(s, _, _)| *s);
            rebuild_paragraph(&text, node, &label, &plan.spans).map_err(refused)?
        } else if !plan.cells.is_empty() {
            rebuild_cells(&text, node, *n, &plan.cells).map_err(refused)?
        } else {
            source(&text, node).to_string()
        };
        let r = node.range();
        splices.push((
            r,
            format!("{}{middle}{}", plan.before.concat(), plan.after.concat()),
        ));
    }
    let mut next = text.clone();
    splices.sort_by_key(|(r, _)| std::cmp::Reverse(r.start));
    for (range, with) in splices {
        next.replace_range(range, &with);
    }
    parse_xml(&next).map_err(|e| {
        OfficeError::Unreadable(format!("the changed document would not be valid ({e})"))
    })?;

    let expected = expected_blocks(&read.blocks, changes, &plans);
    let bytes = if write {
        pkg.rewrite(&[(main.to_string(), Some(next.into_bytes()))])?
    } else {
        Vec::new()
    };
    Ok(Edited {
        bytes,
        applied: changes.len(),
        expected,
    })
}

/// The cells' new text, laid out the way each cell lays out its text now:
/// every paragraph takes back as many lines as it holds, joined by its own
/// line breaks, and keeps its look; a paragraph whose text is unchanged is
/// kept exactly; lines beyond go in new paragraphs in the last one's look;
/// paragraphs left with no line are removed, unless they hold more than
/// text.
fn rebuild_cells(
    text: &str,
    tbl: Node,
    n: usize,
    cells: &[(usize, usize, String)],
) -> Result<String, String> {
    let base = tbl.range().start;
    let mut own = source(text, tbl).to_string();
    let rows: Vec<Node> = children(tbl, "tr").collect();
    let mut edits: Vec<(Range<usize>, String)> = Vec::new();
    for (row, col, new) in cells {
        let label = format!("table {n}, row {row}, column {col}");
        let cell = rows
            .get(row - 1)
            .and_then(|r| children(*r, "tc").nth(col - 1))
            .ok_or_else(|| format!("{label}: the table has no such cell"))?;
        if elements(cell).any(|c| !matches!(c.tag_name().name(), "tcPr" | "p")) {
            return Err(format!(
                "{label} holds a table or a content control, which this change would remove; ask the user to change this cell"
            ));
        }
        let paras: Vec<Node> = children(cell, "p").collect();
        let (Some(first), Some(last)) = (paras.first(), paras.last()) else {
            return Err(format!("{label} has no paragraph"));
        };
        let lines = cell_lines(new);
        let w = w_prefix(text, *first);
        let look = anchor_look(text, *last);
        let mut rebuilt = String::new();
        let mut taken = 0;
        for p in &paras {
            let now: String = text_runs(*p).iter().map(|r| r.text.as_str()).collect();
            let holds = now.matches('\n').count() + 1;
            let first_line = taken + 1;
            let mine = &lines[taken.min(lines.len())..(taken + holds).min(lines.len())];
            taken += holds;
            if mine.is_empty() {
                if holds_more_than_text(*p) {
                    return Err(format!(
                        "{label}: its line {first_line} holds a picture, a field, or a note mark that this change would remove; give the cell at least {first_line} lines, or ask the user to make this change"
                    ));
                }
                continue;
            }
            let joined = mine.join("\n");
            if joined == now {
                rebuilt.push_str(source(text, *p));
            } else {
                rebuilt.push_str(&rebuild_paragraph(
                    text,
                    *p,
                    &label,
                    &[(0, now.chars().count(), joined)],
                )?);
            }
        }
        for line in lines.iter().skip(taken) {
            rebuilt.push_str(&new_paragraph(line, &look, w));
        }
        edits.push((first.range().start - base..last.range().end - base, rebuilt));
    }
    edits.sort_by_key(|(r, _)| std::cmp::Reverse(r.start));
    for (range, with) in edits {
        own.replace_range(range, &with);
    }
    Ok(own)
}

fn replaced(text: &str, spans: &[(usize, usize, String)]) -> String {
    let mut out = String::new();
    for (i, c) in text.chars().enumerate() {
        if let Some((_, _, with)) = spans.iter().find(|(s, _, _)| *s == i) {
            out.push_str(with);
        }
        if !spans.iter().any(|(s, e, _)| (*s..*e).contains(&i)) {
            out.push(c);
        }
    }
    out
}

fn expected_blocks(
    blocks: &[Block],
    changes: &[Change],
    plans: &BTreeMap<usize, Planned>,
) -> Vec<Expected> {
    let mut out = Vec::new();
    for block in blocks {
        let n = block.n();
        let inserted = |after: bool| -> Vec<Expected> {
            changes
                .iter()
                .filter(|c| c.n == n)
                .filter_map(|c| match &c.op {
                    Op::Insert {
                        after: a,
                        paragraphs,
                        ..
                    } if *a == after => Some(
                        paragraphs
                            .iter()
                            .map(|t| Expected::Para(t.replace('\r', ""))),
                    ),
                    _ => None,
                })
                .flatten()
                .collect()
        };
        out.extend(inserted(false));
        let plan = plans.get(&n);
        match block {
            Block::Paragraph(p) => match plan {
                Some(plan) if plan.delete => {}
                Some(plan) if !plan.spans.is_empty() => out.push(Expected::Para(
                    replaced(&p.text, &plan.spans).replace('\r', ""),
                )),
                _ => out.push(Expected::Para(p.text.clone())),
            },
            Block::Table(t) => {
                let mut rows = t.rows.clone();
                if let Some(plan) = plan {
                    for (r, c, new) in &plan.cells {
                        rows[r - 1][c - 1] = cell_lines(new).join("\n");
                    }
                }
                out.push(Expected::Table(rows));
            }
        }
        out.extend(inserted(true));
    }
    out
}

#[cfg(test)]
mod tests;
