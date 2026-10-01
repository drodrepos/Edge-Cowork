//! PowerPoint decks: slides in presentation order, each with its title,
//! the text of its shapes, its tables, and its speaker notes.

use std::collections::HashMap;

use roxmltree::Node;

use super::{
    Link, OfficeError, Package, Warnings, attr, child, children, elements, escape, link_words,
    markdown_table, parse_xml, prefix_of, qname, rel_id, splice,
};

pub const IMAGES: &str = "Images are not extracted.";
pub const CHARTS: &str = "Charts are not extracted.";
pub const DIAGRAMS: &str = "SmartArt diagrams are not extracted.";
pub const MEDIA: &str = "Audio and video are not extracted.";

/// The deepest outline level a slide paragraph can have; anything the
/// file claims beyond it is treated as this, never used as a size.
pub(crate) const MAX_LEVEL: usize = 8;

pub struct Deck {
    pub slides: Vec<SlideInfo>,
    pub warnings: Warnings,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlideInfo {
    pub n: usize,
    pub part: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Slide {
    pub n: usize,
    pub hidden: bool,
    /// The text of the first title shape that has any, its line breaks
    /// kept.
    pub title: Option<String>,
    pub shapes: Vec<Shape>,
    pub notes: Option<String>,
}

/// A numbered shape of a slide. The number is its place among
/// `numbered_shapes`, which the edits count by too.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Shape {
    pub n: usize,
    pub kind: Kind,
    pub content: Content,
    /// Its links to web and mail addresses.
    pub links: Vec<Link>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Title,
    Subtitle,
    /// A placeholder for text the layout gives a slide.
    Body,
    /// A placeholder waiting for a picture, chart, table, or other content.
    Placeholder,
    TextBox,
    /// A drawn shape, which may hold text.
    Drawing,
    Table,
    Picture,
    Media,
    Chart,
    Diagram,
    /// A frame holding something else, such as an embedded object.
    Object,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Kind::Title => "title",
            Kind::Subtitle => "subtitle",
            Kind::Body => "body",
            Kind::Placeholder => "placeholder",
            Kind::TextBox => "text box",
            Kind::Drawing => "shape",
            Kind::Table => "table",
            Kind::Picture => "picture",
            Kind::Media => "video or audio",
            Kind::Chart => "chart",
            Kind::Diagram => "diagram",
            Kind::Object => "object",
        }
    }

    /// Whether the shape's text reads as bullets: a placeholder's does,
    /// a text box's or a drawn shape's does not.
    pub(crate) fn bullets(self) -> bool {
        matches!(self, Kind::Subtitle | Kind::Body | Kind::Placeholder)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Content {
    /// A text body's paragraphs, blank ones dropped; `None` when the shape
    /// has no text body at all.
    Text(Option<Vec<Line>>),
    Table(Vec<Vec<String>>),
    None,
}

impl Shape {
    /// The shape's text, one paragraph to a line; `None` when it holds
    /// no text body.
    pub fn text(&self) -> Option<String> {
        match &self.content {
            Content::Text(Some(lines)) => Some(
                lines
                    .iter()
                    .map(|l| l.text.as_str())
                    .collect::<Vec<_>>()
                    .join("\n"),
            ),
            Content::Text(None) => Some(String::new()),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Line {
    pub level: usize,
    pub text: String,
}

/// The shapes of a slide's tree that carry numbers, in order, a group's
/// members in the group's place. The slide number, date, and footer
/// placeholders and connector lines carry none.
pub(crate) fn numbered_shapes<'a, 'i>(tree: Node<'a, 'i>) -> Vec<Node<'a, 'i>> {
    let mut out = Vec::new();
    collect_shapes(tree, &mut out);
    out
}

fn collect_shapes<'a, 'i>(tree: Node<'a, 'i>, out: &mut Vec<Node<'a, 'i>>) {
    for node in elements(tree) {
        match node.tag_name().name() {
            "sp" => {
                if !matches!(
                    placeholder_type(node).as_deref(),
                    Some("sldNum" | "dt" | "ftr")
                ) {
                    out.push(node);
                }
            }
            "pic" | "graphicFrame" => out.push(node),
            "grpSp" => collect_shapes(node, out),
            _ => {}
        }
    }
}

/// The paragraphs of `xml` whose properties are not where DrawingML puts
/// them, first and once: the byte ranges of every properties element
/// after a paragraph's first child, in order.
fn stray_paragraph_properties(xml: &str) -> Result<Vec<std::ops::Range<usize>>, OfficeError> {
    let doc = parse_xml(xml)?;
    let mut out = Vec::new();
    for p in doc
        .descendants()
        .filter(|n| n.is_element() && n.tag_name().name() == "p" && is_drawing(*n))
    {
        out.extend(
            elements(p)
                .skip(1)
                .filter(|c| c.tag_name().name() == "pPr" && is_drawing(*c))
                .map(|c| c.range()),
        );
    }
    Ok(out)
}

fn is_drawing(node: Node) -> bool {
    node.tag_name().namespace() == Some("http://schemas.openxmlformats.org/drawingml/2006/main")
}

/// `xml` with each paragraph keeping only its first properties element,
/// or `None` when every paragraph already does.
pub(crate) fn one_properties_per_paragraph(xml: &str) -> Result<Option<String>, OfficeError> {
    let stray = stray_paragraph_properties(xml)?;
    if stray.is_empty() {
        return Ok(None);
    }
    Ok(Some(splice(
        xml,
        stray.into_iter().map(|r| (r, String::new())).collect(),
    )))
}

/// Whether every paragraph of `xml` has its properties first and once.
pub(crate) fn paragraph_properties_in_place(xml: &str) -> Result<bool, OfficeError> {
    Ok(stray_paragraph_properties(xml)?.is_empty())
}

/// `xml` with every paragraph whose text holds line breaks written as one
/// paragraph a line, each in the paragraph's properties and its first
/// run's look, or `None` when no paragraph holds one. The building library
/// writes a slide's notes as one run with its line breaks left in it.
pub(crate) fn lines_as_paragraphs(xml: &str) -> Result<Option<String>, OfficeError> {
    let doc = parse_xml(xml)?;
    let mut spans = Vec::new();
    for p in doc
        .descendants()
        .filter(|n| n.is_element() && n.tag_name().name() == "p" && is_drawing(*n))
    {
        let runs: Vec<Node> = elements(p).filter(|c| c.tag_name().name() == "r").collect();
        let text: String = runs
            .iter()
            .filter_map(|r| child(*r, "t"))
            .map(|t| t.text().unwrap_or(""))
            .collect();
        if !text.contains(['\n', '\r']) {
            continue;
        }
        let pq = qname(xml, p);
        let a = prefix_of(pq);
        let props = elements(p)
            .next()
            .filter(|c| c.tag_name().name() == "pPr")
            .map(|c| &xml[c.range()])
            .unwrap_or("");
        let look = runs
            .first()
            .and_then(|r| child(*r, "rPr"))
            .map(|c| &xml[c.range()])
            .unwrap_or("");
        let rebuilt: String = text
            .replace("\r\n", "\n")
            .split(['\n', '\r'])
            .map(|line| {
                if line.is_empty() {
                    format!("<{pq}>{props}</{pq}>")
                } else {
                    format!(
                        "<{pq}>{props}<{a}r>{look}<{a}t>{}</{a}t></{a}r></{pq}>",
                        escape(line)
                    )
                }
            })
            .collect();
        spans.push((p.range(), rebuilt));
    }
    if spans.is_empty() {
        return Ok(None);
    }
    Ok(Some(splice(xml, spans)))
}

/// A new slide's `xml` without the placeholders it leaves empty, or `None`
/// when it has none. The building library puts every placeholder of a
/// slide's layout on the slide, filled or not, and an empty one shows its
/// prompt ("Caption") where the slide means nothing.
pub(crate) fn without_empty_placeholders(xml: &str) -> Result<Option<String>, OfficeError> {
    let doc = parse_xml(xml)?;
    let Some(tree) = shape_tree(doc.root_element()) else {
        return Ok(None);
    };
    let empty: Vec<std::ops::Range<usize>> = numbered_shapes(tree)
        .into_iter()
        .filter(|n| {
            n.tag_name().name() == "sp"
                && placeholder_type(*n).is_some()
                && text_body(*n).is_none_or(|lines| lines.is_empty())
        })
        .map(|n| n.range())
        .collect();
    if empty.is_empty() {
        return Ok(None);
    }
    Ok(Some(splice(
        xml,
        empty.into_iter().map(|r| (r, String::new())).collect(),
    )))
}

/// A notes page's `xml` with each of its placeholders (the slide's
/// picture, the notes, the page number) given its notes master's number
/// for that kind and, where it has none of its own, the master's place and
/// size; `None` when every one already has both. PowerPoint does not find
/// the boxes of the building library's notes pages in their master, as it
/// finds its own: without a place and size of their own, the notes ran off
/// the page in one line.
pub(crate) fn notes_box_from_master(
    xml: &str,
    master: &str,
) -> Result<Option<String>, OfficeError> {
    let master_doc = parse_xml(master)?;
    // Per placeholder kind in the master: its number and its place.
    type Place = (Option<String>, Option<[String; 4]>);
    let mut boxes: HashMap<String, Place> = HashMap::new();
    if let Some(tree) = shape_tree(master_doc.root_element()) {
        for sp in elements(tree).filter(|n| n.tag_name().name() == "sp") {
            let Some(kind) = placeholder_type(sp) else {
                continue;
            };
            let ph = child(sp, "nvSpPr")
                .and_then(|n| child(n, "nvPr"))
                .and_then(|n| child(n, "ph"));
            let idx = ph.and_then(|p| attr(p, "idx")).map(str::to_string);
            let place = child(sp, "spPr")
                .and_then(|p| child(p, "xfrm"))
                .and_then(|x| {
                    let off = child(x, "off")?;
                    let ext = child(x, "ext")?;
                    Some([
                        attr(off, "x")?.to_string(),
                        attr(off, "y")?.to_string(),
                        attr(ext, "cx")?.to_string(),
                        attr(ext, "cy")?.to_string(),
                    ])
                });
            boxes.entry(kind).or_insert((idx, place));
        }
    }
    let doc = parse_xml(xml)?;
    let Some(tree) = shape_tree(doc.root_element()) else {
        return Ok(None);
    };
    let mut splices: Vec<(std::ops::Range<usize>, String)> = Vec::new();
    for sp in elements(tree).filter(|n| n.tag_name().name() == "sp") {
        let Some(kind) = placeholder_type(sp) else {
            continue;
        };
        let Some((idx, place)) = boxes.get(&kind) else {
            continue;
        };
        let Some(ph) = child(sp, "nvSpPr")
            .and_then(|n| child(n, "nvPr"))
            .and_then(|n| child(n, "ph"))
        else {
            continue;
        };
        if let Some(idx) = idx
            && attr(ph, "idx") != Some(idx.as_str())
        {
            let start = ph.range().start;
            let end = super::start_tag_end(xml, start);
            let rebuilt = super::with_attribute(&xml[start..end], "idx", idx, &[]);
            splices.push((start..end, rebuilt));
        }
        let Some(sp_pr) = child(sp, "spPr") else {
            continue;
        };
        if child(sp_pr, "xfrm").is_some() {
            continue;
        }
        let Some([x, y, cx, cy]) = place else {
            continue;
        };
        let q = qname(xml, sp_pr);
        let a = match sp.lookup_prefix("http://schemas.openxmlformats.org/drawingml/2006/main") {
            Some("") | None => String::new(),
            Some(prefix) => format!("{prefix}:"),
        };
        let frame = format!(
            "<{a}xfrm><{a}off x=\"{x}\" y=\"{y}\"/><{a}ext cx=\"{cx}\" cy=\"{cy}\"/></{a}xfrm>"
        );
        let own = &xml[sp_pr.range()];
        let rebuilt = if let Some(open) = own.strip_suffix("/>") {
            format!("{}>{frame}</{q}>", open.trim_end())
        } else {
            let open = own.find('>').map_or(own.len(), |i| i + 1);
            format!("{}{frame}{}", &own[..open], &own[open..])
        };
        splices.push((sp_pr.range(), rebuilt));
    }
    if splices.is_empty() {
        return Ok(None);
    }
    Ok(Some(splice(xml, splices)))
}

/// A deck's presentation part with its notes pages the standard 7.5 by
/// 10 inches its notes master is laid out for, or `None` when they
/// already are. The building library makes them as tall as the slides are
/// wide.
pub(crate) fn standard_notes_page(xml: &str) -> Result<Option<String>, OfficeError> {
    const WIDE: &str = "6858000";
    const TALL: &str = "9144000";
    let doc = parse_xml(xml)?;
    let Some(size) = child(doc.root_element(), "notesSz") else {
        return Ok(None);
    };
    if attr(size, "cx") == Some(WIDE) && attr(size, "cy") == Some(TALL) {
        return Ok(None);
    }
    let q = qname(xml, size);
    let mut text = xml.to_string();
    text.replace_range(size.range(), &format!("<{q} cx=\"{WIDE}\" cy=\"{TALL}\"/>"));
    Ok(Some(text))
}

/// A paragraph's text on one line, as the reader shows it and the edits
/// take it: a line break inside it written <br>.
pub(crate) fn shown_line(text: &str) -> String {
    text.replace("\r\n", "<br>").replace(['\n', '\r'], "<br>")
}

/// A paragraph's outline level; anything the file claims beyond the
/// deepest is taken as the deepest, never used as a size.
pub(crate) fn paragraph_level(p: Node) -> usize {
    child(p, "pPr")
        .and_then(|pr| attr(pr, "lvl"))
        .and_then(|l| l.parse::<usize>().ok())
        .unwrap_or(0)
        .min(MAX_LEVEL)
}

/// A line of bullets as a model writes them, the way the slide's markdown
/// shows them: two leading spaces (or a tab) per level, and a leading dash
/// or dot that is the bullet itself. Returns the level, the text, and
/// whether the line had a bullet mark.
pub(crate) fn bullet_line(raw: &str) -> (usize, &str, bool) {
    let indent: usize = raw
        .chars()
        .take_while(|c| *c == ' ' || *c == '\t')
        .map(|c| if c == '\t' { 2 } else { 1 })
        .sum();
    let rest = raw.trim_start();
    let (text, marked) = match ["- ", "* ", "• ", "– "]
        .iter()
        .find_map(|m| rest.strip_prefix(m))
    {
        Some(text) => (text, true),
        None => (rest, false),
    };
    ((indent / 2).min(MAX_LEVEL), text.trim(), marked)
}

/// The links in a shape's text and table cells: a run whose click opens
/// an outside address, joined with the runs right beside it in the same
/// paragraph that open the same address, since a program splits one link
/// into runs where its look changes.
fn shape_links(node: Node, targets: &HashMap<&str, &str>) -> Vec<Link> {
    let mut out: Vec<Link> = Vec::new();
    for p in node
        .descendants()
        .filter(|n| n.is_element() && n.tag_name().name() == "p")
    {
        let mut joining: Option<&str> = None;
        for c in elements(p) {
            let target = (c.tag_name().name() == "r")
                .then(|| child(c, "rPr"))
                .flatten()
                .and_then(|pr| child(pr, "hlinkClick"))
                .and_then(rel_id)
                .and_then(|id| targets.get(id).copied());
            match target {
                Some(target) => {
                    let text = child(c, "t").and_then(|t| t.text()).unwrap_or("");
                    match out.last_mut() {
                        Some(last) if joining == Some(target) => last.text.push_str(text),
                        _ => out.push(Link {
                            text: text.to_string(),
                            target: target.to_string(),
                        }),
                    }
                    joining = Some(target);
                }
                None => joining = None,
            }
        }
    }
    for l in &mut out {
        l.text = link_words(&l.text);
    }
    out
}

/// The shape tree of a slide's root element.
pub(crate) fn shape_tree<'a, 'i>(root: Node<'a, 'i>) -> Option<Node<'a, 'i>> {
    child(root, "cSld").and_then(|c| child(c, "spTree"))
}

impl Deck {
    pub fn open(pkg: &mut Package, main_part: &str) -> Result<Self, OfficeError> {
        let text = pkg
            .part(main_part)?
            .ok_or_else(|| OfficeError::Unreadable(format!("the part {main_part} is missing")))?;
        let rels = pkg.rels(main_part)?;
        let by_id: HashMap<&str, &str> = rels
            .iter()
            .map(|r| (r.id.as_str(), r.target.as_str()))
            .collect();
        let doc = parse_xml(&text)?;
        let mut slides = Vec::new();
        if let Some(list) = child(doc.root_element(), "sldIdLst") {
            for id in children(list, "sldId") {
                if let Some(part) = rel_id(id).and_then(|rid| by_id.get(rid)) {
                    slides.push(SlideInfo {
                        n: slides.len() + 1,
                        part: part.to_string(),
                    });
                }
            }
        }
        Ok(Self {
            slides,
            warnings: Warnings::default(),
        })
    }

    pub fn slide(&mut self, pkg: &mut Package, info: &SlideInfo) -> Result<Slide, OfficeError> {
        let text = pkg
            .part(&info.part)?
            .ok_or_else(|| OfficeError::Unreadable(format!("the part {} is missing", info.part)))?;
        let doc = parse_xml(&text)?;
        let root = doc.root_element();
        let hidden =
            attr(root, "show").is_some_and(|s| s == "0" || s.eq_ignore_ascii_case("false"));
        let rels = pkg.rels(&info.part)?;
        let targets: HashMap<&str, &str> = rels
            .iter()
            .filter(|r| r.external && r.kind.ends_with("/hyperlink"))
            .map(|r| (r.id.as_str(), r.target.as_str()))
            .collect();
        let shapes: Vec<Shape> = shape_tree(root)
            .map(numbered_shapes)
            .unwrap_or_default()
            .into_iter()
            .enumerate()
            .map(|(i, node)| {
                let mut shape = self.shape(i + 1, node);
                shape.links = shape_links(node, &targets);
                shape
            })
            .collect();
        let title = shapes
            .iter()
            .filter(|s| s.kind == Kind::Title)
            .find_map(|s| s.text().filter(|t| !t.is_empty()));
        let notes = rels
            .iter()
            .find(|r| r.kind.ends_with("/notesSlide"))
            .map(|r| r.target.clone());
        let notes = match notes {
            Some(part) => self.notes(pkg, &part)?,
            None => None,
        };
        Ok(Slide {
            n: info.n,
            hidden,
            title,
            shapes,
            notes,
        })
    }

    fn shape(&mut self, n: usize, node: Node) -> Shape {
        let (kind, content) = match node.tag_name().name() {
            "sp" => {
                let kind = match placeholder_type(node).as_deref() {
                    Some("title" | "ctrTitle") => Kind::Title,
                    Some("subTitle") => Kind::Subtitle,
                    Some("body" | "obj") => Kind::Body,
                    Some(_) => Kind::Placeholder,
                    None if child(node, "nvSpPr")
                        .and_then(|n| child(n, "cNvSpPr"))
                        .and_then(|n| attr(n, "txBox"))
                        .is_some_and(|v| v == "1" || v == "true") =>
                    {
                        Kind::TextBox
                    }
                    None => Kind::Drawing,
                };
                (kind, Content::Text(text_body(node)))
            }
            "pic" => {
                let media = child(node, "nvPicPr")
                    .and_then(|n| child(n, "nvPr"))
                    .is_some_and(|n| {
                        elements(n)
                            .any(|c| matches!(c.tag_name().name(), "videoFile" | "audioFile"))
                    });
                self.warnings.note(if media { MEDIA } else { IMAGES });
                (
                    if media { Kind::Media } else { Kind::Picture },
                    Content::None,
                )
            }
            _ => {
                let data = child(node, "graphic").and_then(|g| child(g, "graphicData"));
                match data {
                    Some(data) => {
                        if let Some(tbl) = child(data, "tbl") {
                            (Kind::Table, Content::Table(table_rows(tbl)))
                        } else if elements(data).any(|c| c.tag_name().name() == "chart") {
                            self.warnings.note(CHARTS);
                            (Kind::Chart, Content::None)
                        } else if attr(data, "uri").is_some_and(|u| u.contains("/diagram")) {
                            self.warnings.note(DIAGRAMS);
                            (Kind::Diagram, Content::None)
                        } else {
                            (Kind::Object, Content::None)
                        }
                    }
                    None => (Kind::Object, Content::None),
                }
            }
        };
        Shape {
            n,
            kind,
            content,
            links: Vec::new(),
        }
    }

    fn notes(&mut self, pkg: &mut Package, part: &str) -> Result<Option<String>, OfficeError> {
        let Some(text) = pkg.part(part)? else {
            return Ok(None);
        };
        let doc = parse_xml(&text)?;
        let Some(tree) = shape_tree(doc.root_element()) else {
            return Ok(None);
        };
        let mut lines = Vec::new();
        for node in elements(tree).filter(|n| n.tag_name().name() == "sp") {
            if placeholder_type(node).as_deref() == Some("body") {
                lines.extend(
                    text_body(node)
                        .unwrap_or_default()
                        .into_iter()
                        .map(|l| l.text),
                );
            }
        }
        let joined = lines.join("\n");
        Ok((!joined.trim().is_empty()).then_some(joined))
    }
}

impl Shape {
    /// The shape's text in the form the edits take: a paragraph to a line,
    /// <br> for a line break inside one; `None` when it holds no text.
    pub fn edit_text(&self) -> Option<String> {
        match &self.content {
            Content::Text(Some(lines)) => Some(
                lines
                    .iter()
                    .map(|l| shown_line(&l.text))
                    .collect::<Vec<_>>()
                    .join("\n"),
            ),
            Content::Text(None) => Some(String::new()),
            _ => None,
        }
    }

    /// The shape as the slide's markdown shows it: its text (as bullets
    /// where it came from a placeholder), a paragraph to a line, or its
    /// table; `None` when it shows nothing.
    pub fn shown(&self) -> Option<String> {
        let text = match &self.content {
            Content::Text(Some(lines)) if !lines.is_empty() => {
                // A paragraph to a line: a line break inside one is shown
                // as <br>, as in a table cell, so it is never taken for a
                // paragraph of its own.
                let bullets = self.kind.bullets();
                lines
                    .iter()
                    .map(|l| {
                        let text = shown_line(&l.text);
                        if bullets {
                            format!("{}- {text}", "  ".repeat(l.level))
                        } else {
                            text
                        }
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            }
            Content::Table(rows) => markdown_table(rows).trim_end().to_string(),
            _ => return None,
        };
        (!text.is_empty()).then_some(text)
    }
}

impl Slide {
    /// The slide as markdown: a heading with its title, the text of its
    /// other shapes (as bullets where it came from a placeholder), tables,
    /// and the notes as a quote. Shapes with no text are left out; the
    /// index lists them.
    pub fn markdown(&self) -> String {
        // The heading is the title on one line, a label; a title of more
        // than one line is shown again below it in the form edits take,
        // since the heading cannot tell a paragraph from a line break.
        let mut out = match &self.title {
            Some(t) => format!("## Slide {}: {}", self.n, t.replace('\n', " ")),
            None => format!("## Slide {}", self.n),
        };
        if self.hidden {
            out.push_str(" (hidden)");
        }
        let mut title_shown = self.title.is_none();
        for shape in &self.shapes {
            let Some(text) = shape.shown() else {
                continue;
            };
            if shape.kind == Kind::Title && !title_shown {
                title_shown = true;
                if !text.contains('\n') && !text.contains("<br>") {
                    continue;
                }
            }
            out.push_str("\n\n");
            out.push_str(&text);
        }
        if let Some(notes) = &self.notes {
            out.push_str("\n\n> Notes: ");
            out.push_str(&notes.replace('\n', "\n> "));
        }
        out
    }
}

/// A table's cells, row by row, each cell's paragraphs one to a line.
pub(crate) fn table_rows(tbl: Node) -> Vec<Vec<String>> {
    children(tbl, "tr")
        .map(|tr| {
            children(tr, "tc")
                .map(|tc| {
                    text_body(tc)
                        .unwrap_or_default()
                        .iter()
                        .map(|l| l.text.as_str())
                        .collect::<Vec<_>>()
                        .join("\n")
                })
                .collect()
        })
        .collect()
}

pub(crate) fn placeholder_type(sp: Node) -> Option<String> {
    let ph = child(sp, "nvSpPr")
        .and_then(|n| child(n, "nvPr"))
        .and_then(|n| child(n, "ph"))?;
    Some(attr(ph, "type").unwrap_or("body").to_string())
}

/// The paragraphs of a shape's or cell's text body, blank ones dropped;
/// `None` when it has no text body.
fn text_body(node: Node) -> Option<Vec<Line>> {
    let body = child(node, "txBody")?;
    Some(
        children(body, "p")
            .filter_map(|p| {
                let level = paragraph_level(p);
                let mut text = String::new();
                for c in elements(p) {
                    match c.tag_name().name() {
                        "r" | "fld" => {
                            if let Some(t) = child(c, "t") {
                                text.push_str(t.text().unwrap_or(""));
                            }
                        }
                        "br" => text.push('\n'),
                        _ => {}
                    }
                }
                (!text.trim().is_empty()).then_some(Line { level, text })
            })
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::office::{Deadline, testkit};

    #[test]
    fn slides_come_in_presentation_order_with_titles_tables_and_notes() {
        let slide1 = r#"<p:sp><p:nvSpPr><p:cNvPr id="2" name="Title 1"/><p:cNvSpPr/><p:nvPr><p:ph type="ctrTitle"/></p:nvPr></p:nvSpPr><p:txBody><a:p><a:r><a:t>Quarterly </a:t></a:r><a:r><a:t>Review</a:t></a:r></a:p></p:txBody></p:sp>
<p:sp><p:nvSpPr><p:cNvPr id="3" name="Subtitle 2"/><p:cNvSpPr/><p:nvPr><p:ph type="subTitle" idx="1"/></p:nvPr></p:nvSpPr><p:txBody><a:p><a:r><a:t>Q3</a:t></a:r></a:p><a:p><a:endParaRPr/></a:p></p:txBody></p:sp>
<p:sp><p:nvSpPr><p:cNvPr id="4" name="Slide Number"/><p:cNvSpPr/><p:nvPr><p:ph type="sldNum"/></p:nvPr></p:nvSpPr><p:txBody><a:p><a:fld type="slidenum"><a:t>1</a:t></a:fld></a:p></p:txBody></p:sp>"#;
        let slide2 = r#"<p:sp><p:nvSpPr><p:cNvPr id="2" name="Title"/><p:cNvSpPr/><p:nvPr><p:ph type="title"/></p:nvPr></p:nvSpPr><p:txBody><a:p><a:r><a:t>Numbers</a:t></a:r></a:p></p:txBody></p:sp>
<p:sp><p:nvSpPr><p:cNvPr id="3" name="Content"/><p:cNvSpPr/><p:nvPr><p:ph idx="1"/></p:nvPr></p:nvSpPr><p:txBody><a:p><a:r><a:t>Revenue up</a:t></a:r></a:p><a:p><a:pPr lvl="1"/><a:r><a:t>by 12%</a:t></a:r></a:p></p:txBody></p:sp>
<p:graphicFrame><p:nvGraphicFramePr><p:cNvPr id="5" name="Table"/></p:nvGraphicFramePr><a:graphic><a:graphicData uri="http://schemas.openxmlformats.org/drawingml/2006/table"><a:tbl><a:tr><a:tc><a:txBody><a:p><a:r><a:t>Region</a:t></a:r></a:p></a:txBody></a:tc><a:tc><a:txBody><a:p><a:r><a:t>Sales</a:t></a:r></a:p></a:txBody></a:tc></a:tr><a:tr><a:tc><a:txBody><a:p><a:r><a:t>North</a:t></a:r></a:p></a:txBody></a:tc><a:tc><a:txBody><a:p><a:r><a:t>10</a:t></a:r></a:p></a:txBody></a:tc></a:tr></a:tbl></a:graphicData></a:graphic></p:graphicFrame>
<p:pic><p:nvPicPr><p:cNvPr id="6" name="Picture"/><p:cNvPicPr/><p:nvPr/></p:nvPicPr></p:pic>"#;
        let slide3 = r#"<p:grpSp><p:sp><p:nvSpPr><p:cNvPr id="7" name="TextBox"/><p:cNvSpPr txBox="1"/><p:nvPr/></p:nvSpPr><p:txBody><a:p><a:r><a:t>Free text</a:t></a:r><a:br/><a:r><a:t>second line</a:t></a:r></a:p></p:txBody></p:sp></p:grpSp>
<p:graphicFrame><a:graphic><a:graphicData uri="http://schemas.openxmlformats.org/drawingml/2006/chart"><c:chart xmlns:c="http://schemas.openxmlformats.org/drawingml/2006/chart"/></a:graphicData></a:graphic></p:graphicFrame>"#;
        let notes2 = r#"<p:sp><p:nvSpPr><p:cNvPr id="2" name="Slide Image"/><p:cNvSpPr/><p:nvPr><p:ph type="sldImg"/></p:nvPr></p:nvSpPr></p:sp>
<p:sp><p:nvSpPr><p:cNvPr id="3" name="Notes"/><p:cNvSpPr/><p:nvPr><p:ph type="body" idx="1"/></p:nvPr></p:nvSpPr><p:txBody><a:p><a:r><a:t>Mention the outlook.</a:t></a:r></a:p><a:p><a:r><a:t>Then pause.</a:t></a:r></a:p></p:txBody></p:sp>"#;
        let bytes = testkit::pptx(&[
            (slide1, None, false),
            (slide2, Some(notes2), false),
            (slide3, None, true),
        ]);
        let dir = tempfile::TempDir::new().unwrap();
        let path = testkit::write(dir.path(), "t.pptx", &bytes);
        let mut pkg = Package::open(&path, Deadline::none()).unwrap();
        let (format, main) = pkg.office_kind().unwrap().unwrap();
        assert_eq!(format, super::super::Format::Pptx);
        let mut deck = Deck::open(&mut pkg, &main).unwrap();
        assert_eq!(deck.slides.len(), 3);

        let s1 = deck.slide(&mut pkg, &deck.slides[0].clone()).unwrap();
        assert_eq!(s1.title.as_deref(), Some("Quarterly Review"));
        let line = |text: &str| Line {
            level: 0,
            text: text.into(),
        };
        assert_eq!(
            s1.shapes,
            vec![
                Shape {
                    n: 1,
                    kind: Kind::Title,
                    content: Content::Text(Some(vec![line("Quarterly Review")])),
                    links: Vec::new(),
                },
                Shape {
                    n: 2,
                    kind: Kind::Subtitle,
                    content: Content::Text(Some(vec![line("Q3")])),
                    links: Vec::new(),
                },
            ]
        );
        assert_eq!(s1.markdown(), "## Slide 1: Quarterly Review\n\n- Q3");

        let s2 = deck.slide(&mut pkg, &deck.slides[1].clone()).unwrap();
        assert_eq!(
            s2.notes.as_deref(),
            Some("Mention the outlook.\nThen pause.")
        );
        assert_eq!(
            s2.markdown(),
            "## Slide 2: Numbers\n\n- Revenue up\n  - by 12%\n\n| Region | Sales |\n| --- | --- |\n| North | 10 |\n\n> Notes: Mention the outlook.\n> Then pause."
        );

        let s3 = deck.slide(&mut pkg, &deck.slides[2].clone()).unwrap();
        assert!(s3.hidden);
        assert_eq!(s3.title, None);
        assert_eq!(
            s3.markdown(),
            "## Slide 3 (hidden)\n\nFree text<br>second line"
        );
        assert_eq!(deck.warnings.as_slice(), &[IMAGES, CHARTS]);
    }

    #[test]
    fn a_level_the_file_claims_is_clamped_never_used_as_a_size() {
        // The reviewer's slide: lvl="100000000000" asked for a 200 GB
        // string of indentation.
        let tree = r#"<p:sp><p:nvSpPr><p:cNvPr id="2" name="B"/><p:cNvSpPr/><p:nvPr><p:ph idx="1"/></p:nvPr></p:nvSpPr><p:txBody><a:p><a:pPr lvl="100000000000"/><a:r><a:t>deep</a:t></a:r></a:p><a:p><a:pPr lvl="18446744073709551615"/><a:r><a:t>deeper</a:t></a:r></a:p><a:p><a:pPr lvl="x"/><a:r><a:t>plain</a:t></a:r></a:p></p:txBody></p:sp>"#;
        let bytes = testkit::pptx(&[(tree, None, false)]);
        let dir = tempfile::TempDir::new().unwrap();
        let path = testkit::write(dir.path(), "t.pptx", &bytes);
        let mut pkg = Package::open(&path, Deadline::none()).unwrap();
        let (_, main) = pkg.office_kind().unwrap().unwrap();
        let mut deck = Deck::open(&mut pkg, &main).unwrap();
        let slide = deck.slide(&mut pkg, &deck.slides[0].clone()).unwrap();
        let Content::Text(Some(lines)) = &slide.shapes[0].content else {
            panic!()
        };
        assert_eq!(
            lines.iter().map(|l| l.level).collect::<Vec<_>>(),
            vec![8, 8, 0]
        );
        assert_eq!(
            slide.markdown(),
            format!(
                "## Slide 1\n\n{0}- deep\n{0}- deeper\n- plain",
                "  ".repeat(8)
            )
        );
    }

    #[test]
    fn every_shape_an_edit_can_address_is_numbered_in_order() {
        // An empty title and an empty body placeholder, a picture
        // placeholder, a group holding a drawn shape and a text box, a
        // connector, a table, a picture, and a chart; the slide number
        // carries no number, and neither does the connector.
        let tree = r#"<p:sp><p:nvSpPr><p:cNvPr id="9" name="Slide Number"/><p:cNvSpPr/><p:nvPr><p:ph type="sldNum"/></p:nvPr></p:nvSpPr><p:txBody><a:p><a:fld type="slidenum"><a:t>4</a:t></a:fld></a:p></p:txBody></p:sp>
<p:sp><p:nvSpPr><p:cNvPr id="2" name="Title"/><p:cNvSpPr/><p:nvPr><p:ph type="title"/></p:nvPr></p:nvSpPr><p:txBody><a:bodyPr/><a:p><a:endParaRPr/></a:p></p:txBody></p:sp>
<p:sp><p:nvSpPr><p:cNvPr id="3" name="Content"/><p:cNvSpPr/><p:nvPr><p:ph idx="1"/></p:nvPr></p:nvSpPr><p:spPr/></p:sp>
<p:sp><p:nvSpPr><p:cNvPr id="4" name="Picture Placeholder"/><p:cNvSpPr/><p:nvPr><p:ph type="pic" idx="2"/></p:nvPr></p:nvSpPr><p:spPr/></p:sp>
<p:grpSp><p:sp><p:nvSpPr><p:cNvPr id="5" name="Arrow"/><p:cNvSpPr/><p:nvPr/></p:nvSpPr><p:txBody><a:p><a:r><a:t>Next</a:t></a:r></a:p></p:txBody></p:sp><p:sp><p:nvSpPr><p:cNvPr id="6" name="TextBox"/><p:cNvSpPr txBox="1"/><p:nvPr/></p:nvSpPr><p:txBody><a:p><a:r><a:t>Aside</a:t></a:r></a:p></p:txBody></p:sp></p:grpSp>
<p:cxnSp><p:nvCxnSpPr><p:cNvPr id="7" name="Line"/><p:cNvCxnSpPr/><p:nvPr/></p:nvCxnSpPr></p:cxnSp>
<p:graphicFrame><a:graphic><a:graphicData uri="http://schemas.openxmlformats.org/drawingml/2006/table"><a:tbl><a:tr><a:tc><a:txBody><a:p><a:r><a:t>A</a:t></a:r></a:p></a:txBody></a:tc></a:tr></a:tbl></a:graphicData></a:graphic></p:graphicFrame>
<p:pic><p:nvPicPr><p:cNvPr id="8" name="Picture"/><p:cNvPicPr/><p:nvPr/></p:nvPicPr></p:pic>
<p:graphicFrame><a:graphic><a:graphicData uri="http://schemas.openxmlformats.org/drawingml/2006/chart"><c:chart xmlns:c="http://schemas.openxmlformats.org/drawingml/2006/chart"/></a:graphicData></a:graphic></p:graphicFrame>"#;
        let bytes = testkit::pptx(&[(tree, None, false)]);
        let dir = tempfile::TempDir::new().unwrap();
        let path = testkit::write(dir.path(), "t.pptx", &bytes);
        let mut pkg = Package::open(&path, Deadline::none()).unwrap();
        let (_, main) = pkg.office_kind().unwrap().unwrap();
        let mut deck = Deck::open(&mut pkg, &main).unwrap();
        let slide = deck.slide(&mut pkg, &deck.slides[0].clone()).unwrap();
        let listed: Vec<(usize, &str, Option<String>)> = slide
            .shapes
            .iter()
            .map(|s| (s.n, s.kind.name(), s.text()))
            .collect();
        let text = |t: &str| Some(t.to_string());
        assert_eq!(
            listed,
            vec![
                (1, "title", text("")),
                (2, "body", text("")),
                (3, "placeholder", text("")),
                (4, "shape", text("Next")),
                (5, "text box", text("Aside")),
                (6, "table", None),
                (7, "picture", None),
                (8, "chart", None),
            ]
        );
        assert_eq!(slide.title, None);
        assert_eq!(
            slide.markdown(),
            "## Slide 1\n\nNext\n\nAside\n\n| A |\n| --- |"
        );
    }

    #[test]
    fn a_second_title_is_shown_as_text_under_the_first() {
        let title = |id: u8, t: &str| {
            format!(
                r#"<p:sp><p:nvSpPr><p:cNvPr id="{id}" name="T"/><p:cNvSpPr/><p:nvPr><p:ph type="title"/></p:nvPr></p:nvSpPr><p:txBody><a:p><a:r><a:t>{t}</a:t></a:r></a:p></p:txBody></p:sp>"#
            )
        };
        let tree = format!("{}{}", title(2, "First"), title(3, "Second"));
        let bytes = testkit::pptx(&[(&tree, None, false)]);
        let dir = tempfile::TempDir::new().unwrap();
        let path = testkit::write(dir.path(), "t.pptx", &bytes);
        let mut pkg = Package::open(&path, Deadline::none()).unwrap();
        let (_, main) = pkg.office_kind().unwrap().unwrap();
        let mut deck = Deck::open(&mut pkg, &main).unwrap();
        let slide = deck.slide(&mut pkg, &deck.slides[0].clone()).unwrap();
        assert_eq!(slide.markdown(), "## Slide 1: First\n\nSecond");
    }

    #[test]
    fn a_paragraph_keeps_its_first_properties_only() {
        // The building library writes properties before each run of a
        // paragraph; DrawingML takes them once, first.
        let xml = r#"<p:sld xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main"><a:p><a:pPr marL="342900"><a:buChar char="x"/></a:pPr><a:r><a:t>A</a:t></a:r><a:pPr indent="0"><a:buNone/></a:pPr><a:r><a:t>B</a:t></a:r><a:pPr/><a:r><a:t>C</a:t></a:r></a:p><a:p><a:r><a:t>D</a:t></a:r></a:p></p:sld>"#;
        assert!(!paragraph_properties_in_place(xml).unwrap());
        let fixed = one_properties_per_paragraph(xml).unwrap().unwrap();
        assert_eq!(
            fixed,
            r#"<p:sld xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main"><a:p><a:pPr marL="342900"><a:buChar char="x"/></a:pPr><a:r><a:t>A</a:t></a:r><a:r><a:t>B</a:t></a:r><a:r><a:t>C</a:t></a:r></a:p><a:p><a:r><a:t>D</a:t></a:r></a:p></p:sld>"#
        );
        assert!(paragraph_properties_in_place(&fixed).unwrap());
        assert_eq!(one_properties_per_paragraph(&fixed).unwrap(), None);
    }

    #[test]
    fn notes_written_as_one_run_become_a_paragraph_a_line() {
        let xml = "<p:notes xmlns:a=\"http://schemas.openxmlformats.org/drawingml/2006/main\" xmlns:p=\"http://schemas.openxmlformats.org/presentationml/2006/main\"><p:txBody><a:p><a:r><a:rPr lang=\"en-US\" dirty=\"0\"/><a:t>Welcome &amp; hello.\n\nKeep it short.</a:t></a:r></a:p><a:p><a:r><a:t>One line</a:t></a:r></a:p></p:txBody></p:notes>";
        let fixed = lines_as_paragraphs(xml).unwrap().unwrap();
        assert_eq!(
            fixed,
            "<p:notes xmlns:a=\"http://schemas.openxmlformats.org/drawingml/2006/main\" xmlns:p=\"http://schemas.openxmlformats.org/presentationml/2006/main\"><p:txBody><a:p><a:r><a:rPr lang=\"en-US\" dirty=\"0\"/><a:t>Welcome &amp; hello.</a:t></a:r></a:p><a:p></a:p><a:p><a:r><a:rPr lang=\"en-US\" dirty=\"0\"/><a:t>Keep it short.</a:t></a:r></a:p><a:p><a:r><a:t>One line</a:t></a:r></a:p></p:txBody></p:notes>"
        );
        assert_eq!(lines_as_paragraphs(&fixed).unwrap(), None);
    }

    #[test]
    fn a_new_slide_loses_the_placeholders_it_left_empty() {
        let xml = r#"<p:sld xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main"><p:cSld><p:spTree><p:sp><p:nvSpPr><p:cNvPr id="2" name="T"/><p:cNvSpPr/><p:nvPr><p:ph type="title"/></p:nvPr></p:nvSpPr><p:txBody><a:p><a:r><a:t>Kept</a:t></a:r></a:p></p:txBody></p:sp><p:sp><p:nvSpPr><p:cNvPr id="3" name="C"/><p:cNvSpPr/><p:nvPr><p:ph type="body" idx="102"/></p:nvPr></p:nvSpPr><p:txBody><a:p><a:r><a:t></a:t></a:r></a:p></p:txBody></p:sp><p:sp><p:nvSpPr><p:cNvPr id="4" name="Box"/><p:cNvSpPr txBox="1"/><p:nvPr/></p:nvSpPr><p:txBody><a:p><a:endParaRPr/></a:p></p:txBody></p:sp><p:sp><p:nvSpPr><p:cNvPr id="5" name="N"/><p:cNvSpPr/><p:nvPr><p:ph type="sldNum"/></p:nvPr></p:nvSpPr><p:txBody><a:p><a:fld type="slidenum"><a:t>1</a:t></a:fld></a:p></p:txBody></p:sp></p:spTree></p:cSld></p:sld>"#;
        let fixed = without_empty_placeholders(xml).unwrap().unwrap();
        assert!(fixed.contains("Kept"));
        assert!(!fixed.contains(r#"name="C""#));
        // A text box is not a placeholder, and the slide number is not
        // numbered: both stay.
        assert!(fixed.contains(r#"name="Box""#));
        assert!(fixed.contains(r#"name="N""#));
        assert_eq!(without_empty_placeholders(&fixed).unwrap(), None);
    }

    #[test]
    fn a_notes_box_takes_the_masters_number_size_and_place() {
        // The building library writes each notes box as number 1 with no
        // size of its own, where its notes master's box is number 3: in
        // the first live run the notes ran off the page in one line.
        let master = r#"<p:notesMaster xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main"><p:cSld><p:spTree><p:sp><p:nvSpPr><p:cNvPr id="3" name="Slide Image"/><p:cNvSpPr/><p:nvPr><p:ph idx="2" type="sldImg"/></p:nvPr></p:nvSpPr><p:spPr><a:xfrm><a:off x="685800" y="1143000"/><a:ext cx="5486400" cy="3086100"/></a:xfrm></p:spPr></p:sp><p:sp><p:nvSpPr><p:cNvPr id="5" name="Notes Placeholder 4"/><p:cNvSpPr/><p:nvPr><p:ph type="body" sz="quarter" idx="3"/></p:nvPr></p:nvSpPr><p:spPr><a:xfrm><a:off x="685800" y="4400550"/><a:ext cx="5486400" cy="3600450"/></a:xfrm><a:prstGeom prst="rect"><a:avLst/></a:prstGeom></p:spPr></p:sp></p:spTree></p:cSld></p:notesMaster>"#;
        let notes = r#"<p:notes xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main"><p:cSld><p:spTree><p:sp><p:nvSpPr><p:cNvPr id="2" name="Slide Image Placeholder 1"/><p:cNvSpPr/><p:nvPr><p:ph type="sldImg"/></p:nvPr></p:nvSpPr><p:spPr/></p:sp><p:sp><p:nvSpPr><p:cNvPr id="3" name="Notes Placeholder 2"/><p:cNvSpPr/><p:nvPr><p:ph type="body" idx="1"/></p:nvPr></p:nvSpPr><p:spPr/><p:txBody><a:bodyPr/><a:p><a:r><a:t>Welcome.</a:t></a:r></a:p></p:txBody></p:sp></p:spTree></p:cSld></p:notes>"#;
        let fixed = notes_box_from_master(notes, master).unwrap().unwrap();
        assert!(
            fixed.contains(r#"<p:ph idx="3" type="body"/></p:nvPr></p:nvSpPr><p:spPr><a:xfrm><a:off x="685800" y="4400550"/><a:ext cx="5486400" cy="3600450"/></a:xfrm></p:spPr>"#),
            "{fixed}"
        );
        assert!(
            fixed.contains(r#"<p:ph idx="2" type="sldImg"/></p:nvPr></p:nvSpPr><p:spPr><a:xfrm><a:off x="685800" y="1143000"/><a:ext cx="5486400" cy="3086100"/></a:xfrm></p:spPr>"#),
            "{fixed}"
        );
        assert_eq!(notes_box_from_master(&fixed, master).unwrap(), None);

        // The review's reproduction: a number written after a line break,
        // or on a tag with children, is replaced, never doubled.
        let spread = notes.replace(
            r#"<p:ph type="body" idx="1"/>"#,
            "<p:ph type=\"body\"\n\t\t idx=\"1\"></p:ph>",
        );
        let fixed = notes_box_from_master(&spread, master).unwrap().unwrap();
        assert!(
            fixed.contains("<p:ph idx=\"3\" type=\"body\"\n\t\t></p:ph>"),
            "{fixed}"
        );
        assert!(crate::office::parse_xml(&fixed).is_ok());
    }
}

#[cfg(test)]
mod link_tests {
    use std::collections::HashMap;

    use super::shape_links;
    use crate::office::{Link, parse_xml};

    fn link(text: &str, target: &str) -> Link {
        Link {
            text: text.into(),
            target: target.into(),
        }
    }

    /// Review of the PDF unit: runs to one address were joined across
    /// the words between them. A link split into runs by its look is one
    /// link; two links with words between them are two.
    #[test]
    fn runs_join_only_side_by_side_in_one_paragraph() {
        let xml = r#"<p:sp xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><p:txBody>
<a:p><a:r><a:rPr><a:hlinkClick r:id="rId5"/></a:rPr><a:t>the </a:t></a:r><a:r><a:rPr b="1"><a:hlinkClick r:id="rId5"/></a:rPr><a:t>full report</a:t></a:r><a:r><a:t> or </a:t></a:r><a:r><a:rPr><a:hlinkClick r:id="rId5"/></a:rPr><a:t>again</a:t></a:r></a:p>
<a:p><a:r><a:rPr><a:hlinkClick r:id="rId5"/></a:rPr><a:t>next</a:t></a:r></a:p>
</p:txBody></p:sp>"#;
        let doc = parse_xml(xml).unwrap();
        let targets: HashMap<&str, &str> = [("rId5", "https://a.example")].into();
        assert_eq!(
            shape_links(doc.root_element(), &targets),
            [
                link("the full report", "https://a.example"),
                link("again", "https://a.example"),
                link("next", "https://a.example"),
            ]
        );
    }
}
