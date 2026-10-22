//! `create_pdf` makes a new PDF from markdown: the core writes the page
//! as HTML, the platform's web engine prints it, and the core reads the
//! pages back before the file is written. `edit_pdf` changes an existing
//! PDF in place: its pages (delete, turn, move), its form, and its
//! annotations. `combine_pdf` makes a new PDF from pages of existing ones.
//! The platform saves every change; the core puts the file's own details
//! back and holds the result to the plan before anything is written.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{Map, Value, json};

use super::office_file::{
    Pictures, Scratch, TIMEOUT, already_exists, office_path, picture_raw, quoted, refused, scratch,
    write_new,
};
use super::{ExecOpts, Tool, ToolCtx, ToolError, display_name, opt_str, req_str};
use crate::office::markdown::{self, Block, Doc, Run, Style};
use crate::office::pdf::details::{Details, with_details};
use crate::office::pdf::html::{self, Expect, Picture};
use crate::office::pdf::{
    A4, Build, Facts, Field, FieldKind, Fill, FillValue, Highlight, LETTER, Mark, Note, Paper, Pdf,
    Take,
};
use crate::office::{Sniff, loose, sniff};
use crate::permission::RiskTier;
use crate::protocol::ToolDef;
use crate::tools::fs::schema;

pub const CREATE_PDF: &str = "create_pdf";
pub const EDIT_PDF: &str = "edit_pdf";
pub const COMBINE_PDF: &str = "combine_pdf";

const MAX_CONTENT_CHARS: usize = 1_000_000;
const MAX_BLOCKS: usize = 20_000;
const MAX_PAGES: usize = 5_000;

/// What the platform's save puts in a file's details, taken back out.
const SAVE_NAMES: [&str; 2] = ["Creator", "Producer"];
/// The details an edited file gets back from its own.
const OWN_DETAILS: [&str; 3] = ["Creator", "Producer", "CreationDate"];

fn pdf_path(ctx: &ToolCtx, raw: &str) -> Result<PathBuf, ToolError> {
    office_path(ctx, raw, "pdf")
}

/// What an open PDF holds, gathered on the thread that opened it.
#[derive(Debug, Clone)]
struct Snapshot {
    pages: Vec<String>,
    turns: Vec<u16>,
    fields: Vec<Field>,
    marks: Vec<Mark>,
    facts: Facts,
}

/// The PDF at `path` opened and read whole, off the async worker.
async fn snapshot(pdf: Arc<dyn Pdf>, path: PathBuf, name: &str) -> Result<Snapshot, ToolError> {
    let what = name.to_string();
    let work = tokio::task::spawn_blocking(move || -> Result<Snapshot, ToolError> {
        let head = std::fs::File::open(&path)
            .and_then(|f| {
                use std::io::Read as _;
                let mut head = Vec::new();
                f.take(1024).read_to_end(&mut head).map(|_| head)
            })
            .map_err(|e| ToolError::Io(format!("{what}: {e}")))?;
        if sniff(&head) != Sniff::Pdf {
            return Err(ToolError::Failed(format!("{what} is not a PDF")));
        }
        let doc = pdf
            .open(&path)
            .map_err(|e| ToolError::Failed(format!("{what} {e}")))?;
        let count = doc.page_count();
        if count > MAX_PAGES {
            return Err(ToolError::Failed(format!(
                "{what} has {count} pages; the PDF tools take up to {MAX_PAGES}"
            )));
        }
        Ok(Snapshot {
            pages: (0..count).map(|i| doc.page_text(i)).collect(),
            turns: (0..count).map(|i| doc.page_turn(i)).collect(),
            fields: doc.fields(),
            marks: doc.marks(),
            facts: doc.facts(),
        })
    });
    match tokio::time::timeout(TIMEOUT, work).await {
        Ok(Ok(result)) => result,
        Ok(Err(e)) => Err(ToolError::Failed(format!("{name} could not be read: {e}"))),
        Err(_) => Err(ToolError::Failed(format!(
            "{name} took longer than {} seconds to read and was given up on",
            TIMEOUT.as_secs()
        ))),
    }
}

/// What a tool is doing with the file it would refuse: changing it, or
/// taking its pages into a new one.
#[derive(Clone, Copy)]
enum Use {
    Change,
    Take,
}

/// Refused when a save would undo what protects the file.
fn refuse_protected(snap: &Snapshot, name: &str, using: Use) -> Result<(), ToolError> {
    if snap.facts.protected {
        return Err(ToolError::Failed(format!(
            "{name} is protected against changes by its author. Saving a change would take that protection off, so the PDF tools do not change it or take pages from it. Tell the user."
        )));
    }
    if snap.facts.signed {
        return Err(ToolError::Failed(match using {
            Use::Change => format!(
                "{name} is signed. Any change would break its signature, so edit_pdf does not change it. Tell the user; they can make the change in their own PDF program."
            ),
            Use::Take => format!(
                "{name} is signed. A page taken from it would show the signature in the new file, but it would not be a valid signature there, which could mislead anyone who reads it, so combine_pdf does not take pages from it. Tell the user: they can combine the other files and keep {name} separate, or combine them in their own PDF program."
            ),
        }));
    }
    Ok(())
}

/// Where `phrase` stands in `page`, as the page's own text: typography
/// folded and spacing and line breaks taken as the same.
fn located(page: &str, phrase: &str) -> Option<String> {
    let words: Vec<String> = crate::office::fold(phrase)
        .split_whitespace()
        .map(|w| {
            w.chars()
                .map(|c| {
                    let quoted = regex::escape(&c.to_string());
                    match c {
                        '\'' => r"['‘’‚‛′]".to_string(),
                        '"' => r#"["“”„‟″]"#.to_string(),
                        '-' => r"[-‐‑‒–—−]".to_string(),
                        _ => quoted,
                    }
                })
                .collect()
        })
        .collect();
    if words.is_empty() {
        return None;
    }
    let pattern = regex::Regex::new(&words.join(r"[\s\u{00A0}\u{2007}\u{202F}]+")).ok()?;
    pattern.find(page).map(|m| m.as_str().to_string())
}

/// A read-back that does not match the plan: the platform drew or saved
/// something other than what the checked call asked for, which the model
/// cannot fix by changing its call.
fn app_fault(what: &str) -> ToolError {
    ToolError::Failed(format!(
        "{what}. This is a fault in the app, not in the call: sending it again, or changing its content, will not help. Nothing was written. Tell the user what happened."
    ))
}

/// Whether a field of this kind holds a value a read-back can hold it to.
fn holds_value(kind: FieldKind) -> bool {
    !matches!(kind, FieldKind::Signature | FieldKind::Button)
}

