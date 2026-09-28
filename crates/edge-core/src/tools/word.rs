//! `create_docx` makes a new Word document from markdown, built by the
//! document engine and read back by the core before it is written.
//! `edit_docx` changes paragraphs and table cells of an existing document
//! in place, keeping everything else in it.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{Map, Value, json};

use super::office_file::{
    Scratch, TIMEOUT, already_exists, failed, office_path, refuse_if_open, refused, scratch,
    without_credit, write_new,
};
use super::{ExecOpts, Tool, ToolCtx, ToolError, display_name, opt_str, req_str};
use crate::docengine::DocEngine;
use crate::office::docx::{self, Block};
use crate::office::docx_edit::{self, Change, Edited, Expected, Op};
use crate::office::markdown::{self, Doc, Run, Style};
use crate::office::picture::{self, MAX_PICTURE_BYTES, MAX_PICTURES_BYTES};
use crate::office::xlsx_edit::EditError;
use crate::office::{Deadline, Format, Package};
use crate::permission::RiskTier;
use crate::protocol::ToolDef;
use crate::tools::fs::schema;

pub const CREATE_DOCX: &str = "create_docx";
pub const EDIT_DOCX: &str = "edit_docx";

const MAX_CONTENT_CHARS: usize = 1_000_000;
const MAX_BLOCKS: usize = 20_000;
const MARGIN: u32 = 1440;
/// Twentieths of a point to pixels at 96 per inch.
const TWIPS_PER_PIXEL: u32 = 15;

fn docx_path(ctx: &ToolCtx, raw: &str) -> Result<PathBuf, ToolError> {
    office_path(ctx, raw, "docx")
}

// ------------------------------------------------------------- create_docx

pub struct CreateDocx {
    pub engine: Option<Arc<dyn DocEngine>>,
}

fn exists_already(path: &Path, name: &str) -> Option<ToolError> {
    already_exists(path, name, CREATE_DOCX, EDIT_DOCX)
}

/// A block of the new document as the reader must find it.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Made {
    Para {
        heading: Option<u8>,
        list: Option<(usize, bool)>,
        text: String,
    },
    Table(Vec<Vec<String>>),
}

struct Planned {
    spec: Value,
    made: Vec<Made>,
    headings: usize,
    tables: usize,
    pictures: usize,
}

/// Where a picture the markdown names is: a path inside a working
/// folder, or a name beside the new document.
fn picture_raw(src: &str, doc_raw: &str) -> String {
    if Path::new(src).is_absolute() {
        return src.to_string();
    }
    match Path::new(doc_raw).parent() {
        Some(dir) => dir.join(src).to_string_lossy().into_owned(),
        None => src.to_string(),
    }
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
            markdown::Block::Para(p) => take(&p.runs),
            markdown::Block::Table { rows, .. } => rows.iter().flatten().for_each(|c| take(c)),
            _ => {}
        }
    }
    out
}

struct Pictures<'c> {
    ctx: &'c ToolCtx,
    doc_raw: &'c str,
    total: u64,
    problems: Vec<String>,
}

impl Pictures<'_> {
    /// The picture's run for the engine, fitted to `max_width` pixels, or
    /// nothing when it cannot be placed (the reason is kept).
    fn run(&mut self, src: &str, alt: &str, max_width: u32, max_height: u32) -> Option<Value> {
        let lower = src.to_ascii_lowercase();
        if lower.starts_with("http://") || lower.starts_with("https://") || lower.contains("://") {
            self.problems.push(format!(
                "the picture {src}: pictures come from files in a working folder, not from the web"
            ));
            return None;
        }
        let raw = picture_raw(src, self.doc_raw);
        let path = match self.ctx.guard.resolve(&raw) {
            Ok(p) => p,
            Err(e) => {
                self.problems.push(format!("the picture {src}: {e}"));
                return None;
            }
        };
        let size = match std::fs::metadata(&path) {
            Ok(m) if m.is_file() => m.len(),
            _ => {
                self.problems.push(format!(
                    "the picture {src} is not a file in a working folder"
                ));
                return None;
            }
        };
        if size > MAX_PICTURE_BYTES {
            self.problems.push(format!(
                "the picture {src} is over {} MB; make a smaller copy first",
                MAX_PICTURE_BYTES / (1024 * 1024)
            ));
            return None;
        }
        self.total += size;
        if self.total > MAX_PICTURES_BYTES {
            self.problems.push(format!(
                "the pictures come to over {} MB together; use fewer or smaller ones",
                MAX_PICTURES_BYTES / (1024 * 1024)
            ));
            return None;
        }
        let bytes = match std::fs::read(&path) {
            Ok(b) => b,
            Err(e) => {
                self.problems.push(format!("the picture {src}: {e}"));
                return None;
            }
        };
        let measured = match picture::measure(&bytes) {
            Ok(m) => m,
            Err(why) => {
                self.problems.push(format!("the picture {src} {why}"));
                return None;
            }
        };
        let (w, h) = picture::fit(measured.width, measured.height, max_width, max_height);
        Some(json!({
            "t": "img",
            "data": picture::base64(&bytes),
            "type": measured.kind.short(),
            "w": w,
            "h": h,
            "alt": alt,
        }))
    }
}

