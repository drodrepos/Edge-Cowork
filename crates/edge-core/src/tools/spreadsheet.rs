//! `create_xlsx` makes a new workbook from a spec, built by the document
//! engine and checked by the core before it is written. `edit_xlsx`
//! changes cells in an existing workbook in place. Formulas are checked,
//! never computed: the user's spreadsheet program computes them on open.

use std::collections::HashSet;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{Map, Value, json};

use super::{ExecOpts, Tool, ToolCtx, ToolError, ToolRegistry, display_name, opt_str, req_str};
use crate::docengine::DocEngine;
use crate::office::formula::{Here, Scope};
use crate::office::xlsx::{MAX_COLS, MAX_ROWS, Workbook, col_letters, parse_ref};
use crate::office::xlsx_edit::{
    self, Append, Change, Content, EditError, Unchecked, check_text, prepare_formula,
};
use crate::office::{Deadline, Format, OfficeError, Package, attr, child, elements, parse_xml};
use crate::permission::RiskTier;
use crate::protocol::ToolDef;
use crate::tools::fs::schema;

pub const CREATE_XLSX: &str = "create_xlsx";
pub const EDIT_XLSX: &str = "edit_xlsx";

const TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
const MAX_SHEETS: usize = 255;
const MAX_CELLS: usize = 500_000;
/// The format a created date takes when its column's format shows none.
const CREATE_DATE_FORMAT: &str = "yyyy-mm-dd";

const VALUES_NOTE: &str = "Formulas have no values in the file until it is opened in a spreadsheet program, which computes them; until then read_document shows formulas without values. Tell the user this.";
const UNCHECKED_NOTE: &str = "The formulas under unchecked_formulas use syntax the checker does not read; they were written as given. Tell the user which ones could not be verified.";

impl ToolRegistry {
    /// `create_xlsx` with the engine that builds its files. The standard
    /// set carries it without one, so a task read back from its log still
    /// knows what the tool changed.
    pub fn with_docengine(mut self, engine: Arc<dyn DocEngine>) -> Self {
        self.register(Arc::new(CreateXlsx {
            engine: Some(engine),
        }));
        self
    }
}

fn failed(name: &str, e: OfficeError) -> ToolError {
    ToolError::Failed(format!("{name} {e}"))
}

fn refused(lines: Vec<String>) -> ToolError {
    const SHOWN: usize = 20;
    let more = lines.len().saturating_sub(SHOWN);
    let mut text = format!(
        "Nothing was written. Fix these and send the whole call again:\n- {}",
        lines
            .iter()
            .take(SHOWN)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n- ")
    );
    if more > 0 {
        text.push_str(&format!("\n- and {more} more"));
    }
    ToolError::Failed(text)
}

fn unchecked_json(list: &[Unchecked]) -> Value {
    json!(
        list.iter()
            .map(|u| json!({"cell": u.cell, "formula": u.formula, "reason": u.reason}))
            .collect::<Vec<_>>()
    )
}

/// A calendar date written as `2026-01-15`.
fn iso_date(text: &str) -> Option<(i64, u32, u32)> {
    let b = text.as_bytes();
    if b.len() != 10 || b[4] != b'-' || b[7] != b'-' {
        return None;
    }
    let y: i64 = text[..4].parse().ok()?;
    let m: u32 = text[5..7].parse().ok()?;
    let d: u32 = text[8..].parse().ok()?;
    let leap = (y % 4 == 0 && y % 100 != 0) || y % 400 == 0;
    let days = match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => return None,
    };
    ((1900..=9999).contains(&y) && (1..=days).contains(&d)).then_some((y, m, d))
}

/// A cell as the model sent it.
fn content_of(value: &Value, label: &str) -> Result<Content, String> {
    Ok(match value {
        Value::Null => Content::Empty,
        Value::Bool(b) => Content::Bool(*b),
        Value::Number(n) => Content::Number(n.to_string()),
        Value::String(s) if s.is_empty() => Content::Empty,
        Value::String(s) if s.starts_with('=') => Content::Formula(s.clone()),
        Value::String(s) => match iso_date(s) {
            Some((y, m, d)) => Content::Date { y, m, d },
            None => Content::Text(s.clone()),
        },
        _ => {
            return Err(format!(
                "{label}: a cell holds a number, text, true or false, or null"
            ));
        }
    })
}

/// The lock file an office program leaves beside a workbook it has open,
/// if there is one.
fn lock_beside(path: &Path) -> Option<String> {
    let (dir, name) = (path.parent()?, path.file_name()?.to_str()?);
    [format!("~${name}"), format!(".~lock.{name}#")]
        .into_iter()
        .find(|lock| dir.join(lock).exists())
}

