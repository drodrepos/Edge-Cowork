//! `read_document`: Word, Excel, PowerPoint, PDF, and CSV files as text
//! the model can read, with an index of the structure beside it —
//! paragraph numbers and their opening words, table shapes, sheet
//! names, slide titles, page numbers. The text lives once, in
//! `content`; the index only points into it.
//!
//! Every format hands the same `Reply` its pieces of text, each
//! labeled with the position a follow-up call would start from. The
//! reply owns the cap, the cut, the stop, and the `continue` object;
//! the formats own only what a piece is.

use std::path::{Path, PathBuf};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};

use crate::office::docx::{self, Block};
use crate::office::pdf::{Field, FieldKind, Mark, Pdf};
use crate::office::pptx::{Deck, SlideInfo};
use crate::office::xlsx::{Sheet, SheetInfo, SheetRead, Workbook};
use crate::office::{
    Deadline, Format, Link, OfficeError, Package, Sniff, Warnings, delimited, link_words,
    links_json, pipe_row, pipe_rule, sniff,
};
use crate::permission::RiskTier;
use crate::protocol::ToolDef;
use crate::tools::fs::schema;
use crate::tools::{ExecOpts, Tool, ToolCtx, ToolError, display_name, opt_str, opt_u64, req_str};

pub const READ_DOCUMENT: &str = "read_document";

const DEFAULT_MAX_CHARS: usize = 16_000;
const MIN_MAX_CHARS: usize = 1_000;
const MAX_MAX_CHARS: usize = 200_000;
/// How much of a paragraph the index quotes, to name it by.
const OPENING_CHARS: usize = 60;
/// How much of a lead (a header row, a heading) is shown when the lead
/// alone is longer than the largest cap: enough to see what it is,
/// little enough that what it leads still follows.
const LONG_LEAD_CHARS: usize = 2_000;
const CUT_MARK: &str = " […]";

/// How long one read may take. The readers check the deadline between
/// parts, rows, and pages and return on their own thread; the same
/// limit is the wall for a step that cannot reach a check.
pub const READ_TIMEOUT: Duration = Duration::from_secs(30);

/// How many rows or pages go by between deadline checks.
const CHECK_EVERY: usize = 256;

pub struct ReadDocument {
    pub timeout: Duration,
}

impl Default for ReadDocument {
    fn default() -> Self {
        Self {
            timeout: READ_TIMEOUT,
        }
    }
}

struct Request {
    path: PathBuf,
    raw: String,
    name: String,
    sheet: Option<String>,
    from_sheet: Option<usize>,
    slide: Option<usize>,
    page: Option<usize>,
    from: usize,
    from_row: Option<usize>,
    max_chars: usize,
    max_chars_given: bool,
}

