//! `read_document`: Word, Excel, PowerPoint, PDF, and CSV files as text
//! the model can read, with the structure it needs to talk about them —
//! paragraph numbers, cell references, slide numbers, pages, rows.

use std::path::{Path, PathBuf};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};

use crate::office::docx::{self, Block};
use crate::office::pdf::PdfReader;
use crate::office::pptx::{Deck, Shape, SlideInfo};
use crate::office::xlsx::{Workbook, parse_ref};
use crate::office::{
    Format, OfficeError, Package, Sniff, Warnings, delimited, pipe_row, pipe_rule, sniff,
};
use crate::permission::RiskTier;
use crate::protocol::ToolDef;
use crate::tools::fs::schema;
use crate::tools::{ExecOpts, Tool, ToolCtx, ToolError, display_name, opt_str, opt_u64, req_str};

pub const READ_DOCUMENT: &str = "read_document";

const DEFAULT_MAX_CHARS: usize = 16_000;
const MIN_MAX_CHARS: usize = 1_000;
const MAX_MAX_CHARS: usize = 200_000;

/// How long one read may take before the call gives up. A read that
/// runs past it finishes on its own thread and is thrown away; the
/// model gets a sentence saying so.
pub const READ_TIMEOUT: Duration = Duration::from_secs(30);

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
    slide: Option<usize>,
    page: Option<usize>,
    from: usize,
    max_chars: usize,
    max_chars_given: bool,
}

