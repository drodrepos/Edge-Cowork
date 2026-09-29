//! Changes to an existing deck, made in the slides' own XML: a phrase in
//! a shape replaced in the look of the words around it, a shape's text
//! rewritten line by line in the look of the paragraphs at each line's
//! level, and a slide copied, with new text, to a place in the deck. Every
//! other byte of every part is kept.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;

use roxmltree::Node;

use super::pptx::{
    Content, Deck, Shape, Slide, SlideInfo, bullet_line, numbered_shapes, paragraph_level,
    shape_tree,
};
use super::xlsx_edit::EditError;
use super::{
    OfficeError, Package, PartChanges, attr, cell_lines, child, children, elements, escape, fold,
    fold_char, loose, opening, parse_xml, prefix_of, qname, rels_name, replaced, splice,
    start_tag_end, table_cell, with_attribute,
};

const MAX_CHANGES: usize = 200;
const MAX_COPIES: usize = 50;
const MAX_TEXT_CHARS: usize = 5_000;
const SLIDE_TYPE: &str = "application/vnd.openxmlformats-officedocument.presentationml.slide+xml";
const SLIDE_REL: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships/slide";
const DRAWING: &str = "http://schemas.openxmlformats.org/drawingml/2006/main";
const RELATIONSHIPS: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
/// Where PowerPoint keeps a deck's sections.
const SECTIONS: &str = "http://schemas.microsoft.com/office/powerpoint/2010/main";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Op {
    /// One phrase in a shape or a table's cells.
    Replace { find: String, with: String },
    /// A text shape's whole text, one line to a paragraph.
    Rewrite { expect: String, text: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    pub slide: usize,
    pub shape: usize,
    pub op: Op,
}

/// A slide copied to stand after another, with new text in its shapes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Copy {
    pub slide: usize,
    /// The copied slide's title now, "" for a slide with none.
    pub expect: String,
    pub after: usize,
    /// Shape numbers and their new whole text.
    pub texts: Vec<(usize, String)>,
}

/// A shape as the reader must find it after the changes; text compared
/// loosely, as `expect` is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Expected {
    Text(String),
    Table(Vec<Vec<String>>),
    Other(&'static str),
}

pub struct Edited {
    pub bytes: Vec<u8>,
    pub applied: usize,
    /// Every slide in the deck's new order, each its shapes.
    pub expected: Vec<Vec<Expected>>,
}

/// What the reader finds on a slide, in the form the changes promise it.
pub fn expected_of(slide: &Slide) -> Vec<Expected> {
    slide
        .shapes
        .iter()
        .map(|s| match &s.content {
            Content::Text(_) => Expected::Text(loose(&s.text().unwrap_or_default())),
            Content::Table(rows) => Expected::Table(
                rows.iter()
                    .map(|r| r.iter().map(|c| loose(c)).collect())
                    .collect(),
            ),
            Content::None => Expected::Other(s.kind.name()),
        })
        .collect()
}

fn refused(line: impl Into<String>) -> EditError {
    EditError::Refused(vec![line.into()])
}

fn source<'t>(text: &'t str, node: Node) -> &'t str {
    &text[node.range()]
}

/// The `a:` prefix a node's document writes DrawingML with.
fn a_prefix<'t>(text: &'t str, node: Node) -> &'t str {
    prefix_of(qname(text, node))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RunKind {
    Text,
    Break,
    Field,
}

/// One run of a paragraph as the reader reads it: where its text starts in
/// the paragraph's text.
struct TextRun<'a, 'i> {
    node: Node<'a, 'i>,
    start: usize,
    text: String,
    kind: RunKind,
}

fn para_runs<'a, 'i>(p: Node<'a, 'i>) -> Vec<TextRun<'a, 'i>> {
    let mut at = 0;
    let mut out = Vec::new();
    for c in elements(p) {
        let (kind, text) = match c.tag_name().name() {
            "r" | "fld" => (
                if c.tag_name().name() == "r" {
                    RunKind::Text
                } else {
                    RunKind::Field
                },
                child(c, "t")
                    .and_then(|t| t.text())
                    .unwrap_or("")
                    .to_string(),
            ),
            "br" => (RunKind::Break, "\n".to_string()),
            _ => continue,
        };
        let len = text.chars().count();
        out.push(TextRun {
            node: c,
            start: at,
            text,
            kind,
        });
        at += len;
    }
    out
}

fn para_text(p: Node) -> String {
    para_runs(p).iter().map(|r| r.text.as_str()).collect()
}

/// Holds something besides text runs and line breaks: a field (a slide
/// number, a date) or an equation.
fn holds_more_than_text(p: Node) -> bool {
    elements(p).any(|c| !matches!(c.tag_name().name(), "pPr" | "r" | "br" | "endParaRPr"))
}

/// A run's look as written, or without its links: text that replaces a
/// paragraph's is not the link its first words were.
fn look(xml: &str, rpr: Node, keep_links: bool) -> String {
    let own = source(xml, rpr);
    if keep_links {
        return own.to_string();
    }
    let base = rpr.range().start;
    let cuts = elements(rpr)
        .filter(|c| matches!(c.tag_name().name(), "hlinkClick" | "hlinkMouseOver"))
        .map(|c| (c.range().start - base..c.range().end - base, String::new()))
        .collect();
    splice(own, cuts)
}

/// Text as runs in the look `rpr`, line breaks as break elements.
fn runs_xml(text: &str, rpr: &str, a: &str) -> String {
    let mut out = String::new();
    for (i, line) in text.split('\n').enumerate() {
        if i > 0 {
            if rpr.is_empty() {
                out.push_str(&format!("<{a}br/>"));
            } else {
                out.push_str(&format!("<{a}br>{rpr}</{a}br>"));
            }
        }
        if !line.is_empty() {
            out.push_str(&format!("<{a}r>{rpr}<{a}t>{}</{a}t></{a}r>", escape(line)));
        }
    }
    out
}

/// A paragraph's end mark's look as a run's, without links, for text put
/// in an empty paragraph.
fn mark_look(text: &str, p: Node) -> String {
    let Some(end) = child(p, "endParaRPr") else {
        return String::new();
    };
    let own = look(text, end, false);
    let q = qname(text, end);
    let a = prefix_of(q);
    own.replacen(&format!("<{q}"), &format!("<{a}rPr"), 1)
        .replace(&format!("</{q}>"), &format!("</{a}rPr>"))
}

/// Where text added at a place in a paragraph goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Put {
    /// Into a run: after the character before the place, or before the
    /// character after it.
    Into(usize, bool),
    /// A run of its own after this run.
    After(usize),
    /// A run of its own before this run.
    Before(usize),
    Nowhere,
}