/// The fitted details and language after the platform's save.
fn settled(bytes: &[u8], details: &Details, name: &str) -> Result<Vec<u8>, ToolError> {
    with_details(bytes, details).map_err(|e| ToolError::Failed(format!("{name}: {e}")))
}

/// The file read back from a scratch copy, as a snapshot.
async fn read_back(
    ctx: &ToolCtx,
    bytes: &[u8],
    name: &str,
) -> Result<(Snapshot, Scratch), ToolError> {
    let check = scratch(ctx, "check", "pdf")?;
    let cleanup = Scratch(vec![check.clone()]);
    std::fs::write(&check, bytes).map_err(|e| ToolError::Io(e.to_string()))?;
    let snap = snapshot(ctx.pdf.clone(), check, name).await?;
    Ok((snap, cleanup))
}

fn letters(text: &str) -> String {
    text.chars().filter(|c| c.is_alphanumeric()).collect()
}

// -------------------------------------------------------------- create_pdf

pub struct CreatePdf;

struct Planned {
    html: String,
    expect: Vec<Expect>,
    paper: Paper,
    title: Option<String>,
    headings: usize,
    tables: usize,
    pictures: usize,
}

fn picture_sources(doc: &Doc) -> Vec<String> {
    let mut out = Vec::new();
    let mut take = |runs: &[Run]| {
        for r in runs {
            if let Run::Image { src, .. } = r {
                out.push(src.clone());
            }
        }
    };
    for block in &doc.blocks {
        match block {
            Block::Para(p) => take(&p.runs),
            Block::Table { rows, .. } => rows.iter().flatten().for_each(|c| take(c)),
            _ => {}
        }
    }
    out
}

fn plan(args: &Value, ctx: &ToolCtx, doc_raw: &str) -> Result<Planned, ToolError> {
    let content = req_str(args, "content")?;
    if content.chars().count() > MAX_CONTENT_CHARS {
        return Err(ToolError::InvalidArgs(format!(
            "content is longer than {MAX_CONTENT_CHARS} characters; split the document"
        )));
    }
    let paper = match opt_str(args, "page_size").unwrap_or("letter") {
        s if s.eq_ignore_ascii_case("letter") || s.is_empty() => LETTER,
        s if s.eq_ignore_ascii_case("a4") => A4,
        other => {
            return Err(ToolError::InvalidArgs(format!(
                "page_size is \"letter\" or \"a4\", not \"{other}\""
            )));
        }
    };
    let doc = markdown::parse(content).map_err(refused)?;
    if doc.blocks.len() > MAX_BLOCKS {
        return Err(refused(vec![format!(
            "the document has {} paragraphs and tables and the limit is {MAX_BLOCKS}; split it",
            doc.blocks.len()
        )]));
    }
    if doc.blocks.is_empty() {
        return Err(ToolError::InvalidArgs(
            "content is empty; write the document's text in markdown".into(),
        ));
    }
    let title = doc.blocks.iter().find_map(|b| match b {
        Block::Para(p) if matches!(p.style, Style::Heading(_)) => {
            Some(markdown::runs_text(&p.runs).replace('\n', " "))
        }
        _ => None,
    });
    let mut pictures = Pictures::new(ctx, doc_raw);
    let (page, expect) = html::page(&doc, title.as_deref().unwrap_or(""), paper, &mut |src| {
        pictures.load(src).map(|l| Picture {
            data: l.data,
            kind: l.kind,
            width: l.width,
            height: l.height,
        })
    });
    if !pictures.problems.is_empty() {
        return Err(refused(pictures.problems));
    }
    let count = |f: fn(&Block) -> bool| doc.blocks.iter().filter(|b| f(b)).count();
    Ok(Planned {
        html: page,
        expect,
        paper,
        title,
        headings: count(|b| matches!(b, Block::Para(p) if matches!(p.style, Style::Heading(_)))),
        tables: count(|b| matches!(b, Block::Table { .. })),
        pictures: picture_sources(&doc).len(),
    })
}

fn exists_already(path: &Path, name: &str, tool: &str) -> Option<ToolError> {
    already_exists(path, name, tool, EDIT_PDF)
}

impl CreatePdf {
    fn prepare(&self, args: &Value, ctx: &ToolCtx) -> Result<(PathBuf, Planned), ToolError> {
        let raw = req_str(args, "path")?;
        let path = pdf_path(ctx, raw)?;
        if let Some(e) = exists_already(&path, display_name(raw), CREATE_PDF) {
            return Err(e);
        }
        let planned = plan(args, ctx, raw)?;
        Ok((path, planned))
    }
}

