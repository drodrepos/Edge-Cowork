//! Reading the documents knowledge workers keep: Word, Excel, and
//! PowerPoint packages, PDFs, and delimited text, and the targeted changes
//! the edit tools make to a package. Nothing here writes a file; a
//! changed package comes back as bytes for the tool to write.
//!
//! Every file here may have come from anywhere, so the openers bound what
//! they take in: a package over [`MAX_ARCHIVE_BYTES`] is refused before it
//! is opened, a part is read only up to [`MAX_PART_BYTES`] whatever its
//! header claims, the XML parser stops at [`MAX_XML_NODES`] and accepts no
//! DTD — which is where entity expansion lives — and an encrypted part is
//! refused in a sentence rather than failed on.

pub mod delimited;
pub mod docx;
pub mod docx_edit;
pub mod formula;
pub mod markdown;
pub mod pdf;
pub mod picture;
pub mod pptx;
pub mod pptx_edit;
#[cfg(test)]
pub(crate) mod testkit;
pub mod xlsx;
pub mod xlsx_edit;

use std::borrow::Cow;
use std::io::{BufReader, Cursor, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::time::{Duration, Instant};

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
/// The deepest element nesting one part may have. A document with a
/// table inside a table inside a content control is about twenty
/// levels; the XML parser recurses once per level and a debug build's
/// frames overflow a 2 MB thread stack somewhere past a hundred, so
/// this is checked with a flat scan before the parser sees the text.
pub const MAX_XML_DEPTH: usize = 64;
/// The most parts a package may list. A document has dozens, a deck
/// with many pictures a few hundred; the count is read from the
/// archive's end record before the zip crate builds its directory.
pub const MAX_PACKAGE_ENTRIES: u64 = 10_000;
/// The largest central directory a package may carry: what the zip
/// crate holds in memory for the part list.
pub const MAX_DIRECTORY_BYTES: u64 = 16 * 1024 * 1024;

/// When a read must stop. Checked between parts, rows, and pages, so a
/// read that runs long returns on its own thread instead of being
/// abandoned there.
#[derive(Debug, Clone, Copy)]
pub struct Deadline {
    at: Option<Instant>,
    secs: u64,
}

impl Deadline {
    pub fn after(limit: Duration) -> Self {
        Self {
            at: Some(Instant::now() + limit),
            secs: limit.as_secs(),
        }
    }

    pub fn none() -> Self {
        Self { at: None, secs: 0 }
    }

    pub fn check(&self) -> Result<(), OfficeError> {
        match self.at {
            Some(at) if Instant::now() >= at => Err(OfficeError::TimedOut(self.secs)),
            _ => Ok(()),
        }
    }
}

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
    #[error("took longer than {0} seconds to read and was given up on")]
    TimedOut(u64),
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

/// Parts to replace (`Some`) or leave out (`None`) when a package is
/// rewritten, by name.
pub type PartChanges = Vec<(String, Option<Vec<u8>>)>;

/// An Office package: a zip archive of XML parts. Opened once, parts
/// read on demand within the caps.
pub struct Package {
    archive: ZipArchive<BufReader<std::fs::File>>,
    deadline: Deadline,
}

impl Package {
    pub fn open(path: &Path, deadline: Deadline) -> Result<Self, OfficeError> {
        let mut file =
            std::fs::File::open(path).map_err(|e| OfficeError::Unreadable(e.to_string()))?;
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
        let entries = entry_count(&mut file, len)?;
        if entries > MAX_PACKAGE_ENTRIES {
            return Err(OfficeError::TooLarge(format!(
                "it lists {entries} parts and the limit is {MAX_PACKAGE_ENTRIES}"
            )));
        }
        let archive = ZipArchive::new(BufReader::new(file))?;
        Ok(Self { archive, deadline })
    }

    pub fn deadline(&self) -> Deadline {
        self.deadline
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
            .filter_map(Result::ok)
            .find(|n| n.eq_ignore_ascii_case(name))
            .map(Cow::into_owned)
    }

    pub fn has(&self, name: &str) -> bool {
        self.locate(name).is_some()
    }

    /// The size a part claims it inflates to, without inflating it.
    pub fn declared_size(&mut self, name: &str) -> Option<u64> {
        let actual = self.locate(name)?;
        self.archive.by_name(&actual).ok().map(|entry| entry.size())
    }

    /// Names of the parts under a folder, for "does this package have any
    /// headers" questions.
    pub fn names_under(&self, prefix: &str) -> Vec<String> {
        self.archive
            .file_names()
            .filter_map(Result::ok)
            .filter(|n| {
                n.get(..prefix.len())
                    .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
                    && n.len() > prefix.len()
            })
            .map(Cow::into_owned)
            .collect()
    }

    /// One part as text, within the part cap; `None` when the package has
    /// no such part. The cap is enforced on the bytes actually inflated,
    /// not on the size the header declares.
    pub fn part(&mut self, name: &str) -> Result<Option<String>, OfficeError> {
        let Some(bytes) = self.part_bytes(name)? else {
            return Ok(None);
        };
        let text = String::from_utf8(bytes)
            .map_err(|_| OfficeError::Unreadable(format!("the part {name} is not UTF-8")))?;
        Ok(Some(text))
    }

    /// One part's bytes, within the part cap, as [`Package::part`] reads
    /// them.
    pub fn part_bytes(&mut self, name: &str) -> Result<Option<Vec<u8>>, OfficeError> {
        let Some(actual) = self.locate(name) else {
            return Ok(None);
        };
        self.deadline.check()?;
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
        Ok(Some(bytes))
    }

    /// A copy of the package with `changes` applied: a part named there is
    /// replaced by the bytes given, or left out for `None`; a named part
    /// the package lacks is added at the end. Every other part is copied
    /// as stored, compressed bytes and all, in its place.
    pub fn rewrite(
        &mut self,
        changes: &[(String, Option<Vec<u8>>)],
    ) -> Result<Vec<u8>, OfficeError> {
        let written =
            |e: std::io::Error| OfficeError::Unreadable(format!("could not be written ({e})"));
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        let mut out = zip::ZipWriter::new(Cursor::new(Vec::new()));
        let mut used = vec![false; changes.len()];
        for i in 0..self.archive.len() {
            self.deadline.check()?;
            let entry = self.archive.by_index(i)?;
            let name = entry.name()?.into_owned();
            match changes
                .iter()
                .position(|(n, _)| n.eq_ignore_ascii_case(&name))
            {
                Some(k) => {
                    used[k] = true;
                    drop(entry);
                    if let Some(bytes) = &changes[k].1 {
                        out.start_file(name, options)?;
                        out.write_all(bytes).map_err(written)?;
                    }
                }
                None => out.raw_copy_file(entry)?,
            }
        }
        for ((name, bytes), used) in changes.iter().zip(used) {
            if let (false, Some(bytes)) = (used, bytes) {
                out.start_file(name.as_str(), options)?;
                out.write_all(bytes).map_err(written)?;
            }
        }
        Ok(out.finish()?.into_inner())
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

/// How many parts the archive lists, from its end-of-central-directory
/// record: the last record in the file, found by scanning back over the
/// comment it may carry. When that record defers to a ZIP64 record —
/// some export libraries write one even for small files — the count
/// comes from there, since that is the one the zip crate will trust.
/// The directory's size is checked on the way, as it is what the zip
/// crate holds in memory.
fn entry_count(file: &mut std::fs::File, len: u64) -> Result<u64, OfficeError> {
    const SIGNATURE: [u8; 4] = [0x50, 0x4B, 0x05, 0x06];
    const LOCATOR: [u8; 4] = [0x50, 0x4B, 0x06, 0x07];
    const ZIP64_RECORD: [u8; 4] = [0x50, 0x4B, 0x06, 0x06];
    const RECORD: usize = 22;
    const LOCATOR_LEN: usize = 20;
    const ZIP64_RECORD_LEN: usize = 56;
    const MAX_COMMENT: u64 = 65_535;
    let damaged = |what: &str| OfficeError::Unreadable(format!("damaged package ({what})"));
    let io = |e: std::io::Error| OfficeError::Unreadable(e.to_string());
    let tail_len = len.min(RECORD as u64 + MAX_COMMENT);
    let mut tail = vec![0u8; tail_len as usize];
    file.seek(SeekFrom::Start(len - tail_len))
        .and_then(|_| file.read_exact(&mut tail))
        .map_err(io)?;
    let u16_at = |b: &[u8], at: usize| u16::from_le_bytes([b[at], b[at + 1]]);
    let u32_at = |b: &[u8], at: usize| u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]]);
    let u64_at = |b: &[u8], at: usize| {
        let mut bytes = [0u8; 8];
        bytes.copy_from_slice(&b[at..at + 8]);
        u64::from_le_bytes(bytes)
    };
    let directory_cap = |size: u64| {
        if size > MAX_DIRECTORY_BYTES {
            Err(OfficeError::TooLarge(format!(
                "its part directory is {} MB and the limit is {} MB",
                size / (1024 * 1024),
                MAX_DIRECTORY_BYTES / (1024 * 1024)
            )))
        } else {
            Ok(())
        }
    };
    // The record the zip crate will use: the last one in the file whose
    // directory lies before it. A decoy planted in a real record's
    // comment fails that test and the crate moves on to the real one,
    // so the count checked must come from the same record.
    let mut search_end = tail.len();
    let (pos, zip64) = loop {
        let Some(pos) = tail[..search_end]
            .windows(SIGNATURE.len())
            .rposition(|w| w == SIGNATURE)
        else {
            return Err(damaged("no end record"));
        };
        let record = &tail[pos..];
        if record.len() >= RECORD {
            let record_at = len - tail_len + pos as u64;
            let zip64 = u16_at(record, 8) == u16::MAX
                || u16_at(record, 10) == u16::MAX
                || u32_at(record, 12) == u32::MAX
                || u32_at(record, 16) == u32::MAX;
            let directory_end = (u32_at(record, 16) as u64).checked_add(u32_at(record, 12) as u64);
            if zip64 || directory_end.is_some_and(|end| end <= record_at) {
                break (pos, zip64);
            }
        }
        if pos == 0 {
            return Err(damaged("no end record"));
        }
        search_end = pos;
    };
    let record = &tail[pos..];
    if !zip64 {
        directory_cap(u32_at(record, 12) as u64)?;
        return Ok(u16_at(record, 10) as u64);
    }
    if pos < LOCATOR_LEN || tail[pos - LOCATOR_LEN..pos - LOCATOR_LEN + 4] != LOCATOR {
        return Err(damaged("no ZIP64 locator"));
    }
    let locator_at = len - tail_len + (pos - LOCATOR_LEN) as u64;
    let at = u64_at(&tail[pos - LOCATOR_LEN..pos], 8);
    if at >= locator_at {
        return Err(damaged("ZIP64 record out of range"));
    }
    // The same record the zip crate will read: from the declared offset
    // it tries every record whose own size field carries it exactly up
    // to the locator. The search is bounded; a record further off than
    // this is not one a writer left.
    const SEARCH_BYTES: u64 = 64 * 1024;
    let window_len = (locator_at - at).min(SEARCH_BYTES) as usize;
    let mut window = vec![0u8; window_len];
    file.seek(SeekFrom::Start(at))
        .and_then(|_| file.read_exact(&mut window))
        .map_err(io)?;
    let mut found = None;
    for c in 0..window_len.saturating_sub(ZIP64_RECORD_LEN - 1) {
        if window[c..c + 4] != ZIP64_RECORD {
            continue;
        }
        let candidate = &window[c..c + ZIP64_RECORD_LEN];
        let size = u64_at(candidate, 4);
        if size
            .checked_add(12)
            .and_then(|end| (at + c as u64).checked_add(end))
            == Some(locator_at)
        {
            found = Some(candidate);
            break;
        }
    }
    let Some(zip64_record) = found else {
        return Err(damaged("no ZIP64 record leads to its locator"));
    };
    directory_cap(u64_at(zip64_record, 40))?;
    Ok(u64_at(zip64_record, 32))
}