/// A paragraph with the spans of its text replaced, each replacement in
/// the look of the text run holding most of what it replaces, its links kept when
/// `keep_links`. Runs whose text does not change are kept byte for byte.
fn rebuild_paragraph(
    text: &str,
    p: Node,
    label: &str,
    spans: &[(usize, usize, String)],
    keep_links: bool,
) -> Result<String, String> {
    let runs = para_runs(p);
    let base = p.range().start;
    let own = source(text, p).to_string();
    let len = |r: &TextRun| r.text.chars().count();
    // A run added text may join: plain text, no link. Next to anything
    // else (a link, a field, a line break) added text is a run of its own.
    let plain = |r: &TextRun| {
        r.kind == RunKind::Text
            && child(r.node, "rPr")
                .is_none_or(|x| !elements(x).any(|c| c.tag_name().name().starts_with("hlink")))
    };
    let before = |at: usize| {
        (at > 0)
            .then(|| {
                runs.iter()
                    .position(|r| r.start < at && at - 1 < r.start + len(r))
            })
            .flatten()
    };
    let after = |at: usize| {
        runs.iter()
            .position(|r| r.start <= at && at < r.start + len(r))
    };
    // The paragraph's characters, for the words added text is glued to.
    let chars: Vec<char> = runs.iter().flat_map(|r| r.text.chars()).collect();
    let word = |i: usize| chars.get(i).is_some_and(|c| !c.is_whitespace());
    // Where text added at a place goes. Inside a run, into that run. Else
    // beside the word it is glued to, with no space between (the "1" of
    // 5M becoming 15M belongs to the word after it); else beside the word
    // before it. Into that word's run when it is plain text; next to a
    // link, a field, or a line break, a run of its own.
    let put = |at: usize, with: &str| -> Put {
        let (b, a) = (before(at), after(at));
        if let (Some(i), Some(j)) = (b, a)
            && i == j
        {
            return Put::Into(i, true);
        }
        let glued_after = with.chars().last().is_some_and(|c| !c.is_whitespace()) && word(at);
        let glued_before =
            with.chars().next().is_some_and(|c| !c.is_whitespace()) && at > 0 && word(at - 1);
        let beside_before = |i: usize| {
            if plain(&runs[i]) {
                Put::Into(i, true)
            } else {
                Put::After(i)
            }
        };
        let beside_after = |j: usize| {
            if plain(&runs[j]) {
                Put::Into(j, false)
            } else {
                Put::Before(j)
            }
        };
        match (b, a) {
            (_, Some(j)) if glued_after && !glued_before => beside_after(j),
            (Some(i), _) => beside_before(i),
            (None, Some(j)) => beside_after(j),
            (None, None) => Put::Nowhere,
        }
    };
    let puts: Vec<Put> = spans
        .iter()
        .map(|(s, e, with)| if s == e { put(*s, with) } else { Put::Nowhere })
        .collect();
    // Where text that replaces a stretch goes: at the start of the text run
    // holding most of that stretch, so it takes the look of most of what it
    // replaces, not of a short label it happens to start in.
    let anchors: Vec<usize> = spans
        .iter()
        .map(|(s, e, _)| {
            let overlap = |r: &TextRun| {
                let (from, to) = (r.start.max(*s), (r.start + len(r)).min(*e));
                to.saturating_sub(from)
            };
            runs.iter()
                .filter(|r| r.kind == RunKind::Text && overlap(r) > 0)
                .fold(None::<&TextRun>, |best, r| match best {
                    Some(b) if overlap(b) >= overlap(r) => Some(b),
                    _ => Some(r),
                })
                .map_or(*s, |r| r.start.max(*s))
        })
        .collect();
    let mut edits: Vec<(Range<usize>, String)> = Vec::new();
    for (idx, run) in runs.iter().enumerate() {
        let mut next = String::new();
        for (i, c) in run.text.chars().enumerate() {
            let at = run.start + i;
            for (((s, e, with), anchor), place) in spans.iter().zip(&anchors).zip(&puts) {
                let here = if s == e {
                    *s == at && *place == Put::Into(idx, false)
                } else {
                    *anchor == at
                };
                if here {
                    next.push_str(with);
                }
            }
            if !spans.iter().any(|(s, e, _)| (*s..*e).contains(&at)) {
                next.push(c);
            }
            for ((s, e, with), place) in spans.iter().zip(&puts) {
                if s == e && *s == at + 1 && *place == Put::Into(idx, true) {
                    next.push_str(with);
                }
            }
        }
        if next == run.text {
            continue;
        }
        if run.kind == RunKind::Field {
            return Err(format!(
                "{label}: the text to change is a field (such as a slide number or a date), which the presentation program fills in itself; leave it, or ask the user to change it"
            ));
        }
        let r = run.node.range();
        let rpr = child(run.node, "rPr")
            .map(|x| look(text, x, keep_links))
            .unwrap_or_default();
        let rq = a_prefix(text, run.node);
        edits.push((r.start - base..r.end - base, runs_xml(&next, &rpr, rq)));
    }
    // Text added beside a link, a field, or a line break: a run of its own,
    // in the look of the run beside it, without a link.
    for ((s, e, with), place) in spans.iter().zip(&puts) {
        if s != e || with.is_empty() {
            continue;
        }
        let (neighbour, at) = match *place {
            Put::After(i) => (&runs[i], runs[i].node.range().end),
            Put::Before(j) => (&runs[j], runs[j].node.range().start),
            _ => continue,
        };
        let rpr = child(neighbour.node, "rPr")
            .map(|x| look(text, x, false))
            .unwrap_or_default();
        edits.push((
            at - base..at - base,
            runs_xml(with, &rpr, a_prefix(text, neighbour.node)),
        ));
    }
    Ok(splice(&own, edits))
}

/// Paragraph properties at `level`: the outline level set and the
/// indents taken out, so the level's own indents apply.
fn properties_at_level(ppr: &str, level: usize, a: &str) -> String {
    if ppr.is_empty() {
        return if level == 0 {
            String::new()
        } else {
            format!("<{a}pPr lvl=\"{level}\"/>")
        };
    }
    let end = start_tag_end(ppr, 0);
    format!(
        "{}{}",
        with_attribute(&ppr[..end], "lvl", &level.to_string(), &["marL", "indent"]),
        &ppr[end..]
    )
}

