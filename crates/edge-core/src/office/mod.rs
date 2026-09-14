//! Reading the documents knowledge workers keep: Word, Excel, and
//! PowerPoint packages, PDFs, and delimited text. Reading only; nothing
//! here writes a file.
//!
//! Every file here may have come from anywhere, so the openers bound what
//! they take in: a package over [`MAX_ARCHIVE_BYTES`] is refused before it
//! is opened, a part is read only up to [`MAX_PART_BYTES`] whatever its
//! header claims, the XML parser stops at [`MAX_XML_NODES`] and accepts no
//! DTD — which is where entity expansion lives — and an encrypted part is
//! refused in a sentence rather than failed on.

pub mod delimited;
pub mod docx;
pub mod pdf;
pub mod pptx;
#[cfg(test)]
pub(crate) mod testkit;
pub mod xlsx;

use std::io::{BufReader, Read};
use std::path::Path;

use roxmltree::{Document, Node, ParsingOptions};
use thiserror::Error;
use zip::ZipArchive;
use zip::result::ZipError;

/// The largest package file this module opens.
pub const MAX_ARCHIVE_BYTES: u64 = 512 * 1024 * 1024;
/// The most bytes one part inside a package may inflate to.
pub const MAX_PART_BYTES: u64 = 32 * 1024 * 1024;
/// The most XML nodes one part may hold.
pub const MAX_XML_NODES: u32 = 4_000_000;

/// Why a file could not be read. The message is a whole sentence about
/// the file; the tool puts the file's name in front of it.
#[derive(Debug, Error)]
pub enum OfficeError {
    #[error(
        "is password-protected or saved in an older binary format (.doc, .xls, .ppt); save it without a password as .docx, .xlsx, or .pptx and try again"
    )]
    Protected,
    #[error("is too large to read: {0}")]
    TooLarge(String),
    #[error("could not be read: {0}")]
    Unreadable(String),
}

impl From<ZipError> for OfficeError {
    fn from(e: ZipError) -> Self {
        match e {
            ZipError::UnsupportedArchive(msg) if msg == ZipError::PASSWORD_REQUIRED => {
                OfficeError::Protected
            }
            ZipError::InvalidPassword => OfficeError::Protected,
            other => OfficeError::Unreadable(format!("damaged package ({other})")),
        }
    }
}

impl From<roxmltree::Error> for OfficeError {
    fn from(e: roxmltree::Error) -> Self {
        match e {
            roxmltree::Error::DtdDetected => OfficeError::Unreadable(
                "a part declares a document type, which an Office file never does".into(),
            ),
            roxmltree::Error::NodesLimitReached => {
                OfficeError::TooLarge(format!("a part has more than {MAX_XML_NODES} elements"))
            }
            other => OfficeError::Unreadable(format!("malformed XML ({other})")),
        }
    }
}

/// The document formats the reader knows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Docx,
    Xlsx,
    Pptx,
    Pdf,
    Csv,
}

impl Format {
    pub fn label(self) -> &'static str {
        match self {
            Format::Docx => "docx",
            Format::Xlsx => "xlsx",
            Format::Pptx => "pptx",
            Format::Pdf => "pdf",
            Format::Csv => "csv",
        }
    }
}

/// What a file's first bytes say it is. The bytes decide before the
/// extension does: a renamed file is still what it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sniff {
    Zip,
    Pdf,
    /// A Compound File Binary container: an encrypted Office package or a
    /// pre-2007 binary document. Both are refused with the same sentence.
    Cfb,
    Other,
}

pub fn sniff(head: &[u8]) -> Sniff {
    const CFB: [u8; 8] = [0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1];
    if head.starts_with(b"PK\x03\x04") || head.starts_with(b"PK\x05\x06") {
        Sniff::Zip
    } else if head.starts_with(&CFB) {
        Sniff::Cfb
    } else if head.windows(4).take(1024).any(|w| w == b"%PDF") {
        Sniff::Pdf
    } else {
        Sniff::Other
    }
}

/// An Office package: a zip archive of XML parts. Opened once, parts
/// read on demand within the caps.
pub struct Package {
    archive: ZipArchive<BufReader<std::fs::File>>,
}