#[async_trait]
impl Tool for CreatePdf {
    fn name(&self) -> &'static str {
        CREATE_PDF
    }
    fn format(&self) -> Option<&'static str> {
        Some("pdf")
    }
    fn tier(&self) -> RiskTier {
        RiskTier::Write
    }
    fn def(&self) -> ToolDef {
        ToolDef {
            name: self.name().into(),
            description: "Create a new PDF in a working folder from markdown, laid out as a clean document with one-inch margins. # to ###### become headings, - and 1. lists become bullet and numbered lists (indent two spaces to nest), | tables | become tables with a shaded header row that repeats on each page, > becomes a quote, ``` becomes a code block, --- becomes a line across the page, and a line holding only \\newpage starts a new page. A single line break is kept as a line break; write each paragraph on one line. Text can be **bold**, *italic*, ~~struck~~, `code`, or a [link](https://…) to a web or email address. ![description](picture.png) places a PNG or JPEG picture from a working folder (a name without a folder is looked for beside the new file; a name with spaces goes in angle brackets, as ![description](<My chart.png>)), shrunk to fit the page. Pages carry no page numbers. HTML, footnotes, and links to files are refused with the reasons. Makes new files only; to change an existing PDF use edit_pdf, and to put pages of PDFs together use combine_pdf.".into(),
            parameters: schema(
                json!({
                    "path": {"type": "string", "description": "Absolute path of the new .pdf file inside a working folder"},
                    "content": {"type": "string", "description": "The whole document in markdown"},
                    "page_size": {"type": "string", "enum": ["letter", "a4"], "description": "Paper size (default letter)"}
                }),
                &["path", "content"],
            ),
        }
    }
    fn arg_paths(&self, args: &Value) -> Vec<String> {
        let Some(raw) = opt_str(args, "path") else {
            return Vec::new();
        };
        let mut out = vec![raw.to_string()];
        if let Some(doc) = opt_str(args, "content").and_then(|c| markdown::parse(c).ok()) {
            out.extend(
                picture_sources(&doc)
                    .iter()
                    .filter(|s| !s.contains("://"))
                    .map(|s| picture_raw(s, raw)),
            );
        }
        out
    }
    fn mutation_targets(&self, args: &Value) -> Vec<String> {
        opt_str(args, "path")
            .map(String::from)
            .into_iter()
            .collect()
    }
    fn run_leaves_a_file(&self) -> bool {
        true
    }
    fn summarize(&self, args: &Value) -> String {
        format!(
            "Create {}",
            opt_str(args, "path").map(display_name).unwrap_or("a PDF")
        )
    }
    async fn check(&self, args: &Value, ctx: &ToolCtx) -> Result<(), ToolError> {
        self.prepare(args, ctx).map(|_| ())
    }
    async fn execute(
        &self,
        args: Value,
        ctx: &ToolCtx,
        _opts: &ExecOpts,
    ) -> Result<Value, ToolError> {
        let raw = req_str(&args, "path")?;
        let (path, planned) = self.prepare(&args, ctx)?;
        let name = display_name(raw).to_string();
        let not_created = |e: String| ToolError::Failed(format!("{name} was not created: {e}"));
        let fault = |e: String| app_fault(&format!("{name} was not created: {e}"));
        let printed = ctx
            .pdf
            .print(planned.html.clone(), planned.paper)
            .await
            .map_err(not_created)?;
        let details = Details {
            drop: SAVE_NAMES.iter().map(|s| s.to_string()).collect(),
            set: planned
                .title
                .iter()
                .map(|t| ("Title".to_string(), t.clone()))
                .collect(),
            lang: None,
        };
        let bytes = settled(&printed, &details, &name)?;
        let (back, _cleanup) = read_back(ctx, &bytes, &name).await?;
        html::check_printed(&back.pages, &planned.expect).map_err(fault)?;
        write_new(&path, raw, &bytes, |p| exists_already(p, &name, CREATE_PDF))?;
        Ok(json!({
            "path": path.to_string_lossy(),
            "action": "created",
            "pages": back.pages.len(),
            "headings": planned.headings,
            "tables": planned.tables,
            "pictures": planned.pictures,
        }))
    }
}

// ---------------------------------------------------------------- edit_pdf

pub struct EditPdf;

/// The kinds of change, each its own list with every field required.
const KINDS: [&str; 7] = [
    "delete",
    "rotate",
    "move",
    "fill",
    "highlight",
    "note",
    "remove",
];

/// The changes as the call states them, before the file is looked at.
#[derive(Debug, Default, Clone)]
struct Asked {
    delete: Vec<usize>,
    rotate: Vec<(usize, u64)>,
    moves: Vec<(Vec<usize>, usize)>,
    fill: Vec<(String, String)>,
    highlight: Vec<(usize, String)>,
    note: Vec<(usize, String, String)>,
    remove: Vec<(usize, String)>,
}

impl Asked {
    fn is_empty(&self) -> bool {
        self.delete.is_empty()
            && self.rotate.is_empty()
            && self.moves.is_empty()
            && self.fill.is_empty()
            && self.highlight.is_empty()
            && self.note.is_empty()
            && self.remove.is_empty()
    }
}

fn fields_of(kind: &str) -> &'static str {
    match kind {
        "delete" => "give page (its number from read_document)",
        "rotate" => {
            "give page (its number from read_document) and degrees (90, 180, or 270, clockwise)"
        }
        "move" => {
            "give pages (a list of page numbers from read_document) and after (the page they go after; 0 puts them first)"
        }
        "fill" => "give field (its name as read_document shows it) and value",
        "highlight" => "give page (its number from read_document) and find (words on that page)",
        "note" => {
            "give page (its number from read_document), text (what the note says), and near (words on that page it sits beside, or \"\" for the page's top corner)"
        }
        _ => {
            "give annotation (its number from read_document) and expect (what read_document shows it saying or covering)"
        }
    }
}

fn asked(args: &Value) -> Result<Asked, ToolError> {
    let mut out = Asked::default();
    let mut problems = Vec::new();
    for kind in KINDS {
        let items = match args.get(kind) {
            None | Some(Value::Null) => continue,
            Some(Value::Array(items)) => items,
            Some(other) => {
                problems.push(format!(
                    "{kind} is a list.{}",
                    crate::tools::sent_as_text(Some(other))
                ));
                continue;
            }
        };
        for (i, item) in items.iter().enumerate() {
            let obj = item.as_object().cloned().unwrap_or_else(Map::new);
            let number = |key: &str| {
                obj.get(key)
                    .and_then(Value::as_u64)
                    .filter(|n| *n > 0)
                    .map(|n| n as usize)
            };
            let text = |key: &str| obj.get(key).and_then(Value::as_str).map(str::to_string);
            let ok = match kind {
                "delete" => match number("page") {
                    Some(p) => {
                        out.delete.push(p);
                        true
                    }
                    None => false,
                },
                "rotate" => match (number("page"), obj.get("degrees").and_then(Value::as_u64)) {
                    (Some(p), Some(d)) => {
                        out.rotate.push((p, d));
                        true
                    }
                    _ => false,
                },
                "move" => {
                    let pages: Option<Vec<usize>> =
                        obj.get("pages").and_then(Value::as_array).map(|a| {
                            a.iter()
                                .filter_map(Value::as_u64)
                                .filter(|n| *n > 0)
                                .map(|n| n as usize)
                                .collect()
                        });
                    let after = obj.get("after").and_then(Value::as_u64).map(|n| n as usize);
                    match (pages.filter(|p| !p.is_empty()), after) {
                        (Some(pages), Some(after)) => {
                            out.moves.push((pages, after));
                            true
                        }
                        _ => false,
                    }
                }
                "fill" => match (text("field"), obj.get("value")) {
                    (Some(f), Some(v)) if !f.is_empty() => {
                        let v = match v {
                            Value::String(s) => s.clone(),
                            Value::Bool(true) => "checked".into(),
                            Value::Bool(false) => "unchecked".into(),
                            Value::Null => String::new(),
                            other => other.to_string(),
                        };
                        {
                            out.fill.push((f, v));
                            true
                        }
                    }
                    _ => false,
                },
                "highlight" => match (
                    number("page"),
                    text("find").filter(|f| !f.trim().is_empty()),
                ) {
                    (Some(p), Some(f)) => {
                        out.highlight.push((p, f));
                        true
                    }
                    _ => false,
                },
                "note" => match (
                    number("page"),
                    text("text").filter(|t| !t.trim().is_empty()),
                    text("near"),
                ) {
                    (Some(p), Some(t), Some(n)) => {
                        out.note.push((p, t, n));
                        true
                    }
                    _ => false,
                },
                _ => match (number("annotation"), text("expect")) {
                    (Some(n), Some(e)) => {
                        out.remove.push((n, e));
                        true
                    }
                    _ => false,
                },
            };
            if !ok {
                problems.push(format!("{kind} {}: {}", i + 1, fields_of(kind)));
            }
        }
    }
    if !problems.is_empty() {
        return Err(refused(problems));
    }
    if out.is_empty() {
        return Err(ToolError::InvalidArgs(
            "give at least one change in delete, rotate, move, fill, highlight, note, or remove"
                .into(),
        ));
    }
    Ok(out)
}