/// A new paragraph in the look of `anchor` (its properties and its first
/// words' look, links left out), at `level`; the anchor's properties are
/// set to that level when its own is another.
fn new_paragraph(text: &str, anchor: Option<Node>, level: usize, xml: &str, a: &str) -> String {
    let (ppr, rpr) = match anchor {
        None => (properties_at_level("", level, a), String::new()),
        Some(p) => {
            let own = elements(p)
                .next()
                .filter(|c| c.tag_name().name() == "pPr")
                .map(|c| source(xml, c).to_string())
                .unwrap_or_default();
            let ppr = if paragraph_level(p) == level {
                own
            } else {
                properties_at_level(&own, level, a)
            };
            let rpr = para_runs(p)
                .into_iter()
                .find(|r| r.kind == RunKind::Text && !r.text.is_empty())
                .and_then(|r| child(r.node, "rPr"))
                .map(|c| look(xml, c, false))
                .unwrap_or_else(|| mark_look(xml, p));
            (ppr, rpr)
        }
    };
    format!("<{a}p>{ppr}{}</{a}p>", runs_xml(text, &rpr, a))
}

/// A rewrite's new text as read_document shows a shape: a paragraph to a
/// line, `<br>` for a line break inside one. In a shape shown as bullets a
/// line also carries its level (two leading spaces a level) and its bullet
/// mark, which is not text; other shapes show no levels.
#[derive(Debug, Clone, PartialEq, Eq)]
struct NewText {
    /// Each paragraph's text, and its level where the shape shows levels.
    paras: Vec<(Option<usize>, String)>,
}

impl NewText {
    fn read(new: &str, bullets: bool) -> Self {
        let paras = new
            .split(['\n', '\r'])
            .filter(|l| !l.trim().is_empty())
            .map(|raw| {
                let (level, text) = if bullets {
                    let (level, text, _) = bullet_line(raw);
                    (Some(level), text)
                } else {
                    (None, raw.trim_end())
                };
                (level, cell_lines(text).join("\n"))
            })
            .collect();
        NewText { paras }
    }

    /// The text as the reader will read it back.
    fn read_back(&self) -> String {
        self.paras
            .iter()
            .map(|(_, t)| t.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// The span of `now` a paragraph's new text changes: what the two share at
/// the start and at the end is kept in the file's own characters and
/// runs, and only the characters between are replaced, so everything next
/// to a change (a link, a field, a superscript, the file's own quotes) is
/// kept as it is. With `fold`, typography is compared as `expect` is (a
/// rewrite: the model's line against the file's text); without it, exactly
/// (a replace: both texts are the model's).
fn changed_span(now: &str, new: &str, fold: bool) -> (usize, usize, String) {
    let a: Vec<char> = now.chars().collect();
    let b: Vec<char> = new.chars().collect();
    let same = |x: &char, y: &char| {
        if fold {
            fold_char(*x) == fold_char(*y)
        } else {
            x == y
        }
    };
    let front = a.iter().zip(&b).take_while(|(x, y)| same(x, y)).count();
    let room = (a.len() - front).min(b.len() - front);
    let back = a
        .iter()
        .rev()
        .zip(b.iter().rev())
        .take(room)
        .take_while(|(x, y)| same(x, y))
        .count();
    (
        front,
        a.len() - back,
        b[front..b.len() - back].iter().collect(),
    )
}

/// A text shape's text body with its text rewritten, a paragraph to a line,
/// returning the byte range to replace in `xml` and what replaces it. A
/// line unchanged from a paragraph, compared as `expect` is, keeps that
/// paragraph exactly; a changed line rebuilds only the part of the next
/// paragraph that differs (at its level, in a shape shown as bullets),
/// unless a later line keeps that paragraph as it is; an added bullet
/// takes the look of the nearest paragraph at its level, and other added
/// lines the last paragraph's. Paragraphs no line takes are removed, and
/// blank paragraphs between are kept.
fn rewrite_shape(
    xml: &str,
    sp: Node,
    label: &str,
    new: &NewText,
) -> Result<(Range<usize>, String), String> {
    let Some(body) = child(sp, "txBody") else {
        // A shape with no text body gets one, where the schema puts it:
        // before its extensions, else last.
        let pq = prefix_of(qname(xml, sp));
        let (a, declare) = match sp.lookup_prefix(DRAWING) {
            Some("") => (String::new(), String::new()),
            Some(prefix) => (format!("{prefix}:"), String::new()),
            None => ("a:".to_string(), format!(" xmlns:a=\"{DRAWING}\"")),
        };
        let paras: String = if new.paras.is_empty() {
            format!("<{a}p/>")
        } else {
            new.paras
                .iter()
                .map(|(level, text)| new_paragraph(text, None, level.unwrap_or(0), xml, &a))
                .collect()
        };
        let body = format!("<{pq}txBody{declare}><{a}bodyPr/><{a}lstStyle/>{paras}</{pq}txBody>");
        let at = match child(sp, "extLst") {
            Some(ext) => ext.range().start,
            None => {
                let end = sp.range().end;
                xml[..end].rfind("</").unwrap_or(end)
            }
        };
        return Ok((at..at, body));
    };
    let paras: Vec<Node> = children(body, "p").collect();
    let (Some(first), Some(last)) = (paras.first(), paras.last()) else {
        return Err(format!("{label} has no paragraph"));
    };
    let pa = a_prefix(xml, *first).to_string();
    // The paragraphs holding text, each with the blank ones just before it.
    let mut targets: Vec<(Node, Vec<Node>)> = Vec::new();
    let mut blanks: Vec<Node> = Vec::new();
    for p in &paras {
        // A paragraph with no text is taken as blank, an equation-only one
        // too; a line never matches it, and it is only ever kept or, when
        // its neighbours go, refused below.
        if para_text(*p).trim().is_empty() {
            blanks.push(*p);
        } else {
            targets.push((*p, std::mem::take(&mut blanks)));
        }
    }
    if targets.is_empty() {
        let own = paragraph_level(*first);
        let rebuilt: String = if new.paras.is_empty() {
            source(xml, *first).to_string()
        } else {
            new.paras
                .iter()
                .map(|(level, text)| {
                    new_paragraph(text, Some(*first), level.unwrap_or(own), xml, &pa)
                })
                .collect()
        };
        return Ok((first.range().start..last.range().end, rebuilt));
    }
    let emptied = [(None, String::new())];
    let lines = if new.paras.is_empty() {
        &emptied[..]
    } else {
        &new.paras[..]
    };
    // Lines are matched to paragraphs in order: a line with the same text
    // as a paragraph further on takes that one, kept exactly, and the
    // paragraphs passed over go (a line was removed); otherwise a line
    // takes the next paragraph when its level fits, rebuilt where it
    // differs; otherwise it is a new paragraph (a line was added).
    let fits = |p: Node, level: &Option<usize>| level.is_none_or(|l| paragraph_level(p) == l);
    // Each paragraph's and line's text as compared, worked out once.
    let now_loose: Vec<String> = targets.iter().map(|(p, _)| loose(&para_text(*p))).collect();
    let line_loose: Vec<String> = lines.iter().map(|(_, t)| loose(t)).collect();
    let mut kept = vec![false; targets.len()];
    let mut emitted: BTreeSet<usize> = BTreeSet::new();
    let mut next = 0;
    let mut rebuilt = String::new();
    for (k, (level, text)) in lines.iter().enumerate() {
        let same = (next..targets.len())
            .find(|j| fits(targets[*j].0, level) && now_loose[*j] == line_loose[k]);
        // The next paragraph is this line's to change unless a later line
        // keeps it as it is: then this line was added before it.
        let kept_later = |j: usize| {
            let p = targets[j].0;
            (k + 1..lines.len()).any(|m| fits(p, &lines[m].0) && now_loose[j] == line_loose[m])
        };
        let taken = same.or_else(|| {
            (next < targets.len() && fits(targets[next].0, level) && !kept_later(next))
                .then_some(next)
        });
        match taken {
            Some(j) => {
                let (p, before) = &targets[j];
                if kept.iter().any(|k| *k) {
                    for blank in before {
                        rebuilt.push_str(source(xml, *blank));
                        emitted.insert(blank.range().start);
                    }
                }
                kept[j] = true;
                emitted.insert(p.range().start);
                next = j + 1;
                let now = para_text(*p);
                if now_loose[j] == line_loose[k] {
                    rebuilt.push_str(source(xml, *p));
                } else {
                    let span = changed_span(&now, text, true);
                    rebuilt.push_str(&rebuild_paragraph(xml, *p, label, &[span], false)?);
                }
            }
            None => {
                let nearest = next.min(targets.len() - 1);
                let (anchor, at) = match level {
                    Some(level) => (
                        (0..=nearest)
                            .rev()
                            .chain(nearest + 1..targets.len())
                            .map(|j| targets[j].0)
                            .find(|p| paragraph_level(*p) == *level)
                            .unwrap_or(targets[nearest].0),
                        *level,
                    ),
                    None => {
                        let last = targets[targets.len() - 1].0;
                        (last, paragraph_level(last))
                    }
                };
                rebuilt.push_str(&new_paragraph(text, Some(anchor), at, xml, &pa));
            }
        }
    }
    for (j, (p, _)) in targets.iter().enumerate() {
        if !kept[j] && holds_more_than_text(*p) {
            return Err(format!(
                "{label}: its line {} holds a field or an equation that this change would remove; keep that line as it is, or ask the user to make this change",
                j + 1
            ));
        }
    }
    let span = targets[0].0.range().start..targets[targets.len() - 1].0.range().end;
    if paras.iter().any(|p| {
        span.contains(&p.range().start)
            && !emitted.contains(&p.range().start)
            && para_text(*p).trim().is_empty()
            && holds_more_than_text(*p)
    }) {
        return Err(format!(
            "{label}: a paragraph holds an equation or other content this change would remove; keep the lines around it, or ask the user to make this change"
        ));
    }
    Ok((span, rebuilt))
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
            "{label}: the text holds a control character, which a slide cannot hold"
        ));
    }
    Ok(())
}