impl Package {
    pub fn open(path: &Path) -> Result<Self, OfficeError> {
        let file = std::fs::File::open(path).map_err(|e| OfficeError::Unreadable(e.to_string()))?;
        let len = file
            .metadata()
            .map_err(|e| OfficeError::Unreadable(e.to_string()))?
            .len();
        if len > MAX_ARCHIVE_BYTES {
            return Err(OfficeError::TooLarge(format!(
                "the file is {} MB and the limit is {} MB",
                len / (1024 * 1024),
                MAX_ARCHIVE_BYTES / (1024 * 1024)
            )));
        }
        let archive = ZipArchive::new(BufReader::new(file))?;
        Ok(Self { archive })
    }

    /// The part's name as the archive spells it, if it has one. Part
    /// names in a package are case-insensitive by the standard; the
    /// archive's are not.
    fn locate(&self, name: &str) -> Option<String> {
        if self.archive.index_for_name(name).is_some() {
            return Some(name.to_string());
        }
        self.archive
            .file_names()
            .find(|n| n.eq_ignore_ascii_case(name))
            .map(str::to_string)
    }

    pub fn has(&self, name: &str) -> bool {
        self.locate(name).is_some()
    }

    /// Names of the parts under a folder, for "does this package have any
    /// headers" questions.
    pub fn names_under(&self, prefix: &str) -> Vec<String> {
        self.archive
            .file_names()
            .filter(|n| {
                n.get(..prefix.len())
                    .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
                    && n.len() > prefix.len()
            })
            .map(str::to_string)
            .collect()
    }

    /// One part as text, within the part cap; `None` when the package has
    /// no such part. The cap is enforced on the bytes actually inflated,
    /// not on the size the header declares.
    pub fn part(&mut self, name: &str) -> Result<Option<String>, OfficeError> {
        let Some(actual) = self.locate(name) else {
            return Ok(None);
        };
        let mut entry = self.archive.by_name(&actual)?;
        if entry.encrypted() {
            return Err(OfficeError::Protected);
        }
        if entry.size() > MAX_PART_BYTES {
            return Err(OfficeError::TooLarge(part_too_large(name)));
        }
        let mut bytes = Vec::with_capacity(entry.size().min(MAX_PART_BYTES) as usize);
        entry
            .by_ref()
            .take(MAX_PART_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| OfficeError::Unreadable(format!("damaged package ({e})")))?;
        if bytes.len() as u64 > MAX_PART_BYTES {
            return Err(OfficeError::TooLarge(part_too_large(name)));
        }
        let text = String::from_utf8(bytes)
            .map_err(|_| OfficeError::Unreadable(format!("the part {name} is not UTF-8")))?;
        Ok(Some(text))
    }

    /// The main document part and which kind of document it is, following
    /// the package's own relationship rather than trusting a file name.
    pub fn office_kind(&mut self) -> Result<Option<(Format, String)>, OfficeError> {
        let target = self
            .rels("")?
            .into_iter()
            .find(|r| r.kind.ends_with("/officeDocument"))
            .map(|r| r.target);
        let main = match target {
            Some(t) => t,
            None => {
                let Some(conventional) = [
                    "word/document.xml",
                    "xl/workbook.xml",
                    "ppt/presentation.xml",
                ]
                .into_iter()
                .find(|n| self.has(n)) else {
                    return Ok(None);
                };
                conventional.to_string()
            }
        };
        let format = if main.starts_with("word/") {
            Format::Docx
        } else if main.starts_with("xl/") {
            Format::Xlsx
        } else if main.starts_with("ppt/") {
            Format::Pptx
        } else {
            return Ok(None);
        };
        Ok(Some((format, main)))
    }