/// What a mark says, or the page text it covers: how read_document shows
/// it and how `expect` names it.
pub(crate) fn mark_shown(m: &Mark) -> &str {
    if m.text.trim().is_empty() {
        &m.covers
    } else {
        &m.text
    }
}

/// A field's value as read_document shows it and a fill takes it.
fn fill_value(field: &Field, value: &str) -> Result<FillValue, String> {
    let name = &field.name;
    if field.read_only {
        return Err(format!("the field \"{name}\" is read-only"));
    }
    match field.kind {
        FieldKind::Text => Ok(FillValue::Text(value.to_string())),
        FieldKind::Checkbox => match value.trim().to_ascii_lowercase().as_str() {
            "checked" | "yes" | "true" | "on" | "x" => Ok(FillValue::Check(true)),
            "unchecked" | "no" | "false" | "off" | "" => Ok(FillValue::Check(false)),
            _ => Err(format!(
                "the field \"{name}\" is a checkbox: its value is \"checked\" or \"unchecked\""
            )),
        },
        FieldKind::Radio | FieldKind::Choice => field
            .options
            .iter()
            .find(|o| loose(o).eq_ignore_ascii_case(&loose(value)))
            .map(|o| FillValue::Choose(o.clone()))
            .ok_or_else(|| {
                format!(
                    "the field \"{name}\" takes one of {}, not \"{value}\"",
                    field
                        .options
                        .iter()
                        .map(|o| format!("\"{o}\""))
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            }),
        FieldKind::Signature => Err(format!(
            "the field \"{name}\" is a signature; the user signs it in their own PDF program"
        )),
        FieldKind::Button => Err(format!(
            "the field \"{name}\" is a button and holds no value"
        )),
    }
}

fn shown_fill(value: &FillValue) -> String {
    match value {
        FillValue::Text(t) | FillValue::Choose(t) => t.clone(),
        FillValue::Check(true) => "checked".into(),
        FillValue::Check(false) => "unchecked".into(),
    }
}

/// A mark as the read-back compares it: its page, kind, and what it says.
type MarkKey = (usize, String, String);

fn mark_key(page: usize, m: &Mark) -> MarkKey {
    (page, m.kind.clone(), loose(mark_shown(m)))
}

/// What the changed file must read back as.
#[derive(Debug, Clone)]
struct Promised {
    /// Each page's text and turn, in the new order.
    pages: Vec<(String, u16)>,
    fills: Vec<(String, String)>,
    /// The marks kept, notes added, and pages with a new highlight,
    /// numbered by the new pages.
    kept: Vec<MarkKey>,
    notes: Vec<MarkKey>,
    highlighted: BTreeSet<usize>,
    details: Details,
}

/// The plan the platform builds and what it must come back as, or every
/// reason the call cannot be done to this file.
fn settle(asked: &Asked, snap: &Snapshot, path: &Path) -> Result<(Build, Promised), Vec<String>> {
    let count = snap.pages.len();
    let mut problems = Vec::new();
    let page_ok = |p: usize, what: &str, problems: &mut Vec<String>| -> bool {
        if p > count {
            problems.push(format!(
                "{what}: there is no page {p}; the file has {count} pages"
            ));
            false
        } else {
            true
        }
    };

    let mut deleted = BTreeSet::new();
    for &p in &asked.delete {
        if page_ok(p, &format!("delete page {p}"), &mut problems) && !deleted.insert(p) {
            problems.push(format!("delete: page {p} is listed twice"));
        }
    }
    if !deleted.is_empty() && deleted.len() == count {
        problems.push(
            "delete: that would take every page; a PDF needs at least one. Delete the file with delete_path instead, if that is what the user wants".into(),
        );
    }
    let gone = |p: usize, what: &str, problems: &mut Vec<String>| -> bool {
        if deleted.contains(&p) {
            problems.push(format!("{what}: page {p} is being deleted"));
            true
        } else {
            false
        }
    };

    let mut turns: BTreeMap<usize, u16> = BTreeMap::new();
    for &(p, degrees) in &asked.rotate {
        let what = format!("rotate page {p}");
        if !page_ok(p, &what, &mut problems) || gone(p, &what, &mut problems) {
            continue;
        }
        let d = match degrees {
            90 | 180 | 270 => degrees as u16,
            _ => {
                problems.push(format!(
                    "{what}: degrees is 90, 180, or 270 (clockwise), not {degrees}"
                ));
                continue;
            }
        };
        if turns.insert(p, d).is_some() {
            problems.push(format!("rotate: page {p} is listed twice"));
        }
    }

    let mut order: Vec<usize> = (1..=count).filter(|p| !deleted.contains(p)).collect();
    let mut moved = BTreeSet::new();
    for (pages, after) in &asked.moves {
        let what = format!(
            "move page{} {}",
            if pages.len() == 1 { "" } else { "s" },
            pages
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        );
        let mut fine = true;
        for &p in pages {
            fine &= page_ok(p, &what, &mut problems) && !gone(p, &what, &mut problems);
            if !moved.insert(p) {
                problems.push(format!("{what}: page {p} is moved twice"));
                fine = false;
            }
        }
        if *after > 0 {
            fine &= page_ok(*after, &what, &mut problems)
                && !gone(*after, &format!("{what} after page {after}"), &mut problems);
            if pages.contains(after) {
                problems.push(format!("{what}: a page cannot go after itself"));
                fine = false;
            }
        }
        if !fine {
            continue;
        }
        order.retain(|p| !pages.contains(p));
        let at = if *after == 0 {
            0
        } else {
            order
                .iter()
                .position(|p| p == after)
                .map_or(order.len(), |i| i + 1)
        };
        for (i, &p) in pages.iter().enumerate() {
            order.insert(at + i, p);
        }
    }

    let mut fills = Vec::new();
    let mut filled = BTreeSet::new();
    if !asked.fill.is_empty() && snap.facts.xml_form {
        problems.push("fill: this form also keeps its data in XML form data, which this tool cannot fill; tell the user to fill it in their PDF program".into());
    }
    for (name, value) in &asked.fill {
        let Some(field) = snap.fields.iter().find(|f| &f.name == name) else {
            let names: Vec<String> = snap
                .fields
                .iter()
                .take(12)
                .map(|f| format!("\"{}\"", f.name))
                .collect();
            problems.push(if names.is_empty() {
                format!("fill: there is no field \"{name}\"; this PDF has no form fields")
            } else {
                format!(
                    "fill: there is no field \"{name}\"; the fields are named as read_document shows them, such as {}",
                    names.join(", ")
                )
            });
            continue;
        };
        if !filled.insert(name.clone()) {
            problems.push(format!("fill: the field \"{name}\" is listed twice"));
            continue;
        }
        match fill_value(field, value) {
            Ok(v) => fills.push(Fill {
                field: name.clone(),
                value: v,
            }),
            Err(why) => problems.push(format!("fill: {why}")),
        }
    }

    let mut highlights = Vec::new();
    for (p, find) in &asked.highlight {
        let what = format!("highlight on page {p}");
        if !page_ok(*p, &what, &mut problems) || gone(*p, &what, &mut problems) {
            continue;
        }
        match located(&snap.pages[p - 1], find) {
            Some(phrase) => highlights.push(Highlight {
                page: p - 1,
                phrase,
            }),
            None => problems.push(format!(
                "{what}: \"{find}\" is not on page {p}; copy the words as read_document shows them"
            )),
        }
    }

    let mut notes = Vec::new();
    for (p, text, near) in &asked.note {
        let what = format!("note on page {p}");
        if !page_ok(*p, &what, &mut problems) || gone(*p, &what, &mut problems) {
            continue;
        }
        let near = if near.trim().is_empty() {
            String::new()
        } else {
            match located(&snap.pages[p - 1], near) {
                Some(found) => found,
                None => {
                    problems.push(format!(
                        "{what}: \"{near}\" is not on page {p}; copy the words as read_document shows them, or give \"\" for the page's top corner"
                    ));
                    continue;
                }
            }
        };
        notes.push(Note {
            page: p - 1,
            text: text.clone(),
            near,
        });
    }

    let mut removed = BTreeSet::new();
    for (n, expect) in &asked.remove {
        let Some(mark) = snap.marks.get(n - 1) else {
            problems.push(format!(
                "remove annotation {n}: there is no annotation {n}; the file has {}",
                snap.marks.len()
            ));
            continue;
        };
        if loose(mark_shown(mark)) != loose(expect) {
            problems.push(format!(
                "remove annotation {n}: it is a {} on page {} showing {}, not {}",
                mark.kind,
                mark.page,
                quoted(mark_shown(mark)),
                quoted(expect)
            ));
            continue;
        }
        if !removed.insert(n - 1) {
            problems.push(format!("remove: annotation {n} is listed twice"));
        }
    }

    if !problems.is_empty() {
        return Err(problems);
    }

    let new_number: BTreeMap<usize, usize> =
        order.iter().enumerate().map(|(i, &p)| (p, i + 1)).collect();
    let kept = snap
        .marks
        .iter()
        .enumerate()
        .filter(|(i, m)| !removed.contains(i) && new_number.contains_key(&m.page))
        .map(|(_, m)| mark_key(new_number[&m.page], m))
        .collect();
    let promised = Promised {
        pages: order
            .iter()
            .map(|&p| {
                let turn = (snap.turns[p - 1] + turns.get(&p).copied().unwrap_or(0)) % 360;
                (snap.pages[p - 1].clone(), turn)
            })
            .collect(),
        fills: fills
            .iter()
            .map(|f| (f.field.clone(), shown_fill(&f.value)))
            .collect(),
        kept,
        notes: notes
            .iter()
            .map(|n| {
                (
                    new_number[&(n.page + 1)],
                    "note".to_string(),
                    loose(&n.text),
                )
            })
            .collect(),
        highlighted: highlights
            .iter()
            .map(|h| new_number[&(h.page + 1)])
            .collect(),
        details: Details {
            drop: OWN_DETAILS.iter().map(|s| s.to_string()).collect(),
            set: snap
                .facts
                .details
                .iter()
                .filter(|(k, _)| OWN_DETAILS.contains(&k.as_str()))
                .cloned()
                .collect(),
            lang: snap.facts.lang.clone(),
        },
    };
    let build = Build {
        sources: vec![path.to_path_buf()],
        pages: order
            .iter()
            .map(|&p| Take {
                source: 0,
                page: p - 1,
                turn: turns.get(&p).copied().unwrap_or(0),
            })
            .collect(),
        fills,
        highlights,
        notes,
        remove: removed.into_iter().collect(),
    };
    Ok((build, promised))
}

/// The changed file held to what the plan promised.
fn check_changed(back: &Snapshot, promised: &Promised) -> Result<(), String> {
    if back.pages.len() != promised.pages.len() {
        return Err(format!(
            "it came out with {} pages where {} were planned",
            back.pages.len(),
            promised.pages.len()
        ));
    }
    for (i, ((text, turn), (got, got_turn))) in promised
        .pages
        .iter()
        .zip(back.pages.iter().zip(&back.turns))
        .enumerate()
    {
        if letters(text) != letters(got) {
            return Err(format!(
                "page {} does not hold the page planned for it",
                i + 1
            ));
        }
        if turn != got_turn {
            return Err(format!(
                "page {} is turned {got_turn} degrees where {turn} were planned",
                i + 1
            ));
        }
    }
    for (name, value) in &promised.fills {
        let got = back.fields.iter().find(|f| &f.name == name);
        if got.map(|f| &f.value) != Some(value) {
            return Err(format!(
                "the field \"{name}\" reads {} where \"{value}\" was planned",
                got.map_or("nothing".to_string(), |f| format!("\"{}\"", f.value))
            ));
        }
    }
    let mut left: Vec<MarkKey> = back.marks.iter().map(|m| mark_key(m.page, m)).collect();
    for want in promised.kept.iter().chain(&promised.notes) {
        match left.iter().position(|k| k == want) {
            Some(i) => {
                left.remove(i);
            }
            None => {
                return Err(format!(
                    "the {} on page {} saying {} is missing",
                    want.1,
                    want.0,
                    quoted(&want.2)
                ));
            }
        }
    }
    for page in &promised.highlighted {
        if !left.iter().any(|k| k.0 == *page && k.1 == "highlight") {
            return Err(format!("no highlight was added on page {page}"));
        }
    }
    if let Some(extra) = left
        .iter()
        .find(|k| !(k.1 == "highlight" && promised.highlighted.contains(&k.0)))
    {
        return Err(format!(
            "an annotation that was to be removed or was never asked for is there: a {} on page {}",
            extra.1, extra.0
        ));
    }
    let own: BTreeMap<&str, &str> = promised
        .details
        .set
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    for key in OWN_DETAILS {
        let got = back
            .facts
            .details
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str());
        if got != own.get(key).copied() {
            return Err(format!("its {key} detail did not come back as it was"));
        }
    }
    Ok(())
}

