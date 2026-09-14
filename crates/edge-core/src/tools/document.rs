//! `read_document`: Word, Excel, PowerPoint, PDF, and CSV files as text
//! the model can read, with an index of the structure beside it —
//! paragraph numbers and their opening words, table shapes, sheet
//! names, slide titles, page numbers. The text lives once, in
//! `content`; the index only points into it.

use std::path::{Path, PathBuf};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};

use crate::office::docx::{self, Block};
use crate::office::pdf::PdfReader;
use crate::office::pptx::{Deck, SlideInfo};
use crate::office::xlsx::{Sheet, SheetInfo, SheetRead, Workbook};
use crate::office::{
    Deadline, Format, OfficeError, Package, Sniff, Warnings, delimited, pipe_row, pipe_rule, sniff,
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
/// What a cut piece's index entry grows by: the `"cut": true` field.
const CUT_FIELD_CHARS: usize = 11;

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

impl Request {
    /// The arguments of the call that returns what this one did not:
    /// the path, the position, and the cap when one was given or a cut
    /// piece needs a larger one.
    fn next_call(&self, position: &[(&str, Value)], max_chars: Option<usize>) -> Value {
        let mut next = json!({"path": self.raw});
        for (key, value) in position {
            next[*key] = value.clone();
        }
        if let Some(cap) = max_chars {
            next["max_chars"] = json!(cap);
        } else if self.max_chars_given {
            next["max_chars"] = json!(self.max_chars);
        }
        next
    }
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
            description: "Read a document from a working folder: Word (.docx), Excel (.xlsx), PowerPoint (.pptx), PDF, or CSV. The text comes back as markdown in `content`, with an index beside it: for a Word file, each paragraph's number, style, and opening words, and each table's number and shape; for a spreadsheet, each sheet's grid with the values the file holds plus every formula as it appears in the formula bar — nothing is recalculated, the values are what the last save left; for a deck, each slide's number and title; for a PDF, the pages; for CSV, the rows. max_chars caps everything returned. A long document stops there with truncated: true and a `continue` object holding the exact arguments for the next call; pass them as they are. Dates in spreadsheets are shown as dates. Use read_file for plain-text files.".into(),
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
        let max_chars_given = opt_u64(&args, "max_chars").is_some();
        let request = Request {
            path,
            raw: raw.to_string(),
            name: display_name(raw).to_string(),
            sheet: opt_str(&args, "sheet")
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            from_sheet: opt_u64(&args, "from_sheet").map(|n| n as usize),
            slide: opt_u64(&args, "slide").map(|n| n as usize),
            page: opt_u64(&args, "page").map(|n| n as usize),
            from: opt_u64(&args, "from").unwrap_or(1).max(1) as usize,
            from_row: opt_u64(&args, "from_row").map(|n| n as usize),
            max_chars: (opt_u64(&args, "max_chars").unwrap_or(DEFAULT_MAX_CHARS as u64) as usize)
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

fn read_any(
    request: &Request,
    pdf: &dyn PdfReader,
    deadline: Deadline,
) -> Result<Value, ToolError> {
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

/// What happened to a piece offered to the budget.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Take {
    /// Landed whole.
    Whole,
    /// Longer than what was left with nothing else to show yet, so this
    /// much of it landed and the rest did not.
    Cut { shown: usize },
    /// Did not fit; nothing landed. The walk stops here.
    Stop,
}

/// Counts every character sent to the model — content and index alike
/// — and says when a piece did not fit.
///
/// A heading or header line is a preamble: it lands, but it does not
/// count as the body having started. The first body piece after it
/// always lands, cut to what is left if it alone is longer, so a read
/// always moves; and a preamble that is itself longer than the cap is
/// cut the same way, named as itself.
struct Budget {
    limit: usize,
    used: usize,
    body_started: bool,
    truncated: bool,
    /// After a cut: the cap a call would need to return that piece
    /// whole and as much again, or `None` when even the largest cap
    /// could not hold the piece.
    cut_needs: Option<Option<usize>>,
}

impl Budget {
    fn new(limit: usize) -> Self {
        Self {
            limit,
            used: 0,
            body_started: false,
            truncated: false,
            cut_needs: None,
        }
    }

    /// A cost with no text of its own, such as the list of sheet names.
    fn charge(&mut self, extra: usize) {
        self.used += extra;
    }

    fn preamble(&mut self, out: &mut String, piece: &str, sep: &str, extra: usize) -> Take {
        self.offer(out, piece, sep, extra, false)
    }

    fn take(&mut self, out: &mut String, piece: &str, sep: &str, extra: usize) -> Take {
        self.offer(out, piece, sep, extra, true)
    }

    fn offer(
        &mut self,
        out: &mut String,
        piece: &str,
        sep: &str,
        extra: usize,
        body: bool,
    ) -> Take {
        let cost = chars(sep) + chars(piece) + extra;
        if self.used + cost <= self.limit {
            out.push_str(sep);
            out.push_str(piece);
            self.used += cost;
            self.body_started |= body;
            return Take::Whole;
        }
        if self.body_started {
            self.truncated = true;
            return Take::Stop;
        }
        let needed = self.used + cost;
        // The piece's index entry, marked cut, still has to fit beside
        // the cut text.
        let room = self
            .limit
            .saturating_sub(self.used + chars(sep) + extra + CUT_FIELD_CHARS);
        let shown = char_prefix(piece, room);
        out.push_str(sep);
        out.push_str(shown);
        out.push_str(" […]");
        self.used = self.limit;
        self.truncated = true;
        self.body_started = true;
        self.cut_needs = Some(
            (needed <= MAX_MAX_CHARS)
                .then(|| (needed * 2).div_ceil(1000) * 1000)
                .map(|cap| cap.min(MAX_MAX_CHARS)),
        );
        Take::Cut {
            shown: chars(shown),
        }
    }
}

/// The note and the follow-up for a piece that was cut. Returns the
/// `continue` object when a larger cap would return the piece whole;
/// otherwise notes that it cannot be and returns `None` so the walk
/// goes on to the next piece.
fn after_cut(
    request: &Request,
    budget: &Budget,
    warnings: &mut Warnings,
    unit: &str,
    position: &[(&str, Value)],
) -> Option<Value> {
    match budget.cut_needs.flatten() {
        Some(needed) => {
            warnings.note(format!(
                "{unit} is longer than max_chars and was cut; `continue` asks for it again with max_chars {needed}."
            ));
            Some(request.next_call(position, Some(needed)))
        }
        None => {
            warnings.note(format!(
                "{unit} is longer than the largest max_chars ({MAX_MAX_CHARS}) and was cut; the rest cannot be returned."
            ));
            None
        }
    }
}

fn base(
    request: &Request,
    format: Format,
    warnings: Warnings,
    budget: &Budget,
    cont: Option<Value>,
) -> Value {
    let mut v = json!({
        "path": request.path.to_string_lossy(),
        "format": format.label(),
        "warnings": warnings.into_vec(),
        "truncated": budget.truncated,
    });
    if let Some(next) = cont {
        v["continue"] = next;
    }
    v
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

fn paragraph_entry(p: &docx::Paragraph, cut: bool) -> Value {
    let mut item = json!({"n": p.n, "starts": opening(&p.text)});
    if let Some(style) = &p.style {
        item["style"] = json!(style);
    }
    if let Some(level) = p.heading {
        item["heading"] = json!(level);
    }
    if let Some(list) = p.list {
        item["list"] = json!({"level": list.level, "ordered": list.ordered});
    }
    if cut {
        item["cut"] = json!(true);
    }
    item
}

fn table_entry(t: &docx::Table, cut: bool) -> Value {
    let mut item = json!({
        "n": t.n,
        "rows": t.rows.len(),
        "cols": t.rows.iter().map(Vec::len).max().unwrap_or(0),
        "header": t.rows.first().cloned().unwrap_or_default(),
    });
    if cut {
        item["cut"] = json!(true);
    }
    item
}

fn read_docx(request: &Request, pkg: &mut Package, main: &str) -> Result<Value, ToolError> {
    let name = &request.name;
    let doc = docx::read(pkg, main).map_err(|e| failed(name, e))?;
    let mut warnings = doc.warnings.clone();
    let mut budget = Budget::new(request.max_chars);
    let mut content = String::new();
    let mut paragraphs = Vec::new();
    let mut tables = Vec::new();
    let mut prev: Option<&Block> = None;
    let mut cont = None;
    let deadline = pkg.deadline();
    'blocks: for (i, block) in doc
        .blocks
        .iter()
        .filter(|b| b.n() >= request.from)
        .enumerate()
    {
        if i.is_multiple_of(CHECK_EVERY) {
            deadline.check().map_err(|e| failed(name, e))?;
        }
        let sep = prev.map(|p| docx::separator(p, block)).unwrap_or("");
        match block {
            Block::Paragraph(p) => {
                if p.text.trim().is_empty() {
                    continue;
                }
                let entry = paragraph_entry(p, false);
                let position = [("from", json!(p.n))];
                match budget.take(&mut content, &block.markdown(), sep, json_chars(&entry) + 1) {
                    Take::Whole => paragraphs.push(entry),
                    Take::Stop => {
                        cont = Some(request.next_call(&position, None));
                        break;
                    }
                    Take::Cut { .. } => {
                        paragraphs.push(paragraph_entry(p, true));
                        let unit = format!("Paragraph {}", p.n);
                        cont = after_cut(request, &budget, &mut warnings, &unit, &position);
                        if cont.is_some() {
                            break;
                        }
                    }
                }
            }
            Block::Table(t) => {
                // The header row and its rule come first, always; the
                // body rows follow one by one, so a long table is read
                // in pieces like anything else.
                let entry = table_entry(t, false);
                let width = t.rows.iter().map(Vec::len).max().unwrap_or(0);
                let head = match t.rows.first() {
                    Some(h) => format!("{}\n{}", pipe_row(h, width), pipe_rule(width)),
                    None => String::new(),
                };
                let start_row = match (t.n == request.from, request.from_row) {
                    (true, Some(row)) => row.max(2),
                    _ => 2,
                };
                let at = |row: usize| [("from", json!(t.n)), ("from_row", json!(row))];
                match budget.preamble(&mut content, &head, sep, json_chars(&entry) + 1) {
                    Take::Whole => {}
                    Take::Stop => {
                        cont = Some(request.next_call(&[("from", json!(t.n))], None));
                        break;
                    }
                    Take::Cut { .. } => {
                        tables.push(table_entry(t, true));
                        let unit = format!("The header row of table {}", t.n);
                        cont = after_cut(request, &budget, &mut warnings, &unit, &at(start_row));
                        if cont.is_some() {
                            break;
                        }
                        prev = Some(block);
                        continue;
                    }
                }
                for (idx, row) in t.rows.iter().enumerate().skip(start_row - 1) {
                    let row_n = idx + 1;
                    match budget.take(&mut content, &pipe_row(row, width), "\n", 0) {
                        Take::Whole => {}
                        Take::Stop => {
                            cont = Some(request.next_call(&at(row_n), None));
                            tables.push(entry);
                            break 'blocks;
                        }
                        Take::Cut { .. } => {
                            let unit = format!("Row {row_n} of table {}", t.n);
                            cont = after_cut(request, &budget, &mut warnings, &unit, &at(row_n));
                            if cont.is_some() {
                                tables.push(entry);
                                break 'blocks;
                            }
                        }
                    }
                }
                tables.push(entry);
            }
        }
        prev = Some(block);
    }
    let mut v = base(request, Format::Docx, warnings, &budget, cont);
    v["blocks"] = json!(doc.blocks.len());
    v["paragraphs"] = json!(paragraphs);
    v["tables"] = json!(tables);
    v["content"] = json!(content);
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

fn sheet_json(info: &SheetInfo, sheet: &Sheet, formulas: Vec<Value>) -> Value {
    json!({
        "n": info.n,
        "name": sheet.name,
        "hidden": info.hidden,
        "rows": sheet.max_row,
        "cols": sheet.max_col,
        "formulas": formulas,
    })
}

fn read_xlsx(request: &Request, pkg: &mut Package, main: &str) -> Result<Value, ToolError> {
    let name = &request.name;
    let book = Workbook::open(pkg, main).map_err(|e| failed(name, e))?;
    let all: Vec<Value> = book
        .sheets
        .iter()
        .map(|s| json!({"n": s.n, "name": s.name, "hidden": s.hidden}))
        .collect();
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
            book.sheets.iter().filter(|s| s.n >= first).collect()
        }
    };
    // Where a follow-up call starts: the one sheet asked for, or this
    // sheet and every sheet after it.
    let position = |info: &SheetInfo, row: u32| -> Vec<(&'static str, Value)> {
        match &request.sheet {
            Some(_) => vec![("sheet", json!(info.name)), ("from", json!(row))],
            None => vec![("from_sheet", json!(info.n)), ("from", json!(row))],
        }
    };
    let mut warnings = book.warnings.clone();
    let mut budget = Budget::new(request.max_chars);
    budget.charge(json_chars(&json!(all)) + 1);
    let mut content = String::new();
    let mut sheets = Vec::new();
    let mut cont = None;
    let deadline = pkg.deadline();
    let mut any_formula = false;
    let mut read_cells = false;
    let mut skipped: Vec<String> = Vec::new();
    'sheets: for (i, info) in selected.iter().enumerate() {
        let from_row = if i == 0 { request.from as u32 } else { 1 };
        let sheet = match book
            .sheet(pkg, info, &mut warnings)
            .map_err(|e| failed(name, e))?
        {
            SheetRead::Cells(sheet) => sheet,
            SheetRead::NoCells => continue,
            SheetRead::Skipped(detail) => {
                warnings.note(format!("Sheet '{}' was skipped: {detail}.", info.name));
                skipped.push(detail);
                continue;
            }
        };
        read_cells = true;
        let sep = if content.is_empty() { "" } else { "\n\n" };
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
        // The sheet's own entry in `sheets`, formulas aside, rides with
        // its heading.
        let wrapper = json_chars(&sheet_json(info, &sheet, Vec::new())) + 1;
        match budget.preamble(&mut content, &heading, sep, wrapper) {
            Take::Whole => {}
            Take::Stop => {
                cont = Some(request.next_call(&position(info, from_row), None));
                break;
            }
            Take::Cut { .. } => {
                let unit = format!("The heading of sheet '{}'", sheet.name);
                cont = after_cut(
                    request,
                    &budget,
                    &mut warnings,
                    &unit,
                    &position(info, from_row),
                );
                sheets.push(sheet_json(info, &sheet, Vec::new()));
                if cont.is_some() {
                    break;
                }
                continue;
            }
        }
        let mut formulas = Vec::new();
        for (j, row) in sheet.rows.iter().filter(|r| r.r >= from_row).enumerate() {
            if j.is_multiple_of(CHECK_EVERY) {
                deadline.check().map_err(|e| failed(name, e))?;
            }
            let row_formulas: Vec<Value> = row.formulas.iter().map(formula_json).collect();
            let extra: usize = row_formulas.iter().map(|f| json_chars(f) + 1).sum();
            match budget.take(&mut content, &sheet.row_line(row), "\n", extra) {
                Take::Whole => {
                    any_formula |= !row_formulas.is_empty();
                    formulas.extend(row_formulas);
                }
                Take::Stop => {
                    cont = Some(request.next_call(&position(info, row.r), None));
                    sheets.push(sheet_json(info, &sheet, formulas));
                    break 'sheets;
                }
                Take::Cut { .. } => {
                    let unit = format!("Row {} of sheet '{}'", row.r, sheet.name);
                    cont = after_cut(
                        request,
                        &budget,
                        &mut warnings,
                        &unit,
                        &position(info, row.r),
                    );
                    if cont.is_some() {
                        sheets.push(sheet_json(info, &sheet, formulas));
                        break 'sheets;
                    }
                }
            }
        }
        sheets.push(sheet_json(info, &sheet, formulas));
    }
    if !read_cells && let Some(detail) = skipped.first() {
        // Every sheet asked for was too large: that is a refusal, not
        // an empty spreadsheet.
        return Err(failed(name, OfficeError::TooLarge(detail.clone())));
    }
    if any_formula {
        warnings.note(
            "Formula values are what the file holds from its last save, not a recalculation.",
        );
    }
    let mut v = base(request, Format::Xlsx, warnings, &budget, cont);
    v["all_sheets"] = json!(all);
    v["sheets"] = json!(sheets);
    v["content"] = json!(content);
    Ok(v)
}

fn slide_entry(slide: &crate::office::pptx::Slide, cut: bool) -> Value {
    let mut v = json!({"n": slide.n, "hidden": slide.hidden, "has_notes": slide.notes.is_some()});
    if let Some(t) = &slide.title {
        v["title"] = json!(t);
    }
    if cut {
        v["cut"] = json!(true);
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
    let position = |n: usize| -> Vec<(&'static str, Value)> {
        match request.slide {
            Some(_) => vec![("slide", json!(n))],
            None => vec![("from", json!(n))],
        }
    };
    let mut warnings = Warnings::default();
    let mut budget = Budget::new(request.max_chars);
    let mut content = String::new();
    let mut slides = Vec::new();
    let mut cont = None;
    for info in &infos {
        let slide = deck.slide(pkg, info).map_err(|e| failed(name, e))?;
        let entry = slide_entry(&slide, false);
        let sep = if content.is_empty() { "" } else { "\n\n" };
        match budget.take(&mut content, &slide.markdown(), sep, json_chars(&entry) + 1) {
            Take::Whole => slides.push(entry),
            Take::Stop => {
                cont = Some(request.next_call(&position(slide.n), None));
                break;
            }
            Take::Cut { .. } => {
                slides.push(slide_entry(&slide, true));
                let unit = format!("Slide {}", slide.n);
                cont = after_cut(request, &budget, &mut warnings, &unit, &position(slide.n));
                if cont.is_some() {
                    break;
                }
            }
        }
    }
    warnings.extend(deck.warnings);
    let mut v = base(request, Format::Pptx, warnings, &budget, cont);
    v["slide_count"] = json!(count);
    v["slides"] = json!(slides);
    v["content"] = json!(content);
    Ok(v)
}

fn read_pdf(
    request: &Request,
    pdf: &dyn PdfReader,
    deadline: Deadline,
) -> Result<Value, ToolError> {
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
    let position = |p: usize| -> Vec<(&'static str, Value)> {
        match request.page {
            Some(_) => vec![("page", json!(p))],
            None => vec![("from", json!(p))],
        }
    };
    let mut warnings = Warnings::default();
    let mut budget = Budget::new(request.max_chars);
    let mut content = String::new();
    let mut shown = Vec::new();
    let mut cont = None;
    let mut any_text = false;
    for p in pages {
        deadline.check().map_err(|e| failed(name, e))?;
        let text = doc.page_text(p - 1);
        any_text |= !text.trim().is_empty();
        let piece = format!("## Page {p}\n\n{}", text.trim());
        let sep = if content.is_empty() { "" } else { "\n\n" };
        let entry = json!({"n": p, "chars": chars(&text)});
        match budget.take(&mut content, &piece, sep, json_chars(&entry) + 1) {
            Take::Whole => shown.push(entry),
            Take::Stop => {
                cont = Some(request.next_call(&position(p), None));
                break;
            }
            Take::Cut { .. } => {
                shown.push(json!({"n": p, "chars": chars(&text), "cut": true}));
                cont = after_cut(
                    request,
                    &budget,
                    &mut warnings,
                    &format!("Page {p}"),
                    &position(p),
                );
                if cont.is_some() {
                    break;
                }
            }
        }
    }
    if !shown.is_empty() && !any_text {
        warnings.note("No text was found on these pages; the PDF may be a scan, and the app does not read images.");
    }
    let mut v = base(request, Format::Pdf, warnings, &budget, cont);
    v["page_count"] = json!(count);
    v["pages"] = json!(shown);
    v["content"] = json!(content);
    Ok(v)
}

fn read_csv(request: &Request, deadline: Deadline) -> Result<Value, ToolError> {
    let name = &request.name;
    let mut reader = delimited::Reader::open(&request.path).map_err(|e| failed(name, e))?;
    let header: Vec<String> = reader
        .next_row()
        .map_err(|e| failed(name, e))?
        .unwrap_or_default();
    let width = header.len().max(reader.width_hint());
    let mut budget = Budget::new(request.max_chars);
    let mut content = String::new();
    let mut cont = None;
    let mut shown = 0usize;
    let mut total = usize::from(!header.is_empty());
    let start = request.from.max(2);
    let mut walking = true;
    if width > 0 {
        let head = format!("{}\n{}", pipe_row(&header, width), pipe_rule(width));
        if let Take::Cut { .. } = budget.preamble(&mut content, &head, "", 0) {
            cont = after_cut(
                request,
                &budget,
                &mut reader.warnings,
                "The header row",
                &[("from", json!(start))],
            );
            walking = false;
        }
        shown = 1;
    }
    let mut n = 1usize;
    let mut wider = false;
    while let Some(row) = reader.next_row().map_err(|e| failed(name, e))? {
        n += 1;
        total = n;
        if n.is_multiple_of(CHECK_EVERY) {
            deadline.check().map_err(|e| failed(name, e))?;
        }
        if !walking || n < start {
            continue;
        }
        wider |= row.len() > width;
        let line = pipe_row(&row, width.max(row.len()));
        match budget.take(&mut content, &line, "\n", 0) {
            Take::Whole => shown += 1,
            Take::Stop => {
                cont = Some(request.next_call(&[("from", json!(n))], None));
                walking = false;
            }
            Take::Cut { .. } => {
                shown += 1;
                cont = after_cut(
                    request,
                    &budget,
                    &mut reader.warnings,
                    &format!("Row {n}"),
                    &[("from", json!(n))],
                );
                if cont.is_some() {
                    walking = false;
                }
            }
        }
    }
    if wider {
        reader
            .warnings
            .note("Some rows have more columns than the header row.");
    }
    let mut v = base(request, Format::Csv, reader.warnings.clone(), &budget, cont);
    v["delimiter"] = json!(reader.delimiter.to_string());
    v["row_count"] = json!(total);
    v["rows_shown"] = json!(shown);
    v["columns"] = json!(width);
    v["content"] = json!(content);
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

    fn ctx_with(grant: &TempDir, pdf: Arc<dyn PdfReader>) -> ToolCtx {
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
    /// cap promises: the content plus every index array. The handful
    /// of scalar fields (a count, a delimiter) are not what the cap is
    /// about.
    fn returned_chars(v: &Value) -> usize {
        let content = v["content"].as_str().map(chars).unwrap_or(0);
        let index: usize = v
            .as_object()
            .unwrap()
            .iter()
            .filter(|(k, value)| {
                *k != "continue" && *k != "warnings" && (value.is_array() || value.is_object())
            })
            .map(|(_, value)| json_chars(value))
            .sum();
        content + index
    }

    /// Follow `continue` to the end, collecting every content piece.
    async fn read_all(tool: &ReadDocument, ctx: &ToolCtx, first: Value) -> (Vec<Value>, String) {
        let mut args = first;
        let mut results = Vec::new();
        let mut all = String::new();
        loop {
            let v = run(tool, ctx, args.clone()).await.unwrap();
            all.push_str(v["content"].as_str().unwrap());
            all.push('\n');
            let done = v["truncated"] == false;
            let next = v.get("continue").cloned();
            results.push(v);
            if done {
                assert!(next.is_none());
                break;
            }
            let next = next.expect("truncated without continue");
            assert_ne!(next, args, "continue repeated itself");
            args = next;
            assert!(results.len() < 40, "never finished");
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
                {"n": 1, "starts": "Report", "style": "heading 1", "heading": 1},
                {"n": 3, "starts": "Body text."}
            ])
        );
        assert_eq!(
            v["tables"],
            json!([{"n": 4, "rows": 2, "cols": 2, "header": ["A", "B"]}])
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
        assert!(returned_chars(&first) <= 1000, "{}", returned_chars(&first));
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
        assert!(content.ends_with(" […]"), "{content}");
        assert_eq!(v["truncated"], true);
        // The second reviewer's point: the cut text is not repeated in
        // the index, so the reply stays within the cap.
        assert_eq!(
            v["paragraphs"],
            json!([{"n": 1, "starts": "x".repeat(60), "cut": true}])
        );
        // The slack is the cut mark and the empty index arrays.
        assert!(returned_chars(&v) <= 1000 + 8, "{}", returned_chars(&v));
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
    async fn a_long_table_is_read_row_by_row_and_never_dead_ends() {
        // The second reviewer's file: a 2,000-row table came back with
        // no rows and, as the last block, no `continue`. Now the header
        // row leads and the body rows follow one by one.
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
        assert_eq!(
            results[0]["tables"],
            json!([{"n": 2, "rows": 301, "cols": 2, "header": ["Name", "Value"]}])
        );
        assert_eq!(results[0]["continue"]["from"], 2);
        assert!(results[0]["continue"]["from_row"].as_u64().unwrap() > 2);
        for v in &results {
            assert!(returned_chars(v) <= 1500, "{}", returned_chars(v));
        }
        // Every row once, each piece led by the header row.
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
        assert_eq!(
            all["all_sheets"],
            json!([{"n": 1, "name": "Budget", "hidden": false}, {"n": 2, "name": "Empty", "hidden": false}])
        );
        assert_eq!(all["sheets"].as_array().unwrap().len(), 2);
        assert_eq!(
            all["sheets"][0]["formulas"][0],
            json!({"ref": "B1", "formula": "=A1*2", "value": "2"})
        );
        assert_eq!(all["sheets"][0]["formulas"].as_array().unwrap().len(), 120);
        let content = all["content"].as_str().unwrap();
        assert!(
            content.starts_with(
                "### Sheet: Budget\n\n|  | A | B |\n| --- | --- | --- |\n| 1 | Item 1 | 2 |\n"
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
            json!([{"n": 2, "name": "Empty", "hidden": false, "rows": 0, "cols": 0, "formulas": []}])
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

        let cut = run(
            &tool,
            &c,
            json!({"path": path.to_string_lossy(), "sheet": "Budget", "max_chars": 1000}),
        )
        .await
        .unwrap();
        assert_eq!(cut["truncated"], true);
        let stopped_at = cut["continue"]["from"].as_u64().unwrap();
        assert_eq!(cut["continue"]["sheet"], "Budget");
        assert!(cut["continue"].get("from_sheet").is_none());
        assert!(stopped_at > 2 && stopped_at < 120, "{stopped_at}");
        assert_eq!(
            cut["sheets"][0]["formulas"].as_array().unwrap().len() as u64,
            stopped_at - 1
        );
        assert!(returned_chars(&cut) <= 1000, "{}", returned_chars(&cut));
        let rest = run(&tool, &c, cut["continue"].clone()).await.unwrap();
        assert_eq!(
            rest["sheets"][0]["formulas"][0]["ref"],
            format!("B{stopped_at}")
        );
        assert!(
            rest["content"]
                .as_str()
                .unwrap()
                .contains(&format!("| {stopped_at} | Item {stopped_at} |"))
        );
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
            assert!(returned_chars(v) <= 2000, "{}", returned_chars(v));
        }
        assert!(all.contains("| 200 | Line item 200 | 200 |"));
        assert!(all.contains("SALARIES SHEET SECRET"));
        assert!(all.contains("Notes here"));
        assert_eq!(all.matches("| 100 | Line item 100 |").count(), 1);
    }

    #[tokio::test]
    async fn a_row_longer_than_the_cap_is_cut_and_the_walk_still_moves() {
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
        assert!(second["content"].as_str().unwrap().ends_with(" […]"));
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
    async fn a_header_row_longer_than_the_cap_is_named_as_itself_and_the_walk_moves() {
        // The second reviewer's survey export: ~600 long column names.
        // The cut header used to blame row 2 and raise the cap one row
        // at a time.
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
        assert!(
            returned_chars(&first) <= 16_000 + 8,
            "{}",
            returned_chars(&first)
        );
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
    async fn a_csv_table_is_as_wide_as_its_widest_sampled_row() {
        // The second reviewer's file: a title line above the real
        // header made a one-column rule over four-column rows.
        let grant = TempDir::new().unwrap();
        let path = testkit::write(
            grant.path(),
            "report.csv",
            b"Quarterly report\nRegion,Q1,Q2,Q3\nEast,1,2,3\nWest,4,5,6,7\n",
        );
        let v = run(
            &ReadDocument::default(),
            &ctx(&grant),
            json!({"path": path.to_string_lossy()}),
        )
        .await
        .unwrap();
        assert_eq!(v["columns"], 4);
        assert_eq!(
            v["content"],
            "| Quarterly report |  |  |  |\n| --- | --- | --- | --- |\n| Region | Q1 | Q2 | Q3 |\n| East | 1 | 2 | 3 |\n| West | 4 | 5 | 6 | 7 |"
        );
        assert_eq!(
            v["warnings"],
            json!(["Some rows have more columns than the header row."])
        );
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
                {"n": 1, "hidden": false, "has_notes": false, "title": "One"},
                {"n": 2, "hidden": false, "has_notes": true, "title": "Two"},
                {"n": 3, "hidden": false, "has_notes": false, "title": "Three"}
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
            json!([{"n": 1, "chars": 13}, {"n": 2, "chars": 13}])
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
        // The readers check the deadline between pages and return with
        // the sentence; no outer wait is involved here.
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
        // The second reviewer's point: the outer wait had been tripled
        // while the message still named the limit.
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
        assert!(returned_chars(&v) <= 1000, "{}", returned_chars(&v));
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
        assert!(returned_chars(&v) <= 16_000);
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
        assert_eq!(v["all_sheets"].as_array().unwrap().len(), 2);
        assert_eq!(v["sheets"].as_array().unwrap().len(), 1);
        assert_eq!(v["sheets"][0]["name"], "Summary");
        assert_eq!(
            v["warnings"],
            json!(["Sheet 'Data' was skipped: the part xl/worksheets/sheet1.xml is over 32 MB."])
        );
        assert!(v["content"].as_str().unwrap().contains("Summary here"));

        // The second reviewer's export: one sheet, too large. That is a
        // refusal, not an empty spreadsheet.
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