    /// The relationships of a part (the package's own for `""`), empty
    /// when it has none. Targets come back as package-absolute part names.
    pub fn rels(&mut self, part: &str) -> Result<Vec<Rel>, OfficeError> {
        let rels_part = rels_name(part);
        let Some(text) = self.part(&rels_part)? else {
            return Ok(Vec::new());
        };
        let doc = parse_xml(&text)?;
        let base = part.rsplit_once('/').map(|(dir, _)| dir).unwrap_or("");
        Ok(doc
            .root_element()
            .children()
            .filter(|n| n.is_element() && n.tag_name().name() == "Relationship")
            .filter_map(|n| {
                let id = attr(n, "Id")?;
                let kind = attr(n, "Type")?;
                let target = attr(n, "Target")?;
                let external =
                    attr(n, "TargetMode").is_some_and(|m| m.eq_ignore_ascii_case("External"));
                Some(Rel {
                    id: id.to_string(),
                    kind: kind.to_string(),
                    target: if external {
                        target.to_string()
                    } else {
                        resolve_target(base, target)
                    },
                    external,
                })
            })
            .collect())
    }
}

fn part_too_large(name: &str) -> String {
    format!(
        "the part {name} is over {} MB",
        MAX_PART_BYTES / (1024 * 1024)
    )
}

/// One relationship of a part: its id, its type URI, and its target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rel {
    pub id: String,
    pub kind: String,
    pub target: String,
    pub external: bool,
}

/// Where a part's relationships live: `word/document.xml` →
/// `word/_rels/document.xml.rels`; the package's own are `_rels/.rels`.
pub fn rels_name(part: &str) -> String {
    match part.rsplit_once('/') {
        Some((dir, file)) => format!("{dir}/_rels/{file}.rels"),
        None => format!("_rels/{part}.rels"),
    }
}

/// A relationship target as a package-absolute part name: absolute
/// targets lose their leading slash, relative ones resolve against the
/// source part's folder, and `..` segments are folded.
pub fn resolve_target(base_dir: &str, target: &str) -> String {
    let mut segments: Vec<&str> = if let Some(abs) = target.strip_prefix('/') {
        abs.split('/').collect()
    } else {
        base_dir
            .split('/')
            .filter(|s| !s.is_empty())
            .chain(target.split('/'))
            .collect()
    };
    let mut out: Vec<&str> = Vec::with_capacity(segments.len());
    for seg in segments.drain(..) {
        match seg {
            "" | "." => {}
            ".." => {
                out.pop();
            }
            s => out.push(s),
        }
    }
    out.join("/")
}

/// Parse one part. No DTD, a node ceiling: the two places an XML parser
/// can be made to eat memory.
pub fn parse_xml(text: &str) -> Result<Document<'_>, OfficeError> {
    Ok(Document::parse_with_options(
        text,
        ParsingOptions {
            allow_dtd: false,
            nodes_limit: MAX_XML_NODES,
            ..Default::default()
        },
    )?)
}

/// An attribute by local name, whatever prefix the file used for it.
pub(crate) fn attr<'a>(node: Node<'a, '_>, name: &str) -> Option<&'a str> {
    node.attributes()
        .find(|a| a.name() == name)
        .map(|a| a.value())
}

/// The `r:id` of a part reference: the attribute named `id` in the
/// relationships namespace, never a same-named plain attribute beside it
/// (a slide id element carries both).
pub(crate) fn rel_id<'a>(node: Node<'a, '_>) -> Option<&'a str> {
    node.attributes()
        .find(|a| {
            a.name() == "id"
                && a.namespace()
                    .is_some_and(|ns| ns.ends_with("/relationships"))
        })
        .map(|a| a.value())
}

/// The first element child with this local name.
pub(crate) fn child<'a, 'i>(node: Node<'a, 'i>, name: &str) -> Option<Node<'a, 'i>> {
    node.children()
        .find(|c| c.is_element() && c.tag_name().name() == name)
}

/// Element children with this local name, in document order.
pub(crate) fn children<'a, 'i>(
    node: Node<'a, 'i>,
    name: &'a str,
) -> impl Iterator<Item = Node<'a, 'i>> + 'a
where
    'i: 'a,
{
    node.children()
        .filter(move |c| c.is_element() && c.tag_name().name() == name)
}

/// Element children, whatever their names.
pub(crate) fn elements<'a, 'i>(node: Node<'a, 'i>) -> impl Iterator<Item = Node<'a, 'i>> + 'a
where
    'i: 'a,
{
    node.children().filter(|c| c.is_element())
}

/// Plain-word notes about what a read left out, each said once.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Warnings(Vec<String>);