#[async_trait]
impl Tool for ReadDocument {
    fn name(&self) -> &'static str {
        READ_DOCUMENT
    }
    fn tier(&self) -> RiskTier {
        RiskTier::Read
    }
    fn def(&self) -> ToolDef {
        ToolDef {
            name: self.name().into(),
            description: "Read a document from a working folder: Word (.docx), Excel (.xlsx), PowerPoint (.pptx), PDF, or CSV. The text comes back as markdown in `content`, with an index beside it: for a Word file, each paragraph's number, style, and opening words, and each table's number and shape; for a spreadsheet, each sheet's grid with the values the file holds plus every formula as it appears in the formula bar — nothing is recalculated, the values are what the last save left, and a formula with no value yet shows in its cell as the formula; for a deck, each slide's number and title, and its shapes numbered from 1 in order, each with its kind (title, subtitle, body, text box, shape, table, picture, chart, and others) and the opening of its text, empty placeholders included; a paragraph, table, or shape with links lists each link's words and address; for a PDF, the pages, each with how many pictures it has (pictures are not read), its links and where they go, its form fields (name, kind, and value, as edit_pdf fills them) and its annotations, numbered through the document; for CSV, the rows. max_chars caps everything returned. A long document stops there with truncated: true and a `continue` object holding the exact arguments for the next call; pass them as they are. Every index entry carries `cut`: true means this reply shows less than all of its item. Dates in spreadsheets are shown as dates. Use read_file for plain-text files.".into(),
            parameters: schema(
                json!({
                    "path": {"type": "string", "description": "Absolute path inside a working folder"},
                    "sheet": {"type": "string", "description": "Spreadsheets: one sheet by name or 1-based number (default: every sheet)"},
                    "from_sheet": {"type": "integer", "description": "Spreadsheets: go on from this sheet number through the rest; comes from `continue`"},
                    "slide": {"type": "integer", "description": "Decks: one slide by 1-based number (default: every slide)"},
                    "page": {"type": "integer", "description": "PDFs: one page by 1-based number (default: every page)"},
                    "from": {"type": "integer", "description": "Start here: a paragraph or table number (Word), row (spreadsheet or CSV), slide, or page; comes from `continue`"},
                    "from_row": {"type": "integer", "description": "Word: the row of the table at `from` to start at; comes from `continue`"},
                    "max_chars": {"type": "integer", "description": "Most characters to return (default 16000, at most 200000)"}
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
    fn summarize(&self, args: &Value) -> String {
        format!(
            "Read {}",
            opt_str(args, "path")
                .map(display_name)
                .unwrap_or("a document")
        )
    }
    async fn execute(
        &self,
        args: Value,
        ctx: &ToolCtx,
        _opts: &ExecOpts,
    ) -> Result<Value, ToolError> {
        let raw = req_str(&args, "path")?;
        let path = ctx.guard.resolve(raw)?;
        // A zero is never a request: a model that fills in every field
        // sends one for each selector it does not mean.
        let given = |key: &str| opt_u64(&args, key).filter(|n| *n > 0);
        let max_chars_given = given("max_chars").is_some();
        let request = Request {
            path,
            raw: raw.to_string(),
            name: display_name(raw).to_string(),
            sheet: opt_str(&args, "sheet")
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            from_sheet: given("from_sheet").map(|n| n as usize),
            slide: given("slide").map(|n| n as usize),
            page: given("page").map(|n| n as usize),
            from: given("from").unwrap_or(1) as usize,
            from_row: given("from_row").map(|n| n as usize),
            max_chars: (given("max_chars").unwrap_or(DEFAULT_MAX_CHARS as u64) as usize)
                .clamp(MIN_MAX_CHARS, MAX_MAX_CHARS),
            max_chars_given,
        };
        let name = request.name.clone();
        let pdf = ctx.pdf.clone();
        let deadline = Deadline::after(self.timeout);
        let work = tokio::task::spawn_blocking(move || read_any(&request, pdf.as_ref(), deadline));
        match tokio::time::timeout(self.timeout, work).await {
            Ok(Ok(result)) => result,
            Ok(Err(join)) => Err(ToolError::Failed(format!(
                "{name} could not be read: the reader stopped unexpectedly ({join})"
            ))),
            Err(_) => Err(failed(&name, OfficeError::TimedOut(self.timeout.as_secs()))),
        }
    }
}

fn failed(name: &str, e: OfficeError) -> ToolError {
    ToolError::Failed(format!("{name} {e}"))
}

fn read_any(request: &Request, pdf: &dyn Pdf, deadline: Deadline) -> Result<Value, ToolError> {
    let head =
        head_bytes(&request.path).map_err(|e| ToolError::Io(format!("{}: {e}", request.raw)))?;
    match sniff(&head) {
        Sniff::Cfb => Err(failed(&request.name, OfficeError::Protected)),
        Sniff::Pdf => read_pdf(request, pdf, deadline),
        Sniff::Zip => read_office(request, deadline),
        Sniff::Other => {
            let ext = request
                .path
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| e.to_ascii_lowercase());
            match ext.as_deref() {
                Some("csv" | "tsv") => read_csv(request, deadline),
                _ if head.starts_with(&[0xFF, 0xFE]) || head.starts_with(&[0xFE, 0xFF]) => {
                    Err(ToolError::Failed(format!(
                        "{} is UTF-16 text; save it as UTF-8 (or as CSV) to read it",
                        request.name
                    )))
                }
                _ => Err(ToolError::Failed(format!(
                    "{} is not a Word, Excel, PowerPoint, PDF, or CSV file this tool can read; a UTF-8 text file is read with read_file, and text in another encoding must be re-saved as UTF-8 first",
                    request.name
                ))),
            }
        }
    }
}

fn head_bytes(path: &Path) -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    let mut file = std::fs::File::open(path)?;
    let mut buf = [0u8; 1024];
    let mut filled = 0;
    while filled < buf.len() {
        let n = file.read(&mut buf[filled..])?;
        if n == 0 {
            break;
        }
        filled += n;
    }
    Ok(buf[..filled].to_vec())
}

fn chars(text: &str) -> usize {
    text.chars().count()
}

fn json_chars(value: &Value) -> usize {
    chars(&value.to_string())
}

fn char_prefix(text: &str, count: usize) -> &str {
    match text.char_indices().nth(count) {
        Some((i, _)) => &text[..i],
        None => text,
    }
}

/// The words a paragraph opens with, to name it by in the index.
fn opening(text: &str) -> String {
    char_prefix(text, OPENING_CHARS).to_string()
}

/// Where a follow-up call starts: the arguments that put it there.
#[derive(Debug, Clone, PartialEq)]
struct Position(Vec<(&'static str, Value)>);

fn at(fields: &[(&'static str, Value)]) -> Position {
    Position(fields.to_vec())
}

/// One piece of a document offered to the reply: its text, the index
/// entry's cost, the position it stands at, and its name for a warning.
struct Piece {
    position: Position,
    text: String,
    sep: &'static str,
    entry_cost: usize,
    label: String,
    /// A header row, a heading, the sheet list: something that leads
    /// what follows and stands at its position.
    lead: bool,
}

/// What happened to a piece offered to the reply.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Landed {
    /// Landed whole.
    Whole,
    /// Landed in part: this many characters of it, then a cut mark. An
    /// index entry rides only with text; a cut that showed nothing
    /// carries none, so the reply stays within the cap. `last` says the
    /// reply is finished with this piece: the caller stops offering.
    Cut { shown: usize, last: bool },
    /// Did not land; the reply is complete. The caller stops offering.
    Stopped,
}

impl Landed {
    /// Whether any of the piece's text landed: its index entry goes in.
    fn landed(self) -> bool {
        matches!(self, Landed::Whole | Landed::Cut { shown: 1.., .. })
    }

    /// Whether the piece was cut: its index entry says so.
    fn cut(self) -> bool {
        matches!(self, Landed::Cut { .. })
    }

    /// Whether the reply is finished with this piece: the caller stops
    /// offering.
    fn last(self) -> bool {
        matches!(self, Landed::Stopped | Landed::Cut { last: true, .. })
    }
}

/// One reply to the model: counts every character it carries, content
/// and index alike, and decides where the reply ends.
///
/// The one rule: a piece that does not fit is cut only when it stands
/// where this call started — refusing it would hand the same position
/// back and the model would loop. Any other piece that does not fit
/// ends the reply, and `continue` points at it. Where the call started
/// is where its first piece stands: the first thing offered, whatever
/// the request said, so a skipped blank paragraph cannot put the real
/// first piece "elsewhere". A piece longer than the largest cap is
/// asked for again at that cap, or, at that cap already, cut once and
/// said so; a lead that long shows its first part so what it leads
/// still follows.
struct Reply<'r> {
    request: &'r Request,
    start: Option<Position>,
    limit: usize,
    used: usize,
    content: String,
    warnings: Warnings,
    truncated: bool,
    cont: Option<Value>,
    done: bool,
}

impl<'r> Reply<'r> {
    fn new(request: &'r Request, warnings: Warnings) -> Self {
        Self {
            request,
            start: None,
            limit: request.max_chars,
            used: 0,
            content: String::new(),
            warnings,
            truncated: false,
            cont: None,
            done: false,
        }
    }

    /// The arguments of the call that returns what this one did not.
    fn next_call(&self, position: &Position, max_chars: Option<usize>) -> Value {
        let mut next = json!({"path": self.request.raw});
        for (key, value) in &position.0 {
            next[*key] = value.clone();
        }
        if let Some(cap) = max_chars {
            next["max_chars"] = json!(cap);
        } else if self.request.max_chars_given {
            next["max_chars"] = json!(self.request.max_chars);
        }
        next
    }

    fn offer(&mut self, piece: Piece) -> Landed {
        if self.done {
            return Landed::Stopped;
        }
        let start = self
            .start
            .get_or_insert_with(|| piece.position.clone())
            .clone();
        let sep = if self.content.is_empty() {
            ""
        } else {
            piece.sep
        };
        let cost = chars(sep) + chars(&piece.text) + piece.entry_cost;
        if self.used + cost <= self.limit {
            self.content.push_str(sep);
            self.content.push_str(&piece.text);
            self.used += cost;
            return Landed::Whole;
        }
        self.truncated = true;
        if piece.position != start {
            self.cont = Some(self.next_call(&piece.position, None));
            self.done = true;
            return Landed::Stopped;
        }
        // At the start: this piece lands, at least in part.
        let needed = self.used + cost;
        let reserved = self.used + chars(sep) + piece.entry_cost + chars(CUT_MARK);
        let mut room = self.limit.saturating_sub(reserved);
        // The cap a call needs to return this piece whole and as much
        // again, or the largest cap when even that is not enough. A lead
        // longer than the largest cap is never asked for again: it shows
        // its first part so what it leads still follows. Neither is a
        // piece that would not fit even at the largest cap when this
        // call is there already.
        let larger_cap = if needed <= MAX_MAX_CHARS {
            Some(((needed * 2).div_ceil(1000) * 1000).min(MAX_MAX_CHARS))
        } else if piece.lead || self.limit == MAX_MAX_CHARS {
            None
        } else {
            Some(MAX_MAX_CHARS)
        };
        // Say which it is: the piece alone is too long, or it does not
        // fit beside what leads it (a sheet list, a header row).
        let alone = chars(&piece.text) + piece.entry_cost;
        if let Some(cap) = larger_cap {
            self.warnings.note(if alone > self.limit {
                format!(
                    "{} is longer than max_chars and was cut; `continue` asks for it again with max_chars {cap}.",
                    piece.label
                )
            } else {
                format!(
                    "{} does not fit within max_chars together with what leads it; `continue` asks for them again with max_chars {cap}.",
                    piece.label
                )
            });
            self.cont = Some(self.next_call(&piece.position, Some(cap)));
            self.done = true;
        } else {
            if piece.lead {
                room = room.min(LONG_LEAD_CHARS);
            }
            self.warnings.note(if alone > MAX_MAX_CHARS {
                format!(
                    "{} is longer than the largest max_chars ({MAX_MAX_CHARS}) and was cut; the rest cannot be returned.",
                    piece.label
                )
            } else {
                format!(
                    "{} does not fit within the largest max_chars ({MAX_MAX_CHARS}) together with what leads it and was cut; the rest cannot be returned.",
                    piece.label
                )
            });
        }
        let shown = char_prefix(&piece.text, room);
        self.content.push_str(sep);
        self.content.push_str(shown);
        self.content.push_str(CUT_MARK);
        self.used = (reserved + chars(shown)).min(self.limit);
        Landed::Cut {
            shown: chars(shown),
            last: self.done,
        }
    }

    /// The reply's fixed fields; the format adds its own beside them.
    fn finish(self, format: Format) -> Value {
        let mut v = json!({
            "path": self.request.path.to_string_lossy(),
            "format": format.label(),
            "warnings": self.warnings.into_vec(),
            "truncated": self.truncated,
            "content": self.content,
        });
        if let Some(next) = self.cont {
            v["continue"] = next;
        }
        v
    }
}

fn read_office(request: &Request, deadline: Deadline) -> Result<Value, ToolError> {
    let name = &request.name;
    let mut pkg = Package::open(&request.path, deadline).map_err(|e| failed(name, e))?;
    let Some((format, main)) = pkg.office_kind().map_err(|e| failed(name, e))? else {
        return Err(ToolError::Failed(format!(
            "{name} is a package but not a Word, Excel, or PowerPoint document; if it came from another program, export it as .docx, .xlsx, or .pptx"
        )));
    };
    match format {
        Format::Docx => read_docx(request, &mut pkg, &main),
        Format::Xlsx => read_xlsx(request, &mut pkg, &main),
        Format::Pptx => read_pptx(request, &mut pkg, &main),
        Format::Pdf | Format::Csv => unreachable!("a package is never one of these"),
    }
}

fn paragraph_entry(p: &docx::Paragraph) -> Value {
    let mut item = json!({"n": p.n, "starts": opening(&p.text), "cut": false});
    if let Some(style) = &p.style {
        item["style"] = json!(style);
    }
    if let Some(level) = p.heading {
        item["heading"] = json!(level);
    }
    if let Some(list) = p.list {
        item["list"] = json!({"level": list.level, "ordered": list.ordered});
    }
    if !p.links.is_empty() {
        item["links"] = links_json(&p.links);
    }
    item
}

/// Mark an index entry as showing less than all of its item. Every entry
/// is made with `cut: false`, so what it is charged is what it carries.
fn mark_cut(entry: &mut Value) {
    entry["cut"] = json!(true);
}

fn table_entry(t: &docx::Table) -> Value {
    let mut item = json!({
        "n": t.n,
        "rows": t.rows.len(),
        "cols": t.rows.iter().map(Vec::len).max().unwrap_or(0),
        "cut": false,
    });
    if !t.links.is_empty() {
        item["links"] = links_json(&t.links);
    }
    item
}

/// The first body row a table shows: its second row, or the row the
/// call asked to continue from when the table is where it starts.
fn table_start_row(request: &Request, t: &docx::Table) -> usize {
    match (t.n == request.from, request.from_row) {
        (true, Some(row)) => row.max(2),
        _ => 2,
    }
}

fn read_docx(request: &Request, pkg: &mut Package, main: &str) -> Result<Value, ToolError> {
    let name = &request.name;
    let doc = docx::read(pkg, main).map_err(|e| failed(name, e))?;
    let blocks: Vec<&Block> = doc
        .blocks
        .iter()
        .filter(|b| b.n() >= request.from)
        .collect();
    let mut reply = Reply::new(request, doc.warnings.clone());
    let mut paragraphs = Vec::new();
    let mut tables = Vec::new();
    let mut prev: Option<&Block> = None;
    let deadline = pkg.deadline();
    for (i, block) in blocks.iter().enumerate() {
        if i.is_multiple_of(CHECK_EVERY) {
            deadline.check().map_err(|e| failed(name, e))?;
        }
        let sep = prev.map(|p| docx::separator(p, block)).unwrap_or("");
        match block {
            Block::Paragraph(p) => {
                if p.text.trim().is_empty() {
                    continue;
                }
                let mut entry = paragraph_entry(p);
                let outcome = reply.offer(Piece {
                    position: at(&[("from", json!(p.n))]),
                    text: block.markdown(),
                    sep,
                    entry_cost: json_chars(&entry) + 1,
                    label: format!("Paragraph {}", p.n),
                    lead: false,
                });
                if outcome.landed() {
                    if outcome.cut() {
                        mark_cut(&mut entry);
                    }
                    paragraphs.push(entry);
                }
                if outcome.last() {
                    break;
                }
            }
            Block::Table(t) => {
                // The header row and its rule lead; the body rows follow
                // one by one, so a long table is read in pieces.
                let mut entry = table_entry(t);
                let width = t.rows.iter().map(Vec::len).max().unwrap_or(0);
                let head = match t.rows.first() {
                    Some(h) => format!("{}\n{}", pipe_row(h, width), pipe_rule(width)),
                    None => String::new(),
                };
                let start_row = table_start_row(request, t);
                let position = |row: usize| at(&[("from", json!(t.n)), ("from_row", json!(row))]);
                let entry_cost = json_chars(&entry) + 1;
                let outcome = reply.offer(Piece {
                    position: position(start_row),
                    text: head,
                    sep,
                    entry_cost,
                    label: format!("The header row of table {}", t.n),
                    lead: true,
                });
                if !outcome.landed() {
                    break;
                }
                let mut stopped = outcome.last();
                if !stopped {
                    for (idx, row) in t.rows.iter().enumerate().skip(start_row - 1) {
                        let row_n = idx + 1;
                        if reply
                            .offer(Piece {
                                position: position(row_n),
                                text: pipe_row(row, width),
                                sep: "\n",
                                entry_cost: 0,
                                label: format!("Row {row_n} of table {}", t.n),
                                lead: false,
                            })
                            .last()
                        {
                            stopped = true;
                            break;
                        }
                    }
                }
                if outcome.cut() || start_row > 2 || stopped {
                    mark_cut(&mut entry);
                }
                tables.push(entry);
                if stopped {
                    break;
                }
            }
        }
        prev = Some(block);
    }
    let mut v = reply.finish(Format::Docx);
    v["blocks"] = json!(doc.blocks.len());
    v["paragraphs"] = json!(paragraphs);
    v["tables"] = json!(tables);
    Ok(v)
}

fn formula_json(f: &crate::office::xlsx::Formula) -> Value {
    let mut v = json!({"ref": f.reference, "value": f.value});
    if let Some(text) = &f.formula {
        v["formula"] = json!(format!("={text}"));
    }
    if let Some(master) = &f.shared_with {
        v["shared_with"] = json!(master);
    }
    v
}

fn sheet_json(info: &SheetInfo, sheet: &Sheet) -> Value {
    json!({
        "n": info.n,
        "name": sheet.name,
        "hidden": info.hidden,
        "rows": sheet.max_row,
        "cols": sheet.max_col,
        "formulas": [],
        "cut": false,
    })
}

fn finish_xlsx(reply: Reply, sheet_count: usize, sheets: Vec<Value>) -> Value {
    let mut v = reply.finish(Format::Xlsx);
    v["sheet_count"] = json!(sheet_count);
    v["sheets"] = json!(sheets);
    v
}

fn read_xlsx(request: &Request, pkg: &mut Package, main: &str) -> Result<Value, ToolError> {
    let name = &request.name;
    let book = Workbook::open(pkg, main).map_err(|e| failed(name, e))?;
    let selected: Vec<&SheetInfo> = match &request.sheet {
        Some(sel) => vec![book.find(sel).ok_or_else(|| {
            let names: Vec<&str> = book.sheets.iter().map(|s| s.name.as_str()).collect();
            ToolError::Failed(format!(
                "{name} has no sheet named or numbered \"{sel}\"; its sheets are: {}",
                names.join(", ")
            ))
        })?],
        None => {
            let first = request.from_sheet.unwrap_or(1);
            if first > book.sheets.len() {
                return Err(ToolError::Failed(format!(
                    "{name} has {} sheets; there is no sheet {first}",
                    book.sheets.len()
                )));
            }
            book.sheets.iter().filter(|s| s.n >= first).collect()
        }
    };
    // Where a follow-up call starts: the one sheet asked for, or this
    // sheet and every sheet after it.
    let position = |info: &SheetInfo, row: u32| -> Position {
        match &request.sheet {
            Some(_) => at(&[("sheet", json!(info.name)), ("from", json!(row))]),
            None => at(&[("from_sheet", json!(info.n)), ("from", json!(row))]),
        }
    };
    let first_row = |i: usize| if i == 0 { request.from as u32 } else { 1 };
    let mut reply = Reply::new(request, book.warnings.clone());
    // The sheet list leads the workbook, as text like everything else.
    let names: Vec<String> = book
        .sheets
        .iter()
        .map(|s| {
            if s.hidden {
                format!("{} (hidden)", s.name)
            } else {
                s.name.clone()
            }
        })
        .collect();
    let list_position = selected
        .first()
        .map(|info| position(info, first_row(0)))
        .unwrap_or_else(|| at(&[("from", json!(request.from))]));
    let list_ended = reply
        .offer(Piece {
            position: list_position,
            text: format!("Sheets: {}", names.join(", ")),
            sep: "",
            entry_cost: 0,
            label: "The list of sheets".into(),
            lead: true,
        })
        .last();
    if list_ended {
        return Ok(finish_xlsx(reply, book.sheets.len(), Vec::new()));
    }
    let deadline = pkg.deadline();
    let mut sheets = Vec::new();
    let mut any_formula = false;
    let mut read_cells = false;
    let mut skipped: Vec<String> = Vec::new();
    for (i, info) in selected.iter().enumerate() {
        let from_row = first_row(i);
        let sheet = match book
            .sheet(pkg, info, &mut reply.warnings)
            .map_err(|e| failed(name, e))?
        {
            SheetRead::Cells(sheet) => sheet,
            SheetRead::NoCells => continue,
            SheetRead::Skipped(detail) => {
                reply
                    .warnings
                    .note(format!("Sheet '{}' was skipped: {detail}.", info.name));
                skipped.push(detail);
                continue;
            }
        };
        read_cells = true;
        let heading = format!(
            "### Sheet: {}{}\n\n{}",
            sheet.name,
            if info.hidden { " (hidden)" } else { "" },
            if sheet.rows.is_empty() {
                "(no cells)".to_string()
            } else {
                sheet.header_line()
            }
        );
        let mut entry = sheet_json(info, &sheet);
        let wrapper = json_chars(&entry) + 1;
        let outcome = reply.offer(Piece {
            position: position(info, from_row),
            text: heading,
            sep: "\n\n",
            entry_cost: wrapper,
            label: format!("The heading of sheet '{}'", sheet.name),
            lead: true,
        });
        if !outcome.landed() {
            break;
        }
        let mut formulas = Vec::new();
        let mut stopped = outcome.last();
        if !stopped {
            for (j, row) in sheet.rows.iter().filter(|r| r.r >= from_row).enumerate() {
                if j.is_multiple_of(CHECK_EVERY) {
                    deadline.check().map_err(|e| failed(name, e))?;
                }
                let row_formulas: Vec<Value> = row.formulas.iter().map(formula_json).collect();
                let extra: usize = row_formulas.iter().map(|f| json_chars(f) + 1).sum();
                let outcome = reply.offer(Piece {
                    position: position(info, row.r),
                    text: sheet.row_line(row),
                    sep: "\n",
                    entry_cost: extra,
                    label: format!("Row {} of sheet '{}'", row.r, sheet.name),
                    lead: false,
                });
                if outcome == Landed::Whole {
                    any_formula |= !row_formulas.is_empty();
                    formulas.extend(row_formulas);
                }
                if outcome.last() {
                    stopped = true;
                    break;
                }
            }
        }
        let first_filled = sheet.rows.first().map(|r| r.r).unwrap_or(from_row);
        entry["formulas"] = json!(formulas);
        if outcome.cut() || from_row > first_filled || stopped {
            mark_cut(&mut entry);
        }
        sheets.push(entry);
        if stopped {
            break;
        }
    }
    if !read_cells && let Some(detail) = skipped.first() {
        // Every sheet asked for was too large: that is a refusal, not
        // an empty spreadsheet.
        return Err(failed(name, OfficeError::TooLarge(detail.clone())));
    }
    if any_formula {
        reply.warnings.note(
            "Formula values are what the file holds from its last save, not a recalculation.",
        );
    }
    Ok(finish_xlsx(reply, book.sheets.len(), sheets))
}

fn slide_entry(slide: &crate::office::pptx::Slide) -> Value {
    let mut v = json!({"n": slide.n, "hidden": slide.hidden, "has_notes": slide.notes.is_some(), "cut": false});
    if let Some(t) = &slide.title {
        v["title"] = json!(t.replace('\n', " "));
    }
    v["shapes"] = slide.shapes.iter().map(shape_entry).collect();
    v
}

/// A slide's shape in the index: its number, what it is, and the opening
/// of its text or the shape of its table.
fn shape_entry(shape: &crate::office::pptx::Shape) -> Value {
    let mut v = json!({"n": shape.n, "kind": shape.kind.name()});
    if let Some(text) = shape.edit_text() {
        v["starts"] = json!(opening(&text));
    }
    if let crate::office::pptx::Content::Table(rows) = &shape.content {
        v["rows"] = json!(rows.len());
        v["cols"] = json!(rows.iter().map(Vec::len).max().unwrap_or(0));
    }
    if !shape.links.is_empty() {
        v["links"] = links_json(&shape.links);
    }
    v
}

fn read_pptx(request: &Request, pkg: &mut Package, main: &str) -> Result<Value, ToolError> {
    let name = &request.name;
    let mut deck = Deck::open(pkg, main).map_err(|e| failed(name, e))?;
    let count = deck.slides.len();
    let infos: Vec<SlideInfo> = match request.slide {
        Some(n) => vec![deck.slides.get(n.wrapping_sub(1)).cloned().ok_or_else(|| {
            ToolError::Failed(format!("{name} has {count} slides; there is no slide {n}"))
        })?],
        None => deck
            .slides
            .iter()
            .filter(|s| s.n >= request.from)
            .cloned()
            .collect(),
    };
    let position = |n: usize| -> Position {
        match request.slide {
            Some(_) => at(&[("slide", json!(n))]),
            None => at(&[("from", json!(n))]),
        }
    };
    let mut reply = Reply::new(request, Warnings::default());
    let mut slides = Vec::new();
    for info in &infos {
        let slide = deck.slide(pkg, info).map_err(|e| failed(name, e))?;
        let mut entry = slide_entry(&slide);
        let outcome = reply.offer(Piece {
            position: position(slide.n),
            text: slide.markdown(),
            sep: "\n\n",
            entry_cost: json_chars(&entry) + 1,
            label: format!("Slide {}", slide.n),
            lead: false,
        });
        if outcome.landed() {
            if outcome.cut() {
                mark_cut(&mut entry);
            }
            slides.push(entry);
        }
        if outcome.last() {
            break;
        }
    }
    reply.warnings.extend(deck.warnings);
    let mut v = reply.finish(Format::Pptx);
    v["slide_count"] = json!(count);
    v["slides"] = json!(slides);
    Ok(v)
}

fn read_pdf(request: &Request, pdf: &dyn Pdf, deadline: Deadline) -> Result<Value, ToolError> {
    let name = &request.name;
    let doc = pdf
        .open(&request.path)
        .map_err(|e| ToolError::Failed(format!("{name} {e}")))?;
    let count = doc.page_count();
    let pages: Vec<usize> = match request.page {
        Some(p) if p >= 1 && p <= count => vec![p],
        Some(p) => {
            return Err(ToolError::Failed(format!(
                "{name} has {count} pages; there is no page {p}"
            )));
        }
        None => (request.from..=count).collect(),
    };
    let position = |p: usize| -> Position {
        match request.page {
            Some(_) => at(&[("page", json!(p))]),
            None => at(&[("from", json!(p))]),
        }
    };
    let fields = doc.fields();
    let marks = doc.marks();
    let facts = doc.facts();
    let mut reply = Reply::new(request, Warnings::default());
    if facts.protected {
        reply.warnings.note("This PDF is protected against changes by its author; edit_pdf and combine_pdf will not change it or take pages from it.");
    }
    if facts.signed {
        reply.warnings.note("This PDF is signed; any change would break the signature, so edit_pdf and combine_pdf will not change it or take pages from it.");
    }
    if facts.attachments {
        reply.warnings.note("This PDF carries files attached inside it; edit_pdf will not change it, since saving would remove them, and combine_pdf does not carry them over.");
    }
    if facts.xml_form && !fields.is_empty() {
        reply.warnings.note(
            "This PDF's form also keeps its data in XML form data, which edit_pdf cannot fill.",
        );
    }
    let mut shown = Vec::new();
    let mut any_text = false;
    for p in pages {
        deadline.check().map_err(|e| failed(name, e))?;
        let text = doc.page_text(p - 1);
        any_text |= !text.trim().is_empty();
        let mut entry = json!({"n": p, "chars": chars(&text), "cut": false});
        let mut body = format!("## Page {p}\n\n{}", text.trim());
        let turn = doc.page_turn(p - 1);
        if turn != 0 {
            entry["turned"] = json!(turn);
            body.push_str(&format!("\n\nTurned: {turn} degrees clockwise."));
        }
        let pictures = doc.page_pictures(p - 1);
        if pictures > 0 {
            entry["pictures"] = json!(pictures);
            let s = if pictures == 1 { "" } else { "s" };
            body.push_str(&format!(
                "\n\nPictures: {pictures} picture{s} on this page, not read: the app reads a PDF's text, not its pictures."
            ));
        }
        let page_links: Vec<Link> = doc
            .page_links(p - 1)
            .into_iter()
            .map(|l| Link {
                text: link_words(&l.text),
                ..l
            })
            .collect();
        if !page_links.is_empty() {
            entry["links"] = links_json(&page_links);
        }
        let on_page: Vec<&Field> = fields.iter().filter(|f| f.page == p).collect();
        if !on_page.is_empty() {
            entry["fields"] = json!(on_page.len());
            body.push_str("\n\nForm fields:");
            for f in on_page {
                body.push_str(&format!("\n- {}", field_line(f)));
            }
        }
        let page_marks: Vec<(usize, &Mark)> = marks
            .iter()
            .enumerate()
            .filter(|(_, m)| m.page == p)
            .collect();
        if !page_marks.is_empty() {
            entry["annotations"] = json!(page_marks.len());
            body.push_str("\n\nAnnotations:");
            for (i, m) in page_marks {
                body.push_str(&format!("\n- {}: {}", i + 1, mark_line(m)));
            }
        }
        let outcome = reply.offer(Piece {
            position: position(p),
            text: body,
            sep: "\n\n",
            entry_cost: json_chars(&entry) + 1,
            label: format!("Page {p}"),
            lead: false,
        });
        if outcome.landed() {
            let mut entry = entry;
            if outcome.cut() {
                mark_cut(&mut entry);
            }
            shown.push(entry);
        }
        if outcome.last() {
            break;
        }
    }
    if !shown.is_empty() && !any_text {
        reply.warnings.note("No text was found on these pages; the PDF may be a scan, and the app does not read images.");
    }
    let mut v = reply.finish(Format::Pdf);
    v["page_count"] = json!(count);
    v["pages"] = json!(shown);
    Ok(v)
}

/// A form field as read_document shows it: its name as edit_pdf takes it,
/// its kind, and its value.
fn field_line(f: &Field) -> String {
    let mut kind = f.kind.word().to_string();
    if matches!(f.kind, FieldKind::Radio | FieldKind::Choice) && !f.options.is_empty() {
        let options: Vec<String> = f.options.iter().map(|o| format!("\"{o}\"")).collect();
        kind = format!("{kind} of {}", options.join(", "));
    }
    if f.read_only {
        kind.push_str(", read-only");
    }
    match f.kind {
        FieldKind::Signature | FieldKind::Button => format!("\"{}\" ({kind})", f.name),
        FieldKind::Checkbox => format!("\"{}\" ({kind}): {}", f.name, f.value),
        _ => format!("\"{}\" ({kind}): \"{}\"", f.name, f.value),
    }
}

/// An annotation as read_document shows it: its kind, who made it, and
/// what it says or covers.
fn mark_line(m: &Mark) -> String {
    let by = if m.author.trim().is_empty() {
        String::new()
    } else {
        format!(" by {}", m.author.trim())
    };
    let flat = |t: &str| t.split_whitespace().collect::<Vec<_>>().join(" ");
    if !m.text.trim().is_empty() {
        format!("{}{by}: \"{}\"", m.kind, flat(&m.text))
    } else if !m.covers.trim().is_empty() {
        format!("{}{by} on \"{}\"", m.kind, flat(&m.covers))
    } else {
        format!("{}{by}", m.kind)
    }
}

fn read_csv(request: &Request, deadline: Deadline) -> Result<Value, ToolError> {
    let name = &request.name;
    let mut reader = delimited::Reader::open(&request.path).map_err(|e| failed(name, e))?;
    let header: Vec<String> = reader
        .next_row()
        .map_err(|e| failed(name, e))?
        .unwrap_or_default();
    // The first row's own cell count is the table's width: no guess
    // from the rows below it. A row with more cells shows them all.
    let width = header.len();
    let start_row = request.from.max(2);
    let mut reply = Reply::new(request, Warnings::default());
    let mut shown = 0usize;
    let mut total = usize::from(!header.is_empty());
    let mut reading = true;
    if width > 0 {
        let outcome = reply.offer(Piece {
            position: at(&[("from", json!(start_row))]),
            text: format!("{}\n{}", pipe_row(&header, width), pipe_rule(width)),
            sep: "",
            entry_cost: 0,
            label: "The header row".into(),
            lead: true,
        });
        shown += usize::from(outcome.landed());
        reading = !outcome.last();
    }
    // Every row goes by, decoded only while it may be shown; its width
    // is known either way, so the note below is true of the whole file.
    let mut n = 1usize;
    let mut wider = false;
    loop {
        let decode = reading && n + 1 >= start_row;
        let row = if decode {
            match reader.next_row().map_err(|e| failed(name, e))? {
                Some(row) => Some(row),
                None => break,
            }
        } else if reader.skip_row().map_err(|e| failed(name, e))? {
            None
        } else {
            break;
        };
        n += 1;
        total = n;
        if n.is_multiple_of(CHECK_EVERY) {
            deadline.check().map_err(|e| failed(name, e))?;
        }
        wider |= reader.last_width() > width;
        let Some(row) = row else {
            continue;
        };
        let outcome = reply.offer(Piece {
            position: at(&[("from", json!(n))]),
            text: pipe_row(&row, width.max(row.len())),
            sep: "\n",
            entry_cost: 0,
            label: format!("Row {n}"),
            lead: false,
        });
        shown += usize::from(outcome.landed());
        reading = !outcome.last();
    }
    if wider {
        reader
            .warnings
            .note("Some rows have more columns than the first row.");
    }
    reply.warnings.extend(reader.warnings.clone());
    let mut v = reply.finish(Format::Csv);
    v["delimiter"] = json!(reader.delimiter.to_string());
    v["row_count"] = json!(total);
    v["rows_shown"] = json!(shown);
    v["columns"] = json!(width);
    Ok(v)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::office::pdf::fake::FakePdf;
    use crate::office::testkit;
    use crate::sandbox::PathGuard;
    use crate::sandbox::backup::BackupStore;
    use crate::sandbox::testutil::MockTrasher;
    use std::sync::Arc;
    use std::time::Instant;
    use tempfile::TempDir;

    fn ctx_with(grant: &TempDir, pdf: Arc<dyn Pdf>) -> ToolCtx {
        ToolCtx {
            guard: PathGuard::new([grant.path().to_path_buf()]).unwrap(),
            trasher: Arc::new(MockTrasher::new(grant.path().join("graveyard"))),
            backup: Arc::new(BackupStore::new(
                grant.path().join("session"),
                vec![grant.path().to_path_buf()],
            )),
            tmp_dir: grant.path().join("tmp"),
            pdf,
        }
    }

    fn ctx(grant: &TempDir) -> ToolCtx {
        ctx_with(
            grant,
            Arc::new(FakePdf::pages(&["Page one text", "Page two text"])),
        )
    }

    async fn run(tool: &ReadDocument, ctx: &ToolCtx, args: Value) -> Result<Value, ToolError> {
        tool.execute(args, ctx, &ExecOpts::default()).await
    }

    fn message(err: ToolError) -> String {
        err.to_string()
    }

    /// Everything that scales with the document, measured the way the
    /// cap promises: the content plus every index entry and the comma
    /// before it. An array's brackets are not charged to any entry.
    fn returned_chars(v: &Value) -> usize {
        let content = v["content"].as_str().map(chars).unwrap_or(0);
        let index: usize = v
            .as_object()
            .unwrap()
            .iter()
            .filter(|(k, value)| *k != "continue" && *k != "warnings" && value.is_array())
            .map(|(_, value)| match value.as_array().map(Vec::len) {
                Some(0) => 0,
                _ => json_chars(value) - 1,
            })
            .sum();
        content + index
    }

    /// Every reply stays within the cap its call used, exactly.
    fn within(v: &Value, cap: usize) {
        let got = returned_chars(v);
        assert!(got <= cap, "{got} over a cap of {cap}");
    }

    /// Follow `continue` to the end, collecting every result and the
    /// content pieces in order.
    async fn read_all(tool: &ReadDocument, ctx: &ToolCtx, first: Value) -> (Vec<Value>, String) {
        let mut args = first;
        let mut results = Vec::new();
        let mut all = String::new();
        loop {
            let v = run(tool, ctx, args.clone()).await.unwrap();
            // Every reply stays within the cap its own call used.
            let cap = args["max_chars"]
                .as_u64()
                .unwrap_or(DEFAULT_MAX_CHARS as u64) as usize;
            within(&v, cap);
            all.push_str(v["content"].as_str().unwrap());
            all.push('\n');
            let done = v["truncated"] == false;
            let next = v.get("continue").cloned();
            results.push(v);
            if done {
                assert!(next.is_none());
                break;
            }
            let Some(next) = next else {
                break;
            };
            assert_ne!(next, args, "continue repeated itself");
            args = next;
            assert!(results.len() < 60, "never finished");
        }
        (results, all)
    }

    #[tokio::test]
    async fn a_word_file_comes_back_as_markdown_with_an_index_and_no_digest() {
        let grant = TempDir::new().unwrap();
        let body = r#"<w:p><w:pPr><w:pStyle w:val="Heading1"/></w:pPr><w:r><w:t>Report</w:t></w:r></w:p>
<w:p/>
<w:p><w:r><w:t>Body text.</w:t></w:r></w:p>
<w:tbl><w:tr><w:tc><w:p><w:r><w:t>A</w:t></w:r></w:p></w:tc><w:tc><w:p><w:r><w:t>B</w:t></w:r></w:p></w:tc></w:tr><w:tr><w:tc><w:p><w:r><w:t>1</w:t></w:r></w:p></w:tc><w:tc><w:p><w:r><w:t>2</w:t></w:r></w:p></w:tc></w:tr></w:tbl>"#;
        let path = testkit::write(grant.path(), "report.docx", &testkit::docx(body, &[]));
        let tool = ReadDocument::default();
        assert_eq!(
            tool.summarize(&json!({"path": path.to_string_lossy()})),
            "Read report.docx"
        );
        assert_eq!(tool.tier(), RiskTier::Read);
        assert_eq!(
            tool.arg_paths(&json!({"path": "/x/report.docx"})),
            vec!["/x/report.docx"]
        );
        let v = run(&tool, &ctx(&grant), json!({"path": path.to_string_lossy()}))
            .await
            .unwrap();
        assert_eq!(v["format"], "docx");
        assert_eq!(v["blocks"], 4);
        assert_eq!(v["truncated"], false);
        assert!(v.get("continue").is_none());
        assert!(v.get(crate::tools::fs::DIGEST).is_none());
        assert_eq!(
            v["paragraphs"],
            json!([
                {"n": 1, "starts": "Report", "style": "heading 1", "heading": 1, "cut": false},
                {"n": 3, "starts": "Body text.", "cut": false}
            ])
        );
        assert_eq!(
            v["tables"],
            json!([{"n": 4, "rows": 2, "cols": 2, "cut": false}])
        );
        assert_eq!(
            v["content"],
            "# Report\n\nBody text.\n\n| A | B |\n| --- | --- |\n| 1 | 2 |"
        );
        assert_eq!(v["warnings"], json!([]));
    }

    #[tokio::test]
    async fn a_long_document_stops_at_the_cap_and_says_where_to_continue() {
        let grant = TempDir::new().unwrap();
        let body: String = (1..=60)
            .map(|i| format!("<w:p><w:r><w:t>Paragraph number {i:02} with some words in it to fill space.</w:t></w:r></w:p>"))
            .collect();
        let path = testkit::write(grant.path(), "long.docx", &testkit::docx(&body, &[]));
        let tool = ReadDocument::default();
        let c = ctx(&grant);
        let first = run(
            &tool,
            &c,
            json!({"path": path.to_string_lossy(), "max_chars": 1000}),
        )
        .await
        .unwrap();
        assert_eq!(first["truncated"], true);
        let shown = first["paragraphs"].as_array().unwrap().len();
        assert!(shown > 3 && shown < 60, "{shown}");
        let next = &first["continue"];
        assert_eq!(next["path"], path.to_string_lossy().as_ref());
        assert_eq!(next["from"], shown + 1);
        assert_eq!(next["max_chars"], 1000);
        assert_eq!(first["warnings"], json!([]));
        within(&first, 1000);
        assert_eq!(
            first["paragraphs"][0]["starts"],
            "Paragraph number 01 with some words in it to fill space."
        );

        let (results, _) = read_all(&tool, &c, next.clone()).await;
        assert_eq!(results[0]["paragraphs"][0]["n"], shown + 1);
        let seen: usize = results
            .iter()
            .map(|v| v["paragraphs"].as_array().unwrap().len())
            .sum();
        assert_eq!(seen + shown, 60);
    }

    #[tokio::test]
    async fn one_oversized_paragraph_is_cut_within_the_cap_and_asked_for_again() {
        let grant = TempDir::new().unwrap();
        let big = "x".repeat(3000);
        let body =
            format!("<w:p><w:r><w:t>{big}</w:t></w:r></w:p><w:p><w:r><w:t>after</w:t></w:r></w:p>");
        let path = testkit::write(grant.path(), "big.docx", &testkit::docx(&body, &[]));
        let tool = ReadDocument::default();
        let c = ctx(&grant);
        let v = run(
            &tool,
            &c,
            json!({"path": path.to_string_lossy(), "max_chars": 1000}),
        )
        .await
        .unwrap();
        let content = v["content"].as_str().unwrap();
        assert!(content.ends_with(CUT_MARK), "{content}");
        assert_eq!(v["truncated"], true);
        assert_eq!(
            v["paragraphs"],
            json!([{"n": 1, "starts": "x".repeat(60), "cut": true}])
        );
        within(&v, 1000);
        assert_eq!(v["continue"]["from"], 1);
        let needed = v["continue"]["max_chars"].as_u64().unwrap();
        assert!(needed >= 3000 && needed % 1000 == 0, "{needed}");
        assert_eq!(
            v["warnings"],
            json!([format!(
                "Paragraph 1 is longer than max_chars and was cut; `continue` asks for it again with max_chars {needed}."
            )])
        );
        let whole = run(&tool, &c, v["continue"].clone()).await.unwrap();
        assert_eq!(whole["truncated"], false);
        assert_eq!(whole["paragraphs"].as_array().unwrap().len(), 2);
        assert!(whole["content"].as_str().unwrap().ends_with("\n\nafter"));
        assert!(whole["content"].as_str().unwrap().contains(&big));
    }

    #[tokio::test]
    async fn a_blank_first_paragraph_does_not_empty_the_reply() {
        // The fourth reviewer's file: Word documents routinely open with
        // an empty paragraph; the long paragraph after it was refused
        // as "not at the start" and the reply came back empty.
        let grant = TempDir::new().unwrap();
        let long = "w".repeat(20_000);
        let body = format!("<w:p/><w:p><w:r><w:t>{long}</w:t></w:r></w:p>");
        let path = testkit::write(grant.path(), "opens-blank.docx", &testkit::docx(&body, &[]));
        let v = run(
            &ReadDocument::default(),
            &ctx(&grant),
            json!({"path": path.to_string_lossy()}),
        )
        .await
        .unwrap();
        assert!(
            chars(v["content"].as_str().unwrap()) > 15_000,
            "{}",
            v["content"]
        );
        assert_eq!(v["paragraphs"][0]["n"], 2);
        assert_eq!(v["paragraphs"][0]["cut"], true);
        assert_eq!(v["continue"]["from"], 2);
        assert!(v["continue"]["max_chars"].as_u64().unwrap() >= 20_000);
    }

    #[tokio::test]
    async fn a_piece_over_the_largest_cap_is_asked_for_at_that_cap_first() {
        // The fourth reviewer's page: 250,000 characters read at the
        // default cap was cut to 16,000 and declared unreturnable, when
        // a call at the largest cap returns twelve times as much.
        let grant = TempDir::new().unwrap();
        let path = testkit::write(grant.path(), "huge-page.pdf", b"%PDF-1.4\n");
        let big = "p".repeat(MAX_MAX_CHARS + 50_000);
        let c = ctx_with(&grant, Arc::new(FakePdf::pages(&[&big, "after"])));
        let tool = ReadDocument::default();
        let first = run(&tool, &c, json!({"path": path.to_string_lossy()}))
            .await
            .unwrap();
        assert_eq!(
            first["continue"],
            json!({"path": path.to_string_lossy(), "from": 1, "max_chars": MAX_MAX_CHARS})
        );
        assert_eq!(
            first["warnings"],
            json!([format!(
                "Page 1 is longer than max_chars and was cut; `continue` asks for it again with max_chars {MAX_MAX_CHARS}."
            )])
        );
        let second = run(&tool, &c, first["continue"].clone()).await.unwrap();
        assert!(chars(second["content"].as_str().unwrap()) > MAX_MAX_CHARS - 200);
        assert_eq!(
            second["warnings"],
            json!([format!(
                "Page 1 is longer than the largest max_chars ({MAX_MAX_CHARS}) and was cut; the rest cannot be returned."
            )])
        );
        assert_eq!(second["continue"]["from"], 2);
        let third = run(&tool, &c, second["continue"].clone()).await.unwrap();
        assert_eq!(third["content"], "## Page 2\n\nafter");
        assert_eq!(third["truncated"], false);
    }

    #[tokio::test]
    async fn a_long_table_is_read_row_by_row_and_never_dead_ends() {
        let grant = TempDir::new().unwrap();
        let rows: String = (1..=300)
            .map(|i| format!("<w:tr><w:tc><w:p><w:r><w:t>Row {i}</w:t></w:r></w:p></w:tc><w:tc><w:p><w:r><w:t>Value number {i}</w:t></w:r></w:p></w:tc></w:tr>"))
            .collect();
        let body = format!(
            "<w:p><w:r><w:t>Intro</w:t></w:r></w:p><w:tbl><w:tr><w:tc><w:p><w:r><w:t>Name</w:t></w:r></w:p></w:tc><w:tc><w:p><w:r><w:t>Value</w:t></w:r></w:p></w:tc></w:tr>{rows}</w:tbl>"
        );
        let path = testkit::write(grant.path(), "table.docx", &testkit::docx(&body, &[]));
        let tool = ReadDocument::default();
        let c = ctx(&grant);
        let first = json!({"path": path.to_string_lossy(), "max_chars": 1500});
        let (results, all) = read_all(&tool, &c, first).await;
        assert!(results.len() >= 4, "{}", results.len());
        // The table is marked cut on every page that shows less than all
        // of it: the first (stopped early) and the later ones (started
        // late) alike.
        assert_eq!(
            results[0]["tables"],
            json!([{"n": 2, "rows": 301, "cols": 2, "cut": true}])
        );
        for v in &results[1..] {
            assert_eq!(v["tables"][0]["cut"], true, "{}", v["tables"]);
        }
        assert_eq!(results[0]["continue"]["from"], 2);
        assert!(results[0]["continue"]["from_row"].as_u64().unwrap() > 2);
        for v in &results {
            within(v, 1500);
            assert_eq!(v["warnings"], json!([]));
        }
        for i in 1..=300 {
            assert_eq!(
                all.matches(&format!("| Row {i} | Value number {i} |"))
                    .count(),
                1,
                "row {i}"
            );
        }
        assert_eq!(
            all.matches("| Name | Value |\n| --- | --- |").count(),
            results.len()
        );
    }

    #[tokio::test]
    async fn a_form_of_one_row_tables_pages_instead_of_escalating() {
        // The third reviewer's form: header-only tables, where a run of
        // leads turned the first overflow into a false cut that blamed
        // a thirty-character header and doubled the cap every call.
        let grant = TempDir::new().unwrap();
        let body: String = (1..=30)
            .map(|i| format!("<w:tbl><w:tr><w:tc><w:p><w:r><w:t>Field {i}</w:t></w:r></w:p></w:tc><w:tc><w:p><w:r><w:t>Value of field number {i}</w:t></w:r></w:p></w:tc></w:tr></w:tbl>"))
            .collect();
        let path = testkit::write(grant.path(), "form.docx", &testkit::docx(&body, &[]));
        let tool = ReadDocument::default();
        let c = ctx(&grant);
        let (results, all) = read_all(
            &tool,
            &c,
            json!({"path": path.to_string_lossy(), "max_chars": 1000}),
        )
        .await;
        assert!(results.len() >= 3, "{}", results.len());
        for v in &results {
            assert_eq!(v["warnings"], json!([]), "{}", v["warnings"]);
            within(v, 1000);
            if let Some(next) = v.get("continue") {
                assert_eq!(next["max_chars"], 1000);
                assert_eq!(next["from_row"], 2);
            }
        }
        for i in 1..=30 {
            assert_eq!(
                all.matches(&format!("| Field {i} | Value of field number {i} |"))
                    .count(),
                1
            );
        }
    }

    #[tokio::test]
    async fn a_table_header_beyond_any_cap_still_lets_its_rows_through() {
        // The third reviewer's table: a header cell holding a pasted
        // clause longer than the largest cap dropped every body row.
        let grant = TempDir::new().unwrap();
        let clause = "c".repeat(MAX_MAX_CHARS + 5_000);
        let body = format!(
            "<w:tbl><w:tr><w:tc><w:p><w:r><w:t>{clause}</w:t></w:r></w:p></w:tc></w:tr><w:tr><w:tc><w:p><w:r><w:t>first body row</w:t></w:r></w:p></w:tc></w:tr><w:tr><w:tc><w:p><w:r><w:t>second body row</w:t></w:r></w:p></w:tc></w:tr></w:tbl><w:p><w:r><w:t>after the table</w:t></w:r></w:p>"
        );
        let path = testkit::write(grant.path(), "clause.docx", &testkit::docx(&body, &[]));
        // At the default cap: the header shows its first part and the
        // rows follow in the same reply (fifth review: the clamp had
        // moved to the largest cap only, and the header filled the
        // reply).
        let v = run(
            &ReadDocument::default(),
            &ctx(&grant),
            json!({"path": path.to_string_lossy()}),
        )
        .await
        .unwrap();
        let content = v["content"].as_str().unwrap();
        assert!(
            content.contains("| first body row |"),
            "{}",
            &content[content.len() - 200..]
        );
        assert!(content.contains("| second body row |"));
        assert!(content.ends_with("after the table"));
        assert_eq!(v["truncated"], true);
        assert!(v.get("continue").is_none());
        assert_eq!(
            v["warnings"],
            json!([format!(
                "The header row of table 1 is longer than the largest max_chars ({MAX_MAX_CHARS}) and was cut; the rest cannot be returned."
            )])
        );
        assert!(chars(content) < LONG_LEAD_CHARS + 200, "{}", chars(content));
        assert_eq!(
            v["tables"],
            json!([{"n": 1, "rows": 3, "cols": 1, "cut": true}])
        );
    }

    #[tokio::test]
    async fn a_wide_table_header_stays_within_the_cap() {
        // The third reviewer's table: thirty long headings in the first
        // row, copied whole into the index past the cap.
        let grant = TempDir::new().unwrap();
        let cells: String = (1..=30)
            .map(|i| {
                format!(
                    "<w:tc><w:p><w:r><w:t>{}</w:t></w:r></w:p></w:tc>",
                    format!("Heading {i} ").repeat(9)
                )
            })
            .collect();
        let body = format!("<w:tbl><w:tr>{cells}</w:tr><w:tr>{cells}</w:tr></w:tbl>");
        let path = testkit::write(grant.path(), "wide.docx", &testkit::docx(&body, &[]));
        let v = run(
            &ReadDocument::default(),
            &ctx(&grant),
            json!({"path": path.to_string_lossy(), "max_chars": 1000}),
        )
        .await
        .unwrap();
        within(&v, 1000);
        assert_eq!(
            v["tables"],
            json!([{"n": 1, "rows": 2, "cols": 30, "cut": true}])
        );
        assert!(v["continue"]["max_chars"].as_u64().unwrap() > 1000);
    }

    #[tokio::test]
    async fn a_spreadsheet_lists_its_sheets_selects_one_and_continues_inside_it() {
        let grant = TempDir::new().unwrap();
        let rows: String = (1..=120)
            .map(|r| format!(r#"<row r="{r}"><c r="A{r}" t="inlineStr"><is><t>Item {r}</t></is></c><c r="B{r}"><f>A{r}*2</f><v>{}</v></c></row>"#, r * 2))
            .collect();
        let bytes = testkit::xlsx(&[("Budget", &rows), ("Empty", "")], None, None);
        let path = testkit::write(grant.path(), "budget.xlsx", &bytes);
        let tool = ReadDocument::default();
        let c = ctx(&grant);
        let all = run(&tool, &c, json!({"path": path.to_string_lossy()}))
            .await
            .unwrap();
        assert_eq!(all["format"], "xlsx");
        assert_eq!(all["sheet_count"], 2);
        assert_eq!(all["sheets"].as_array().unwrap().len(), 2);
        assert_eq!(
            all["sheets"][0]["formulas"][0],
            json!({"ref": "B1", "formula": "=A1*2", "value": "2"})
        );
        assert_eq!(all["sheets"][0]["formulas"].as_array().unwrap().len(), 120);
        let content = all["content"].as_str().unwrap();
        assert!(
            content.starts_with(
                "Sheets: Budget, Empty\n\n### Sheet: Budget\n\n|  | A | B |\n| --- | --- | --- |\n| 1 | Item 1 | 2 |\n"
            ),
            "{content}"
        );
        assert!(
            content.ends_with("### Sheet: Empty\n\n(no cells)"),
            "{content}"
        );
        assert_eq!(
            all["warnings"],
            json!([
                "Formula values are what the file holds from its last save, not a recalculation."
            ])
        );

        let by_number = run(
            &tool,
            &c,
            json!({"path": path.to_string_lossy(), "sheet": "2"}),
        )
        .await
        .unwrap();
        assert_eq!(
            by_number["sheets"],
            json!([{"n": 2, "name": "Empty", "hidden": false, "rows": 0, "cols": 0, "formulas": [], "cut": false}])
        );

        let err = run(
            &tool,
            &c,
            json!({"path": path.to_string_lossy(), "sheet": "Totals"}),
        )
        .await
        .unwrap_err();
        assert_eq!(
            message(err),
            "budget.xlsx has no sheet named or numbered \"Totals\"; its sheets are: Budget, Empty"
        );
        let err = run(
            &tool,
            &c,
            json!({"path": path.to_string_lossy(), "from_sheet": 3}),
        )
        .await
        .unwrap_err();
        assert_eq!(
            message(err),
            "budget.xlsx has 2 sheets; there is no sheet 3"
        );

        let cut = run(
            &tool,
            &c,
            json!({"path": path.to_string_lossy(), "sheet": "Budget", "max_chars": 1000}),
        )
        .await
        .unwrap();
        assert_eq!(cut["truncated"], true);
        assert_eq!(cut["sheets"][0]["cut"], true);
        assert_eq!(all["sheets"][0]["cut"], false);
        let stopped_at = cut["continue"]["from"].as_u64().unwrap();
        assert_eq!(cut["continue"]["sheet"], "Budget");
        assert!(cut["continue"].get("from_sheet").is_none());
        assert!(stopped_at > 2 && stopped_at < 120, "{stopped_at}");
        assert_eq!(
            cut["sheets"][0]["formulas"].as_array().unwrap().len() as u64,
            stopped_at - 1
        );
        within(&cut, 1000);
        let rest = run(&tool, &c, cut["continue"].clone()).await.unwrap();
        assert_eq!(
            rest["sheets"][0]["formulas"][0]["ref"],
            format!("B{stopped_at}")
        );
        assert_eq!(rest["sheets"][0]["cut"], true);
        assert!(
            rest["content"]
                .as_str()
                .unwrap()
                .contains(&format!("| {stopped_at} | Item {stopped_at} |"))
        );
    }

    #[tokio::test]
    async fn the_cap_holds_on_every_page_at_every_cap() {
        // Every page of a paged table and a paged workbook stays within
        // the cap its call used, cut marks included, at caps that land
        // the mark at every offset. One row in each is longer than every
        // cap in the sweep, so each cap cuts, and every row still comes
        // back whole exactly once across the pages (the tenth review).
        let grant = TempDir::new().unwrap();
        let long = "L".repeat(1_100);
        let cell = |text: &str| format!("<w:tc><w:p><w:r><w:t>{text}</w:t></w:r></w:p></w:tc>");
        let rows: String = (1..=120)
            .map(|i| {
                let name = if i == 60 {
                    long.clone()
                } else {
                    format!("Row {i}")
                };
                format!(
                    "<w:tr>{}{}</w:tr>",
                    cell(&name),
                    cell(&format!("Value {i}"))
                )
            })
            .collect();
        let body = format!(
            "<w:tbl><w:tr>{}{}</w:tr>{rows}</w:tbl>",
            cell("Name"),
            cell("Value")
        );
        let docx = testkit::write(grant.path(), "sweep.docx", &testkit::docx(&body, &[]));
        let sheet = |label: &str| -> String {
            (1..=80)
                .map(|r| {
                    let text = if r == 40 { long.clone() } else { format!("{label} {r}") };
                    format!(r#"<row r="{r}"><c r="A{r}" t="inlineStr"><is><t>{text}</t></is></c><c r="B{r}"><f>A{r}*2</f><v>{}</v></c></row>"#, r * 2)
                })
                .collect()
        };
        let xlsx = testkit::write(
            grant.path(),
            "sweep.xlsx",
            &testkit::xlsx(
                &[("Budget", &sheet("Item")), ("Notes", &sheet("Note"))],
                None,
                None,
            ),
        );
        let once = |all: &str, line: &str| {
            let seen = all.lines().filter(|l| *l == line).count();
            assert_eq!(seen, 1, "{} seen {seen} times", char_prefix(line, 40));
        };
        let tool = ReadDocument::default();
        let c = ctx(&grant);
        for cap in (1000..1040).step_by(8) {
            let (_, all) = read_all(
                &tool,
                &c,
                json!({"path": docx.to_string_lossy(), "max_chars": cap}),
            )
            .await;
            for i in 1..=120 {
                let name = if i == 60 {
                    long.clone()
                } else {
                    format!("Row {i}")
                };
                once(&all, &format!("| {name} | Value {i} |"));
            }
            let (_, all) = read_all(
                &tool,
                &c,
                json!({"path": xlsx.to_string_lossy(), "max_chars": cap}),
            )
            .await;
            for label in ["Item", "Note"] {
                for r in 1..=80 {
                    let text = if r == 40 {
                        long.clone()
                    } else {
                        format!("{label} {r}")
                    };
                    let line = format!("| {r} | {text} | {} |", r * 2);
                    // The long row is the same on both sheets.
                    if r == 40 {
                        assert_eq!(all.lines().filter(|l| *l == line).count(), 2, "cap {cap}");
                    } else {
                        once(&all, &line);
                    }
                }
            }
        }
    }

    #[tokio::test]
    async fn a_piece_that_fits_with_its_entry_lands_whole() {
        // The tenth reviewer's paragraph: within eleven characters of the
        // cap, it was charged for a `cut` key it could only carry if cut,
        // and so was cut with a warning that it is longer than the cap.
        let grant = TempDir::new().unwrap();
        let cap = 1_000;
        let entry = |text: &str| json!({"n": 1, "starts": opening(text), "cut": false});
        let mut len = 900;
        let text = loop {
            let text = "t".repeat(len);
            if chars(&text) + json_chars(&entry(&text)) + 1 == cap - 5 {
                break text;
            }
            len += 1;
        };
        let body = format!("<w:p><w:r><w:t>{text}</w:t></w:r></w:p>");
        let path = testkit::write(grant.path(), "fits.docx", &testkit::docx(&body, &[]));
        let v = run(
            &ReadDocument::default(),
            &ctx(&grant),
            json!({"path": path.to_string_lossy(), "max_chars": cap}),
        )
        .await
        .unwrap();
        assert_eq!(v["truncated"], false, "{}", v["warnings"]);
        assert_eq!(v["content"], text);
        assert_eq!(v["paragraphs"], json!([entry(&text)]));
        assert_eq!(v["warnings"], json!([]));
    }

    #[tokio::test]
    async fn rows_written_out_of_order_are_read_in_row_order() {
        // The tenth reviewer's sheet: rows in the XML as 3, 1, 2. Its
        // first row was taken in document order, so a read from row 1
        // said the sheet was cut and a read from row 2 skipped row 1's
        // successor.
        let grant = TempDir::new().unwrap();
        let row = |r: u32| {
            format!(r#"<row r="{r}"><c r="A{r}" t="inlineStr"><is><t>R{r}</t></is></c></row>"#)
        };
        let xml = format!("{}{}{}", row(3), row(1), row(2));
        let path = testkit::write(
            grant.path(),
            "shuffled.xlsx",
            &testkit::xlsx(&[("Data", &xml)], None, None),
        );
        let tool = ReadDocument::default();
        let c = ctx(&grant);
        let whole = run(&tool, &c, json!({"path": path.to_string_lossy()}))
            .await
            .unwrap();
        assert!(
            whole["content"]
                .as_str()
                .unwrap()
                .ends_with("| 1 | R1 |\n| 2 | R2 |\n| 3 | R3 |"),
            "{}",
            whole["content"]
        );
        assert_eq!(whole["sheets"][0]["cut"], false);
        let rest = run(
            &tool,
            &c,
            json!({"path": path.to_string_lossy(), "from": 2}),
        )
        .await
        .unwrap();
        assert!(
            rest["content"]
                .as_str()
                .unwrap()
                .ends_with("|\n| 2 | R2 |\n| 3 | R3 |"),
            "{}",
            rest["content"]
        );
        assert_eq!(rest["sheets"][0]["cut"], true);
    }

    #[tokio::test]
    async fn a_sheet_shown_whole_from_its_first_filled_row_is_not_marked_cut() {
        // The ninth reviewer's sheet: its first filled row is row 3, so a
        // continuation that starts there shows all of it.
        let grant = TempDir::new().unwrap();
        let first: String = (1..=5)
            .map(|r| {
                format!(r#"<row r="{r}"><c r="A{r}" t="inlineStr"><is><t>A{r}</t></is></c></row>"#)
            })
            .collect();
        let second: String = (3..=12)
            .map(|r| {
                format!(r#"<row r="{r}"><c r="A{r}" t="inlineStr"><is><t>B{r}</t></is></c></row>"#)
            })
            .collect();
        let path = testkit::write(
            grant.path(),
            "blank-row.xlsx",
            &testkit::xlsx(&[("First", &first), ("Second", &second)], None, None),
        );
        let tool = ReadDocument::default();
        let c = ctx(&grant);
        let whole = run(
            &tool,
            &c,
            json!({"path": path.to_string_lossy(), "from_sheet": 2, "from": 3}),
        )
        .await
        .unwrap();
        assert_eq!(whole["sheets"][0]["name"], "Second");
        assert_eq!(whole["sheets"][0]["cut"], false, "{}", whole["sheets"][0]);
        let partial = run(
            &tool,
            &c,
            json!({"path": path.to_string_lossy(), "from_sheet": 2, "from": 4}),
        )
        .await
        .unwrap();
        assert_eq!(partial["sheets"][0]["cut"], true);
    }

    #[tokio::test]
    async fn a_workbook_read_in_pieces_reaches_every_sheet() {
        let grant = TempDir::new().unwrap();
        let budget: String = (1..=200)
            .map(|r| format!(r#"<row r="{r}"><c r="A{r}" t="inlineStr"><is><t>Line item {r}</t></is></c><c r="B{r}"><v>{r}</v></c></row>"#))
            .collect();
        let salaries =
            r#"<row r="1"><c r="A1" t="inlineStr"><is><t>SALARIES SHEET SECRET</t></is></c></row>"#;
        let notes = r#"<row r="1"><c r="A1" t="inlineStr"><is><t>Notes here</t></is></c></row>"#;
        let bytes = testkit::xlsx(
            &[
                ("Budget", &budget),
                ("Salaries", salaries),
                ("Notes", notes),
            ],
            None,
            None,
        );
        let path = testkit::write(grant.path(), "book.xlsx", &bytes);
        let tool = ReadDocument::default();
        let c = ctx(&grant);
        let first = json!({"path": path.to_string_lossy(), "max_chars": 2000});
        let (results, all) = read_all(&tool, &c, first).await;
        assert!(results.len() >= 3, "{}", results.len());
        for v in &results[..results.len() - 1] {
            let next = &v["continue"];
            assert!(next.get("from_sheet").is_some(), "{next}");
            assert!(next.get("sheet").is_none(), "{next}");
            within(v, 2000);
        }
        // A sheet the reply shows less than all of says so, whether it
        // stopped before the sheet's end or started after its beginning;
        // a sheet shown whole does not.
        assert_eq!(results[0]["sheets"][0]["cut"], true);
        let last_sheets = results.last().unwrap()["sheets"]
            .as_array()
            .unwrap()
            .clone();
        assert_eq!(last_sheets[0]["name"], "Budget");
        assert_eq!(last_sheets[0]["cut"], true, "{}", last_sheets[0]);
        let notes = last_sheets.last().unwrap();
        assert_eq!(notes["name"], "Notes");
        assert_eq!(notes["cut"], false, "{notes}");
        assert!(all.contains("| 200 | Line item 200 | 200 |"));
        assert!(all.contains("SALARIES SHEET SECRET"));
        assert!(all.contains("Notes here"));
        assert_eq!(all.matches("| 100 | Line item 100 |").count(), 1);
    }

    #[tokio::test]
    async fn a_workbook_of_many_empty_sheets_pages_by_sheet() {
        // The third reviewer's workbook: forty empty sheets at the
        // smallest cap returned no content, over the cap, blaming the
        // first heading. The sheet list is a line of text now, and a
        // heading that does not fit is a page break.
        let grant = TempDir::new().unwrap();
        let sheets: Vec<(String, &str)> = (1..=40)
            .map(|i| (format!("Empty sheet number {i:03}"), ""))
            .collect();
        let refs: Vec<(&str, &str)> = sheets.iter().map(|(n, r)| (n.as_str(), *r)).collect();
        let path = testkit::write(grant.path(), "many.xlsx", &testkit::xlsx(&refs, None, None));
        let tool = ReadDocument::default();
        let c = ctx(&grant);
        let (results, all) = read_all(
            &tool,
            &c,
            json!({"path": path.to_string_lossy(), "max_chars": 1000}),
        )
        .await;
        assert!(results.len() >= 3, "{}", results.len());
        // The list of forty names fits the smallest cap; the first
        // heading does not fit beside it, and the warning says so
        // rather than calling a thirty-character heading too long.
        assert_eq!(
            results[0]["warnings"],
            json!([format!(
                "The heading of sheet 'Empty sheet number 001' does not fit within max_chars together with what leads it; `continue` asks for them again with max_chars {}.",
                results[0]["continue"]["max_chars"]
            )])
        );
        for v in &results[1..] {
            assert_eq!(v["warnings"], json!([]), "{}", v["warnings"]);
        }
        for i in 1..=40 {
            assert_eq!(
                all.matches(&format!("### Sheet: Empty sheet number {i:03}\n"))
                    .count(),
                1,
                "sheet {i}"
            );
        }
        assert_eq!(results.last().unwrap()["sheet_count"], 40);
    }

    #[tokio::test]
    async fn a_row_longer_than_the_cap_is_cut_and_the_reading_still_moves() {
        let grant = TempDir::new().unwrap();
        let note = "n".repeat(3000);
        let text = format!("name,note\nshort,fine\nlong,{note}\nlast,row\n");
        let path = testkit::write(grant.path(), "notes.csv", text.as_bytes());
        let tool = ReadDocument::default();
        let c = ctx(&grant);
        let first = run(
            &tool,
            &c,
            json!({"path": path.to_string_lossy(), "max_chars": 1000}),
        )
        .await
        .unwrap();
        assert_eq!(first["truncated"], true);
        assert_eq!(
            first["continue"],
            json!({"path": path.to_string_lossy(), "from": 3, "max_chars": 1000})
        );
        let second = run(&tool, &c, first["continue"].clone()).await.unwrap();
        assert_eq!(second["truncated"], true);
        assert!(second["content"].as_str().unwrap().ends_with(CUT_MARK));
        let next = &second["continue"];
        assert_eq!(next["from"], 3);
        let needed = next["max_chars"].as_u64().unwrap();
        assert!(needed >= 3000, "{needed}");
        assert_eq!(
            second["warnings"],
            json!([format!(
                "Row 3 is longer than max_chars and was cut; `continue` asks for it again with max_chars {needed}."
            )])
        );
        let third = run(&tool, &c, next.clone()).await.unwrap();
        assert_eq!(third["truncated"], false);
        let content = third["content"].as_str().unwrap();
        assert!(content.contains(&format!("| long | {note} |")));
        assert!(content.ends_with("| last | row |"));
        assert_eq!(third["row_count"], 4);

        let rows = format!(
            r#"<row r="1"><c r="A1" t="inlineStr"><is><t>short</t></is></c></row><row r="2"><c r="A2" t="inlineStr"><is><t>{note}</t></is></c></row><row r="3"><c r="A3" t="inlineStr"><is><t>after</t></is></c></row>"#
        );
        let xlsx = testkit::write(
            grant.path(),
            "notes.xlsx",
            &testkit::xlsx(&[("S1", &rows)], None, None),
        );
        let (_, seen) = read_all(
            &tool,
            &c,
            json!({"path": xlsx.to_string_lossy(), "max_chars": 1000}),
        )
        .await;
        assert!(seen.contains("| 3 | after |"), "{seen}");
    }

    #[tokio::test]
    async fn a_header_row_longer_than_the_cap_is_named_as_itself_and_the_reading_moves() {
        let grant = TempDir::new().unwrap();
        let names: Vec<String> = (1..=600)
            .map(|i| format!("Question {i:03} about something rather long"))
            .collect();
        let mut text = names.join(",");
        text.push('\n');
        for r in 1..=20 {
            let row: Vec<String> = (1..=600).map(|i| format!("{r}.{i}")).collect();
            text.push_str(&row.join(","));
            text.push('\n');
        }
        let path = testkit::write(grant.path(), "survey.csv", text.as_bytes());
        let tool = ReadDocument::default();
        let c = ctx(&grant);
        let first = run(&tool, &c, json!({"path": path.to_string_lossy()}))
            .await
            .unwrap();
        assert_eq!(first["truncated"], true);
        assert_eq!(first["rows_shown"], 1);
        let needed = first["continue"]["max_chars"].as_u64().unwrap();
        assert_eq!(
            first["warnings"],
            json!([format!(
                "The header row is longer than max_chars and was cut; `continue` asks for it again with max_chars {needed}."
            )])
        );
        assert_eq!(first["continue"]["from"], 2);
        within(&first, 16_000);
        let second = run(&tool, &c, first["continue"].clone()).await.unwrap();
        let content = second["content"].as_str().unwrap();
        assert!(
            content.starts_with(&format!("| {} |", names.join(" | "))),
            "{}",
            &content[..80]
        );
        assert!(
            second["rows_shown"].as_u64().unwrap() >= 3,
            "{}",
            second["rows_shown"]
        );
        assert_eq!(second["columns"], 600);
        let (_, all) = read_all(&tool, &c, first["continue"].clone()).await;
        assert!(all.contains("| 20.600 |"));
    }

    #[tokio::test]
    async fn a_header_row_beyond_any_cap_still_lets_the_rows_through() {
        // The third reviewer's survey: 6,000 columns, a header past the
        // largest cap, and a reply with no rows and no way on.
        let grant = TempDir::new().unwrap();
        let names: Vec<String> = (1..=6000)
            .map(|i| format!("Question {i:04} of the survey"))
            .collect();
        let mut text = names.join(",");
        text.push('\n');
        for r in 1..=5 {
            let row: Vec<String> = (1..=6000).map(|i| format!("{r}.{i}")).collect();
            text.push_str(&row.join(","));
            text.push('\n');
        }
        let path = testkit::write(grant.path(), "huge-survey.csv", text.as_bytes());
        let tool = ReadDocument::default();
        let c = ctx(&grant);
        let (results, all) = read_all(
            &tool,
            &c,
            json!({"path": path.to_string_lossy(), "max_chars": 200_000}),
        )
        .await;
        assert!(all.contains("| 1.1 | 1.2 |"), "no rows came back");
        assert!(
            all.contains("| 5.5999 | 5.6000 |"),
            "the last row never came back"
        );
        assert_eq!(
            results[0]["warnings"],
            json!([format!(
                "The header row is longer than the largest max_chars ({MAX_MAX_CHARS}) and was cut; the rest cannot be returned."
            )])
        );
        assert_eq!(results.last().unwrap()["row_count"], 6);
    }

    #[tokio::test]
    async fn a_csv_table_is_as_wide_as_its_first_row_and_rows_show_all_their_cells() {
        // Three review rounds of guessing the width from the rows below
        // (widest, then most common) each broke on an ordinary file: a
        // title line above the header, one ragged row, a long preamble.
        // The first row's own cell count is the width; every row shows
        // all its cells; a difference is said.
        let grant = TempDir::new().unwrap();
        let tool = ReadDocument::default();
        let c = ctx(&grant);
        let titled = testkit::write(
            grant.path(),
            "report.csv",
            b"Quarterly report\nRegion,Q1,Q2,Q3\nEast,1,2,3\nWest,4,5,6\n",
        );
        let v = run(&tool, &c, json!({"path": titled.to_string_lossy()}))
            .await
            .unwrap();
        assert_eq!(v["columns"], 1);
        assert_eq!(
            v["content"],
            "| Quarterly report |\n| --- |\n| Region | Q1 | Q2 | Q3 |\n| East | 1 | 2 | 3 |\n| West | 4 | 5 | 6 |"
        );
        assert_eq!(
            v["warnings"],
            json!(["Some rows have more columns than the first row."])
        );

        let ragged = testkit::write(grant.path(), "ragged.csv", b"a,b,c\n1,2,3,\n4,5,6\n7,8,9\n");
        let v = run(&tool, &c, json!({"path": ragged.to_string_lossy()}))
            .await
            .unwrap();
        assert_eq!(v["columns"], 3);
        assert_eq!(
            v["content"],
            "| a | b | c |\n| --- | --- | --- |\n| 1 | 2 | 3 |  |\n| 4 | 5 | 6 |\n| 7 | 8 | 9 |"
        );
        // One trailing comma does not cast doubt on the header (fifth
        // review).
        assert_eq!(
            v["warnings"],
            json!(["Some rows have more columns than the first row."])
        );

        // The note is true of the whole file, not of one page: the wider
        // rows here start past the first page and before a continuation.
        let mut late = String::from("a,b\n");
        for i in 1..=3000 {
            late.push_str(&format!(
                "{i},{i}{}\n",
                if i >= 2000 { ",extra" } else { "" }
            ));
        }
        let late = testkit::write(grant.path(), "late.csv", late.as_bytes());
        let first = run(
            &tool,
            &c,
            json!({"path": late.to_string_lossy(), "max_chars": 1000}),
        )
        .await
        .unwrap();
        assert_eq!(
            first["warnings"],
            json!(["Some rows have more columns than the first row."])
        );
        let page = run(
            &tool,
            &c,
            json!({"path": late.to_string_lossy(), "from": 2500, "max_chars": 1000}),
        )
        .await
        .unwrap();
        assert_eq!(
            page["warnings"],
            json!(["Some rows have more columns than the first row."])
        );
        assert!(
            page["content"]
                .as_str()
                .unwrap()
                .starts_with("| a | b |\n| --- | --- |\n| 2499 | 2499 | extra |")
        );

        let statement = testkit::write(
            grant.path(),
            "statement.csv",
            b"Account Statement\nAccount: 12345\nPeriod: Jan\nPrepared by: Ops\nDate,Description,Amount,Balance\n1,a,2,3\n4,b,5,6\n",
        );
        let v = run(&tool, &c, json!({"path": statement.to_string_lossy()}))
            .await
            .unwrap();
        assert_eq!(v["columns"], 1);
        assert!(
            v["content"]
                .as_str()
                .unwrap()
                .contains("| Date | Description | Amount | Balance |")
        );
        assert!(
            v["content"]
                .as_str()
                .unwrap()
                .ends_with("| 4 | b | 5 | 6 |")
        );
        assert_eq!(v["rows_shown"], 7);
    }

    #[tokio::test]
    async fn a_deck_reads_one_slide_or_all_and_refuses_a_missing_number() {
        let grant = TempDir::new().unwrap();
        let slide = |t: &str| {
            format!(
                r#"<p:sp><p:nvSpPr><p:cNvPr id="2" name="T"/><p:cNvSpPr/><p:nvPr><p:ph type="title"/></p:nvPr></p:nvSpPr><p:txBody><a:p><a:r><a:t>{t}</a:t></a:r></a:p></p:txBody></p:sp>"#
            )
        };
        let (a, b, c3) = (slide("One"), slide("Two"), slide("Three"));
        let bytes = testkit::pptx(&[
            (&a, None, false),
            (
                &b,
                Some(
                    r#"<p:sp><p:nvSpPr><p:cNvPr id="3" name="N"/><p:cNvSpPr/><p:nvPr><p:ph type="body"/></p:nvPr></p:nvSpPr><p:txBody><a:p><a:r><a:t>Say hi</a:t></a:r></a:p></p:txBody></p:sp>"#,
                ),
                false,
            ),
            (&c3, None, false),
        ]);
        let path = testkit::write(grant.path(), "deck.pptx", &bytes);
        let tool = ReadDocument::default();
        let c = ctx(&grant);
        let all = run(&tool, &c, json!({"path": path.to_string_lossy()}))
            .await
            .unwrap();
        assert_eq!(all["slide_count"], 3);
        assert_eq!(
            all["slides"],
            json!([
                {"n": 1, "hidden": false, "has_notes": false, "title": "One", "cut": false,
                 "shapes": [{"n": 1, "kind": "title", "starts": "One"}]},
                {"n": 2, "hidden": false, "has_notes": true, "title": "Two", "cut": false,
                 "shapes": [{"n": 1, "kind": "title", "starts": "Two"}]},
                {"n": 3, "hidden": false, "has_notes": false, "title": "Three", "cut": false,
                 "shapes": [{"n": 1, "kind": "title", "starts": "Three"}]}
            ])
        );
        assert_eq!(
            all["content"],
            "## Slide 1: One\n\n## Slide 2: Two\n\n> Notes: Say hi\n\n## Slide 3: Three"
        );
        let one = run(
            &tool,
            &c,
            json!({"path": path.to_string_lossy(), "slide": 3}),
        )
        .await
        .unwrap();
        assert_eq!(one["slides"][0]["n"], 3);
        assert_eq!(one["content"], "## Slide 3: Three");
        let from = run(
            &tool,
            &c,
            json!({"path": path.to_string_lossy(), "from": 2}),
        )
        .await
        .unwrap();
        assert_eq!(from["slides"][0]["n"], 2);
        let err = run(
            &tool,
            &c,
            json!({"path": path.to_string_lossy(), "slide": 4}),
        )
        .await
        .unwrap_err();
        assert_eq!(message(err), "deck.pptx has 3 slides; there is no slide 4");
    }

    /// A model filling every field sends zeros for the selectors it does
    /// not mean; a zero is never a request, so the whole deck is read.
    #[tokio::test]
    async fn zero_selectors_ask_for_nothing() {
        let grant = TempDir::new().unwrap();
        let title = |t: &str| {
            format!(
                r#"<p:sp><p:nvSpPr><p:cNvPr id="2" name="T"/><p:cNvSpPr/><p:nvPr><p:ph type="title"/></p:nvPr></p:nvSpPr><p:txBody><a:p><a:r><a:t>{t}</a:t></a:r></a:p></p:txBody></p:sp>"#
            )
        };
        let (a, b) = (title("One"), title("Two"));
        let bytes = testkit::pptx(&[(&a, None, false), (&b, None, false)]);
        let path = testkit::write(grant.path(), "deck.pptx", &bytes);
        let all = run(
            &ReadDocument::default(),
            &ctx(&grant),
            json!({"path": path.to_string_lossy(), "slide": 0, "page": 0, "from": 0, "from_row": 0, "from_sheet": 0, "max_chars": 0, "sheet": ""}),
        )
        .await
        .unwrap();
        assert_eq!(all["content"], "## Slide 1: One\n\n## Slide 2: Two");
    }

    #[tokio::test]
    async fn a_pdf_goes_through_the_seam_page_by_page() {
        let grant = TempDir::new().unwrap();
        let path = testkit::write(grant.path(), "paper.pdf", b"%PDF-1.4\n(not really)\n");
        let tool = ReadDocument::default();
        let c = ctx(&grant);
        let all = run(&tool, &c, json!({"path": path.to_string_lossy()}))
            .await
            .unwrap();
        assert_eq!(all["format"], "pdf");
        assert_eq!(all["page_count"], 2);
        assert_eq!(
            all["pages"],
            json!([{"n": 1, "chars": 13, "cut": false}, {"n": 2, "chars": 13, "cut": false}])
        );
        assert_eq!(
            all["content"],
            "## Page 1\n\nPage one text\n\n## Page 2\n\nPage two text"
        );
        let two = run(
            &tool,
            &c,
            json!({"path": path.to_string_lossy(), "page": 2}),
        )
        .await
        .unwrap();
        assert_eq!(two["content"], "## Page 2\n\nPage two text");
        let err = run(
            &tool,
            &c,
            json!({"path": path.to_string_lossy(), "page": 3}),
        )
        .await
        .unwrap_err();
        assert_eq!(message(err), "paper.pdf has 2 pages; there is no page 3");

        let scan = ctx_with(&grant, Arc::new(FakePdf::pages(&["", "  "])));
        let v = run(&tool, &scan, json!({"path": path.to_string_lossy()}))
            .await
            .unwrap();
        assert_eq!(
            v["warnings"],
            json!([
                "No text was found on these pages; the PDF may be a scan, and the app does not read images."
            ])
        );

        let locked = ctx_with(
            &grant,
            Arc::new(FakePdf {
                locked: true,
                ..FakePdf::pages(&[])
            }),
        );
        let err = run(&tool, &locked, json!({"path": path.to_string_lossy()}))
            .await
            .unwrap_err();
        assert_eq!(
            message(err),
            "paper.pdf is password-protected; remove the password and try again"
        );

        let none = ctx_with(&grant, Arc::new(crate::office::pdf::NoPdf));
        let err = run(&tool, &none, json!({"path": path.to_string_lossy()}))
            .await
            .unwrap_err();
        assert_eq!(
            message(err),
            "paper.pdf cannot be read in this build of the app"
        );
    }

    #[tokio::test]
    async fn a_page_longer_than_the_cap_is_cut_and_asked_for_again_whole() {
        let grant = TempDir::new().unwrap();
        let path = testkit::write(grant.path(), "dense.pdf", b"%PDF-1.4\n");
        let mut pages: Vec<String> = (1..=10).map(|p| format!("Page {p} short text")).collect();
        pages[6] = "d".repeat(2500);
        let page_refs: Vec<&str> = pages.iter().map(String::as_str).collect();
        let c = ctx_with(&grant, Arc::new(FakePdf::pages(&page_refs)));
        let tool = ReadDocument::default();
        let (_, seen) = read_all(
            &tool,
            &c,
            json!({"path": path.to_string_lossy(), "max_chars": 1000}),
        )
        .await;
        assert!(
            seen.contains(&"d".repeat(2500)),
            "page 7 never came back whole"
        );
        assert!(seen.contains("Page 10 short text"));

        let alone = run(
            &tool,
            &c,
            json!({"path": path.to_string_lossy(), "page": 7, "max_chars": 1000}),
        )
        .await
        .unwrap();
        assert_eq!(alone["truncated"], true);
        assert_eq!(alone["pages"][0]["cut"], true);
        assert_eq!(alone["continue"]["page"], 7);
        assert!(alone["continue"]["max_chars"].as_u64().unwrap() >= 2500);
        let whole = run(&tool, &c, alone["continue"].clone()).await.unwrap();
        assert_eq!(whole["truncated"], false);
        assert!(
            whole["content"]
                .as_str()
                .unwrap()
                .contains(&"d".repeat(2500))
        );
    }

    #[test]
    fn a_read_that_runs_long_returns_on_its_own_thread() {
        let grant = TempDir::new().unwrap();
        let path = testkit::write(grant.path(), "slow.pdf", b"%PDF-1.4\n");
        let pages: Vec<&str> = vec!["p"; 40];
        let pdf = FakePdf {
            page_delay: Duration::from_millis(10),
            ..FakePdf::pages(&pages)
        };
        let request = Request {
            path: path.clone(),
            raw: path.to_string_lossy().into_owned(),
            name: "slow.pdf".into(),
            sheet: None,
            from_sheet: None,
            slide: None,
            page: None,
            from: 1,
            from_row: None,
            max_chars: DEFAULT_MAX_CHARS,
            max_chars_given: false,
        };
        let started = Instant::now();
        let err = read_pdf(&request, &pdf, Deadline::after(Duration::from_millis(60))).unwrap_err();
        let elapsed = started.elapsed();
        assert_eq!(
            message(err),
            "slow.pdf took longer than 0 seconds to read and was given up on"
        );
        assert!(elapsed < Duration::from_millis(400), "{elapsed:?}");
    }

    #[tokio::test]
    async fn an_open_that_cannot_be_interrupted_ends_at_the_limit_it_names() {
        let grant = TempDir::new().unwrap();
        let path = testkit::write(grant.path(), "stuck.pdf", b"%PDF-1.4\n");
        let stuck = ctx_with(
            &grant,
            Arc::new(FakePdf {
                delay: Duration::from_millis(600),
                ..FakePdf::pages(&["x"])
            }),
        );
        let quick = ReadDocument {
            timeout: Duration::from_millis(100),
        };
        let started = Instant::now();
        let err = run(&quick, &stuck, json!({"path": path.to_string_lossy()}))
            .await
            .unwrap_err();
        let elapsed = started.elapsed();
        assert_eq!(
            message(err),
            "stuck.pdf took longer than 0 seconds to read and was given up on"
        );
        assert!(elapsed < Duration::from_millis(400), "{elapsed:?}");
    }

    #[tokio::test]
    async fn a_csv_keeps_its_header_on_every_continuation_and_counts_all_rows() {
        let grant = TempDir::new().unwrap();
        let mut text = String::from("name;amount\n");
        for i in 1..=200 {
            text.push_str(&format!("Person number {i};{}\n", i * 10));
        }
        let path = testkit::write(grant.path(), "list.csv", text.as_bytes());
        let tool = ReadDocument::default();
        let c = ctx(&grant);
        let v = run(
            &tool,
            &c,
            json!({"path": path.to_string_lossy(), "max_chars": 1000}),
        )
        .await
        .unwrap();
        assert_eq!(v["format"], "csv");
        assert_eq!(v["delimiter"], ";");
        assert_eq!(v["row_count"], 201);
        assert_eq!(v["columns"], 2);
        assert_eq!(v["truncated"], true);
        within(&v, 1000);
        let content = v["content"].as_str().unwrap();
        assert!(
            content.starts_with("| name | amount |\n| --- | --- |\n| Person number 1 | 10 |\n"),
            "{content}"
        );
        let from = v["continue"]["from"].as_u64().unwrap();
        assert_eq!(v["rows_shown"], from - 1);
        let next = run(&tool, &c, v["continue"].clone()).await.unwrap();
        let content = next["content"].as_str().unwrap();
        assert!(
            content.starts_with(&format!(
                "| name | amount |\n| --- | --- |\n| Person number {} |",
                from - 1
            )),
            "{content}"
        );
        assert_eq!(next["row_count"], 201);

        let mut big = String::from("id,value\n");
        for i in 0..200_000 {
            big.push_str(&format!("{i},{}\n", i * 3));
        }
        let path = testkit::write(grant.path(), "big.csv", big.as_bytes());
        let v = run(&tool, &c, json!({"path": path.to_string_lossy()}))
            .await
            .unwrap();
        assert_eq!(v["row_count"], 200_001);
        assert_eq!(v["truncated"], true);
        within(&v, 16_000);
    }

    #[tokio::test]
    async fn what_the_bytes_say_decides_and_every_refusal_is_a_sentence() {
        let grant = TempDir::new().unwrap();
        let tool = ReadDocument::default();
        let c = ctx(&grant);
        let read = |name: &str, bytes: Vec<u8>| {
            let path = testkit::write(grant.path(), name, &bytes);
            json!({"path": path.to_string_lossy()})
        };

        let cfb = read(
            "old.doc",
            vec![0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1, 0, 0, 0, 0],
        );
        let err = run(&tool, &c, cfb).await.unwrap_err();
        assert_eq!(
            message(err),
            "old.doc is password-protected or saved in an older binary format (.doc, .xls, .ppt); save it without a password as .docx, .xlsx, or .pptx and try again"
        );

        let plain = read("notes.docx", b"just some text".to_vec());
        let err = run(&tool, &c, plain).await.unwrap_err();
        assert_eq!(
            message(err),
            "notes.docx is not a Word, Excel, PowerPoint, PDF, or CSV file this tool can read; a UTF-8 text file is read with read_file, and text in another encoding must be re-saved as UTF-8 first"
        );

        let mut utf16 = vec![0xFF, 0xFE];
        for unit in "hello".encode_utf16() {
            utf16.extend_from_slice(&unit.to_le_bytes());
        }
        let err = run(&tool, &c, read("notes.txt", utf16)).await.unwrap_err();
        assert_eq!(
            message(err),
            "notes.txt is UTF-16 text; save it as UTF-8 (or as CSV) to read it"
        );

        let zip = read("archive.docx", testkit::package(&[("hello.txt", "hi")]));
        let err = run(&tool, &c, zip).await.unwrap_err();
        assert_eq!(
            message(err),
            "archive.docx is a package but not a Word, Excel, or PowerPoint document; if it came from another program, export it as .docx, .xlsx, or .pptx"
        );

        let rels = testkit::root_rels("word/document.xml");
        let doc = r#"<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body><w:p><w:r><w:t>secret</w:t></w:r></w:p></w:body></w:document>"#;
        let encrypted = read(
            "locked.docx",
            testkit::encrypted_package(
                &[
                    ("[Content_Types].xml", testkit::CONTENT_TYPES),
                    ("_rels/.rels", &rels),
                    ("word/document.xml", doc),
                ],
                b"pw",
            ),
        );
        let err = run(&tool, &c, encrypted).await.unwrap_err();
        assert!(
            message(err).starts_with(
                "locked.docx is password-protected or saved in an older binary format"
            )
        );

        let whole = testkit::docx("<w:p><w:r><w:t>fine</w:t></w:r></w:p>", &[]);
        let cut = read("cut.docx", whole[..whole.len() / 2].to_vec());
        let err = run(&tool, &c, cut).await.unwrap_err();
        assert!(message(err).starts_with("cut.docx could not be read: damaged package"));

        let bomb = read(
            "bomb.docx",
            testkit::docx(
                r#"<w:p><w:r><w:t>&lol;</w:t></w:r></w:p>"#,
                &[(
                    "word/styles.xml",
                    r#"<?xml version="1.0"?><!DOCTYPE s [<!ENTITY lol "lol"><!ENTITY lol2 "&lol;&lol;&lol;&lol;&lol;&lol;&lol;&lol;&lol;&lol;">]><w:styles xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">&lol2;</w:styles>"#,
                )],
            ),
        );
        let err = run(&tool, &c, bomb).await.unwrap_err();
        assert_eq!(
            message(err),
            "bomb.docx could not be read: a part declares a document type, which an Office file never does"
        );

        let deep = read(
            "deep.docx",
            testkit::docx(
                &format!("{}{}", "<w:sdt>".repeat(60_000), "</w:sdt>".repeat(60_000)),
                &[],
            ),
        );
        let err = run(&tool, &c, deep).await.unwrap_err();
        assert_eq!(
            message(err),
            "deep.docx is too large to read: a part nests elements more than 64 deep"
        );

        let padding = " ".repeat((crate::office::MAX_PART_BYTES + 1024) as usize);
        let huge_body = format!("<w:p><w:r><w:t>big</w:t></w:r></w:p>{padding}");
        let huge = read("huge.docx", testkit::docx(&huge_body, &[]));
        let err = run(&tool, &c, huge).await.unwrap_err();
        assert_eq!(
            message(err),
            "huge.docx is too large to read: the part word/document.xml is over 32 MB"
        );

        let outside = TempDir::new().unwrap();
        let elsewhere = testkit::write(outside.path(), "far.docx", &whole);
        let err = run(&tool, &c, json!({"path": elsewhere.to_string_lossy()}))
            .await
            .unwrap_err();
        assert_eq!(
            err.to_result_value()["error"]["type"],
            "outside_working_folders"
        );

        let err = run(
            &tool,
            &c,
            json!({"path": grant.path().join("missing.docx").to_string_lossy()}),
        )
        .await
        .unwrap_err();
        assert_eq!(err.to_result_value()["error"]["type"], "io_error");
    }

    #[tokio::test]
    async fn an_oversized_sheet_is_skipped_unless_it_is_all_there_is() {
        let grant = TempDir::new().unwrap();
        let padding = " ".repeat((crate::office::MAX_PART_BYTES + 1024) as usize);
        let big =
            format!(r#"<row r="1"><c r="A1" t="inlineStr"><is><t>big</t></is></c></row>{padding}"#);
        let small = r#"<row r="1"><c r="A1" t="inlineStr"><is><t>Summary here</t></is></c></row>"#;
        let path = testkit::write(
            grant.path(),
            "budget_2026.xlsx",
            &testkit::xlsx(&[("Data", &big), ("Summary", small)], None, None),
        );
        let tool = ReadDocument::default();
        let c = ctx(&grant);
        let v = run(&tool, &c, json!({"path": path.to_string_lossy()}))
            .await
            .unwrap();
        assert_eq!(v["sheet_count"], 2);
        assert_eq!(v["sheets"].as_array().unwrap().len(), 1);
        assert_eq!(v["sheets"][0]["name"], "Summary");
        assert_eq!(
            v["warnings"],
            json!(["Sheet 'Data' was skipped: the part xl/worksheets/sheet1.xml is over 32 MB."])
        );
        assert!(v["content"].as_str().unwrap().contains("Summary here"));

        let only = testkit::write(
            grant.path(),
            "export.xlsx",
            &testkit::xlsx(&[("Data", &big)], None, None),
        );
        let err = run(&tool, &c, json!({"path": only.to_string_lossy()}))
            .await
            .unwrap_err();
        assert_eq!(
            message(err),
            "export.xlsx is too large to read: the part xl/worksheets/sheet1.xml is over 32 MB"
        );
        let err = run(
            &tool,
            &c,
            json!({"path": path.to_string_lossy(), "sheet": "Data"}),
        )
        .await
        .unwrap_err();
        assert!(message(err).starts_with("budget_2026.xlsx is too large to read"));
    }
}

#[cfg(test)]
mod link_tests {
    use std::path::Path;
    use std::sync::Arc;

    use serde_json::{Value, json};
    use tempfile::TempDir;

    use super::ReadDocument;
    use crate::office::pdf::NoPdf;
    use crate::sandbox::PathGuard;
    use crate::sandbox::backup::BackupStore;
    use crate::sandbox::testutil::MockTrasher;
    use crate::tools::{ExecOpts, Tool, ToolCtx};

    fn read(golden: &str) -> Value {
        let grant = TempDir::new().unwrap();
        let from = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/golden")
            .join(golden);
        let path = grant.path().join(from.file_name().unwrap());
        std::fs::copy(&from, &path).unwrap();
        read_path(&grant, &path)
    }

    fn read_path(grant: &TempDir, path: &Path) -> Value {
        let ctx = ToolCtx {
            guard: PathGuard::new([grant.path().to_path_buf()]).unwrap(),
            trasher: Arc::new(MockTrasher::new(grant.path().join("graveyard"))),
            backup: Arc::new(BackupStore::new(
                grant.path().join("session"),
                vec![grant.path().to_path_buf()],
            )),
            tmp_dir: grant.path().join("tmp"),
            pdf: Arc::new(NoPdf),
        };
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(ReadDocument::default().execute(
            json!({"path": path.to_string_lossy()}),
            &ctx,
            &ExecOpts::default(),
        ))
        .unwrap()
    }

    fn links_in(entries: &Value) -> Vec<Value> {
        entries
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|e| e.get("links"))
            .flat_map(|l| l.as_array().cloned().unwrap_or_default())
            .collect()
    }

    /// Live run, 2026-09-30: a model that had just written a link into a
    /// Word document could not see it with read_document, and went to the
    /// shell to look inside the file. The index gives each paragraph's,
    /// table's, and shape's links, in files the app's own engines write.
    #[test]
    fn a_word_documents_links_are_in_its_paragraph_index() {
        let out = read("docx/report.docx");
        assert_eq!(
            links_in(&out["paragraphs"]),
            [json!({"text": "the dashboard", "target": "https://example.com/dashboard"})]
        );
        assert!(!out["content"].as_str().unwrap().contains("https://"));
    }

    /// Review of the PDF unit: two separate links to one address in a
    /// paragraph were read as one link, "supportsupport". In Word each
    /// link is whole.
    #[test]
    fn two_word_links_to_one_address_stay_two() {
        let grant = TempDir::new().unwrap();
        let body = r#"<w:p><w:r><w:t xml:space="preserve">Email </w:t></w:r><w:hyperlink r:id="rId9"><w:r><w:t>support</w:t></w:r></w:hyperlink><w:r><w:t xml:space="preserve"> today or </w:t></w:r><w:hyperlink r:id="rId9"><w:r><w:t>support</w:t></w:r></w:hyperlink><w:r><w:t xml:space="preserve"> later.</w:t></w:r></w:p>"#;
        let rels = r#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId9" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/hyperlink" Target="mailto:s@example.com" TargetMode="External"/></Relationships>"#;
        let bytes = crate::office::testkit::docx(body, &[("word/_rels/document.xml.rels", rels)]);
        let path = crate::office::testkit::write(grant.path(), "note.docx", &bytes);
        let out = read_path(&grant, &path);
        let link = json!({"text": "support", "target": "mailto:s@example.com"});
        assert_eq!(links_in(&out["paragraphs"]), [link.clone(), link]);
    }

    #[test]
    fn a_decks_links_are_in_its_shape_index() {
        let out = read("pptx/deck.pptx");
        let links: Vec<Value> = out["slides"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|s| links_in(&s["shapes"]))
            .collect();
        assert_eq!(
            links,
            [json!({"text": "the site", "target": "https://example.com"})]
        );
    }
}