fn xlsx_path(ctx: &ToolCtx, raw: &str) -> Result<PathBuf, ToolError> {
    let path = ctx.guard.resolve(raw)?;
    let is_xlsx = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("xlsx"));
    if !is_xlsx {
        return Err(ToolError::InvalidArgs(format!(
            "{} is not an .xlsx file name",
            display_name(raw)
        )));
    }
    Ok(path)
}

// ------------------------------------------------------------- create_xlsx

pub struct CreateXlsx {
    pub engine: Option<Arc<dyn DocEngine>>,
}

fn already_exists(path: &Path, name: &str) -> Option<ToolError> {
    path.symlink_metadata().is_ok().then(|| {
        ToolError::Failed(format!(
            "{name} already exists. create_xlsx makes new files only: choose another name, or use edit_xlsx to change this one."
        ))
    })
}

impl CreateXlsx {
    /// Everything that can be settled before the engine runs: the name, a
    /// file already there, the spec and its formulas, and an engine to run.
    fn prepare(
        &self,
        args: &Value,
        ctx: &ToolCtx,
    ) -> Result<(PathBuf, Planned, Arc<dyn DocEngine>), ToolError> {
        let raw = req_str(args, "path")?;
        let path = xlsx_path(ctx, raw)?;
        if let Some(e) = already_exists(&path, display_name(raw)) {
            return Err(e);
        }
        let planned = plan(args)?;
        let engine = self.engine.clone().ok_or_else(|| {
            ToolError::Failed(
                "Spreadsheets cannot be created here: the document engine is not running.".into(),
            )
        })?;
        Ok((path, planned, engine))
    }
}

/// What a cell must read back as, once the engine has built the file.
#[derive(Debug, Clone, PartialEq)]
enum Expected {
    Number(f64),
    Text(String),
    Bool(bool),
    Date(String, i64),
    Formula(String),
}

struct Planned {
    spec: Value,
    names: Vec<String>,
    expected: Vec<(usize, u32, u32, Expected)>,
    unchecked: Vec<Unchecked>,
    formulas: usize,
    shape: Vec<(String, usize, usize)>,
}

fn check_sheet_name(name: &str, seen: &mut HashSet<String>) -> Result<(), String> {
    let n = name.chars().count();
    if n == 0 || n > 31 {
        return Err(format!("sheet name '{name}': 1 to 31 characters"));
    }
    if name.contains([':', '\\', '/', '?', '*', '[', ']']) {
        return Err(format!(
            "sheet name '{name}': it may not contain : \\ / ? * [ or ]"
        ));
    }
    if name.starts_with('\'') || name.ends_with('\'') {
        return Err(format!(
            "sheet name '{name}': it may not start or end with an apostrophe"
        ));
    }
    if name.eq_ignore_ascii_case("history") {
        return Err(format!(
            "sheet name '{name}': spreadsheet programs reserve it"
        ));
    }
    if !seen.insert(name.to_lowercase()) {
        return Err(format!("sheet name '{name}': two sheets have this name"));
    }
    Ok(())
}

fn column_range(key: &str) -> Option<(u32, u32)> {
    let letters = |s: &str| {
        let s = s.trim();
        (!s.is_empty() && s.len() <= 3 && s.chars().all(|c| c.is_ascii_alphabetic()))
            .then(|| parse_ref(&format!("{s}1")).map(|(c, _)| c))
            .flatten()
            .filter(|c| *c <= MAX_COLS)
    };
    let (a, b) = key.split_once(':').unwrap_or((key, key));
    let (a, b) = (letters(a)?, letters(b)?);
    (a <= b).then_some((a, b))
}