impl Warnings {
    pub fn note(&mut self, text: impl Into<String>) {
        let text = text.into();
        if !self.0.contains(&text) {
            self.0.push(text);
        }
    }
    pub fn extend(&mut self, other: Warnings) {
        for w in other.0 {
            self.note(w);
        }
    }
    pub fn into_vec(self) -> Vec<String> {
        self.0
    }
    pub fn as_slice(&self) -> &[String] {
        &self.0
    }
}

/// A pipe-table cell: no pipes, no line breaks.
pub(crate) fn table_cell(text: &str) -> String {
    text.replace('|', "\\|")
        .replace("\r\n", " ")
        .replace(['\n', '\r'], " ")
}

/// One pipe-table row, padded to `width` cells.
pub(crate) fn pipe_row(row: &[String], width: usize) -> String {
    let mut cells: Vec<String> = row.iter().map(|c| table_cell(c)).collect();
    cells.resize(width, String::new());
    format!("| {} |", cells.join(" | "))
}

/// The rule under a pipe-table header.
pub(crate) fn pipe_rule(width: usize) -> String {
    format!("|{}", " --- |".repeat(width))
}

/// A markdown table: the first row is the header, as markdown requires.
pub(crate) fn markdown_table(rows: &[Vec<String>]) -> String {
    let width = rows.iter().map(Vec::len).max().unwrap_or(0);
    if width == 0 {
        return String::new();
    }
    let mut out = String::new();
    let mut rows = rows.iter();
    if let Some(head) = rows.next() {
        out.push_str(&pipe_row(head, width));
        out.push('\n');
        out.push_str(&pipe_rule(width));
        out.push('\n');
    }
    for row in rows {
        out.push_str(&pipe_row(row, width));
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sniffing_reads_the_bytes_not_the_name() {
        assert_eq!(sniff(b"PK\x03\x04rest"), Sniff::Zip);
        assert_eq!(sniff(b"%PDF-1.7\n"), Sniff::Pdf);
        assert_eq!(sniff(b"\xEF\xBB\xBF%PDF-1.4"), Sniff::Pdf);
        assert_eq!(
            sniff(&[0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1, 0, 0]),
            Sniff::Cfb
        );
        assert_eq!(sniff(b"a,b,c\n1,2,3\n"), Sniff::Other);
        assert_eq!(sniff(b""), Sniff::Other);
    }

    #[test]
    fn relationship_targets_become_package_names() {
        assert_eq!(resolve_target("", "word/document.xml"), "word/document.xml");
        assert_eq!(
            resolve_target("xl", "worksheets/sheet1.xml"),
            "xl/worksheets/sheet1.xml"
        );
        assert_eq!(
            resolve_target("xl", "/xl/worksheets/sheet1.xml"),
            "xl/worksheets/sheet1.xml"
        );
        assert_eq!(
            resolve_target("ppt/slides", "../notesSlides/notesSlide1.xml"),
            "ppt/notesSlides/notesSlide1.xml"
        );
        assert_eq!(rels_name(""), "_rels/.rels");
        assert_eq!(
            rels_name("word/document.xml"),
            "word/_rels/document.xml.rels"
        );
    }

    #[test]
    fn xml_with_a_doctype_is_refused_before_any_entity_expands() {
        let bomb = r#"<?xml version="1.0"?>
<!DOCTYPE lolz [<!ENTITY lol "lol"><!ENTITY lol2 "&lol;&lol;&lol;&lol;&lol;&lol;&lol;&lol;&lol;&lol;">]>
<a>&lol2;</a>"#;
        let err = parse_xml(bomb).unwrap_err();
        assert!(matches!(err, OfficeError::Unreadable(_)), "{err}");
        assert!(err.to_string().contains("document type"), "{err}");
    }

    #[test]
    fn a_markdown_table_has_a_header_and_escapes_pipes() {
        let rows = vec![
            vec!["Item".to_string(), "Cost".to_string()],
            vec!["a|b".to_string(), "1\n2".to_string()],
            vec!["short".to_string()],
        ];
        assert_eq!(
            markdown_table(&rows),
            "| Item | Cost |\n| --- | --- |\n| a\\|b | 1 2 |\n| short |  |\n"
        );
        assert_eq!(markdown_table(&[]), "");
    }
}