fn part_too_large(name: &str) -> String {
    format!(
        "the part {name} is over {} MB",
        MAX_PART_BYTES / (1024 * 1024)
    )
}

/// A link in a document to a web or mail address: the words it covers
/// and where it goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Link {
    pub text: String,
    pub target: String,
}

/// Each link's words and address as the reply's index gives them.
pub(crate) fn links_json(links: &[Link]) -> serde_json::Value {
    serde_json::Value::Array(
        links
            .iter()
            .map(|l| serde_json::json!({"text": l.text, "target": l.target}))
            .collect(),
    )
}

/// A link's words on one line, as the index shows them.
pub(crate) fn link_words(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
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

/// Parse one part. No DTD, a node ceiling, a depth ceiling: the three
/// places an XML parser can be made to eat memory or stack.
pub fn parse_xml(text: &str) -> Result<Document<'_>, OfficeError> {
    check_depth(text)?;
    Ok(Document::parse_with_options(
        text,
        ParsingOptions {
            allow_dtd: false,
            nodes_limit: MAX_XML_NODES,
            ..Default::default()
        },
    )?)
}

/// Refuse text whose elements nest deeper than [`MAX_XML_DEPTH`]. A flat
/// scan over the markup: tags open and close, comments, CDATA sections,
/// and processing instructions are skipped, and quotes inside a tag are
/// honoured so a `>` in an attribute value does not end it. Text never
/// holds a bare `<`, so every `<` starts markup.
fn check_depth(text: &str) -> Result<(), OfficeError> {
    let b = text.as_bytes();
    let skip_past = |from: usize, end: &[u8]| -> usize {
        b[from.min(b.len())..]
            .windows(end.len())
            .position(|w| w == end)
            .map(|p| from + p + end.len())
            .unwrap_or(b.len())
    };
    let mut depth = 0usize;
    let mut i = 0;
    while i < b.len() {
        if b[i] != b'<' {
            i += 1;
            continue;
        }
        let rest = &b[i..];
        if rest.starts_with(b"<!--") {
            i = skip_past(i + 4, b"-->");
            continue;
        }
        if rest.starts_with(b"<![CDATA[") {
            i = skip_past(i + 9, b"]]>");
            continue;
        }
        if rest.starts_with(b"<?") {
            i = skip_past(i + 2, b"?>");
            continue;
        }
        if rest.starts_with(b"<!") {
            i += 2;
            continue;
        }
        let closing = rest.get(1) == Some(&b'/');
        let mut j = i + 1;
        let mut quote = 0u8;
        let mut self_closing = false;
        while j < b.len() {
            let c = b[j];
            if quote != 0 {
                if c == quote {
                    quote = 0;
                }
            } else if c == b'"' || c == b'\'' {
                quote = c;
            } else if c == b'>' {
                self_closing = b[j - 1] == b'/';
                break;
            }
            j += 1;
        }
        if closing {
            depth = depth.saturating_sub(1);
        } else if !self_closing {
            depth += 1;
            if depth > MAX_XML_DEPTH {
                return Err(OfficeError::TooLarge(format!(
                    "a part nests elements more than {MAX_XML_DEPTH} deep"
                )));
            }
        }
        i = j + 1;
    }
    Ok(())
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

/// Text made safe to write inside an element or an attribute's quotes.
pub(crate) fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\r' => out.push_str("&#13;"),
            c => out.push(c),
        }
    }
    out
}