fn plan(args: &Value) -> Result<Planned, ToolError> {
    let sheets = args
        .get("sheets")
        .and_then(Value::as_array)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            ToolError::InvalidArgs("'sheets' (a list of at least one sheet) is required".into())
        })?;
    if sheets.len() > MAX_SHEETS {
        return Err(ToolError::InvalidArgs(format!(
            "at most {MAX_SHEETS} sheets"
        )));
    }
    let mut problems = Vec::new();
    let mut seen = HashSet::new();
    let names: Vec<String> = sheets
        .iter()
        .enumerate()
        .map(|(i, s)| {
            let name = s
                .get("name")
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| format!("Sheet{}", i + 1));
            if let Err(e) = check_sheet_name(&name, &mut seen) {
                problems.push(e);
            }
            name
        })
        .collect();
    let scope_names: Vec<String> = Vec::new();
    let scope = Scope {
        sheets: &names,
        names: &scope_names,
    };
    let mut expected = Vec::new();
    let mut unchecked = Vec::new();
    let mut formulas = 0;
    let mut out_sheets = Vec::new();
    let mut shape = Vec::new();
    let mut total = 0usize;
    for (i, sheet) in sheets.iter().enumerate() {
        let name = &names[i];
        let rows = match sheet.get("rows") {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Array(rows)) => rows.clone(),
            Some(_) => {
                problems.push(format!(
                    "{name}: rows is a list of rows, each a list of cells"
                ));
                continue;
            }
        };
        if rows.len() > MAX_ROWS as usize {
            problems.push(format!("{name}: more than {MAX_ROWS} rows"));
            continue;
        }
        let mut formats = Vec::new();
        match sheet.get("number_formats") {
            None | Some(Value::Null) => {}
            Some(Value::Object(map)) => {
                for (key, format) in map {
                    let (Some((a, b)), Some(format)) = (
                        column_range(key),
                        format.as_str().filter(|f| !f.is_empty() && f.len() <= 255),
                    ) else {
                        problems.push(format!(
                            "{name}: number_formats maps a column (\"B\") or columns (\"B:D\") to a format like \"#,##0.00\""
                        ));
                        continue;
                    };
                    for col in a..=b {
                        if formats.iter().any(|(c, _)| *c == col) {
                            problems.push(format!(
                                "{name}: number_formats gives column {} more than one format",
                                col_letters(col)
                            ));
                            break;
                        }
                        formats.push((col, format.to_string()));
                    }
                }
            }
            Some(_) => problems.push(format!("{name}: number_formats is an object")),
        }
        let mut out_rows = Vec::with_capacity(rows.len());
        let mut width = 0;
        for (r, row) in rows.iter().enumerate() {
            let Some(cells) = row.as_array() else {
                problems.push(format!("{name}: row {} is not a list of cells", r + 1));
                continue;
            };
            if cells.len() > MAX_COLS as usize {
                problems.push(format!("{name}: row {} is wider than column XFD", r + 1));
                continue;
            }
            width = width.max(cells.len());
            total += cells.len();
            let mut out = Vec::with_capacity(cells.len());
            for (c, value) in cells.iter().enumerate() {
                let (col, row_n) = (c as u32 + 1, r as u32 + 1);
                let label = format!("{name}!{}{row_n}", col_letters(col));
                let content = match content_of(value, &label) {
                    Ok(content) => content,
                    Err(e) => {
                        problems.push(e);
                        out.push(Value::Null);
                        continue;
                    }
                };
                let (cell, expect) = match content {
                    Content::Empty => (Value::Null, None),
                    Content::Number(n) => (
                        json!({"t": "n", "v": value}),
                        n.parse::<f64>().ok().map(Expected::Number),
                    ),
                    Content::Bool(b) => (json!({"t": "b", "v": b}), Some(Expected::Bool(b))),
                    Content::Text(t) => {
                        if let Err(e) = check_text(&label, &t) {
                            problems.push(e);
                        }
                        (json!({"t": "s", "v": t}), Some(Expected::Text(t)))
                    }
                    Content::Date { y, m, d } => {
                        let text = format!("{y:04}-{m:02}-{d:02}");
                        // Every date carries the format it shows in: its
                        // column's when that shows dates, otherwise the
                        // standard one, so the builder chooses nothing.
                        let own = formats
                            .iter()
                            .find(|(c, _)| *c == col)
                            .map(|(_, f)| f.as_str())
                            .filter(|f| crate::office::xlsx::code_shows_date(f))
                            .unwrap_or(CREATE_DATE_FORMAT);
                        let serial = crate::office::xlsx::days_from_civil(y, m, d) + 25_569;
                        (
                            json!({"t": "d", "v": text, "f": own}),
                            Some(Expected::Date(text, serial)),
                        )
                    }
                    Content::Formula(given) => match prepare_formula(
                        &label,
                        &given,
                        &scope,
                        Here {
                            sheet: name,
                            col,
                            row: row_n,
                        },
                    ) {
                        Ok((stored, note)) => {
                            formulas += 1;
                            unchecked.extend(note);
                            (
                                json!({"t": "f", "v": stored}),
                                Some(Expected::Formula(stored)),
                            )
                        }
                        Err(e) => {
                            problems.push(e);
                            (Value::Null, None)
                        }
                    },
                };
                if let Some(e) = expect {
                    expected.push((i, row_n, col, e));
                }
                out.push(cell);
            }
            out_rows.push(Value::Array(out));
        }
        let widths = match sheet.get("column_widths") {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Array(w)) => w
                .iter()
                .map(|v| match v {
                    Value::Null => Value::Null,
                    v => match v.as_f64().filter(|w| (0.0..=255.0).contains(w)) {
                        Some(w) => json!(w),
                        None => {
                            problems
                                .push(format!("{name}: a column width is a number from 0 to 255"));
                            Value::Null
                        }
                    },
                })
                .collect(),
            Some(_) => {
                problems.push(format!("{name}: column_widths is a list of numbers"));
                Vec::new()
            }
        };
        let bold: Vec<u64> = match sheet.get("bold_rows") {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Array(rows)) => rows
                .iter()
                .filter_map(|r| {
                    let n = r.as_u64().filter(|n| (1..=u64::from(MAX_ROWS)).contains(n));
                    if n.is_none() {
                        problems.push(format!("{name}: bold_rows holds row numbers from 1"));
                    }
                    n
                })
                .collect(),
            Some(_) => {
                problems.push(format!("{name}: bold_rows is a list of row numbers"));
                Vec::new()
            }
        };
        let freeze = match sheet.get("freeze_rows") {
            None | Some(Value::Null) => 0,
            Some(v) => match v.as_u64().filter(|n| *n <= u64::from(MAX_ROWS)) {
                Some(n) => n,
                None => {
                    problems.push(format!("{name}: freeze_rows is a number of rows"));
                    0
                }
            },
        };
        shape.push((name.clone(), rows.len(), width));
        out_sheets.push(json!({
            "name": name,
            "rows": out_rows,
            "widths": widths,
            "formats": formats
                .iter()
                .map(|(col, format)| json!({"col": col, "format": format}))
                .collect::<Vec<_>>(),
            "bold_rows": bold,
            "freeze_rows": freeze,
        }));
    }
    if total > MAX_CELLS {
        problems.push(format!(
            "the spec holds {total} cells and the limit is {MAX_CELLS}; split the data across files"
        ));
    }
    if !problems.is_empty() {
        return Err(refused(problems));
    }
    Ok(Planned {
        spec: json!({"sheets": out_sheets}),
        names,
        expected,
        unchecked,
        formulas,
        shape,
    })
}

