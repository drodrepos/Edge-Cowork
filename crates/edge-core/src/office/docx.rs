//! Word documents: the body as numbered blocks — paragraphs with the
//! style they carry, and tables — plus a markdown line for each.
//!
//! Numbers count body blocks in order, paragraphs and tables alike, so a
//! number is an address in the document and stays one when a table sits
//! between two paragraphs.

use std::collections::HashMap;

use roxmltree::Node;

use super::{
    Link, OfficeError, Package, Warnings, attr, child, elements, link_words, markdown_table,
    parse_xml, rel_id,
};

pub const IMAGES: &str = "Images are not extracted.";
pub const TRACKED: &str =
    "The document has tracked changes: deleted text is left out and inserted text is included.";
pub const EQUATIONS: &str = "Equations are not extracted.";
pub const NOTES: &str = "Footnotes and endnotes are not included.";
pub const COMMENTS: &str = "Comments are not included.";
pub const HEADERS: &str = "Headers and footers are not included.";
pub const EMBEDDED: &str = "Content embedded from another file is not included.";

/// Word's deepest list level; a file claiming more is treated as this.
const MAX_LEVEL: usize = 8;
/// A header or footer part larger than this is not a header: it is not
/// inflated for the side-part note.
const MAX_SIDE_PART_BYTES: u64 = 1024 * 1024;
/// The most header and footer bytes inflated altogether for the note.
/// A real document's are kilobytes; this is the bound on the work.
const MAX_SIDE_BYTES: u64 = 32 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Docx {
    pub blocks: Vec<Block>,
    pub warnings: Warnings,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Block {
    Paragraph(Paragraph),
    Table(Table),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Paragraph {
    pub n: usize,
    /// The paragraph style's name as the document names it ("Heading 1",
    /// "List Paragraph"); `None` for the default style.
    pub style: Option<String>,
    /// Outline level 1–9 when the style is a heading, or the Title.
    pub heading: Option<u8>,
    pub list: Option<ListItem>,
    pub text: String,
    /// Its links to web and mail addresses.
    pub links: Vec<Link>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ListItem {
    pub level: usize,
    pub ordered: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Table {
    pub n: usize,
    pub rows: Vec<Vec<String>>,
    /// The links in its cells, row by row.
    pub links: Vec<Link>,
}

impl Block {
    pub fn n(&self) -> usize {
        match self {
            Block::Paragraph(p) => p.n,
            Block::Table(t) => t.n,
        }
    }

    pub fn is_list_item(&self) -> bool {
        matches!(self, Block::Paragraph(p) if p.list.is_some())
    }

    /// The block as markdown, without a trailing newline.
    pub fn markdown(&self) -> String {
        match self {
            Block::Table(t) => markdown_table(&t.rows).trim_end().to_string(),
            Block::Paragraph(p) => {
                if let Some(level) = p.heading {
                    format!("{} {}", "#".repeat(level as usize), p.text)
                } else if let Some(item) = p.list {
                    format!(
                        "{}{} {}",
                        "  ".repeat(item.level),
                        if item.ordered { "1." } else { "-" },
                        p.text
                    )
                } else {
                    p.text.clone()
                }
            }
        }
    }
}

/// What goes between two rendered blocks: list items sit on adjacent
/// lines, everything else is its own paragraph.
pub fn separator(prev: &Block, next: &Block) -> &'static str {
    if prev.is_list_item() && next.is_list_item() {
        "\n"
    } else {
        "\n\n"
    }
}

#[derive(Debug, Default, Clone)]
struct Style {
    name: String,
    based_on: Option<String>,
    outline: Option<u8>,
    num: Option<(String, usize)>,
}

struct Reader {
    styles: HashMap<String, Style>,
    /// numId → abstractNumId
    nums: HashMap<String, String>,
    /// abstractNumId → ilvl → numFmt
    formats: HashMap<String, HashMap<usize, String>>,
    warnings: Warnings,
    next: usize,
    /// The document's links to outside addresses, by relationship id.
    targets: HashMap<String, String>,
    /// The links read since the paragraph or table began.
    links: Vec<Link>,
}

pub fn read(pkg: &mut Package, main_part: &str) -> Result<Docx, OfficeError> {
    let dir = main_part.rsplit_once('/').map(|(d, _)| d).unwrap_or("word");
    let mut reader = Reader {
        styles: HashMap::new(),
        nums: HashMap::new(),
        formats: HashMap::new(),
        warnings: Warnings::default(),
        next: 0,
        targets: pkg
            .rels(main_part)?
            .into_iter()
            .filter(|r| r.external && r.kind.ends_with("/hyperlink"))
            .map(|r| (r.id, r.target))
            .collect(),
        links: Vec::new(),
    };
    if let Some(text) = pkg.part(&format!("{dir}/styles.xml"))? {
        reader.load_styles(&text)?;
    }
    if let Some(text) = pkg.part(&format!("{dir}/numbering.xml"))? {
        reader.load_numbering(&text)?;
    }
    let text = pkg
        .part(main_part)?
        .ok_or_else(|| OfficeError::Unreadable(format!("the part {main_part} is missing")))?;
    let doc = parse_xml(&text)?;
    let body = child(doc.root_element(), "body")
        .ok_or_else(|| OfficeError::Unreadable("the document has no body".into()))?;
    let mut blocks = Vec::new();
    reader.read_body(body, &mut blocks);
    reader.note_side_parts(pkg, dir)?;
    Ok(Docx {
        blocks,
        warnings: reader.warnings,
    })
}

impl Reader {
    fn load_styles(&mut self, text: &str) -> Result<(), OfficeError> {
        let doc = parse_xml(text)?;
        for style in elements(doc.root_element()).filter(|s| s.tag_name().name() == "style") {
            if attr(style, "type").is_some_and(|t| t != "paragraph") {
                continue;
            }
            let Some(id) = attr(style, "styleId") else {
                continue;
            };
            let name = child(style, "name")
                .and_then(|n| attr(n, "val"))
                .unwrap_or(id)
                .to_string();
            let based_on = child(style, "basedOn")
                .and_then(|n| attr(n, "val"))
                .map(str::to_string);
            let ppr = child(style, "pPr");
            let outline = ppr
                .and_then(|p| child(p, "outlineLvl"))
                .and_then(|o| attr(o, "val"))
                .and_then(|v| v.parse::<u8>().ok())
                .filter(|v| *v < 9)
                .map(|v| v + 1);
            let num = ppr.and_then(|p| child(p, "numPr")).and_then(num_pr);
            self.styles.insert(
                id.to_string(),
                Style {
                    name,
                    based_on,
                    outline,
                    num,
                },
            );
        }
        Ok(())
    }

    fn load_numbering(&mut self, text: &str) -> Result<(), OfficeError> {
        let doc = parse_xml(text)?;
        for node in elements(doc.root_element()) {
            match node.tag_name().name() {
                "abstractNum" => {
                    let Some(id) = attr(node, "abstractNumId") else {
                        continue;
                    };
                    let mut levels = HashMap::new();
                    for lvl in elements(node).filter(|l| l.tag_name().name() == "lvl") {
                        let Some(ilvl) = attr(lvl, "ilvl").and_then(|v| v.parse().ok()) else {
                            continue;
                        };
                        let fmt = child(lvl, "numFmt")
                            .and_then(|f| attr(f, "val"))
                            .unwrap_or("decimal");
                        levels.insert(ilvl, fmt.to_string());
                    }
                    self.formats.insert(id.to_string(), levels);
                }
                "num" => {
                    if let (Some(id), Some(abs)) = (
                        attr(node, "numId"),
                        child(node, "abstractNumId").and_then(|a| attr(a, "val")),
                    ) {
                        self.nums.insert(id.to_string(), abs.to_string());
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// The style and the styles it is based on, nearest first. A style
    /// id the styles part does not define is still what the paragraph
    /// says about itself, so it comes back under its own id.
    fn style_chain(&self, id: &str) -> Vec<Style> {
        let mut out: Vec<Style> = Vec::new();
        let mut cur = Some(id.to_string());
        while let Some(id) = cur.take() {
            let Some(style) = self.styles.get(&id) else {
                if out.is_empty() {
                    out.push(Style {
                        name: id,
                        ..Style::default()
                    });
                }
                break;
            };
            if out.iter().any(|s| s.name == style.name) || out.len() > 12 {
                break;
            }
            out.push(style.clone());
            cur = style.based_on.clone();
        }
        out
    }

    fn list_item(&self, num_id: &str, ilvl: usize) -> Option<ListItem> {
        if num_id == "0" {
            return None;
        }
        let abs = self.nums.get(num_id)?;
        let fmt = self.formats.get(abs)?.get(&ilvl)?;
        match fmt.as_str() {
            "none" => None,
            "bullet" => Some(ListItem {
                level: ilvl,
                ordered: false,
            }),
            _ => Some(ListItem {
                level: ilvl,
                ordered: true,
            }),
        }
    }

    fn read_body(&mut self, body: Node, blocks: &mut Vec<Block>) {
        let mut nodes = Vec::new();
        body_nodes(body, &mut nodes);
        for c in nodes {
            match c.tag_name().name() {
                "p" => {
                    self.next += 1;
                    let p = self.paragraph(self.next, c);
                    blocks.push(Block::Paragraph(p));
                }
                "tbl" => {
                    self.next += 1;
                    let rows = self.table(c);
                    let links = std::mem::take(&mut self.links);
                    blocks.push(Block::Table(Table {
                        n: self.next,
                        rows,
                        links,
                    }));
                }
                _ => self.warnings.note(EMBEDDED),
            }
        }
    }

    fn paragraph(&mut self, n: usize, p: Node) -> Paragraph {
        let ppr = child(p, "pPr");
        let style_id = ppr
            .and_then(|pr| child(pr, "pStyle"))
            .and_then(|s| attr(s, "val"));
        let chain = style_id.map(|id| self.style_chain(id)).unwrap_or_default();
        let style = chain.first().map(|s| s.name.clone());
        let heading = chain
            .iter()
            .find_map(|s| heading_level(&s.name))
            .or_else(|| {
                chain
                    .iter()
                    .find_map(|s| s.outline)
                    .filter(|l| (1..=9).contains(l))
            });
        let num = ppr
            .and_then(|pr| child(pr, "numPr"))
            .and_then(num_pr)
            .or_else(|| chain.iter().find_map(|s| s.num.clone()));
        let list = num.and_then(|(id, ilvl)| self.list_item(&id, ilvl));
        let mut text = String::new();
        self.runs(p, &mut text);
        Paragraph {
            n,
            style,
            heading,
            list,
            text,
            links: std::mem::take(&mut self.links),
        }
    }

    fn runs(&mut self, node: Node, out: &mut String) {
        for c in elements(node) {
            match c.tag_name().name() {
                "r" => self.run(c, out),
                "del" | "moveFrom" => self.warnings.note(TRACKED),
                "ins" | "moveTo" => {
                    self.warnings.note(TRACKED);
                    self.runs(c, out);
                }
                "hyperlink" => {
                    let start = out.len();
                    self.runs(c, out);
                    if let Some(target) = rel_id(c).and_then(|id| self.targets.get(id)) {
                        self.links.push(Link {
                            text: link_words(&out[start..]),
                            target: target.clone(),
                        });
                    }
                }
                "smartTag" | "fldSimple" | "customXml" | "sdt" | "sdtContent" | "dir" | "bdo" => {
                    self.runs(c, out)
                }
                "oMath" | "oMathPara" => self.warnings.note(EQUATIONS),
                _ => {}
            }
        }
    }

    fn run(&mut self, run: Node, out: &mut String) {
        for c in elements(run) {
            match c.tag_name().name() {
                "t" => out.push_str(c.text().unwrap_or("")),
                "tab" => out.push('\t'),
                "br" | "cr" => out.push('\n'),
                "noBreakHyphen" => out.push('-'),
                "drawing" | "pict" | "object" => self.warnings.note(IMAGES),
                _ => {}
            }
        }
    }

    fn table(&mut self, tbl: Node) -> Vec<Vec<String>> {
        elements(tbl)
            .filter(|r| r.tag_name().name() == "tr")
            .map(|row| {
                elements(row)
                    .filter(|c| c.tag_name().name() == "tc")
                    .map(|cell| self.cell_text(cell))
                    .collect()
            })
            .collect()
    }

    fn cell_text(&mut self, cell: Node) -> String {
        let mut lines: Vec<String> = Vec::new();
        self.cell_lines(cell, &mut lines);
        lines.join("\n")
    }

    fn cell_lines(&mut self, node: Node, lines: &mut Vec<String>) {
        for c in elements(node) {
            match c.tag_name().name() {
                "p" => {
                    let mut text = String::new();
                    self.runs(c, &mut text);
                    lines.push(text);
                }
                "tbl" => {
                    for row in self.table(c) {
                        lines.push(row.join(" "));
                    }
                }
                "sdt" => {
                    if let Some(content) = child(c, "sdtContent") {
                        self.cell_lines(content, lines);
                    }
                }
                "customXml" => self.cell_lines(c, lines),
                _ => {}
            }
        }
    }

    /// Parts the body does not show, noted when they hold anything. A
    /// side part that cannot be read or parsed is not the body's
    /// problem and is passed over; only the deadline stops the read.
    /// The work is bounded by the bytes actually inflated.
    fn note_side_parts(&mut self, pkg: &mut Package, dir: &str) -> Result<(), OfficeError> {
        let mut left = MAX_SIDE_BYTES;
        for name in ["footnotes.xml", "endnotes.xml"] {
            if let Some(text) = side_part(pkg, &format!("{dir}/{name}"), None, &mut left)?
                && let Ok(doc) = parse_xml(&text)
                && elements(doc.root_element()).any(|n| attr(n, "type").is_none() && has_text(n))
            {
                self.warnings.note(NOTES);
            }
        }
        if let Some(text) = side_part(pkg, &format!("{dir}/comments.xml"), None, &mut left)?
            && let Ok(doc) = parse_xml(&text)
            && elements(doc.root_element()).any(|n| n.tag_name().name() == "comment")
        {
            self.warnings.note(COMMENTS);
        }
        // Headers and footers: many small candidates, so one that
        // declares more than a header ever holds is not opened.
        let side: Vec<String> = pkg
            .names_under(&format!("{dir}/"))
            .into_iter()
            .filter(|n| {
                let file = n.rsplit('/').next().unwrap_or(n);
                (file.starts_with("header") || file.starts_with("footer")) && file.ends_with(".xml")
            })
            .collect();
        for name in side {
            if left == 0 {
                break;
            }
            if let Some(text) = side_part(pkg, &name, Some(MAX_SIDE_PART_BYTES), &mut left)?
                && parse_xml(&text).is_ok_and(|doc| has_text(doc.root_element()))
            {
                self.warnings.note(HEADERS);
                break;
            }
        }
        Ok(())
    }
}

/// The body's paragraphs and tables in reading order, those inside content
/// controls and custom XML included, and content embedded from another
/// file (`altChunk`), which takes no number. Block numbers count the
/// paragraphs and tables here, so the reader and the edits agree on them.
pub(crate) fn body_nodes<'a, 'i>(node: Node<'a, 'i>, out: &mut Vec<Node<'a, 'i>>) {
    for c in elements(node) {
        match c.tag_name().name() {
            "p" | "tbl" | "altChunk" => out.push(c),
            "sdt" => {
                if let Some(content) = child(c, "sdtContent") {
                    body_nodes(content, out);
                }
            }
            "customXml" => body_nodes(c, out),
            _ => {}
        }
    }
}

/// The body's numbered blocks: block `n` is at index `n - 1`.
pub(crate) fn numbered_nodes<'a, 'i>(body: Node<'a, 'i>) -> Vec<Node<'a, 'i>> {
    let mut nodes = Vec::new();
    body_nodes(body, &mut nodes);
    nodes.retain(|n| n.tag_name().name() != "altChunk");
    nodes
}

/// One side part's text, within the bytes `left` for all of them. A
/// part declaring more than `max_declared` is not opened; a part that
/// cannot be read or parsed is passed over, and only the deadline stops
/// the read.
fn side_part(
    pkg: &mut Package,
    name: &str,
    max_declared: Option<u64>,
    left: &mut u64,
) -> Result<Option<String>, OfficeError> {
    if let Some(max) = max_declared
        && pkg
            .declared_size(name)
            .is_none_or(|declared| declared > max)
    {
        return Ok(None);
    }
    let text = match pkg.part(name) {
        Ok(Some(text)) => text,
        Ok(None) => return Ok(None),
        Err(OfficeError::TimedOut(secs)) => return Err(OfficeError::TimedOut(secs)),
        Err(OfficeError::TooLarge(_)) => {
            *left = 0;
            return Ok(None);
        }
        Err(_) => return Ok(None),
    };
    let inflated = text.len() as u64;
    if inflated > *left {
        *left = 0;
        return Ok(None);
    }
    *left -= inflated;
    Ok(Some(text))
}

fn num_pr(num_pr: Node) -> Option<(String, usize)> {
    let id = child(num_pr, "numId").and_then(|n| attr(n, "val"))?;
    let ilvl = child(num_pr, "ilvl")
        .and_then(|n| attr(n, "val"))
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(0)
        .min(MAX_LEVEL);
    Some((id.to_string(), ilvl))
}

/// Any non-blank `t` under the node.
fn has_text(node: Node) -> bool {
    node.descendants()
        .filter(|d| d.is_element() && d.tag_name().name() == "t")
        .any(|t| t.text().is_some_and(|s| !s.trim().is_empty()))
}

/// "heading 3" and "Heading3" → 3; "Title" → 1. Word names the built-in
/// styles this way in every language, whatever id the language gave them.
fn heading_level(name: &str) -> Option<u8> {
    let compact: String = name
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect::<String>()
        .to_ascii_lowercase();
    if compact == "title" {
        return Some(1);
    }
    let level: u8 = compact.strip_prefix("heading")?.parse().ok()?;
    (1..=9).contains(&level).then_some(level)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::office::{Deadline, testkit};

    /// Rewrite the uncompressed size an archive declares for one part,
    /// in its central directory entry and its local header, so the
    /// bytes inflate to something else than the archive claims.
    fn lie_about_size(bytes: &mut [u8], name: &str, size: u32) {
        let name = name.as_bytes();
        let mut i = 0;
        while i + 4 <= bytes.len() {
            let (size_at, len_at, name_at) = match &bytes[i..i + 4] {
                [0x50, 0x4B, 0x01, 0x02] => (24, 28, 46),
                [0x50, 0x4B, 0x03, 0x04] => (22, 26, 30),
                _ => {
                    i += 1;
                    continue;
                }
            };
            let name_len = u16::from_le_bytes([bytes[i + len_at], bytes[i + len_at + 1]]) as usize;
            if bytes.get(i + name_at..i + name_at + name_len) == Some(name) {
                bytes[i + size_at..i + size_at + 4].copy_from_slice(&size.to_le_bytes());
            }
            i += 4;
        }
    }

    fn read_docx(body: &str, extra: &[(&str, &str)]) -> Docx {
        let dir = tempfile::TempDir::new().unwrap();
        let path = testkit::write(dir.path(), "t.docx", &testkit::docx(body, extra));
        let mut pkg = Package::open(&path, Deadline::none()).unwrap();
        let (format, main) = pkg.office_kind().unwrap().unwrap();
        assert_eq!(format, super::super::Format::Docx);
        read(&mut pkg, &main).unwrap()
    }

    #[test]
    fn headings_lists_and_tables_come_back_numbered_in_body_order() {
        let body = r#"
<w:p><w:pPr><w:pStyle w:val="Heading1"/></w:pPr><w:r><w:t>Plan</w:t></w:r></w:p>
<w:p><w:r><w:t xml:space="preserve">First </w:t></w:r><w:r><w:t>sentence.</w:t></w:r></w:p>
<w:p><w:pPr><w:numPr><w:ilvl w:val="0"/><w:numId w:val="1"/></w:numPr></w:pPr><w:r><w:t>one</w:t></w:r></w:p>
<w:p><w:pPr><w:numPr><w:ilvl w:val="1"/><w:numId w:val="1"/></w:numPr></w:pPr><w:r><w:t>two</w:t></w:r></w:p>
<w:p><w:pPr><w:numPr><w:ilvl w:val="0"/><w:numId w:val="2"/></w:numPr></w:pPr><w:r><w:t>step</w:t></w:r></w:p>
<w:tbl><w:tr><w:tc><w:p><w:r><w:t>Item</w:t></w:r></w:p></w:tc><w:tc><w:p><w:r><w:t>Cost</w:t></w:r></w:p></w:tc></w:tr>
<w:tr><w:tc><w:p><w:r><w:t>Rent</w:t></w:r></w:p></w:tc><w:tc><w:p><w:r><w:t>1200</w:t></w:r></w:p></w:tc></w:tr></w:tbl>
<w:p><w:r><w:t>After.</w:t></w:r></w:p>
<w:sectPr/>"#;
        let d = read_docx(body, &[]);
        assert!(d.warnings.as_slice().is_empty(), "{:?}", d.warnings);
        assert_eq!(d.blocks.len(), 7);
        let Block::Paragraph(h) = &d.blocks[0] else {
            panic!()
        };
        assert_eq!(
            (h.n, h.heading, h.style.as_deref()),
            (1, Some(1), Some("heading 1"))
        );
        assert_eq!(d.blocks[0].markdown(), "# Plan");
        assert_eq!(d.blocks[1].markdown(), "First sentence.");
        assert_eq!(d.blocks[2].markdown(), "- one");
        assert_eq!(d.blocks[3].markdown(), "  - two");
        assert_eq!(d.blocks[4].markdown(), "1. step");
        let Block::Table(t) = &d.blocks[5] else {
            panic!()
        };
        assert_eq!(t.n, 6);
        assert_eq!(t.rows, vec![vec!["Item", "Cost"], vec!["Rent", "1200"]]);
        assert_eq!(
            d.blocks[5].markdown(),
            "| Item | Cost |\n| --- | --- |\n| Rent | 1200 |"
        );
        assert_eq!(d.blocks[6].n(), 7);
        assert_eq!(separator(&d.blocks[2], &d.blocks[3]), "\n");
        assert_eq!(separator(&d.blocks[4], &d.blocks[5]), "\n\n");
    }

    #[test]
    fn tracked_changes_images_and_side_parts_are_said_once() {
        let body = r#"
<w:p><w:r><w:t>Keep </w:t></w:r><w:del><w:r><w:delText>gone</w:delText></w:r></w:del><w:ins><w:r><w:t>added</w:t></w:r></w:ins></w:p>
<w:p><w:r><w:drawing/></w:r><w:r><w:drawing/></w:r></w:p>
<w:p><w:hyperlink><w:r><w:t>link text</w:t></w:r></w:hyperlink><w:r><w:tab/><w:t>tabbed</w:t><w:br/><w:t>broken</w:t></w:r></w:p>"#;
        let footnotes = r#"<?xml version="1.0"?><w:footnotes xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:footnote w:type="separator" w:id="-1"><w:p><w:r><w:separator/></w:r></w:p></w:footnote><w:footnote w:id="1"><w:p><w:r><w:t>A real note</w:t></w:r></w:p></w:footnote></w:footnotes>"#;
        let header = r#"<?xml version="1.0"?><w:hdr xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:p><w:r><w:t>Confidential</w:t></w:r></w:p></w:hdr>"#;
        let d = read_docx(
            body,
            &[
                ("word/footnotes.xml", footnotes),
                ("word/header1.xml", header),
            ],
        );
        assert_eq!(d.blocks[0].markdown(), "Keep added");
        assert_eq!(d.blocks[2].markdown(), "link text\ttabbed\nbroken");
        assert_eq!(d.warnings.as_slice(), &[TRACKED, IMAGES, NOTES, HEADERS]);
    }

    #[test]
    fn a_style_inherits_its_heading_and_list_from_the_style_it_is_based_on() {
        let styles = r#"<?xml version="1.0"?><w:styles xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
<w:style w:type="paragraph" w:styleId="Heading2"><w:name w:val="heading 2"/><w:pPr><w:outlineLvl w:val="1"/></w:pPr></w:style>
<w:style w:type="paragraph" w:styleId="MyHead"><w:name w:val="My Head"/><w:basedOn w:val="Heading2"/></w:style>
<w:style w:type="paragraph" w:styleId="Outlined"><w:name w:val="Outlined"/><w:pPr><w:outlineLvl w:val="2"/></w:pPr></w:style>
<w:style w:type="paragraph" w:styleId="ListBullet"><w:name w:val="List Bullet"/><w:pPr><w:numPr><w:numId w:val="1"/></w:numPr></w:pPr></w:style>
<w:style w:type="character" w:styleId="Strong"><w:name w:val="Strong"/></w:style>
</w:styles>"#;
        let body = r#"
<w:p><w:pPr><w:pStyle w:val="MyHead"/></w:pPr><w:r><w:t>Inherited</w:t></w:r></w:p>
<w:p><w:pPr><w:pStyle w:val="Outlined"/></w:pPr><w:r><w:t>By level</w:t></w:r></w:p>
<w:p><w:pPr><w:pStyle w:val="ListBullet"/></w:pPr><w:r><w:t>styled bullet</w:t></w:r></w:p>
<w:p><w:pPr><w:pStyle w:val="Missing"/></w:pPr><w:r><w:t>unknown style</w:t></w:r></w:p>"#;
        let d = read_docx(body, &[("word/styles.xml", styles)]);
        assert_eq!(d.blocks[0].markdown(), "## Inherited");
        let Block::Paragraph(p) = &d.blocks[0] else {
            panic!()
        };
        assert_eq!(p.style.as_deref(), Some("My Head"));
        assert_eq!(d.blocks[1].markdown(), "### By level");
        assert_eq!(d.blocks[2].markdown(), "- styled bullet");
        let Block::Paragraph(p) = &d.blocks[3] else {
            panic!()
        };
        assert_eq!(
            (p.style.as_deref(), p.heading, p.list),
            (Some("Missing"), None, None)
        );
    }

    #[test]
    fn levels_the_file_claims_are_clamped_never_used_as_sizes() {
        // The reviewer's file: an ilvl of 100000000000 would have sized
        // the indentation; an outline level of 255 overflowed a u8.
        let styles = r#"<?xml version="1.0"?><w:styles xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
<w:style w:type="paragraph" w:styleId="Over"><w:name w:val="Over"/><w:pPr><w:outlineLvl w:val="255"/></w:pPr></w:style>
</w:styles>"#;
        let body = r#"
<w:p><w:pPr><w:numPr><w:ilvl w:val="100000000000"/><w:numId w:val="1"/></w:numPr></w:pPr><w:r><w:t>deep bullet</w:t></w:r></w:p>
<w:p><w:pPr><w:numPr><w:ilvl w:val="1"/><w:numId w:val="1"/></w:numPr></w:pPr><w:r><w:t>level one</w:t></w:r></w:p>
<w:p><w:pPr><w:pStyle w:val="Over"/></w:pPr><w:r><w:t>no heading</w:t></w:r></w:p>"#;
        let levels: String = (0..=8)
            .map(|l| format!(r#"<w:lvl w:ilvl="{l}"><w:numFmt w:val="bullet"/></w:lvl>"#))
            .collect();
        let numbering = format!(
            r#"<?xml version="1.0"?><w:numbering xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:abstractNum w:abstractNumId="0">{levels}</w:abstractNum><w:num w:numId="1"><w:abstractNumId w:val="0"/></w:num></w:numbering>"#
        );
        let d = read_docx(
            body,
            &[
                ("word/styles.xml", styles),
                ("word/numbering.xml", &numbering),
            ],
        );
        let Block::Paragraph(p) = &d.blocks[0] else {
            panic!()
        };
        assert_eq!(p.list.map(|l| l.level), Some(8));
        assert_eq!(
            d.blocks[0].markdown(),
            format!("{}- deep bullet", "  ".repeat(8))
        );
        assert_eq!(d.blocks[1].markdown(), "  - level one");
        let Block::Paragraph(p) = &d.blocks[2] else {
            panic!()
        };
        assert_eq!(p.heading, None);
    }

    #[test]
    fn every_real_header_part_is_examined_and_a_huge_one_is_not_a_header() {
        // The first reviewer's file: 20,000 header parts, each inflating
        // to the part cap, all opened for one note. The second's: a
        // count cap that lost the note for a long document whose only
        // running header sat past the cap. Now the size decides.
        let empty = r#"<?xml version="1.0"?><w:hdr xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:p/></w:hdr>"#;
        let text = r#"<?xml version="1.0"?><w:hdr xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:p><w:r><w:t>Confidential</w:t></w:r></w:p></w:hdr>"#;
        let names: Vec<String> = (1..=40).map(|i| format!("word/header{i:05}.xml")).collect();
        let mut parts: Vec<(&str, &str)> = names.iter().map(|n| (n.as_str(), empty)).collect();
        parts.last_mut().unwrap().1 = text;
        let d = read_docx("<w:p><w:r><w:t>body</w:t></w:r></w:p>", &parts);
        assert_eq!(d.warnings.as_slice(), &[HEADERS]);

        let huge = format!("{}{}", text, " ".repeat(MAX_SIDE_PART_BYTES as usize + 1));
        let d = read_docx(
            "<w:p><w:r><w:t>body</w:t></w:r></w:p>",
            &[("word/header1.xml", &huge)],
        );
        assert!(d.warnings.as_slice().is_empty(), "{:?}", d.warnings);

        // The third reviewer's file: a side part that is not XML. Not
        // the body's problem.
        let d = read_docx(
            "<w:p><w:r><w:t>body</w:t></w:r></w:p>",
            &[("word/header1.xml", "<w:hdr><w:p><w:r><w:t>unclosed")],
        );
        assert_eq!(d.blocks.len(), 1);
        assert!(d.warnings.as_slice().is_empty());

        // Side parts that declare a hundred bytes and inflate to a few
        // megabytes each: the bound is on the bytes actually inflated,
        // so the scan stops after a few of them instead of running to
        // the deadline (fifth review). The text in the last part is
        // never reached; the body reads at once.
        let big = " ".repeat(4 * 1024 * 1024);
        let names: Vec<String> = (1..=20).map(|i| format!("word/header{i:03}.xml")).collect();
        let mut parts: Vec<(&str, &str)> =
            names.iter().map(|n| (n.as_str(), big.as_str())).collect();
        parts.last_mut().unwrap().1 = text;
        let mut bytes = testkit::docx("<w:p><w:r><w:t>body</w:t></w:r></w:p>", &parts);
        for name in &names {
            lie_about_size(&mut bytes, name, 100);
        }
        let dir = tempfile::TempDir::new().unwrap();
        let path = testkit::write(dir.path(), "sidebomb.docx", &bytes);
        let started = std::time::Instant::now();
        let mut pkg = Package::open(&path, Deadline::none()).unwrap();
        let (_, main) = pkg.office_kind().unwrap().unwrap();
        let d = read(&mut pkg, &main).unwrap();
        assert_eq!(d.blocks.len(), 1);
        assert!(d.warnings.as_slice().is_empty(), "{:?}", d.warnings);
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "{:?}",
            started.elapsed()
        );

        // A side part that declares a hundred bytes and inflates past
        // the part cap is refused at its declared size, so it costs no
        // more than it claimed; the part after it is still read.
        let liar = " ".repeat((crate::office::MAX_PART_BYTES + 1024) as usize);
        let mut bytes = testkit::docx(
            "<w:p><w:r><w:t>body</w:t></w:r></w:p>",
            &[("word/header1.xml", &liar), ("word/header2.xml", text)],
        );
        lie_about_size(&mut bytes, "word/header1.xml", 100);
        let path = testkit::write(dir.path(), "liar.docx", &bytes);
        let mut pkg = Package::open(&path, Deadline::none()).unwrap();
        assert!(
            matches!(
                pkg.part("word/header1.xml"),
                Err(OfficeError::Unreadable(_))
            ),
            "a part longer than it declares must not be read"
        );
        let (_, main) = pkg.office_kind().unwrap().unwrap();
        let started = std::time::Instant::now();
        let d = read(&mut pkg, &main).unwrap();
        assert_eq!(d.blocks.len(), 1);
        assert_eq!(d.warnings.as_slice(), &[HEADERS]);
        assert!(
            started.elapsed() < std::time::Duration::from_secs(1),
            "{:?}",
            started.elapsed()
        );

        // A footnotes part of a few hundred notes is over a megabyte;
        // it is read, and the note is made (sixth review: the header
        // size gate had been applied to it).
        let many_notes: String = (1..=500)
            .map(|i| {
                format!(
                    r#"<w:footnote w:id="{i}"><w:p><w:r><w:t>{}</w:t></w:r></w:p></w:footnote>"#,
                    "note text ".repeat(300)
                )
            })
            .collect();
        let big_notes = format!(
            r#"<?xml version="1.0"?><w:footnotes xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">{many_notes}</w:footnotes>"#
        );
        assert!(big_notes.len() as u64 > MAX_SIDE_PART_BYTES);
        let d = read_docx(
            "<w:p><w:r><w:t>body</w:t></w:r></w:p>",
            &[("word/footnotes.xml", &big_notes)],
        );
        assert_eq!(d.warnings.as_slice(), &[NOTES]);

        // A footnotes part too large to read is not the body's problem
        // either (fifth review: it refused the whole document).
        let huge_notes = format!(
            r#"<?xml version="1.0"?><w:footnotes xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">{}</w:footnotes>"#,
            " ".repeat((crate::office::MAX_PART_BYTES + 1024) as usize)
        );
        let d = read_docx(
            "<w:p><w:r><w:t>body</w:t></w:r></w:p>",
            &[("word/footnotes.xml", &huge_notes)],
        );
        assert_eq!(d.blocks.len(), 1);
        assert!(d.warnings.as_slice().is_empty(), "{:?}", d.warnings);

        // The work is bounded by bytes, not by a count: thirty-two
        // parts of a megabyte each, the text in the last, all read.
        let padded = format!(
            "{}{}",
            text,
            " ".repeat(MAX_SIDE_PART_BYTES as usize - text.len())
        );
        let names: Vec<String> = (1..=32).map(|i| format!("word/footer{i:03}.xml")).collect();
        let mut parts: Vec<(&str, &str)> = names.iter().map(|n| (n.as_str(), empty)).collect();
        parts.last_mut().unwrap().1 = &padded;
        let d = read_docx("<w:p><w:r><w:t>body</w:t></w:r></w:p>", &parts);
        assert_eq!(d.warnings.as_slice(), &[HEADERS]);
    }

    #[test]
    fn content_controls_are_read_and_nested_tables_flatten_into_the_cell() {
        let body = r#"
<w:sdt><w:sdtContent><w:p><w:r><w:t>Inside control</w:t></w:r></w:p></w:sdtContent></w:sdt>
<w:tbl><w:tr><w:tc><w:p><w:r><w:t>Outer</w:t></w:r></w:p><w:tbl><w:tr><w:tc><w:p><w:r><w:t>in</w:t></w:r></w:p></w:tc><w:tc><w:p><w:r><w:t>ner</w:t></w:r></w:p></w:tc></w:tr></w:tbl></w:tc></w:tr></w:tbl>"#;
        let d = read_docx(body, &[]);
        assert_eq!(d.blocks[0].markdown(), "Inside control");
        let Block::Table(t) = &d.blocks[1] else {
            panic!()
        };
        assert_eq!(t.rows, vec![vec!["Outer\nin ner"]]);
        assert_eq!(d.blocks[1].markdown(), "| Outer<br>in ner |\n| --- |");
    }
}