impl Request {
    /// The arguments a follow-up call needs, with the selector and
    /// starting point filled in.
    fn continue_with(&self, selector: Option<(&str, Value)>, from: usize) -> Value {
        let mut next = json!({"path": self.raw, "from": from});
        if let Some((key, value)) = selector {
            next[key] = value;
        }
        if self.max_chars_given {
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
            description: "Read a document from a working folder: Word (.docx), Excel (.xlsx), PowerPoint (.pptx), PDF, or CSV. The text comes back as markdown in `content`, with the document's structure beside it: numbered paragraphs with their styles and tables for a Word file; each sheet's grid with the values the file holds, plus every formula as it appears in the formula bar, for a spreadsheet — nothing is recalculated, the values are what the last save left; slides with titles, text, and speaker notes for a deck; pages for a PDF; rows for CSV. A long document stops at max_chars with truncated: true and a `continue` object holding the arguments for the next call. Dates in spreadsheets are shown as dates. Use read_file for plain-text files.".into(),
            parameters: schema(
                json!({
                    "path": {"type": "string", "description": "Absolute path inside a working folder"},
                    "sheet": {"type": "string", "description": "Spreadsheets: one sheet by name or 1-based number (default: every sheet)"},
                    "slide": {"type": "integer", "description": "Decks: one slide by 1-based number (default: every slide)"},
                    "page": {"type": "integer", "description": "PDFs: one page by 1-based number (default: every page)"},
                    "from": {"type": "integer", "description": "Start here: a paragraph number (Word), row (spreadsheet or CSV), slide, or page. Copy it from a previous result's `continue`."},
                    "max_chars": {"type": "integer", "description": "Most characters of content to return (default 16000)"}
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
            slide: opt_u64(&args, "slide").map(|n| n as usize),
            page: opt_u64(&args, "page").map(|n| n as usize),
            from: opt_u64(&args, "from").unwrap_or(1).max(1) as usize,
            max_chars: (opt_u64(&args, "max_chars").unwrap_or(DEFAULT_MAX_CHARS as u64) as usize)
                .clamp(MIN_MAX_CHARS, MAX_MAX_CHARS),
            max_chars_given,
        };
        let name = request.name.clone();
        let pdf = ctx.pdf.clone();
        let work = tokio::task::spawn_blocking(move || read_any(&request, pdf.as_ref()));
        match tokio::time::timeout(self.timeout, work).await {
            Ok(Ok(result)) => result,
            Ok(Err(join)) => Err(ToolError::Failed(format!(
                "{name} could not be read: the reader stopped unexpectedly ({join})"
            ))),
            Err(_) => Err(ToolError::Failed(format!(
                "{name} took longer than {} seconds to read and was given up on",
                self.timeout.as_secs()
            ))),
        }
    }
}

fn failed(name: &str, e: OfficeError) -> ToolError {
    ToolError::Failed(format!("{name} {e}"))
}

fn read_any(request: &Request, pdf: &dyn PdfReader) -> Result<Value, ToolError> {
    let head =
        head_bytes(&request.path).map_err(|e| ToolError::Io(format!("{}: {e}", request.raw)))?;
    match sniff(&head) {
        Sniff::Cfb => Err(failed(&request.name, OfficeError::Protected)),
        Sniff::Pdf => read_pdf(request, pdf),
        Sniff::Zip => read_office(request),
        Sniff::Other => {
            let ext = request
                .path
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| e.to_ascii_lowercase());
            match ext.as_deref() {
                Some("csv" | "tsv") => read_csv(request),
                _ => Err(ToolError::Failed(format!(
                    "{} is not a Word, Excel, PowerPoint, PDF, or CSV file this tool can read; for a plain-text file use read_file",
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

/// Counts characters into `content`; says when a piece did not fit.
struct Budget {
    limit: usize,
    used: usize,
    truncated: bool,
}

impl Budget {
    fn new(limit: usize) -> Self {
        Self {
            limit,
            used: 0,
            truncated: false,
        }
    }

    /// Append `piece` after `sep` if it fits; otherwise mark the output
    /// truncated and return false. The first piece always lands, cut to
    /// the limit if it alone is longer, so a read never returns nothing.
    fn take(&mut self, out: &mut String, piece: &str, sep: &str) -> bool {
        let extra = sep.chars().count() + piece.chars().count();
        if self.used + extra > self.limit {
            if self.used == 0 {
                let cut = char_prefix(piece, self.limit);
                out.push_str(cut);
                if cut.len() < piece.len() {
                    out.push_str(" […]");
                    self.truncated = true;
                }
                self.used = self.limit;
                return true;
            }
            self.truncated = true;
            return false;
        }
        out.push_str(sep);
        out.push_str(piece);
        self.used += extra;
        true
    }
}

fn char_prefix(text: &str, chars: usize) -> &str {
    match text.char_indices().nth(chars) {
        Some((i, _)) => &text[..i],
        None => text,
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

fn read_office(request: &Request) -> Result<Value, ToolError> {
    let name = &request.name;
    let mut pkg = Package::open(&request.path).map_err(|e| failed(name, e))?;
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

fn read_docx(request: &Request, pkg: &mut Package, main: &str) -> Result<Value, ToolError> {
    let doc = docx::read(pkg, main).map_err(|e| failed(&request.name, e))?;
    let mut budget = Budget::new(request.max_chars);
    let mut content = String::new();
    let mut paragraphs = Vec::new();
    let mut tables = Vec::new();
    let mut prev: Option<&Block> = None;
    let mut cont = None;
    for block in doc.blocks.iter().filter(|b| b.n() >= request.from) {
        if let Block::Paragraph(p) = block
            && p.text.trim().is_empty()
        {
            continue;
        }
        let sep = prev.map(|p| docx::separator(p, block)).unwrap_or("");
        if !budget.take(&mut content, &block.markdown(), sep) {
            cont = Some(request.continue_with(None, block.n()));
            break;
        }
        match block {
            Block::Paragraph(p) => {
                let mut item = json!({"n": p.n, "text": p.text});
                if let Some(style) = &p.style {
                    item["style"] = json!(style);
                }
                if let Some(level) = p.heading {
                    item["heading"] = json!(level);
                }
                if let Some(list) = p.list {
                    item["list"] = json!({"level": list.level, "ordered": list.ordered});
                }
                paragraphs.push(item);
            }
            Block::Table(t) => tables.push(json!({"n": t.n, "rows": t.rows})),
        }
        prev = Some(block);
    }
    let mut v = base(request, Format::Docx, doc.warnings, &budget, cont);
    v["blocks"] = json!(doc.blocks.len());
    v["paragraphs"] = json!(paragraphs);
    v["tables"] = json!(tables);
    v["content"] = json!(content);
    Ok(v)
}

fn read_xlsx(request: &Request, pkg: &mut Package, main: &str) -> Result<Value, ToolError> {
    let name = &request.name;
    let book = Workbook::open(pkg, main).map_err(|e| failed(name, e))?;
    let all: Vec<Value> = book
        .sheets
        .iter()
        .map(|s| json!({"n": s.n, "name": s.name, "hidden": s.hidden}))
        .collect();
    let selected: Vec<_> = match &request.sheet {
        Some(sel) => vec![book.find(sel).ok_or_else(|| {
            let names: Vec<&str> = book.sheets.iter().map(|s| s.name.as_str()).collect();
            ToolError::Failed(format!(
                "{name} has no sheet named or numbered \"{sel}\"; its sheets are: {}",
                names.join(", ")
            ))
        })?],
        None => book.sheets.iter().collect(),
    };
    let mut warnings = book.warnings.clone();
    let mut budget = Budget::new(request.max_chars);
    let mut content = String::new();
    let mut sheets = Vec::new();
    let mut cont = None;
    'sheets: for info in selected {
        let Some(sheet) = book.sheet(pkg, info).map_err(|e| failed(name, e))? else {
            continue;
        };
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
        if !budget.take(&mut content, &heading, sep) {
            cont = Some(request.continue_with(Some(("sheet", json!(sheet.name))), request.from));
            break;
        }
        let mut formulas = Vec::new();
        let formula_json = |f: &crate::office::xlsx::Formula| {
            let mut v = json!({"ref": f.reference, "value": f.value});
            if let Some(text) = &f.formula {
                v["formula"] = json!(format!("={text}"));
            }
            if let Some(master) = &f.shared_with {
                v["shared_with"] = json!(master);
            }
            v
        };
        for row in sheet.rows.iter().filter(|r| r.r >= request.from as u32) {
            if !budget.take(&mut content, &sheet.row_line(row), "\n") {
                cont =
                    Some(request.continue_with(Some(("sheet", json!(sheet.name))), row.r as usize));
                sheets.push(sheet_json(info, &sheet, formulas));
                break 'sheets;
            }
            formulas.extend(
                sheet
                    .formulas
                    .iter()
                    .filter(|f| parse_ref(&f.reference).is_some_and(|(_, r)| r == row.r))
                    .map(formula_json),
            );
        }
        sheets.push(sheet_json(info, &sheet, formulas));
    }
    if sheets
        .iter()
        .any(|s| s["formulas"].as_array().is_some_and(|f| !f.is_empty()))
    {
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

fn sheet_json(
    info: &crate::office::xlsx::SheetInfo,
    sheet: &crate::office::xlsx::Sheet,
    formulas: Vec<Value>,
) -> Value {
    json!({
        "n": info.n,
        "name": sheet.name,
        "hidden": info.hidden,
        "rows": sheet.max_row,
        "cols": sheet.max_col,
        "formulas": formulas,
    })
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
    let mut budget = Budget::new(request.max_chars);
    let mut content = String::new();
    let mut slides = Vec::new();
    let mut cont = None;
    for info in &infos {
        let slide = deck.slide(pkg, info).map_err(|e| failed(name, e))?;
        let sep = if content.is_empty() { "" } else { "\n\n" };
        if !budget.take(&mut content, &slide.markdown(), sep) {
            cont = Some(request.continue_with(None, slide.n));
            break;
        }
        let shapes: Vec<Value> = slide
            .shapes
            .iter()
            .map(|s| match s {
                Shape::Text { placeholder, lines } => {
                    let mut v = json!({"lines": lines.iter().map(|l| &l.text).collect::<Vec<_>>()});
                    if let Some(p) = placeholder {
                        v["placeholder"] = json!(p);
                    }
                    v
                }
                Shape::Table { rows } => json!({"rows": rows}),
            })
            .collect();
        let mut v = json!({"n": slide.n, "hidden": slide.hidden, "shapes": shapes});
        if let Some(t) = &slide.title {
            v["title"] = json!(t);
        }
        if let Some(n) = &slide.notes {
            v["notes"] = json!(n);
        }
        slides.push(v);
    }
    let mut v = base(request, Format::Pptx, deck.warnings, &budget, cont);
    v["slide_count"] = json!(count);
    v["slides"] = json!(slides);
    v["content"] = json!(content);
    Ok(v)
}

fn read_pdf(request: &Request, pdf: &dyn PdfReader) -> Result<Value, ToolError> {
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
    let mut warnings = Warnings::default();
    let mut budget = Budget::new(request.max_chars);
    let mut content = String::new();
    let mut shown = Vec::new();
    let mut cont = None;
    let mut any_text = false;
    for p in pages {
        let text = doc.page_text(p - 1);
        any_text |= !text.trim().is_empty();
        let piece = format!("## Page {p}\n\n{}", text.trim());
        let sep = if content.is_empty() { "" } else { "\n\n" };
        if !budget.take(&mut content, &piece, sep) {
            cont = Some(request.continue_with(None, p));
            break;
        }
        shown.push(json!({"n": p, "chars": text.chars().count()}));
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

fn read_csv(request: &Request) -> Result<Value, ToolError> {
    let data = delimited::read(&request.path).map_err(|e| failed(&request.name, e))?;
    let header: Vec<String> = data.rows.first().cloned().unwrap_or_default();
    let width = data.rows.iter().map(Vec::len).max().unwrap_or(0);
    let mut budget = Budget::new(request.max_chars);
    let mut content = String::new();
    let mut cont = None;
    let mut shown = 0usize;
    if width > 0 {
        let head = format!("{}\n{}", pipe_row(&header, width), pipe_rule(width));
        budget.take(&mut content, &head, "");
        shown = 1;
    }
    let start = request.from.max(2);
    for (i, row) in data.rows.iter().enumerate().skip(start - 1) {
        if !budget.take(&mut content, &pipe_row(row, width), "\n") {
            cont = Some(request.continue_with(None, i + 1));
            break;
        }
        shown += 1;
    }
    let mut v = base(request, Format::Csv, data.warnings, &budget, cont);
    v["delimiter"] = json!(data.delimiter.to_string());
    v["row_count"] = json!(data.rows.len());
    v["rows_shown"] = json!(shown);
    v["header"] = json!(header);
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

    #[tokio::test]
    async fn a_word_file_comes_back_as_markdown_with_numbered_paragraphs_and_no_digest() {
        let grant = TempDir::new().unwrap();
        let body = r#"<w:p><w:pPr><w:pStyle w:val="Heading1"/></w:pPr><w:r><w:t>Report</w:t></w:r></w:p>
<w:p/>
<w:p><w:r><w:t>Body text.</w:t></w:r></w:p>
<w:tbl><w:tr><w:tc><w:p><w:r><w:t>A</w:t></w:r></w:p></w:tc><w:tc><w:p><w:r><w:t>B</w:t></w:r></w:p></w:tc></w:tr></w:tbl>"#;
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
                {"n": 1, "text": "Report", "style": "heading 1", "heading": 1},
                {"n": 3, "text": "Body text."}
            ])
        );
        assert_eq!(v["tables"], json!([{"n": 4, "rows": [["A", "B"]]}]));
        assert_eq!(
            v["content"],
            "# Report\n\nBody text.\n\n| A | B |\n| --- | --- |"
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
        assert!(shown > 5 && shown < 60, "{shown}");
        let next = &first["continue"];
        assert_eq!(next["path"], path.to_string_lossy().as_ref());
        assert_eq!(next["from"], shown + 1);
        assert_eq!(next["max_chars"], 1000);
        assert!(first["content"].as_str().unwrap().chars().count() <= 1000);

        let second = run(&tool, &c, next.clone()).await.unwrap();
        assert_eq!(second["paragraphs"][0]["n"], shown + 1);
        assert!(
            second["content"]
                .as_str()
                .unwrap()
                .starts_with(&format!("Paragraph number {:02}", shown + 1))
        );
        // Every paragraph is reachable by following `continue`.
        let mut seen = shown;
        let mut args = next.clone();
        loop {
            let v = run(&tool, &c, args).await.unwrap();
            seen += v["paragraphs"].as_array().unwrap().len();
            if v["truncated"] == false {
                break;
            }
            args = v["continue"].clone();
        }
        assert_eq!(seen, 60);
    }

    #[tokio::test]
    async fn one_oversized_paragraph_is_cut_rather_than_returned_whole() {
        let grant = TempDir::new().unwrap();
        let big = "x".repeat(3000);
        let body =
            format!("<w:p><w:r><w:t>{big}</w:t></w:r></w:p><w:p><w:r><w:t>after</w:t></w:r></w:p>");
        let path = testkit::write(grant.path(), "big.docx", &testkit::docx(&body, &[]));
        let v = run(
            &ReadDocument::default(),
            &ctx(&grant),
            json!({"path": path.to_string_lossy(), "max_chars": 1000}),
        )
        .await
        .unwrap();
        let content = v["content"].as_str().unwrap();
        assert!(content.ends_with(" […]"), "{content}");
        assert_eq!(content.chars().count(), 1004);
        assert_eq!(v["truncated"], true);
        assert_eq!(v["continue"]["from"], 2);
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
        assert!(stopped_at > 2 && stopped_at < 120, "{stopped_at}");
        assert_eq!(
            cut["sheets"][0]["formulas"].as_array().unwrap().len() as u64,
            stopped_at - 1
        );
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
        assert_eq!(all["slides"].as_array().unwrap().len(), 3);
        assert_eq!(all["slides"][1]["notes"], "Say hi");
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
        assert_eq!(
            one["slides"],
            json!([{"n": 3, "hidden": false, "shapes": [], "title": "Three"}])
        );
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
                pages: vec![],
                locked: true,
                delay: Duration::ZERO,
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

        let slow = ctx_with(
            &grant,
            Arc::new(FakePdf {
                pages: vec!["x".into()],
                locked: false,
                delay: Duration::from_millis(300),
            }),
        );
        let quick = ReadDocument {
            timeout: Duration::from_millis(50),
        };
        let err = run(&quick, &slow, json!({"path": path.to_string_lossy()}))
            .await
            .unwrap_err();
        assert_eq!(
            message(err),
            "paper.pdf took longer than 0 seconds to read and was given up on"
        );
    }

    #[tokio::test]
    async fn a_csv_keeps_its_header_on_every_continuation() {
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
        assert_eq!(v["header"], json!(["name", "amount"]));
        assert_eq!(v["truncated"], true);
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
            "notes.docx is not a Word, Excel, PowerPoint, PDF, or CSV file this tool can read; for a plain-text file use read_file"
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
}