/// The plan, checked against the file as it is now.
async fn prepare_edit(
    args: &Value,
    ctx: &ToolCtx,
) -> Result<(PathBuf, Build, Promised, Asked), ToolError> {
    let raw = req_str(args, "path")?;
    let name = display_name(raw).to_string();
    let path = pdf_path(ctx, raw)?;
    let asked = asked(args)?;
    let snap = snapshot(ctx.pdf.clone(), path.clone(), &name).await?;
    refuse_protected(&snap, &name, Use::Change)?;
    if snap.facts.attachments {
        return Err(ToolError::Failed(format!(
            "{name} carries files attached inside it, such as an e-invoice's data or a portfolio's documents. Saving any change would remove them, so edit_pdf does not change it. Tell the user; they can make the change in their own PDF program."
        )));
    }
    let (build, promised) = settle(&asked, &snap, &path).map_err(refused)?;
    Ok((path, build, promised, asked))
}

/// The plan built by the platform off the async worker.
async fn built(ctx: &ToolCtx, build: Build, name: &str) -> Result<Vec<u8>, ToolError> {
    let pdf = ctx.pdf.clone();
    let work = tokio::task::spawn_blocking(move || pdf.build(&build));
    match tokio::time::timeout(TIMEOUT * 2, work).await {
        Ok(Ok(Ok(bytes))) => Ok(bytes),
        Ok(Ok(Err(e))) => Err(ToolError::Failed(format!("{name} {e}"))),
        Ok(Err(e)) => Err(ToolError::Failed(format!(
            "{name} could not be changed: {e}"
        ))),
        Err(_) => Err(ToolError::Failed(format!(
            "{name} took longer than {} seconds to change and was given up on; nothing was written",
            (TIMEOUT * 2).as_secs()
        ))),
    }
}