fn table_of<'a, 'i>(shape: Node<'a, 'i>) -> Option<Node<'a, 'i>> {
    shape
        .descendants()
        .find(|n| n.is_element() && n.tag_name().name() == "tbl")
}

/// The groups of paragraphs a shape's text lives in, in the reader's
/// order: a text shape's one group, or a table's cells, one group each.
fn shape_containers<'a, 'i>(shape: Node<'a, 'i>) -> Vec<Vec<Node<'a, 'i>>> {
    match shape.tag_name().name() {
        "sp" => vec![
            child(shape, "txBody")
                .map(|b| children(b, "p").collect())
                .unwrap_or_default(),
        ],
        "graphicFrame" => table_of(shape)
            .into_iter()
            .flat_map(|tbl| {
                children(tbl, "tr")
                    .flat_map(|tr| children(tr, "tc"))
                    .map(|tc| {
                        child(tc, "txBody")
                            .map(|b| children(b, "p").collect())
                            .unwrap_or_default()
                    })
                    .collect::<Vec<_>>()
            })
            .collect(),
        _ => Vec::new(),
    }
}

/// The paragraphs a shape's text lives in, in the reader's order.
fn shape_paragraphs<'a, 'i>(shape: Node<'a, 'i>) -> Vec<Node<'a, 'i>> {
    shape_containers(shape).into_iter().flatten().collect()
}

/// Why a phrase is not found in one paragraph, in the way that works for
/// where it runs: across a line break, across a text's or a cell's
/// paragraphs, across cells, or not there at all.
fn not_found(label: &str, find: &str, find_text: &str, node: Node, shape: &Shape) -> String {
    let flat = |t: &str| fold(&t.replace(['\n', '\r'], " "));
    let needle = flat(find_text);
    let containers = shape_containers(node);
    let table = node.tag_name().name() == "graphicFrame";
    let joined = |c: &[Node]| {
        flat(
            &c.iter()
                .map(|p| para_text(*p))
                .collect::<Vec<_>>()
                .join(" "),
        )
    };
    let in_one = containers
        .iter()
        .flatten()
        .any(|p| flat(&para_text(*p)).contains(&needle));
    if in_one && find_text.contains('\n') {
        // The find has <br> where the text has none.
        format!(
            "{label} does not contain \"{find}\"; it holds \"{}\"",
            shape_as_shown(shape)
        )
    } else if in_one {
        format!(
            "{label}: \"{find}\" runs across a line break, which read_document shows as <br>; write the break as <br> in find"
        )
    } else if containers.iter().any(|c| joined(c).contains(&needle)) {
        if table {
            format!(
                "{label}: \"{find}\" runs across two paragraphs of a table cell; change the part in each on its own"
            )
        } else {
            format!(
                "{label}: \"{find}\" runs across two paragraphs, two lines as read_document shows them; change the part in each on its own, or rewrite the shape"
            )
        }
    } else if table && joined(&containers.concat()).contains(&needle) {
        format!("{label}: \"{find}\" runs across two table cells; change each cell on its own")
    } else {
        format!(
            "{label} does not contain \"{find}\"; it holds \"{}\"",
            shape_as_shown(shape)
        )
    }
}

/// Char spans of a paragraph's text and what replaces each.
type Spans = Vec<(usize, usize, String)>;