/// The qualified name an element was written with (`c`, or `x:c`).
pub(crate) fn qname<'t>(text: &'t str, node: Node) -> &'t str {
    let from = node.range().start + 1;
    let rest = &text[from..];
    let end = rest
        .find(|c: char| c.is_whitespace() || c == '/' || c == '>')
        .unwrap_or(rest.len());
    &rest[..end]
}

/// The prefix of a qualified name with its colon (`x:`), or nothing.
pub(crate) fn prefix_of(qname: &str) -> &str {
    qname
        .rsplit_once(':')
        .map(|(p, _)| &qname[..p.len() + 1])
        .unwrap_or("")
}

/// Where an element's start tag ends: just past its `>`, quotes skipped.
pub(crate) fn start_tag_end(text: &str, from: usize) -> usize {
    let mut quote: Option<char> = None;
    for (i, c) in text[from..].char_indices() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some(_), _) => {}
            (None, '"' | '\'') => quote = Some(c),
            (None, '>') => return from + i + 1,
            _ => {}
        }
    }
    text.len()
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

/// Text as `expect` is compared: typography folded, and every run of
/// spaces and line breaks one space, so a paragraph quoted in a refusal
/// on one line still matches when it is copied back.
pub(crate) fn loose(text: &str) -> String {
    fold(text).split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Text with a word processor's typographic characters as their plain forms: curly
/// quotes and apostrophes, non-breaking and narrow spaces, dashes. One
/// character for one, so a position in the folded text is the same
/// position in the text.
pub(crate) fn fold(text: &str) -> String {
    text.chars().map(fold_char).collect()
}

/// One character of [`fold`].
pub(crate) fn fold_char(c: char) -> char {
    match c {
        '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}' | '\u{2032}' => '\'',
        '\u{201C}' | '\u{201D}' | '\u{201E}' | '\u{201F}' | '\u{2033}' => '"',
        '\u{00A0}' | '\u{2007}' | '\u{202F}' => ' ',
        '\u{2010}' | '\u{2011}' | '\u{2012}' | '\u{2013}' | '\u{2014}' | '\u{2212}' => '-',
        c => c,
    }
}

/// `text` with each range replaced by its text; the ranges never overlap.
pub(crate) fn splice(text: &str, mut splices: Vec<(std::ops::Range<usize>, String)>) -> String {
    splices.sort_by(|a, b| b.0.start.cmp(&a.0.start).then(b.0.end.cmp(&a.0.end)));
    let mut out = text.to_string();
    for (range, with) in splices {
        out.replace_range(range, &with);
    }
    out
}

/// `text` with each char span replaced by its text, text added at the end
/// included: the one definition of what a text reads as after its changes.
pub(crate) fn replaced(text: &str, spans: &[(usize, usize, String)]) -> String {
    let mut out = String::new();
    let mut len = 0;
    for (i, c) in text.chars().enumerate() {
        if let Some((_, _, with)) = spans.iter().find(|(s, _, _)| *s == i) {
            out.push_str(with);
        }
        if !spans.iter().any(|(s, e, _)| (*s..*e).contains(&i)) {
            out.push(c);
        }
        len = i + 1;
    }
    for (_, _, with) in spans.iter().filter(|(s, e, _)| *s == len && *e == len) {
        out.push_str(with);
    }
    out
}

/// The opening of a paragraph's or shape's text for a refusal to quote, on
/// one line, so a quote copied back as `expect` still matches.
pub(crate) fn opening(text: &str) -> String {
    let flat = text.replace('\n', " ");
    let mut out: String = flat.chars().take(120).collect();
    if flat.chars().count() > 120 {
        out.push('…');
    }
    out
}

/// An element's start tag with the attribute `name` set to `value`, right
/// after the element's name, and the attributes named in `strip` taken
/// out; however the tag's attributes are spaced.
pub(crate) fn with_attribute(tag: &str, name: &str, value: &str, strip: &[&str]) -> String {
    let mut out = tag.to_string();
    for gone in strip.iter().chain(std::iter::once(&name)) {
        let pattern = format!(r#"\s{}\s*=\s*(?:"[^"]*"|'[^']*')"#, regex::escape(gone));
        let re = regex::Regex::new(&pattern).expect("an escaped name makes a valid pattern");
        out = re.replace_all(&out, "").into_owned();
    }
    let name_end = out[1..]
        .find(|c: char| c.is_whitespace() || c == '/' || c == '>')
        .map_or(out.len(), |i| i + 1);
    format!(
        "{} {name}=\"{}\"{}",
        &out[..name_end],
        escape(value),
        &out[name_end..]
    )
}

/// A pipe-table cell: pipes escaped, and each line break shown as
/// `<br>`, the form markdown tables use and the edit tools take back.
pub(crate) fn table_cell(text: &str) -> String {
    text.replace('|', "\\|")
        .replace("\r\n", "<br>")
        .replace(['\n', '\r'], "<br>")
}

/// A cell's new text as the lines it holds: `<br>` in any of its
/// spellings, and line breaks, separate them.
pub(crate) fn cell_lines(text: &str) -> Vec<String> {
    static BREAK: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?i)<br\s*/?>|\r\n|\r|\n").expect("a fixed pattern")
    });
    BREAK.split(text).map(str::to_string).collect()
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
    fn nesting_past_the_depth_cap_is_refused_before_the_parser_recurses() {
        // The reviewer's file: 60,000 nested content controls in 7 KB
        // of deflated XML, which overflowed the stack and aborted the app.
        let deep = format!(
            "<w:document xmlns:w=\"x\"><w:body>{}{}</w:body></w:document>",
            "<w:sdt>".repeat(60_000),
            "</w:sdt>".repeat(60_000)
        );
        let err = parse_xml(&deep).unwrap_err();
        assert_eq!(
            err.to_string(),
            "is too large to read: a part nests elements more than 64 deep"
        );
        // Real nesting a document reaches parses fine, and markup that
        // looks deep but is not — self-closing tags, quoted angle
        // brackets, comments, CDATA — is counted right.
        let shallow = format!(
            "<a>{}<b/><c d=\">\" e='/>'/>{}<!-- <x> --><![CDATA[<y>]]>{}</a>",
            "<n>".repeat(50),
            "<m/>".repeat(1000),
            "</n>".repeat(50)
        );
        assert!(parse_xml(&shallow).is_ok());
        let over = format!("{}{}", "<n>".repeat(65), "</n>".repeat(65));
        assert!(parse_xml(&over).is_err());
        let at_cap = format!("{}{}", "<n>".repeat(64), "</n>".repeat(64));
        assert!(parse_xml(&at_cap).is_ok());
    }

    #[test]
    fn a_package_listing_too_many_parts_is_refused_at_the_end_record() {
        let dir = tempfile::TempDir::new().unwrap();
        let mut w = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        let opts = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        for i in 0..=MAX_PACKAGE_ENTRIES {
            w.start_file(format!("p/{i}"), opts).unwrap();
        }
        let bytes = w.finish().unwrap().into_inner();
        let path = dir.path().join("many.docx");
        std::fs::write(&path, bytes).unwrap();
        let err = Package::open(&path, Deadline::none()).err().unwrap();
        assert_eq!(
            err.to_string(),
            "is too large to read: it lists 10001 parts and the limit is 10000"
        );
        // An ordinary package opens, and its count comes from the record.
        let ok = crate::office::testkit::docx("<w:p/>", &[]);
        let path = dir.path().join("fine.docx");
        std::fs::write(&path, &ok).unwrap();
        let mut file = std::fs::File::open(&path).unwrap();
        assert_eq!(entry_count(&mut file, ok.len() as u64).unwrap(), 5);
        assert!(Package::open(&path, Deadline::none()).is_ok());
        // A ZIP64 marker in the record: the count comes from the ZIP64
        // record the zip crate would trust (the third reviewer's export
        // library writes one for small files too), and the cap applies
        // to it. Built by hand: the ZIP64 record, its locator, then the
        // classic record with its count at the marker.
        let zip64_tail = |entries: u64, directory: Option<u64>| -> Vec<u8> {
            let mut bytes = ok.clone();
            let eocd = bytes
                .windows(4)
                .rposition(|w| w == [0x50, 0x4B, 0x05, 0x06])
                .unwrap();
            let mut classic = bytes[eocd..].to_vec();
            let real_size = u32::from_le_bytes(classic[12..16].try_into().unwrap()) as u64;
            let real_offset = u32::from_le_bytes(classic[16..20].try_into().unwrap()) as u64;
            bytes.truncate(eocd);
            let record_at = bytes.len() as u64;
            let mut record = vec![0x50, 0x4B, 0x06, 0x06];
            record.extend_from_slice(&44u64.to_le_bytes());
            record.extend_from_slice(&45u16.to_le_bytes());
            record.extend_from_slice(&45u16.to_le_bytes());
            record.extend_from_slice(&[0u8; 8]);
            record.extend_from_slice(&entries.to_le_bytes());
            record.extend_from_slice(&entries.to_le_bytes());
            record.extend_from_slice(&directory.unwrap_or(real_size).to_le_bytes());
            record.extend_from_slice(&real_offset.to_le_bytes());
            assert_eq!(record.len(), 56);
            bytes.extend_from_slice(&record);
            bytes.extend_from_slice(&[0x50, 0x4B, 0x06, 0x07]);
            bytes.extend_from_slice(&[0u8; 4]);
            bytes.extend_from_slice(&record_at.to_le_bytes());
            bytes.extend_from_slice(&1u32.to_le_bytes());
            classic[10..12].copy_from_slice(&[0xFF, 0xFF]);
            bytes.extend_from_slice(&classic);
            bytes
        };
        let small = zip64_tail(5, None);
        let path = dir.path().join("zip64.docx");
        std::fs::write(&path, &small).unwrap();
        let mut file = std::fs::File::open(&path).unwrap();
        assert_eq!(entry_count(&mut file, small.len() as u64).unwrap(), 5);
        // And it opens and reads, as a small export from a library that
        // always writes ZIP64 must.
        let mut pkg = Package::open(&path, Deadline::none()).unwrap();
        assert_eq!(pkg.office_kind().unwrap().unwrap().0, Format::Docx);
        assert!(pkg.part("word/document.xml").unwrap().is_some());
        // A record that does not lead to its locator is refused, since
        // the zip crate would go looking for another one.
        let mut decoy = small.clone();
        let record = decoy
            .windows(4)
            .rposition(|w| w == [0x50, 0x4B, 0x06, 0x06])
            .unwrap();
        decoy[record + 4..record + 12].copy_from_slice(&40u64.to_le_bytes());
        let path2 = dir.path().join("decoy.docx");
        std::fs::write(&path2, &decoy).unwrap();
        assert!(matches!(
            Package::open(&path2, Deadline::none()).err().unwrap(),
            OfficeError::Unreadable(_)
        ));
        let many = zip64_tail(5_000_000, None);
        std::fs::write(&path, &many).unwrap();
        assert_eq!(
            Package::open(&path, Deadline::none())
                .err()
                .unwrap()
                .to_string(),
            "is too large to read: it lists 5000000 parts and the limit is 10000"
        );
        let wide = zip64_tail(5, Some(40 * 1024 * 1024));
        std::fs::write(&path, &wide).unwrap();
        assert_eq!(
            Package::open(&path, Deadline::none())
                .err()
                .unwrap()
                .to_string(),
            "is too large to read: its part directory is 40 MB and the limit is 16 MB"
        );
        // Stray signature bytes at the declared offset with the real
        // record a little further on: found by searching forward, as
        // the zip crate does (fifth review).
        let mut padded = small.clone();
        let record = padded
            .windows(4)
            .rposition(|w| w == [0x50, 0x4B, 0x06, 0x06])
            .unwrap();
        let junk = [0x50, 0x4B, 0x06, 0x06, 9, 9, 9, 9, 9, 9, 9, 9, 9, 9, 9, 9];
        padded.splice(record..record, junk);
        let mut file = std::fs::File::open(&path).unwrap();
        drop(file);
        let path3 = dir.path().join("padded.docx");
        std::fs::write(&path3, &padded).unwrap();
        file = std::fs::File::open(&path3).unwrap();
        assert_eq!(entry_count(&mut file, padded.len() as u64).unwrap(), 5);

        // A decoy classic end record planted in the real record's
        // comment: the zip crate skips it (its directory does not lie
        // before it) and builds from the real one, so the cap must be
        // checked on the real one too (fifth review).
        let mut planted = ok.clone();
        let eocd = planted
            .windows(4)
            .rposition(|w| w == [0x50, 0x4B, 0x05, 0x06])
            .unwrap();
        planted[eocd + 10..eocd + 12].copy_from_slice(&20_000u16.to_le_bytes());
        planted[eocd + 20..eocd + 22].copy_from_slice(&22u16.to_le_bytes());
        let mut decoy = vec![0x50, 0x4B, 0x05, 0x06];
        decoy.extend_from_slice(&[0u8; 4]);
        decoy.extend_from_slice(&1u16.to_le_bytes());
        decoy.extend_from_slice(&1u16.to_le_bytes());
        decoy.extend_from_slice(&0u32.to_le_bytes());
        decoy.extend_from_slice(&0x7FFF_FFFFu32.to_le_bytes());
        decoy.extend_from_slice(&0u16.to_le_bytes());
        planted.extend_from_slice(&decoy);
        let path4 = dir.path().join("planted.docx");
        std::fs::write(&path4, &planted).unwrap();
        assert_eq!(
            Package::open(&path4, Deadline::none())
                .err()
                .unwrap()
                .to_string(),
            "is too large to read: it lists 20000 parts and the limit is 10000"
        );

        // A marker with no ZIP64 record behind it: damaged, not a panic.
        let mut bare = ok.clone();
        let eocd = bare
            .windows(4)
            .rposition(|w| w == [0x50, 0x4B, 0x05, 0x06])
            .unwrap();
        bare[eocd + 16..eocd + 20].copy_from_slice(&[0xFF; 4]);
        std::fs::write(&path, &bare).unwrap();
        assert!(matches!(
            Package::open(&path, Deadline::none()).err().unwrap(),
            OfficeError::Unreadable(_)
        ));
        // No end record at all: an ordinary error, not a panic.
        let path = dir.path().join("junk.docx");
        std::fs::write(&path, b"PK\x03\x04 not really").unwrap();
        assert!(matches!(
            Package::open(&path, Deadline::none()).err().unwrap(),
            OfficeError::Unreadable(_)
        ));
    }

    #[test]
    fn an_expired_deadline_stops_the_next_part_read() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("t.docx");
        std::fs::write(&path, crate::office::testkit::docx("<w:p/>", &[])).unwrap();
        let mut pkg = Package::open(&path, Deadline::after(Duration::ZERO)).unwrap();
        let err = pkg.part("word/document.xml").unwrap_err();
        assert_eq!(
            err.to_string(),
            "took longer than 0 seconds to read and was given up on"
        );
        assert!(Deadline::none().check().is_ok());
        assert!(Deadline::after(Duration::from_secs(60)).check().is_ok());
    }

    #[test]
    fn a_markdown_table_escapes_pipes_and_shows_line_breaks_as_br() {
        let rows = vec![
            vec!["Item".to_string(), "Cost".to_string()],
            vec!["a|b".to_string(), "1\n2".to_string()],
            vec!["short".to_string()],
        ];
        assert_eq!(
            markdown_table(&rows),
            "| Item | Cost |\n| --- | --- |\n| a\\|b | 1<br>2 |\n| short |  |\n"
        );
        assert_eq!(markdown_table(&[]), "");
    }
}