/// The engine's file with its metadata claiming no author and naming no
/// program: the user directed what went into it.
fn without_credit(pkg: &mut Package) -> Result<Vec<u8>, OfficeError> {
    let mut changes = Vec::new();
    if let Some(app) = pkg.part("docProps/app.xml")? {
        let doc = parse_xml(&app)?;
        if let Some(node) =
            elements(doc.root_element()).find(|n| n.tag_name().name() == "Application")
        {
            let r = node.range();
            changes.push((
                "docProps/app.xml".to_string(),
                Some(format!("{}{}", &app[..r.start], &app[r.end..]).into_bytes()),
            ));
        }
    }
    if let Some(core) = pkg.part("docProps/core.xml")? {
        let doc = parse_xml(&core)?;
        let mut spans: Vec<(std::ops::Range<usize>, String)> = elements(doc.root_element())
            .filter(|n| matches!(n.tag_name().name(), "creator" | "lastModifiedBy"))
            .map(|n| {
                let r = n.range();
                let q: String = core[r.start + 1..]
                    .chars()
                    .take_while(|c| !c.is_whitespace() && *c != '>' && *c != '/')
                    .collect();
                (r, format!("<{q}></{q}>"))
            })
            .collect();
        spans.sort_by_key(|span| std::cmp::Reverse(span.0.start));
        let mut text = core.clone();
        for (range, with) in spans {
            text.replace_range(range, &with);
        }
        changes.push(("docProps/core.xml".to_string(), Some(text.into_bytes())));
    }
    pkg.rewrite(&changes)
}