fn runs_json(runs: &[Run], pictures: &mut Pictures, max_width: u32, max_height: u32) -> Value {
    json!(
        runs.iter()
            .filter_map(|r| match r {
                Run::Text {
                    text,
                    bold,
                    italic,
                    strike,
                    code,
                    link,
                } => {
                    let mut v = json!({"t": "text", "v": text});
                    for (key, on) in [("b", bold), ("i", italic), ("s", strike), ("code", code)] {
                        if *on {
                            v[key] = json!(true);
                        }
                    }
                    if let Some(link) = link {
                        v["link"] = json!(link);
                    }
                    Some(v)
                }
                Run::Break => Some(json!({"t": "br"})),
                Run::Image { src, alt } => pictures.run(src, alt, max_width, max_height),
            })
            .collect::<Vec<_>>()
    )
}

fn plan(args: &Value, ctx: &ToolCtx, doc_raw: &str) -> Result<Planned, ToolError> {
    let content = req_str(args, "content")?;
    if content.chars().count() > MAX_CONTENT_CHARS {
        return Err(ToolError::InvalidArgs(format!(
            "content is longer than {MAX_CONTENT_CHARS} characters; split the document"
        )));
    }
    let (width, height) = match opt_str(args, "page_size").unwrap_or("letter") {
        s if s.eq_ignore_ascii_case("letter") => (12_240u32, 15_840u32),
        s if s.eq_ignore_ascii_case("a4") => (11_906, 16_838),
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
    let text_width = (width - 2 * MARGIN) / TWIPS_PER_PIXEL;
    let text_height = (height - 2 * MARGIN) / TWIPS_PER_PIXEL * 9 / 10;
    let mut pictures = Pictures {
        ctx,
        doc_raw,
        total: 0,
        problems: Vec::new(),
    };
    let mut blocks = Vec::new();
    let mut made = Vec::new();
    let (mut headings, mut tables, mut count) = (0, 0, 0);
    for block in &doc.blocks {
        match block {
            markdown::Block::Para(p) => {
                let style = match p.style {
                    Style::Normal => "normal".to_string(),
                    Style::Heading(n) => {
                        headings += 1;
                        format!("h{n}")
                    }
                    Style::Quote => "quote".into(),
                    Style::Code => "code".into(),
                };
                blocks.push(json!({
                    "t": "p",
                    "style": style,
                    "item": p.item.map(|i| json!({"list": i.list, "level": i.level})),
                    "indent": p.indent,
                    "runs": runs_json(&p.runs, &mut pictures, text_width, text_height),
                }));
                made.push(Made::Para {
                    heading: match p.style {
                        Style::Heading(n) => Some(n),
                        _ => None,
                    },
                    list: p.item.map(|i| (i.level, doc.lists[i.list].ordered)),
                    text: markdown::runs_text(&p.runs),
                });
            }
            markdown::Block::Table { align, rows } => {
                tables += 1;
                let cols = rows.iter().map(Vec::len).max().unwrap_or(0).max(1);
                let cell_width = text_width / cols as u32;
                blocks.push(json!({
                    "t": "table",
                    "align": align,
                    "rows": rows.iter().map(|row| row.iter().map(|cell| runs_json(cell, &mut pictures, cell_width, text_height)).collect::<Vec<_>>()).collect::<Vec<_>>(),
                }));
                made.push(Made::Table(
                    rows.iter()
                        .map(|row| {
                            (0..cols)
                                .map(|c| {
                                    row.get(c)
                                        .map(|cell| markdown::runs_text(cell))
                                        .unwrap_or_default()
                                })
                                .collect()
                        })
                        .collect(),
                ));
            }
            markdown::Block::PageBreak => {
                blocks.push(json!({"t": "pagebreak"}));
                made.push(Made::Para {
                    heading: None,
                    list: None,
                    text: "\n".into(),
                });
            }
            markdown::Block::Rule => {
                blocks.push(json!({"t": "rule"}));
                made.push(Made::Para {
                    heading: None,
                    list: None,
                    text: String::new(),
                });
            }
        }
        count += 1;
    }
    if !pictures.problems.is_empty() {
        return Err(refused(pictures.problems));
    }
    if count == 0 {
        return Err(ToolError::InvalidArgs(
            "content is empty; write the document's text in markdown".into(),
        ));
    }
    let picture_count = picture_sources(&doc).len();
    Ok(Planned {
        spec: json!({
            "page": {"width": width, "height": height, "margin": MARGIN},
            "lists": doc.lists.iter().map(|l| json!({"ordered": l.ordered, "start": l.start})).collect::<Vec<_>>(),
            "blocks": blocks,
        }),
        made,
        headings,
        tables,
        pictures: picture_count,
    })
}

impl CreateDocx {
    /// Everything that can be settled before the engine runs: the name, a
    /// file already there, the content and its pictures, and an engine.
    fn prepare(
        &self,
        args: &Value,
        ctx: &ToolCtx,
    ) -> Result<(PathBuf, Planned, Arc<dyn DocEngine>), ToolError> {
        let raw = req_str(args, "path")?;
        let path = docx_path(ctx, raw)?;
        if let Some(e) = exists_already(&path, display_name(raw)) {
            return Err(e);
        }
        let planned = plan(args, ctx, raw)?;
        let engine = self.engine.clone().ok_or_else(|| {
            ToolError::Failed(
                "Word documents cannot be created here: the document engine is not running.".into(),
            )
        })?;
        Ok((path, planned, engine))
    }
}

/// Read the finished file back with the core's own reader and hold it to
/// the plan: every paragraph and table in order, with its text, its
/// heading level, and its list.
fn verify_made(path: &Path, made: &[Made]) -> Result<(), String> {
    let mut pkg = Package::open(path, Deadline::after(TIMEOUT)).map_err(|e| e.to_string())?;
    let Some((Format::Docx, main)) = pkg.office_kind().map_err(|e| e.to_string())? else {
        return Err(
            "the new file did not come out as specified (it is not a Word document)".into(),
        );
    };
    let read = docx::read(&mut pkg, &main).map_err(|e| e.to_string())?;
    let got: Vec<Made> = read
        .blocks
        .iter()
        .map(|b| match b {
            Block::Paragraph(p) => Made::Para {
                heading: p.heading,
                list: p.list.map(|l| (l.level, l.ordered)),
                text: p.text.clone(),
            },
            Block::Table(t) => Made::Table(t.rows.clone()),
        })
        .collect();
    if got.len() != made.len() {
        return Err(format!(
            "the new file did not come out as specified (it has {} paragraphs and tables where {} were asked for)",
            got.len(),
            made.len()
        ));
    }
    for (i, (g, m)) in got.iter().zip(made).enumerate() {
        if g != m {
            return Err(format!(
                "the new file did not come out as specified (block {} is {g:?} where {m:?} was asked for)",
                i + 1
            ));
        }
    }
    Ok(())
}

#[async_trait]
impl Tool for CreateDocx {
    fn name(&self) -> &'static str {
        CREATE_DOCX
    }
    fn tier(&self) -> RiskTier {
        RiskTier::Write
    }
    fn def(&self) -> ToolDef {
        ToolDef {
            name: self.name().into(),
            description: "Create a new Word document (.docx) in a working folder from markdown. The file is a real Word document that opens in Word, Pages, and Google Docs: # to ###### become Word's heading styles, - and 1. lists become bullet and numbered lists (indent two spaces to nest), | tables | become tables with a shaded header row, > becomes a quote, ``` becomes a code block, --- becomes a line across the page, and a line holding only \\newpage starts a new page. Text can be **bold**, *italic*, ~~struck~~, `code`, or a [link](https://…) to a web or email address. ![description](picture.png) places a PNG or JPEG picture from a working folder (a name without a folder is looked for beside the new document; a name with spaces goes in angle brackets, as ![description](<My chart.png>)), shrunk to fit the page. HTML, footnotes, and links to files are refused with the reasons. Makes new files only; to change an existing document use edit_docx.".into(),
            parameters: schema(
                json!({
                    "path": {"type": "string", "description": "Absolute path of the new .docx file inside a working folder"},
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
            opt_str(args, "path")
                .map(display_name)
                .unwrap_or("a Word document")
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
        let (path, planned, engine) = self.prepare(&args, ctx)?;
        let name = display_name(raw).to_string();
        let exists = |path: &Path| exists_already(path, &name);
        let built = engine
            .docx_create(&planned.spec)
            .await
            .map_err(|e| ToolError::Failed(format!("{name} was not created: {e}")))?;

        let first = scratch(ctx, "built", "docx")?;
        let last = scratch(ctx, "final", "docx")?;
        let _cleanup = Scratch(vec![first.clone(), last.clone()]);
        std::fs::write(&first, &built).map_err(|e| ToolError::Io(e.to_string()))?;
        let bytes = tokio::task::spawn_blocking({
            let (first, last) = (first.clone(), last.clone());
            let made = planned.made.clone();
            move || -> Result<Vec<u8>, String> {
                let mut pkg =
                    Package::open(&first, Deadline::after(TIMEOUT)).map_err(|e| e.to_string())?;
                let bytes = without_credit(&mut pkg).map_err(|e| e.to_string())?;
                std::fs::write(&last, &bytes).map_err(|e| e.to_string())?;
                verify_made(&last, &made)?;
                Ok(bytes)
            }
        })
        .await
        .map_err(|e| ToolError::Failed(format!("{name} was not created: {e}")))?
        .map_err(|e| ToolError::Failed(format!("{name} was not created: {e}")))?;

        write_new(&path, raw, &bytes, exists)?;
        Ok(json!({
            "path": path.to_string_lossy(),
            "action": "created",
            "paragraphs_and_tables": planned.made.len(),
            "headings": planned.headings,
            "tables": planned.tables,
            "pictures": planned.pictures,
        }))
    }
}

// --------------------------------------------------------------- edit_docx

pub struct EditDocx;

/// The kinds of change, each its own list: every field of an entry is
/// required, so a model that fills in every field it is offered never
/// asks for two kinds of change at once.
const KINDS: [&str; 5] = ["replace", "rewrite", "delete", "insert", "cells"];

fn strings(value: &Value) -> Option<Vec<String>> {
    match value {
        Value::String(s) => Some(vec![s.clone()]),
        Value::Array(items) => items
            .iter()
            .map(|v| v.as_str().map(str::to_string))
            .collect(),
        _ => None,
    }
}

fn changes(args: &Value) -> Result<Vec<Change>, ToolError> {
    let mut out = Vec::new();
    let mut problems = Vec::new();
    for kind in KINDS {
        let items = match args.get(kind) {
            None | Some(Value::Null) => continue,
            Some(Value::Array(items)) => items,
            Some(_) => {
                problems.push(format!("{kind} is a list"));
                continue;
            }
        };
        for (i, item) in items.iter().enumerate() {
            let label = format!("{kind} {}", i + 1);
            let obj = item.as_object().cloned().unwrap_or_else(Map::new);
            let number = |key: &str| {
                obj.get(key)
                    .and_then(Value::as_u64)
                    .filter(|n| *n > 0)
                    .map(|n| n as usize)
            };
            let text = |key: &str| obj.get(key).and_then(Value::as_str).map(str::to_string);
            let expect = obj.get("expect").and_then(|v| match v {
                Value::String(s) => Some(s.clone()),
                Value::Null => None,
                other => Some(other.to_string()),
            });
            let change = match kind {
                "replace" => match (number("paragraph"), text("find"), text("replace")) {
                    (Some(n), Some(find), Some(with)) => Some(Change {
                        n,
                        expect: None,
                        op: Op::Replace { find, with },
                    }),
                    _ => None,
                },
                "rewrite" => match (number("paragraph"), &expect, text("text")) {
                    (Some(n), Some(_), Some(new)) => Some(Change {
                        n,
                        expect: expect.clone(),
                        op: Op::Text(new),
                    }),
                    _ => None,
                },
                "delete" => match (number("paragraph"), &expect) {
                    (Some(n), Some(_)) => Some(Change {
                        n,
                        expect: expect.clone(),
                        op: Op::Delete,
                    }),
                    _ => None,
                },
                "insert" => {
                    let after = match text("where").as_deref() {
                        Some("before") => Some(false),
                        Some("after") => Some(true),
                        _ => None,
                    };
                    let paragraphs = obj
                        .get("paragraphs")
                        .and_then(strings)
                        .filter(|p| !p.is_empty());
                    match (number("paragraph"), &expect, after, paragraphs) {
                        (Some(n), Some(_), Some(after), Some(paragraphs)) => Some(Change {
                            n,
                            expect: expect.clone(),
                            op: Op::Insert {
                                after,
                                paragraphs,
                                style: text("style").filter(|s| !s.trim().is_empty()),
                            },
                        }),
                        _ => None,
                    }
                }
                _ => match (
                    number("table"),
                    number("row"),
                    number("col"),
                    &expect,
                    text("text"),
                ) {
                    (Some(n), Some(row), Some(col), Some(_), Some(new)) => Some(Change {
                        n,
                        expect: expect.clone(),
                        op: Op::Cell {
                            row,
                            col,
                            text: new,
                        },
                    }),
                    _ => None,
                },
            };
            match change {
                Some(change) => out.push(change),
                None => problems.push(format!("{label}: {}", fields_of(kind))),
            }
        }
    }
    if !problems.is_empty() {
        return Err(refused(problems));
    }
    if out.is_empty() {
        return Err(ToolError::InvalidArgs(
            "give at least one change in replace, rewrite, delete, insert, or cells".into(),
        ));
    }
    Ok(out)
}

/// What an entry of each kind gives, for the refusal to name.
fn fields_of(kind: &str) -> &'static str {
    match kind {
        "replace" => "give paragraph (its number from read_document), find, and replace",
        "rewrite" => "give paragraph (its number from read_document), expect, and text",
        "delete" => "give paragraph (its number from read_document) and expect",
        "insert" => {
            "give paragraph (its number from read_document), expect, where (\"before\" or \"after\"), paragraphs (a list of their text), and style (\"\" for the paragraph's own look)"
        }
        _ => "give table (its number from read_document), row and col (from 1), expect, and text",
    }
}

/// The edited document's bytes, made from the file as it is now and not
/// yet written: the dry run before the card and the real run share it.
async fn prepare_edit(
    args: &Value,
    ctx: &ToolCtx,
    write: bool,
) -> Result<(PathBuf, Edited), ToolError> {
    let raw = req_str(args, "path")?;
    let name = display_name(raw).to_string();
    let path = docx_path(ctx, raw)?;
    let changes = changes(args)?;
    refuse_if_open(&path, &name)?;
    let work_path = path.clone();
    let done = tokio::task::spawn_blocking(move || -> Result<Edited, ToolError> {
        let mut pkg =
            Package::open(&work_path, Deadline::after(TIMEOUT)).map_err(|e| failed(&name, e))?;
        let main = match pkg.office_kind().map_err(|e| failed(&name, e))? {
            Some((Format::Docx, main)) => main,
            _ => {
                return Err(ToolError::Failed(format!(
                    "{name} is not a Word document this tool can change"
                )));
            }
        };
        match docx_edit::apply(&mut pkg, &main, &changes, write) {
            Ok(done) => Ok(done),
            Err(EditError::Office(e)) => Err(failed(&name, e)),
            Err(EditError::Refused(lines)) => Err(refused(lines)),
        }
    })
    .await
    .map_err(|e| ToolError::Failed(format!("{} was not changed: {e}", display_name(raw))))??;
    Ok((path, done))
}

/// The changed document read back and held to what the changes promised,
/// before it replaces the file.
fn verify_edit(path: &Path, expected: &[Expected]) -> Result<(), String> {
    let mut pkg = Package::open(path, Deadline::after(TIMEOUT)).map_err(|e| e.to_string())?;
    let Some((Format::Docx, main)) = pkg.office_kind().map_err(|e| e.to_string())? else {
        return Err("the changed file is not a Word document".into());
    };
    let got: Vec<Expected> = docx::read(&mut pkg, &main)
        .map_err(|e| e.to_string())?
        .blocks
        .into_iter()
        .map(|b| match b {
            Block::Paragraph(p) => Expected::Para(p.text),
            Block::Table(t) => Expected::Table(t.rows),
        })
        .collect();
    if got != expected {
        let at = got
            .iter()
            .zip(expected)
            .position(|(g, e)| g != e)
            .unwrap_or(got.len().min(expected.len()));
        return Err(format!(
            "the change did not come out as specified (at paragraph or table {})",
            at + 1
        ));
    }
    Ok(())
}

fn quoted(text: &str) -> String {
    let flat = text.replace('\n', " ");
    let short: String = flat.chars().take(80).collect();
    if flat.chars().count() > 80 {
        format!("\"{short}…\"")
    } else {
        format!("\"{short}\"")
    }
}

#[async_trait]
impl Tool for EditDocx {
    fn name(&self) -> &'static str {
        EDIT_DOCX
    }
    fn tier(&self) -> RiskTier {
        RiskTier::Write
    }
    fn def(&self) -> ToolDef {
        ToolDef {
            name: self.name().into(),
            description: "Change an existing Word document (.docx) in a working folder, keeping everything else in it as it is: styles, pictures, headers, comments, and the look of every paragraph not changed. Read it with read_document first: paragraphs and tables are numbered there, and each change names one by that number. Put each change in the list for its kind; leave the other lists empty. replace: one phrase in a paragraph, in the look of the words around it; it must appear exactly once in the paragraph. rewrite: a paragraph's new whole text, in the look of its first words. delete: remove a paragraph. insert: new paragraphs before or after a paragraph, in its own look (the same list, the same style), or in a paragraph style the document has, such as \"Normal\" after a heading. cells: a table cell's new text. expect is the paragraph's or cell's whole text now, as read_document showed it. New text is plain: no markdown; \\n starts a new line. All the changes are made together or not at all: if anything does not match, nothing is changed and the reasons come back. A document with tracked changes, with Track Changes on, or protected against editing is refused. The file must not be open in another program.".into(),
            parameters: schema(
                json!({
                    "path": {"type": "string", "description": "Absolute path of the .docx file inside a working folder"},
                    "replace": {"type": "array", "description": "Phrases to change", "items": {"type": "object", "properties": {
                        "paragraph": {"type": "integer", "description": "The paragraph's number from read_document"},
                        "find": {"type": "string", "description": "The phrase as it appears in the paragraph"},
                        "replace": {"type": "string", "description": "What replaces it"}
                    }, "required": ["paragraph", "find", "replace"]}},
                    "rewrite": {"type": "array", "description": "Paragraphs to give new whole text", "items": {"type": "object", "properties": {
                        "paragraph": {"type": "integer", "description": "The paragraph's number from read_document"},
                        "expect": {"type": "string", "description": "The paragraph's whole text now"},
                        "text": {"type": "string", "description": "Its new whole text"}
                    }, "required": ["paragraph", "expect", "text"]}},
                    "delete": {"type": "array", "description": "Paragraphs to remove", "items": {"type": "object", "properties": {
                        "paragraph": {"type": "integer", "description": "The paragraph's number from read_document"},
                        "expect": {"type": "string", "description": "The paragraph's whole text now"}
                    }, "required": ["paragraph", "expect"]}},
                    "insert": {"type": "array", "description": "New paragraphs", "items": {"type": "object", "properties": {
                        "paragraph": {"type": "integer", "description": "The number from read_document of the paragraph they go beside"},
                        "expect": {"type": "string", "description": "That paragraph's whole text now"},
                        "where": {"type": "string", "enum": ["before", "after"]},
                        "paragraphs": {"type": "array", "items": {"type": "string"}, "description": "The new paragraphs' text, in order"},
                        "style": {"type": "string", "description": "A paragraph style the document has, such as \"Normal\" or \"Heading 2\"; \"\" takes the paragraph's own look"}
                    }, "required": ["paragraph", "expect", "where", "paragraphs", "style"]}},
                    "cells": {"type": "array", "description": "Table cells to give new text", "items": {"type": "object", "properties": {
                        "table": {"type": "integer", "description": "The table's number from read_document"},
                        "row": {"type": "integer", "description": "From 1; the header row is row 1"},
                        "col": {"type": "integer", "description": "From 1"},
                        "expect": {"type": "string", "description": "The cell's text now"},
                        "text": {"type": "string", "description": "Its new text; <br> between lines, as read_document shows them"}
                    }, "required": ["table", "row", "col", "expect", "text"]}}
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
            opt_str(args, "path")
                .map(display_name)
                .unwrap_or("a Word document")
        )
    }
    /// The changes as the model states them, for the card: each paragraph
    /// or cell with what it holds now and what it will hold.
    fn preview(&self, args: &Value) -> Option<String> {
        let path = opt_str(args, "path")?;
        let changes = changes(args).ok()?;
        let mut lines = vec![path.to_string(), String::new()];
        for c in &changes {
            let before = c.expect.as_deref().map(quoted).unwrap_or_default();
            lines.push(match &c.op {
                Op::Text(new) => format!("Paragraph {}: {before} → {}", c.n, quoted(new)),
                Op::Replace { find, with } => {
                    format!("Paragraph {}: {} → {}", c.n, quoted(find), quoted(with))
                }
                Op::Delete => format!("Delete paragraph {}: {before}", c.n),
                Op::Insert {
                    after,
                    paragraphs,
                    style,
                } => {
                    let place = if *after { "After" } else { "Before" };
                    let style = style
                        .as_deref()
                        .map(|s| format!(" in the style {s}"))
                        .unwrap_or_default();
                    let mut text = format!("{place} paragraph {}, add{style}:", c.n);
                    for p in paragraphs {
                        text.push_str(&format!("\n  {}", quoted(p)));
                    }
                    text
                }
                Op::Cell { row, col, text } => format!(
                    "Table {}, row {row}, column {col}: {before} → {}",
                    c.n,
                    quoted(text)
                ),
            });
        }
        Some(lines.join("\n"))
    }
    async fn check(&self, args: &Value, ctx: &ToolCtx) -> Result<(), ToolError> {
        prepare_edit(args, ctx, false).await.map(|_| ())
    }
    async fn execute(
        &self,
        args: Value,
        ctx: &ToolCtx,
        _opts: &ExecOpts,
    ) -> Result<Value, ToolError> {
        let raw = req_str(&args, "path")?;
        let name = display_name(raw).to_string();
        let (path, done) = prepare_edit(&args, ctx, true).await?;
        let check = scratch(ctx, "edited", "docx")?;
        let _cleanup = Scratch(vec![check.clone()]);
        std::fs::write(&check, &done.bytes).map_err(|e| ToolError::Io(e.to_string()))?;
        let expected = done.expected.clone();
        tokio::task::spawn_blocking(move || verify_edit(&check, &expected))
            .await
            .map_err(|e| ToolError::Failed(format!("{name} was not changed: {e}")))?
            .map_err(|e| ToolError::Failed(format!("{name} was not changed: {e}")))?;
        std::fs::write(&path, &done.bytes).map_err(|e| ToolError::Io(format!("{raw}: {e}")))?;
        Ok(json!({
            "path": path.to_string_lossy(),
            "applied": done.applied,
            "paragraphs_and_tables": done.expected.len(),
        }))
    }
}

#[cfg(test)]
mod tests;