#[async_trait]
impl Tool for EditPdf {
    fn name(&self) -> &'static str {
        EDIT_PDF
    }
    fn format(&self) -> Option<&'static str> {
        Some("pdf")
    }
    fn tier(&self) -> RiskTier {
        RiskTier::Write
    }
    fn def(&self) -> ToolDef {
        let page =
            json!({"type": "integer", "description": "The page's number from read_document"});
        ToolDef {
            name: self.name().into(),
            description: "Change an existing PDF in a working folder: its pages, its form, and its annotations. The words on a page cannot be changed; to change the text, make a new document. Read it with read_document first: pages are numbered there, form fields are listed under their page with their names and values, and annotations are numbered. Put each change in the list for its kind; leave the other lists empty. delete: remove a page. rotate: turn a page clockwise by 90, 180, or 270 degrees. move: put pages after another page (after 0 puts them first). fill: give a form field a value — text for a text field, \"checked\" or \"unchecked\" for a checkbox, one of the listed options for radio buttons or a choice. highlight: highlight every place some words appear on a page. note: add a note on a page, beside some words on it or in its top corner. remove: take away an annotation. Every page number is the page's number now, before any of the changes. Numbers printed on the pages themselves are not renumbered when pages move or go. All the changes are made together or not at all. Saving keeps the pages, bookmarks, form, links, and annotations; a custom page numbering the file shows in a viewer (such as i, ii, iii) is lost. A PDF protected against changes or signed is refused.".into(),
            parameters: schema(
                json!({
                    "path": {"type": "string", "description": "Absolute path of the .pdf file inside a working folder"},
                    "delete": {"type": "array", "description": "Pages to remove", "items": {"type": "object", "properties": {"page": page}, "required": ["page"]}},
                    "rotate": {"type": "array", "description": "Pages to turn", "items": {"type": "object", "properties": {
                        "page": page,
                        "degrees": {"type": "integer", "enum": [90, 180, 270], "description": "Clockwise"}
                    }, "required": ["page", "degrees"]}},
                    "move": {"type": "array", "description": "Pages to put elsewhere", "items": {"type": "object", "properties": {
                        "pages": {"type": "array", "items": {"type": "integer"}, "description": "The pages' numbers from read_document, in the order they go"},
                        "after": {"type": "integer", "description": "The page they go after; 0 puts them first"}
                    }, "required": ["pages", "after"]}},
                    "fill": {"type": "array", "description": "Form fields to fill", "items": {"type": "object", "properties": {
                        "field": {"type": "string", "description": "The field's name as read_document shows it"},
                        "value": {"type": "string", "description": "Its new value"}
                    }, "required": ["field", "value"]}},
                    "highlight": {"type": "array", "description": "Words to highlight", "items": {"type": "object", "properties": {
                        "page": page,
                        "find": {"type": "string", "description": "The words as read_document shows them on that page"}
                    }, "required": ["page", "find"]}},
                    "note": {"type": "array", "description": "Notes to add", "items": {"type": "object", "properties": {
                        "page": page,
                        "text": {"type": "string", "description": "What the note says"},
                        "near": {"type": "string", "description": "Words on that page it sits beside, or \"\" for the page's top corner"}
                    }, "required": ["page", "text", "near"]}},
                    "remove": {"type": "array", "description": "Annotations to take away", "items": {"type": "object", "properties": {
                        "annotation": {"type": "integer", "description": "The annotation's number from read_document"},
                        "expect": {"type": "string", "description": "What read_document shows it saying or covering"}
                    }, "required": ["annotation", "expect"]}}
                }),
                &["path"],
            ),
        }
    }
    fn arg_paths(&self, args: &Value) -> Vec<String> {
        opt_str(args, "path")
            .map(String::from)
            .into_iter()
            .collect()
    }
    fn mutation_targets(&self, args: &Value) -> Vec<String> {
        self.arg_paths(args)
    }
    fn run_leaves_a_file(&self) -> bool {
        true
    }
    fn summarize(&self, args: &Value) -> String {
        format!(
            "Edit {}",
            opt_str(args, "path").map(display_name).unwrap_or("a PDF")
        )
    }
    fn preview(&self, args: &Value) -> Option<String> {
        let path = opt_str(args, "path")?;
        let a = asked(args).ok()?;
        let mut lines = vec![path.to_string(), String::new()];
        for p in &a.delete {
            lines.push(format!("Delete page {p}"));
        }
        for (p, d) in &a.rotate {
            lines.push(format!("Turn page {p} by {d} degrees clockwise"));
        }
        for (pages, after) in &a.moves {
            let list = pages
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", ");
            let s = if pages.len() == 1 { "" } else { "s" };
            lines.push(if *after == 0 {
                format!("Move page{s} {list} to the front")
            } else {
                format!("Move page{s} {list} after page {after}")
            });
        }
        for (field, value) in &a.fill {
            lines.push(format!("Fill \"{field}\" with {}", quoted(value)));
        }
        for (p, find) in &a.highlight {
            lines.push(format!("Highlight {} on page {p}", quoted(find)));
        }
        for (p, text, near) in &a.note {
            let place = if near.trim().is_empty() {
                String::new()
            } else {
                format!(" beside {}", quoted(near))
            };
            lines.push(format!("Add a note on page {p}{place}: {}", quoted(text)));
        }
        for (n, expect) in &a.remove {
            lines.push(format!("Remove annotation {n}: {}", quoted(expect)));
        }
        Some(lines.join("\n"))
    }
    async fn check(&self, args: &Value, ctx: &ToolCtx) -> Result<(), ToolError> {
        prepare_edit(args, ctx).await.map(|_| ())
    }
    async fn execute(
        &self,
        args: Value,
        ctx: &ToolCtx,
        _opts: &ExecOpts,
    ) -> Result<Value, ToolError> {
        let raw = req_str(&args, "path")?;
        let name = display_name(raw).to_string();
        let (path, build, promised, asked) = prepare_edit(&args, ctx).await?;
        let bytes = built(ctx, build, &name).await?;
        let bytes = settled(&bytes, &promised.details, &name)?;
        let (back, _cleanup) = read_back(ctx, &bytes, &name).await?;
        check_changed(&back, &promised)
            .map_err(|e| app_fault(&format!("{name} was not changed: {e}")))?;
        std::fs::write(&path, &bytes).map_err(|e| ToolError::Io(format!("{raw}: {e}")))?;
        let applied = asked.delete.len()
            + asked.rotate.len()
            + asked.moves.len()
            + asked.fill.len()
            + asked.highlight.len()
            + asked.note.len()
            + asked.remove.len();
        Ok(json!({
            "path": path.to_string_lossy(),
            "applied": applied,
            "pages": back.pages.len(),
            "annotations": back.marks.len(),
        }))
    }
}