/// Read the finished file back with the core's own reader and hold it to
/// the spec: every sheet in order, every cell, every formula, nothing
/// extra, and the mark that makes the program compute on open.
fn verify(
    path: &Path,
    names: &[String],
    expected: &[(usize, u32, u32, Expected)],
) -> Result<(), String> {
    let mismatch = |what: String| {
        Err(format!(
            "the new file did not come out as specified ({what})"
        ))
    };
    let mut pkg = Package::open(path, Deadline::after(TIMEOUT)).map_err(|e| e.to_string())?;
    let Some((Format::Xlsx, main)) = pkg.office_kind().map_err(|e| e.to_string())? else {
        return mismatch("it is not a workbook".into());
    };
    let book = Workbook::open(&mut pkg, &main).map_err(|e| e.to_string())?;
    let got: Vec<&str> = book.sheets.iter().map(|s| s.name.as_str()).collect();
    if got != names.iter().map(String::as_str).collect::<Vec<_>>() {
        return mismatch(format!("its sheets are {}", got.join(", ")));
    }
    let workbook = pkg
        .part(&main)
        .map_err(|e| e.to_string())?
        .unwrap_or_default();
    let doc = parse_xml(&workbook).map_err(|e| e.to_string())?;
    if child(doc.root_element(), "calcPr").and_then(|c| attr(c, "fullCalcOnLoad")) != Some("1") {
        return mismatch("it is not marked to compute on open".into());
    }
    for (i, info) in book.sheets.iter().enumerate() {
        let mut warnings = crate::office::Warnings::default();
        let sheet = book
            .sheet(&mut pkg, info, &mut warnings)
            .map_err(|e| e.to_string())?
            .cells()
            .ok_or("a sheet has no cells part")?;
        let mut wanted: std::collections::HashMap<(u32, u32), &Expected> = expected
            .iter()
            .filter(|e| e.0 == i)
            .map(|(_, r, c, e)| ((*r, *c), e))
            .collect();
        for row in &sheet.rows {
            for cell in &row.cells {
                let Some(expect) = wanted.remove(&(row.r, cell.col)) else {
                    return mismatch(format!(
                        "{}!{} holds \"{}\"",
                        info.name, cell.reference, cell.value
                    ));
                };
                let formula = row.formulas.iter().find(|f| f.reference == cell.reference);
                let number = cell.stored.parse::<f64>().ok();
                let ok = match expect {
                    Expected::Number(n) => number == Some(*n),
                    Expected::Text(t) => cell.value == *t,
                    Expected::Bool(b) => cell.value == if *b { "TRUE" } else { "FALSE" },
                    Expected::Date(_, serial) => number == Some(*serial as f64),
                    Expected::Formula(f) => {
                        formula.and_then(|x| x.formula.as_deref()) == Some(f.as_str())
                            && cell.value.is_empty()
                    }
                };
                if !ok {
                    return mismatch(format!(
                        "{}!{} holds \"{}\" where {expect:?} was asked for",
                        info.name, cell.reference, cell.value
                    ));
                }
            }
        }
        if let Some(((r, c), e)) = wanted.iter().min_by_key(|(k, _)| **k) {
            return mismatch(format!(
                "{}!{}{r} is missing {e:?}",
                info.name,
                col_letters(*c)
            ));
        }
    }
    Ok(())
}

fn scratch(ctx: &ToolCtx, what: &str) -> Result<PathBuf, ToolError> {
    std::fs::create_dir_all(&ctx.tmp_dir).map_err(|e| ToolError::Io(e.to_string()))?;
    Ok(ctx
        .tmp_dir
        .join(format!("{what}-{}.xlsx", ulid::Ulid::new())))
}

struct Scratch(Vec<PathBuf>);

impl Drop for Scratch {
    fn drop(&mut self) {
        for p in &self.0 {
            let _ = std::fs::remove_file(p);
        }
    }
}