/// The phrases replaced in one paragraph.
struct ParaEdit {
    range: Range<usize>,
    /// Its shape's label, for a refusal.
    label: String,
    /// Each phrase asked for, as a char range of the paragraph's text.
    phrases: Vec<(usize, usize)>,
    /// What each phrase comes down to: the part that differs and its text.
    spans: Spans,
}

/// One slide's changes, planned against its XML.
#[derive(Default)]
struct SlidePlan {
    /// Per paragraph (by its start byte): the phrases replaced in it.
    spans: BTreeMap<usize, ParaEdit>,
    /// Per shape number: its new text.
    rewrites: BTreeMap<usize, NewText>,
}

/// What a shape reads back as once the planned spans are replaced in its
/// paragraphs, read as the reader reads it: blank paragraphs left out.
fn read_after(shape: Node, spans: &BTreeMap<usize, ParaEdit>) -> Expected {
    let text_of = |p: Node| -> String {
        let now = para_text(p);
        match spans.get(&p.range().start) {
            Some(edit) => replaced(&now, &edit.spans),
            None => now,
        }
    };
    let body = |b: Option<Node>| -> String {
        b.map(|b| {
            children(b, "p")
                .map(text_of)
                .filter(|t| !t.trim().is_empty())
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default()
    };
    match table_of(shape).filter(|_| shape.tag_name().name() == "graphicFrame") {
        Some(tbl) => Expected::Table(
            children(tbl, "tr")
                .map(|tr| {
                    children(tr, "tc")
                        .map(|tc| loose(&body(child(tc, "txBody"))))
                        .collect()
                })
                .collect(),
        ),
        None => Expected::Text(loose(&body(child(shape, "txBody")))),
    }
}

fn slide_label(slide: usize, shape: usize) -> String {
    format!("slide {slide}, shape {shape}")
}

/// Why a shape's text cannot be changed, or `None` when it can be.
fn not_text(shape: &Shape, label: &str, rewriting: bool) -> Option<String> {
    match (&shape.content, rewriting) {
        (Content::Text(_), _) => None,
        (Content::Table(_), true) => Some(format!(
            "{label} is a table: change a cell's text with replace, giving the cell's text as find"
        )),
        (Content::Table(_), false) => None,
        (Content::None, _) => Some(format!(
            "{label} is a {}, which holds no text to change",
            shape.kind.name()
        )),
    }
}

/// The shape as read_document shows it, for a refusal to quote: bullet
/// marks, a line to a paragraph, <br> for a line break inside one; a table
/// row by row.
fn shape_as_shown(shape: &Shape) -> String {
    let shown = match &shape.content {
        Content::Table(rows) => rows
            .iter()
            .map(|r| {
                r.iter()
                    .map(|c| table_cell(c))
                    .collect::<Vec<_>>()
                    .join(" | ")
            })
            .collect::<Vec<_>>()
            .join(" / "),
        _ => shape.shown().unwrap_or_default(),
    };
    let mut out: String = shown.chars().take(400).collect();
    if shown.chars().count() > 400 {
        out.push('…');
    }
    out
}

/// Does `expect` name the shape's text, however read_document's form of
/// it was copied: with or without bullet marks, line breaks as <br> or as
/// new lines, typography and spacing loose?
fn expect_matches(expect: &str, shape: &Shape) -> bool {
    loose(&NewText::read(expect, shape.kind.bullets()).read_back())
        == loose(&shape.text().unwrap_or_default())
}

/// Plan the replaces and rewrites of one slide's shapes, setting what the
/// reader must then find in `expected`; problems are pushed.
fn plan_slide(
    xml: &str,
    slide: &Slide,
    changes: &[&Change],
    expected: &mut [Expected],
    problems: &mut Vec<String>,
) -> Result<SlidePlan, OfficeError> {
    let doc = parse_xml(xml)?;
    let nodes = shape_tree(doc.root_element())
        .map(numbered_shapes)
        .unwrap_or_default();
    let mut plan = SlidePlan::default();
    let mut replaced_in: BTreeSet<usize> = BTreeSet::new();
    for change in changes {
        let label = slide_label(change.slide, change.shape);
        let Some(shape) = change
            .shape
            .checked_sub(1)
            .and_then(|k| slide.shapes.get(k))
        else {
            problems.push(format!(
                "slide {} has no shape {}; it has {}, numbered as read_document shows them",
                change.slide,
                change.shape,
                slide.shapes.len()
            ));
            continue;
        };
        let node = nodes[change.shape - 1];
        match &change.op {
            Op::Rewrite { expect, text } => {
                if let Some(why) = not_text(shape, &label, true) {
                    problems.push(why);
                    continue;
                }
                if !expect_matches(expect, shape) {
                    problems.push(format!(
                        "{label} does not hold what was expected; it holds \"{}\". Read the deck again: it may have changed.",
                        shape_as_shown(shape)
                    ));
                    continue;
                }
                if let Err(e) = check_text(&label, text) {
                    problems.push(e);
                    continue;
                }
                if plan.rewrites.contains_key(&change.shape) || replaced_in.contains(&change.shape)
                {
                    problems.push(format!("{label} is changed twice in this call"));
                    continue;
                }
                let new = NewText::read(text, shape.kind.bullets());
                expected[change.shape - 1] = Expected::Text(loose(&new.read_back()));
                plan.rewrites.insert(change.shape, new);
            }
            Op::Replace { find, with } => {
                if let Some(why) = not_text(shape, &label, false) {
                    problems.push(why);
                    continue;
                }
                if let Err(e) = check_text(&label, with) {
                    problems.push(e);
                    continue;
                }
                if find.is_empty() {
                    problems.push(format!("{label}: find is empty"));
                    continue;
                }
                if find.contains(['\n', '\r']) {
                    problems.push(format!(
                        "{label}: find is text within one paragraph; write a line break inside it as <br>, as read_document shows it"
                    ));
                    continue;
                }
                if with.contains(['\n', '\r']) {
                    problems.push(format!(
                        "{label}: replace changes text within one paragraph, so its new text cannot start a new bullet or line; rewrite the shape to add one, or write <br> for a line break inside the paragraph"
                    ));
                    continue;
                }
                // <br> is a line break inside the paragraph, as shown.
                let find_text = cell_lines(find).join("\n");
                let with_text = cell_lines(with).join("\n");
                if plan.rewrites.contains_key(&change.shape) {
                    problems.push(format!("{label} is changed twice in this call"));
                    continue;
                }
                let needle = fold(&find_text);
                let mut found = Vec::new();
                for p in shape_paragraphs(node) {
                    let folded = fold(&para_text(p));
                    for (byte, _) in folded.match_indices(needle.as_str()) {
                        let s = folded[..byte].chars().count();
                        found.push((p, s, s + find_text.chars().count()));
                    }
                }
                let (p, s, e) = match found.as_slice() {
                    [] => {
                        problems.push(not_found(&label, find, &find_text, node, shape));
                        continue;
                    }
                    [one] => *one,
                    many => {
                        problems.push(format!(
                            "{label}: \"{find}\" appears {} times; give more of the text so it appears once",
                            many.len()
                        ));
                        continue;
                    }
                };
                let entry = plan
                    .spans
                    .entry(p.range().start)
                    .or_insert_with(|| ParaEdit {
                        range: p.range(),
                        label: label.clone(),
                        phrases: Vec::new(),
                        spans: Vec::new(),
                    });
                if entry.phrases.iter().any(|(a, b)| s < *b && *a < e) {
                    problems.push(format!(
                        "{label}: two phrases to change overlap at \"{find}\""
                    ));
                    continue;
                }
                // Only what differs between the phrase and its new text is
                // rebuilt, so a line break both keep stays as it is; two
                // changes that come down to one place would lose one.
                let (from, to, middle) = changed_span(&find_text, &with_text, false);
                let (ns, ne) = (s + from, s + to);
                if entry.spans.iter().any(|(a, b, _)| {
                    (ns < *b && *a < ne)
                        || (ns == ne && *a <= ns && ns <= *b)
                        || (a == b && ns <= *a && *a <= ne)
                }) {
                    problems.push(format!(
                        "{label}: two changes meet at the same place, at \"{find}\"; make them one change"
                    ));
                    continue;
                }
                entry.phrases.push((s, e));
                entry.spans.push((ns, ne, middle));
                replaced_in.insert(change.shape);
            }
        }
    }
    for shape in replaced_in {
        expected[shape - 1] = read_after(nodes[shape - 1], &plan.spans);
    }
    Ok(plan)
}

/// The slide's XML with its plan applied.
fn apply_plan(xml: &str, plan: &SlidePlan, slide_n: usize) -> Result<String, String> {
    let doc = parse_xml(xml).map_err(|e| e.to_string())?;
    let nodes = shape_tree(doc.root_element())
        .map(numbered_shapes)
        .unwrap_or_default();
    let mut splices: Vec<(Range<usize>, String)> = Vec::new();
    for (shape, new) in &plan.rewrites {
        let label = slide_label(slide_n, *shape);
        splices.push(rewrite_shape(xml, nodes[shape - 1], &label, new)?);
    }
    for edit in plan.spans.values() {
        let p = doc
            .descendants()
            .find(|n| n.is_element() && n.range() == edit.range)
            .expect("planned against this parse");
        splices.push((
            edit.range.clone(),
            rebuild_paragraph(xml, p, &edit.label, &edit.spans, true)?,
        ));
    }
    Ok(splice(xml, splices))
}

/// The relationships a copied slide may take with it, and the ids of those
/// it leaves: notes and comments belong to the slide they were written for.
fn copy_rels(rels_xml: &str, slide_n: usize) -> Result<(String, Vec<String>), String> {
    let doc = parse_xml(rels_xml).map_err(|e| e.to_string())?;
    let root = doc.root_element();
    let mut out = rels_xml[..start_tag_end(rels_xml, root.range().start)].to_string();
    let mut left = Vec::new();
    for rel in elements(root).filter(|n| n.tag_name().name() == "Relationship") {
        let kind = attr(rel, "Type").unwrap_or("");
        let short = kind.rsplit('/').next().unwrap_or("");
        match short {
            // A link to another slide can point there from the copy too.
            "slideLayout" | "image" | "hyperlink" | "slide" => out.push_str(source(rels_xml, rel)),
            "notesSlide" | "comments" => left.extend(attr(rel, "Id").map(str::to_string)),
            other => {
                let what = match other {
                    "chart" => "a chart".to_string(),
                    "diagramData" | "diagramLayout" | "diagramQuickStyle" | "diagramColors"
                    | "diagramDrawing" => "a diagram".to_string(),
                    "video" | "audio" | "media" => "video or audio".to_string(),
                    "oleObject" | "package" => "an embedded object".to_string(),
                    "tags" => "data an add-in keeps with it".to_string(),
                    _ => "content of its own".to_string(),
                };
                return Err(format!(
                    "slide {slide_n} holds {what}, which a copy cannot share with it; ask the user to duplicate the slide in their presentation program"
                ));
            }
        }
    }
    out.push_str(&format!("</{}>", qname(rels_xml, root)));
    Ok((out, left))
}

/// A copied slide's XML without the id its program gave the original, so
/// the two are not taken for one, and without the extensions that link to
/// what the copy left behind (a modern comment's link lives in one).
fn copy_cleaned(xml: &str, left: &[String], slide_n: usize) -> Result<String, String> {
    let doc = parse_xml(xml).map_err(|e| e.to_string())?;
    let mut cuts: BTreeMap<usize, Range<usize>> = BTreeMap::new();
    for ext in doc
        .descendants()
        .filter(|n| n.is_element() && n.tag_name().name() == "ext")
        .filter(|n| elements(*n).any(|c| c.tag_name().name() == "creationId"))
    {
        cuts.insert(ext.range().start, ext.range());
    }
    for node in doc.descendants().filter(|n| {
        n.is_element()
            && n.attributes().any(|a| {
                a.namespace() == Some(RELATIONSHIPS) && left.iter().any(|id| id == a.value())
            })
    }) {
        let Some(ext) = node
            .ancestors()
            .find(|a| a.is_element() && a.tag_name().name() == "ext")
        else {
            return Err(format!(
                "slide {slide_n} links its notes or comments into its content, which a copy cannot take; ask the user to duplicate the slide in their presentation program"
            ));
        };
        cuts.insert(ext.range().start, ext.range());
    }
    Ok(splice(
        xml,
        cuts.into_values().map(|r| (r, String::new())).collect(),
    ))
}

/// A copy planned: the slide it copies, the slide it goes after, its XML,
/// and its relationships.
struct PlannedCopy {
    source: usize,
    after: usize,
    xml: String,
    rels: String,
}

/// The changes made to the deck, as bytes when `write`, and the deck as
/// the reader must find it afterwards.
pub fn apply(
    pkg: &mut Package,
    main: &str,
    changes: &[Change],
    copies: &[Copy],
    write: bool,
) -> Result<Edited, EditError> {
    if changes.len() > MAX_CHANGES {
        return Err(refused(format!(
            "at most {MAX_CHANGES} changes in one call"
        )));
    }
    if copies.len() > MAX_COPIES {
        return Err(refused(format!("at most {MAX_COPIES} copies in one call")));
    }
    let pres_xml = pkg
        .part(main)?
        .ok_or_else(|| OfficeError::Unreadable(format!("the part {main} is missing")))?;
    {
        let pres = parse_xml(&pres_xml)?;
        if elements(pres.root_element()).any(|n| n.tag_name().name() == "modifyVerifier") {
            return Err(refused(
                "This deck asks for a password to change it. Ask the user to remove the password in their presentation program first, then try again.",
            ));
        }
    }
    let mut deck = Deck::open(pkg, main)?;
    let infos: Vec<SlideInfo> = deck.slides.clone();
    let count = infos.len();
    let mut slides: Vec<Slide> = Vec::with_capacity(count);
    for info in &infos {
        slides.push(deck.slide(pkg, info)?);
    }
    let mut expected: Vec<Vec<Expected>> = slides.iter().map(expected_of).collect();

    let mut problems: Vec<String> = Vec::new();
    let no_slide = |n: usize| {
        format!("there is no slide {n}; the deck has {count}, numbered as read_document shows them")
    };
    let mut by_slide: BTreeMap<usize, Vec<&Change>> = BTreeMap::new();
    for change in changes {
        if change.slide == 0 || change.slide > count {
            problems.push(no_slide(change.slide));
            continue;
        }
        by_slide.entry(change.slide).or_default().push(change);
    }
    // Per slide number: its XML with this call's changes made.
    let mut edited: BTreeMap<usize, String> = BTreeMap::new();
    for (n, list) in &by_slide {
        let info = &infos[n - 1];
        let xml = pkg
            .part(&info.part)?
            .ok_or_else(|| OfficeError::Unreadable(format!("the part {} is missing", info.part)))?;
        let plan = plan_slide(
            &xml,
            &slides[n - 1],
            list,
            &mut expected[n - 1],
            &mut problems,
        )?;
        if problems.is_empty() {
            edited.insert(*n, apply_plan(&xml, &plan, *n).map_err(refused)?);
        }
    }

    // Copies: each from the slide with this call's changes made, placed
    // after a slide by its number now, copies after the same slide in the
    // order given.
    let mut copies_after: BTreeMap<usize, Vec<Vec<Expected>>> = BTreeMap::new();
    let mut planned: Vec<PlannedCopy> = Vec::new();
    for (i, copy) in copies.iter().enumerate() {
        let label = format!("duplicate {}", i + 1);
        let Some(slide) = copy.slide.checked_sub(1).and_then(|k| slides.get(k)) else {
            problems.push(format!("{label}: {}", no_slide(copy.slide)));
            continue;
        };
        if copy.after == 0 || copy.after > count {
            problems.push(format!(
                "{label}: after is a slide number from 1 to {count}; the copy goes after that slide"
            ));
            continue;
        }
        let title = slide.title.clone().unwrap_or_default();
        if loose(&NewText::read(&copy.expect, false).read_back()) != loose(&title) {
            problems.push(format!(
                "{label}: slide {}'s title is not what was expected; it is \"{}\". Read the deck again: it may have changed.",
                copy.slide,
                opening(&title)
            ));
            continue;
        }
        let info = &infos[copy.slide - 1];
        let xml = match edited.get(&copy.slide) {
            Some(xml) => xml.clone(),
            None => pkg.part(&info.part)?.ok_or_else(|| {
                OfficeError::Unreadable(format!("the part {} is missing", info.part))
            })?,
        };
        let rels = pkg.part(&rels_name(&info.part))?.unwrap_or_else(|| {
            "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\"></Relationships>".into()
        });
        let (rels, left) = match copy_rels(&rels, copy.slide) {
            Ok(r) => r,
            Err(e) => {
                problems.push(format!("{label}: {e}"));
                continue;
            }
        };
        let mut shapes = expected[copy.slide - 1].clone();
        let rewrites: Vec<Change> = copy
            .texts
            .iter()
            .map(|(shape, text)| Change {
                slide: copy.slide,
                shape: *shape,
                op: Op::Rewrite {
                    // The shape as shown, so it reads back exactly as the
                    // shape's text, a line starting with a dash included.
                    expect: slide
                        .shapes
                        .get(shape.wrapping_sub(1))
                        .and_then(|s| s.shown())
                        .unwrap_or_default(),
                    text: text.clone(),
                },
            })
            .collect();
        let refs: Vec<&Change> = rewrites.iter().collect();
        let before = problems.len();
        let plan = plan_slide(&xml, slide, &refs, &mut shapes, &mut problems)?;
        for p in problems.iter_mut().skip(before) {
            *p = format!("{label}: {p}");
        }
        if problems.len() > before {
            continue;
        }
        let next = match apply_plan(&xml, &plan, copy.slide)
            .and_then(|x| copy_cleaned(&x, &left, copy.slide))
        {
            Ok(next) => next,
            Err(e) => {
                problems.push(format!("{label}: {e}"));
                continue;
            }
        };
        copies_after.entry(copy.after).or_default().push(shapes);
        planned.push(PlannedCopy {
            source: copy.slide,
            after: copy.after,
            xml: next,
            rels,
        });
    }
    if !problems.is_empty() {
        return Err(EditError::Refused(problems));
    }

    // The deck's new order.
    let mut order: Vec<Vec<Expected>> = Vec::new();
    for (i, shapes) in expected.into_iter().enumerate() {
        order.push(shapes);
        if let Some(list) = copies_after.remove(&(i + 1)) {
            order.extend(list);
        }
    }

    let mut part_changes: PartChanges = Vec::new();
    for (n, xml) in edited {
        parse_xml(&xml).map_err(|e| {
            OfficeError::Unreadable(format!("the changed slide would not be valid ({e})"))
        })?;
        part_changes.push((infos[n - 1].part.clone(), Some(xml.into_bytes())));
    }
    if !planned.is_empty() {
        part_changes.extend(copy_parts(pkg, main, &pres_xml, &infos, &planned)?);
    }
    let bytes = if write {
        pkg.rewrite(&part_changes)?
    } else {
        Vec::new()
    };
    Ok(Edited {
        bytes,
        applied: changes.len() + copies.len(),
        expected: order,
    })
}

/// The parts a deck gains and changes when slides are copied: each copy's
/// slide part and relationships, the presentation's list of slides (and
/// of each section's slides, when it has sections) and its relationships,
/// and the package's content types.
fn copy_parts(
    pkg: &mut Package,
    main: &str,
    pres_xml: &str,
    infos: &[SlideInfo],
    copies: &[PlannedCopy],
) -> Result<PartChanges, EditError> {
    let pres_rels_name = rels_name(main);
    let pres_rels = pkg
        .part(&pres_rels_name)?
        .ok_or_else(|| OfficeError::Unreadable("the deck's relationships are missing".into()))?;
    let types = pkg
        .part("[Content_Types].xml")?
        .ok_or_else(|| OfficeError::Unreadable("the package's content types are missing".into()))?;
    let main_dir = main.rsplit_once('/').map(|(d, _)| d).unwrap_or("");

    // Fresh names: slide parts, relationship ids, and slide ids.
    let taken_parts: Vec<String> = pkg
        .names_under("")
        .into_iter()
        .map(|n| n.to_ascii_lowercase())
        .collect();
    let rels_doc = parse_xml(&pres_rels)?;
    let rid_first = elements(rels_doc.root_element())
        .filter_map(|r| attr(r, "Id"))
        .filter_map(|id| id.strip_prefix("rId").and_then(|n| n.parse::<u64>().ok()))
        .max()
        .unwrap_or(0)
        + 1;
    let pres = parse_xml(pres_xml)?;
    let list = child(pres.root_element(), "sldIdLst")
        .ok_or_else(|| OfficeError::Unreadable("the deck has no list of slides".into()))?;
    let ids: Vec<Node> = children(list, "sldId").collect();
    let id_first = ids
        .iter()
        .filter_map(|n| attr(*n, "id").and_then(|v| v.parse::<u64>().ok()))
        .max()
        .unwrap_or(255)
        .max(255)
        + 1;
    let rid_attr = ids
        .first()
        .and_then(|n| {
            let tag = &pres_xml[n.range().start..start_tag_end(pres_xml, n.range().start)];
            tag.split_whitespace()
                .filter_map(|a| a.split_once('='))
                .map(|(name, _)| name)
                .find(|name| name.ends_with(":id"))
                .map(str::to_string)
        })
        .unwrap_or_else(|| "r:id".to_string());
    let sld_q = ids
        .first()
        .map(|n| qname(pres_xml, *n).to_string())
        .unwrap_or_else(|| format!("{}sldId", prefix_of(qname(pres_xml, list))));
    // The sections' own lists of slides, when the deck has sections.
    let section_ids: Vec<Node> = pres
        .descendants()
        .filter(|n| {
            n.is_element()
                && n.tag_name().name() == "sldId"
                && n.tag_name().namespace() == Some(SECTIONS)
        })
        .collect();
    let last_section_list = pres.descendants().rfind(|n| {
        n.is_element()
            && n.tag_name().name() == "sldIdLst"
            && n.tag_name().namespace() == Some(SECTIONS)
    });

    let mut out: PartChanges = Vec::new();
    let mut new_rels = String::new();
    let mut new_types = String::new();
    // Per byte position: the new elements inserted there, in order.
    let mut inserts: BTreeMap<usize, String> = BTreeMap::new();
    let mut number = 1u64;
    for (k, copy) in copies.iter().enumerate() {
        let dir = infos[copy.source - 1]
            .part
            .rsplit_once('/')
            .map(|(d, _)| d.to_string())
            .unwrap_or_default();
        let name = loop {
            let candidate = format!("{dir}/slide{number}.xml");
            number += 1;
            if !taken_parts.contains(&candidate.to_ascii_lowercase())
                && !out.iter().any(|(n, _)| n.eq_ignore_ascii_case(&candidate))
            {
                break candidate;
            }
        };
        out.push((name.clone(), Some(copy.xml.clone().into_bytes())));
        out.push((rels_name(&name), Some(copy.rels.clone().into_bytes())));
        let rid = format!("rId{}", rid_first + k as u64);
        let id = id_first + k as u64;
        let target = match name.strip_prefix(&format!("{main_dir}/")) {
            Some(rel) if !main_dir.is_empty() => rel.to_string(),
            _ => format!("/{name}"),
        };
        new_rels.push_str(&format!(
            "<Relationship Id=\"{rid}\" Type=\"{SLIDE_REL}\" Target=\"{}\"/>",
            escape(&target)
        ));
        new_types.push_str(&format!(
            "<Override PartName=\"/{}\" ContentType=\"{SLIDE_TYPE}\"/>",
            escape(&name)
        ));
        let after = ids.get(copy.after - 1).or(ids.last());
        let anchor = after.map(|n| n.range().end).unwrap_or(0);
        inserts
            .entry(anchor)
            .or_default()
            .push_str(&format!("<{sld_q} id=\"{id}\" {rid_attr}=\"{rid}\"/>"));
        // In a deck with sections, the copy joins the section of the slide
        // it goes after.
        let after_id = after.and_then(|n| attr(*n, "id"));
        if let Some(entry) = section_ids.iter().find(|n| attr(**n, "id") == after_id) {
            let q = qname(pres_xml, *entry);
            inserts
                .entry(entry.range().end)
                .or_default()
                .push_str(&format!("<{q} id=\"{id}\"/>"));
        } else if let Some(section) = last_section_list {
            let own = source(pres_xml, section);
            if own.ends_with("/>") {
                return Err(refused(
                    "The deck's last section has no slides listed in a form this tool can add to; ask the user to duplicate the slide in their presentation program.",
                ));
            }
            let close = section.range().start + own.rfind("</").unwrap_or(own.len());
            let q = format!("{}sldId", prefix_of(qname(pres_xml, section)));
            inserts
                .entry(close)
                .or_default()
                .push_str(&format!("<{q} id=\"{id}\"/>"));
        }
    }
    let pres_next = splice(
        pres_xml,
        inserts
            .into_iter()
            .map(|(at, with)| (at..at, with))
            .collect(),
    );
    let close_before = |xml: &str, add: &str| -> Result<String, OfficeError> {
        let doc = parse_xml(xml)?;
        let root = doc.root_element();
        let end = root.range().end;
        let close = xml[..end].rfind("</").ok_or_else(|| {
            OfficeError::Unreadable("a list the copy joins is written empty".into())
        })?;
        let mut next = xml.to_string();
        next.insert_str(close, add);
        Ok(next)
    };
    let rels_next = close_before(&pres_rels, &new_rels)?;
    let types_next = close_before(&types, &new_types)?;
    for (what, xml) in [
        ("deck", &pres_next),
        ("deck's relationships", &rels_next),
        ("content types", &types_next),
    ] {
        parse_xml(xml).map_err(|e| {
            OfficeError::Unreadable(format!("the changed {what} would not be valid ({e})"))
        })?;
    }
    out.push((main.to_string(), Some(pres_next.into_bytes())));
    out.push((pres_rels_name, Some(rels_next.into_bytes())));
    out.push((
        "[Content_Types].xml".to_string(),
        Some(types_next.into_bytes()),
    ));
    Ok(out)
}

#[cfg(test)]
mod tests;