// ------------------------------------------------------------- combine_pdf

pub struct CombinePdf;

/// The 1-based pages a part names: every page for "" or "all", else
/// numbers and ranges such as "1-3, 5".
fn page_list(spec: &str, count: usize) -> Result<Vec<usize>, String> {
    let spec = spec.trim();
    if spec.is_empty() || spec.eq_ignore_ascii_case("all") {
        return Ok((1..=count).collect());
    }
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    let number = |s: &str| -> Result<usize, String> {
        let n: usize = s
            .trim()
            .parse()
            .map_err(|_| format!("\"{}\" is not a page number", s.trim()))?;
        if n == 0 || n > count {
            return Err(format!("there is no page {n}; the file has {count} pages"));
        }
        Ok(n)
    };
    for piece in spec.split(',') {
        let piece = piece.trim();
        if piece.is_empty() {
            continue;
        }
        let (from, to) = match piece.split_once(['-', '–', '—']) {
            Some((a, b)) => (number(a)?, number(b)?),
            None => {
                let n = number(piece)?;
                (n, n)
            }
        };
        if from > to {
            return Err(format!("{piece} runs backwards; write it as {to}-{from}"));
        }
        for p in from..=to {
            if !seen.insert(p) {
                return Err(format!("page {p} is listed twice"));
            }
            out.push(p);
        }
    }
    if out.is_empty() {
        return Err("no pages are named".into());
    }
    Ok(out)
}

struct Part {
    raw: String,
    pages: String,
}

fn parts(args: &Value) -> Result<Vec<Part>, ToolError> {
    let items = args
        .get("parts")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
        .ok_or_else(|| {
            ToolError::InvalidArgs(format!(
                "'parts' is required: a list of the PDFs to take pages from, in order.{}",
                crate::tools::sent_as_text(args.get("parts"))
            ))
        })?;
    let mut out = Vec::new();
    let mut problems = Vec::new();
    for (i, item) in items.iter().enumerate() {
        let path = item
            .get("path")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let pages = item.get("pages").and_then(Value::as_str);
        match (path, pages) {
            (Some(path), Some(pages)) => out.push(Part {
                raw: path.to_string(),
                pages: pages.to_string(),
            }),
            _ => problems.push(format!(
                "part {}: give path (a PDF in a working folder) and pages (\"all\", or numbers and ranges such as \"1-3, 5\")",
                i + 1
            )),
        }
    }
    if !problems.is_empty() {
        return Err(refused(problems));
    }
    Ok(out)
}

struct Combined {
    path: PathBuf,
    build: Build,
    /// Each new page's text and turn.
    pages: Vec<(String, u16)>,
    details: Details,
    files: usize,
    /// Every form value the new pages must hold. A field's page is the
    /// page of its first box, which moves when a field shown on several
    /// pages has them reordered, so values are held without pages.
    values: Vec<String>,
    /// The parts whose attached files do not come across.
    attachments_left: Vec<String>,
}