#[async_trait]
impl Tool for CreateXlsx {
    fn name(&self) -> &'static str {
        CREATE_XLSX
    }
    fn tier(&self) -> RiskTier {
        RiskTier::Write
    }
    fn def(&self) -> ToolDef {
        ToolDef {
            name: self.name().into(),
            description: "Create a new Excel workbook (.xlsx) in a working folder. Each sheet has rows of cells starting at A1; a cell is a number, text, true or false, or null for empty. Text starting with = is a formula (commas between arguments); text like 2026-01-15 becomes a date. Every formula is checked before anything is written: one that names a function, sheet, or name that does not exist, or is not a complete formula, refuses the whole call with the reasons. Functions whose results spill into other cells (FILTER, SORT, UNIQUE, XLOOKUP, SEQUENCE and the like) are refused; use the classic ones. Formulas using syntax the checker does not read are written as given and listed under unchecked_formulas: tell the user which. Formulas have no values until the user opens the file in a spreadsheet program, which computes them. Makes new files only; to change an existing workbook use edit_xlsx.".into(),
            parameters: schema(
                json!({
                    "path": {"type": "string", "description": "Absolute path of the new .xlsx file inside a working folder"},
                    "sheets": {"type": "array", "description": "The sheets in order", "items": {"type": "object", "properties": {
                        "name": {"type": "string", "description": "1 to 31 characters, none of : \\ / ? * [ ]"},
                        "rows": {"type": "array", "description": "Rows from row 1, each a list of cells from column A", "items": {"type": "array", "items": {}}},
                        "column_widths": {"type": "array", "description": "Width of each column from A in characters; null keeps the default", "items": {"type": ["number", "null"]}},
                        "number_formats": {"type": "object", "description": "Column letter (\"B\") or range (\"B:D\") to a number format such as \"#,##0.00\", \"0%\", or \"yyyy-mm-dd\"", "additionalProperties": {"type": "string"}},
                        "bold_rows": {"type": "array", "description": "Row numbers shown in bold, such as a header or total row", "items": {"type": "integer"}},
                        "freeze_rows": {"type": "integer", "description": "How many top rows stay in view when scrolling"}
                    }, "required": ["name", "rows"]}}
                }),
                &["path", "sheets"],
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
            "Create {}",
            opt_str(args, "path")
                .map(display_name)
                .unwrap_or("a spreadsheet")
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
        let exists = |path: &Path| already_exists(path, &name);
        let built = engine
            .xlsx_create(&planned.spec)
            .await
            .map_err(|e| ToolError::Failed(format!("{name} was not created: {e}")))?;

        let first = scratch(ctx, "built")?;
        let last = scratch(ctx, "final")?;
        let _cleanup = Scratch(vec![first.clone(), last.clone()]);
        std::fs::write(&first, &built).map_err(|e| ToolError::Io(e.to_string()))?;
        let bytes = tokio::task::spawn_blocking({
            let (first, last) = (first.clone(), last.clone());
            let (names, expected) = (planned.names.clone(), planned.expected.clone());
            move || -> Result<Vec<u8>, String> {
                let mut pkg =
                    Package::open(&first, Deadline::after(TIMEOUT)).map_err(|e| e.to_string())?;
                let bytes = without_credit(&mut pkg).map_err(|e| e.to_string())?;
                std::fs::write(&last, &bytes).map_err(|e| e.to_string())?;
                verify(&last, &names, &expected)?;
                Ok(bytes)
            }
        })
        .await
        .map_err(|e| ToolError::Failed(format!("{name} was not created: {e}")))?
        .map_err(|e| ToolError::Failed(format!("{name} was not created: {e}")))?;

        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| ToolError::Io(e.to_string()))?;
        }
        let mut file = match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                return Err(exists(&path).unwrap_or_else(|| ToolError::Io(e.to_string())));
            }
            Err(e) => return Err(ToolError::Io(format!("{raw}: {e}"))),
        };
        file.write_all(&bytes)
            .and_then(|_| file.sync_all())
            .map_err(|e| ToolError::Io(format!("{raw}: {e}")))?;

        let mut result = json!({
            "path": path.to_string_lossy(),
            "action": "created",
            "sheets": planned.shape.iter().map(|(n, rows, cols)| json!({"name": n, "rows": rows, "cols": cols})).collect::<Vec<_>>(),
            "formulas": planned.formulas,
        });
        if planned.formulas > 0 {
            result["note"] = json!(VALUES_NOTE);
        }
        if !planned.unchecked.is_empty() {
            result["unchecked_formulas"] = unchecked_json(&planned.unchecked);
            result["unchecked_note"] = json!(UNCHECKED_NOTE);
        }
        Ok(result)
    }
}

// --------------------------------------------------------------- edit_xlsx

pub struct EditXlsx;

struct Edits {
    changes: Vec<Change>,
    appends: Vec<Append>,
}

fn text_of(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        Value::Bool(true) => "TRUE".into(),
        Value::Bool(false) => "FALSE".into(),
        other => other.to_string(),
    }
}