async fn prepare_combine(args: &Value, ctx: &ToolCtx) -> Result<Combined, ToolError> {
    let raw = req_str(args, "path")?;
    let name = display_name(raw).to_string();
    let path = pdf_path(ctx, raw)?;
    if let Some(e) = exists_already(&path, &name, COMBINE_PDF) {
        return Err(e);
    }
    let parts = parts(args)?;
    let mut problems = Vec::new();
    let mut sources = Vec::new();
    let mut pages = Vec::new();
    let mut takes = Vec::new();
    let mut lang = None;
    let mut attachments_left: Vec<String> = Vec::new();
    // Every part the tool will not take, named in one refusal.
    let mut blocked: Vec<String> = Vec::new();
    let mut values = Vec::new();
    for (i, part) in parts.iter().enumerate() {
        let part_name = display_name(&part.raw).to_string();
        let source = pdf_path(ctx, &part.raw)?;
        if source == path {
            problems.push(format!(
                "part {}: the new file cannot be one of its parts",
                i + 1
            ));
            continue;
        }
        let snap = snapshot(ctx.pdf.clone(), source.clone(), &part_name).await?;
        if let Err(why) = refuse_protected(&snap, &part_name, Use::Take) {
            if !blocked.contains(&why.to_string()) {
                blocked.push(why.to_string());
            }
            continue;
        }
        if snap.facts.attachments && !attachments_left.contains(&part_name) {
            attachments_left.push(part_name.clone());
        }
        match page_list(&part.pages, snap.pages.len()) {
            Ok(list) => {
                if i == 0 {
                    lang = snap.facts.lang.clone();
                }
                for p in list {
                    takes.push(Take {
                        source: sources.len(),
                        page: p - 1,
                        turn: 0,
                    });
                    pages.push((snap.pages[p - 1].clone(), snap.turns[p - 1]));
                    values.extend(
                        snap.fields
                            .iter()
                            .filter(|f| f.page == p && holds_value(f.kind))
                            .map(|f| f.value.clone()),
                    );
                }
                sources.push(source);
            }
            Err(why) => problems.push(format!("part {} ({part_name}): {why}", i + 1)),
        }
    }
    if !blocked.is_empty() {
        return Err(ToolError::Failed(blocked.join("\n")));
    }
    if !problems.is_empty() {
        return Err(refused(problems));
    }
    if pages.len() > MAX_PAGES {
        return Err(ToolError::Failed(format!(
            "that comes to {} pages; the PDF tools make up to {MAX_PAGES}",
            pages.len()
        )));
    }
    let files = sources.iter().collect::<BTreeSet<_>>().len();
    Ok(Combined {
        path,
        build: Build {
            sources,
            pages: takes,
            ..Build::default()
        },
        pages,
        details: Details {
            drop: SAVE_NAMES.iter().map(|s| s.to_string()).collect(),
            set: Vec::new(),
            lang,
        },
        files,
        values,
        attachments_left,
    })
}

#[async_trait]
impl Tool for CombinePdf {
    fn name(&self) -> &'static str {
        COMBINE_PDF
    }
    fn format(&self) -> Option<&'static str> {
        Some("pdf")
    }
    fn tier(&self) -> RiskTier {
        RiskTier::Write
    }
    fn def(&self) -> ToolDef {
        ToolDef {
            name: self.name().into(),
            description: "Make a new PDF in a working folder from pages of existing PDFs: put whole files together, or take chosen pages out of one into a file of their own. The parts go in the order given, each file's pages in the order named. The files taken from are left as they are. The new file keeps the first file's bookmarks, title, author, and language, and names no program as its maker. Pages keep their links, annotations, and filled-in form fields with their values; fields from the second and later files take new plain names, such as \"text5\", which read_document shows. Files attached inside a PDF are not carried over. A PDF protected against changes or signed is refused. Makes new files only.".into(),
            parameters: schema(
                json!({
                    "path": {"type": "string", "description": "Absolute path of the new .pdf file inside a working folder"},
                    "parts": {"type": "array", "description": "The PDFs to take pages from, in order", "items": {"type": "object", "properties": {
                        "path": {"type": "string", "description": "Absolute path of a PDF inside a working folder"},
                        "pages": {"type": "string", "description": "\"all\", or page numbers and ranges from read_document such as \"1-3, 5\""}
                    }, "required": ["path", "pages"]}}
                }),
                &["path", "parts"],
            ),
        }
    }
    fn arg_paths(&self, args: &Value) -> Vec<String> {
        let mut out: Vec<String> = opt_str(args, "path")
            .map(String::from)
            .into_iter()
            .collect();
        if let Some(items) = args.get("parts").and_then(Value::as_array) {
            out.extend(
                items
                    .iter()
                    .filter_map(|i| i.get("path").and_then(Value::as_str))
                    .map(String::from),
            );
        }
        out
    }
    fn mutation_targets(&self, args: &Value) -> Vec<String> {
        opt_str(args, "path")
            .map(String::from)
            .into_iter()
            .collect()
    }
    fn run_leaves_a_file(&self) -> bool {
        true
    }
    fn summarize(&self, args: &Value) -> String {
        let target = opt_str(args, "path").map(display_name).unwrap_or("a PDF");
        match args.get("parts").and_then(Value::as_array).map(Vec::len) {
            Some(1) => format!("Make {target} from pages of a PDF"),
            Some(n) => format!("Make {target} from {n} parts"),
            None => format!("Make {target}"),
        }
    }
    fn preview(&self, args: &Value) -> Option<String> {
        let path = opt_str(args, "path")?;
        let parts = parts(args).ok()?;
        let mut lines = vec![path.to_string(), String::new()];
        for p in &parts {
            let pages = p.pages.trim();
            let which = if pages.is_empty() || pages.eq_ignore_ascii_case("all") {
                "every page".to_string()
            } else {
                format!("pages {pages}")
            };
            lines.push(format!("{} — {which}", p.raw));
        }
        Some(lines.join("\n"))
    }
    async fn check(&self, args: &Value, ctx: &ToolCtx) -> Result<(), ToolError> {
        prepare_combine(args, ctx).await.map(|_| ())
    }
    async fn execute(
        &self,
        args: Value,
        ctx: &ToolCtx,
        _opts: &ExecOpts,
    ) -> Result<Value, ToolError> {
        let raw = req_str(&args, "path")?;
        let name = display_name(raw).to_string();
        let c = prepare_combine(&args, ctx).await?;
        let bytes = built(ctx, c.build, &name).await?;
        let bytes = settled(&bytes, &c.details, &name)?;
        let (back, _cleanup) = read_back(ctx, &bytes, &name).await?;
        let got: Vec<(String, u16)> = back
            .pages
            .iter()
            .cloned()
            .zip(back.turns.iter().copied())
            .collect();
        if got.len() != c.pages.len()
            || got
                .iter()
                .zip(&c.pages)
                .any(|(g, w)| letters(&g.0) != letters(&w.0) || g.1 != w.1)
        {
            return Err(app_fault(&format!(
                "{name} was not created: its pages did not come out as planned"
            )));
        }
        let mut held: Vec<&String> = back
            .fields
            .iter()
            .filter(|f| holds_value(f.kind))
            .map(|f| &f.value)
            .collect();
        for value in &c.values {
            match held.iter().position(|h| *h == value) {
                Some(i) => {
                    held.remove(i);
                }
                None => {
                    return Err(app_fault(&format!(
                        "{name} was not created: a form field lost its value {}",
                        quoted(value)
                    )));
                }
            }
        }
        write_new(&c.path, raw, &bytes, |p| {
            exists_already(p, &name, COMBINE_PDF)
        })?;
        let mut out = json!({
            "path": c.path.to_string_lossy(),
            "action": "created",
            "pages": got.len(),
            "files": c.files,
        });
        if !c.attachments_left.is_empty() {
            out["note"] = json!(format!(
                "The files attached inside {} were not carried over; tell the user.",
                c.attachments_left.join(", ")
            ));
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests;