fn edits(args: &Value) -> Result<Edits, ToolError> {
    let mut problems = Vec::new();
    let list = |key: &str| -> Result<Vec<Value>, ToolError> {
        match args.get(key) {
            None | Some(Value::Null) => Ok(Vec::new()),
            Some(Value::Array(a)) => Ok(a.clone()),
            Some(_) => Err(ToolError::InvalidArgs(format!("'{key}' is a list"))),
        }
    };
    let (changes_in, appends_in) = (list("changes")?, list("append")?);
    if changes_in.is_empty() && appends_in.is_empty() {
        return Err(ToolError::InvalidArgs(
            "give at least one entry in 'changes' or 'append'".into(),
        ));
    }
    let mut changes = Vec::new();
    for (i, c) in changes_in.iter().enumerate() {
        let obj = c.as_object().cloned().unwrap_or_else(Map::new);
        let sheet = obj.get("sheet").and_then(Value::as_str).unwrap_or_default();
        let cell = obj.get("cell").and_then(Value::as_str).unwrap_or_default();
        if sheet.is_empty() || cell.is_empty() {
            problems.push(format!("change {}: 'sheet' and 'cell' are required", i + 1));
            continue;
        }
        let label = format!("{sheet}!{cell}");
        let Some(expect) = obj.get("expect") else {
            problems.push(format!(
                "{label}: 'expect' is required — what read_document showed in the cell (\"\" if empty)"
            ));
            continue;
        };
        let clear = obj.get("clear").and_then(Value::as_bool).unwrap_or(false);
        let content = match (clear, obj.get("value")) {
            (true, _) => Content::Empty,
            (false, Some(v)) => match content_of(v, &label) {
                Ok(content) => content,
                Err(e) => {
                    problems.push(e);
                    continue;
                }
            },
            (false, None) => {
                problems.push(format!("{label}: give a 'value', or clear: true"));
                continue;
            }
        };
        changes.push(Change {
            sheet: sheet.to_string(),
            cell: cell.to_string(),
            expect: text_of(expect),
            content,
        });
    }
    let mut appends = Vec::new();
    for (i, a) in appends_in.iter().enumerate() {
        let sheet = a.get("sheet").and_then(Value::as_str).unwrap_or_default();
        let rows = a
            .get("rows")
            .and_then(Value::as_array)
            .filter(|r| !r.is_empty());
        let (false, Some(rows)) = (sheet.is_empty(), rows) else {
            problems.push(format!(
                "append {}: 'sheet' and 'rows' (a list of rows, each a list of cells) are required",
                i + 1
            ));
            continue;
        };
        let mut out = Vec::new();
        for (r, row) in rows.iter().enumerate() {
            let Some(cells) = row.as_array() else {
                problems.push(format!(
                    "append to {sheet}: row {} is not a list of cells",
                    r + 1
                ));
                continue;
            };
            let mut contents = Vec::new();
            for value in cells {
                match content_of(value, &format!("append to {sheet}, row {}", r + 1)) {
                    Ok(c) => contents.push(c),
                    Err(e) => problems.push(e),
                }
            }
            out.push(contents);
        }
        appends.push(Append {
            sheet: sheet.to_string(),
            rows: out,
        });
    }
    if !problems.is_empty() {
        return Err(refused(problems));
    }
    Ok(Edits { changes, appends })
}

/// The edited workbook's bytes, made from the file as it is now and not
/// yet written: the dry run before the card and the real run share it.
async fn prepare_edit(
    args: &Value,
    ctx: &ToolCtx,
    write: bool,
) -> Result<(PathBuf, xlsx_edit::Edited), ToolError> {
    let raw = req_str(args, "path")?;
    let name = display_name(raw).to_string();
    let path = xlsx_path(ctx, raw)?;
    let edits = edits(args)?;
    if let Some(lock) = lock_beside(&path) {
        return Err(ToolError::Failed(format!(
            "{name} is open in another program: its lock file, {lock}, is beside it. Ask the user to close it there, then try again. Do not remove the lock file yourself: if the user says the file is not open anywhere, tell them a program that quit unexpectedly left {lock} behind, and that they can remove it."
        )));
    }
    let work_path = path.clone();
    let work_name = name.clone();
    let done = tokio::task::spawn_blocking(move || -> Result<xlsx_edit::Edited, ToolError> {
        let name = work_name;
        let mut pkg =
            Package::open(&work_path, Deadline::after(TIMEOUT)).map_err(|e| failed(&name, e))?;
        let main = match pkg.office_kind().map_err(|e| failed(&name, e))? {
            Some((Format::Xlsx, main)) => main,
            _ => {
                return Err(ToolError::Failed(format!(
                    "{name} is not an Excel workbook this tool can change"
                )));
            }
        };
        match xlsx_edit::apply(&mut pkg, &main, &edits.changes, &edits.appends, write) {
            Ok(done) => Ok(done),
            Err(EditError::Office(e)) => Err(failed(&name, e)),
            Err(EditError::Refused(lines)) => Err(refused(lines)),
        }
    })
    .await
    .map_err(|e| ToolError::Failed(format!("{name} was not changed: {e}")))??;
    Ok((path, done))
}

fn shown(content: &Content) -> String {
    match content {
        Content::Empty => "(cleared)".into(),
        Content::Number(n) => n.clone(),
        Content::Text(t) => format!("\"{t}\""),
        Content::Bool(b) => if *b { "TRUE" } else { "FALSE" }.into(),
        Content::Formula(f) => f.clone(),
        Content::Date { y, m, d } => format!("{y:04}-{m:02}-{d:02}"),
    }
}

#[async_trait]
impl Tool for EditXlsx {
    fn name(&self) -> &'static str {
        EDIT_XLSX
    }
    fn tier(&self) -> RiskTier {
        RiskTier::Write
    }
    fn def(&self) -> ToolDef {
        ToolDef {
            name: self.name().into(),
            description: "Change cells in an existing Excel workbook (.xlsx) in a working folder, keeping everything else in the file as it is: formatting, other cells, charts, and sheets. Read it with read_document first. Each change names the sheet, the cell (like B4), `expect` — what the cell holds now as read_document showed it: its value, or its formula starting with =, or \"\" for an empty cell — and either a new `value` or clear: true. A value is a number, text, true or false; text starting with = is a formula; text like 2026-01-15 becomes a date. `append` adds rows after a sheet's last filled row. If any cell does not hold what you expected, or any formula is broken, nothing is changed and the reasons come back. Functions whose results spill into other cells (FILTER, SORT, UNIQUE, XLOOKUP, SEQUENCE and the like) are refused. Formula values are computed when the user opens the file; until then read_document shows the old values. The file must not be open in another program.".into(),
            parameters: schema(
                json!({
                    "path": {"type": "string", "description": "Absolute path of the .xlsx file inside a working folder"},
                    "changes": {"type": "array", "description": "Cells to set or clear", "items": {"type": "object", "properties": {
                        "sheet": {"type": "string"},
                        "cell": {"type": "string", "description": "Like B4"},
                        "expect": {"description": "What the cell holds now: its value, its formula with =, or \"\" if empty"},
                        "value": {"description": "The new number, text, true/false, or =formula"},
                        "clear": {"type": "boolean", "description": "Empty the cell instead of setting a value"}
                    }, "required": ["sheet", "cell", "expect"]}},
                    "append": {"type": "array", "description": "Rows to add after a sheet's last filled row", "items": {"type": "object", "properties": {
                        "sheet": {"type": "string"},
                        "rows": {"type": "array", "description": "Each a list of cells from column A", "items": {"type": "array", "items": {}}}
                    }, "required": ["sheet", "rows"]}}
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
                .unwrap_or("a spreadsheet")
        )
    }
    /// The changes as the model states them, for the card: each cell with
    /// what it must hold now and what it will hold.
    fn preview(&self, args: &Value) -> Option<String> {
        let path = opt_str(args, "path")?;
        let edits = edits(args).ok()?;
        let mut lines = vec![path.to_string(), String::new()];
        for c in &edits.changes {
            let before = if c.expect.is_empty() {
                "(empty)".to_string()
            } else {
                c.expect.clone()
            };
            lines.push(format!(
                "{}!{}: {before} → {}",
                c.sheet,
                c.cell,
                shown(&c.content)
            ));
        }
        for a in &edits.appends {
            lines.push(format!(
                "Add {} row{} to {}:",
                a.rows.len(),
                if a.rows.len() == 1 { "" } else { "s" },
                a.sheet
            ));
            for row in &a.rows {
                lines.push(format!(
                    "  {}",
                    row.iter()
                        .map(|c| match c {
                            Content::Empty => String::new(),
                            c => shown(c),
                        })
                        .collect::<Vec<_>>()
                        .join(" | ")
                ));
            }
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
        let (path, done) = prepare_edit(&args, ctx, true).await?;
        std::fs::write(&path, &done.bytes).map_err(|e| ToolError::Io(format!("{raw}: {e}")))?;
        let mut result = json!({
            "path": path.to_string_lossy(),
            "applied": done.cells,
            "note": VALUES_NOTE,
        });
        if !done.appended.is_empty() {
            result["appended"] = json!(
                done.appended
                    .iter()
                    .map(|(s, first, n)| json!({"sheet": s, "first_row": first, "rows": n}))
                    .collect::<Vec<_>>()
            );
        }
        if !done.unchecked.is_empty() {
            result["unchecked_formulas"] = unchecked_json(&done.unchecked);
            result["unchecked_note"] = json!(UNCHECKED_NOTE);
        }
        Ok(result)
    }
}

#[cfg(test)]
mod tests;
