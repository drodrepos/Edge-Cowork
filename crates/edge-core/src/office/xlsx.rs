//! Excel workbooks: each sheet's cells with the value the file holds and
//! the formula text as saved. Nothing is calculated; a value is what the
//! last program to save the file left in it.

use std::collections::HashMap;

use roxmltree::Node;

use super::{
    OfficeError, Package, Warnings, attr, child, children, elements, parse_xml, rel_id, table_cell,
};

/// True when a picture of the workbook would show formula results that
/// are missing or out of date: its first sheet holds formulas, and either
/// one has no stored result (no spreadsheet program has saved the file)
/// or the workbook is marked to recalculate when opened (a cell was
/// changed since one did). False for a file that cannot be read as a
/// workbook.
pub fn first_sheet_awaits_results(path: &std::path::Path, deadline: super::Deadline) -> bool {
    let read = || -> Result<bool, OfficeError> {
        let mut pkg = Package::open(path, deadline)?;
        let Some((super::Format::Xlsx, main)) = pkg.office_kind()? else {
            return Ok(false);
        };
        let book = Workbook::open(&mut pkg, &main)?;
        let Some(first) = book.sheets.iter().find(|s| !s.hidden && s.part.is_some()) else {
            return Ok(false);
        };
        let Some(sheet) = book
            .sheet(&mut pkg, first, &mut Warnings::default())?
            .cells()
        else {
            return Ok(false);
        };
        let mut formulas = sheet
            .rows
            .iter()
            .flat_map(|row| row.formulas.iter())
            .peekable();
        if formulas.peek().is_none() {
            return Ok(false);
        }
        if formulas.any(|f| !f.stored) {
            return Ok(true);
        }
        let workbook = pkg.part(&main)?.unwrap_or_default();
        let doc = parse_xml(&workbook)?;
        Ok(
            child(doc.root_element(), "calcPr").and_then(|c| attr(c, "fullCalcOnLoad"))
                == Some("1"),
        )
    };
    read().unwrap_or(false)
}

/// Serial dates: the day count Excel stores, shown as a date when the
/// cell's number format says so.
const UNIX_DAYS_TO_1900_SYSTEM: i64 = 25569;
const UNIX_DAYS_TO_1904_SYSTEM: i64 = 24107;

/// Excel's own grid. A reference past it is not a cell, and it is never
/// used as a size.
pub const MAX_COLS: u32 = 16_384;
pub const MAX_ROWS: u32 = 1_048_576;

pub const GRID: &str = "Cells beyond Excel's grid (column XFD, row 1048576) were ignored.";

pub struct Workbook {
    pub sheets: Vec<SheetInfo>,
    /// The workbook's defined names, for the formula checker.
    pub names: Vec<String>,
    pub warnings: Warnings,
    shared: Vec<String>,
    styles: Vec<DateStyle>,
    /// The book's own number formats, by id, as dates or not.
    formats: HashMap<u32, DateStyle>,
    date1904: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SheetInfo {
    pub n: usize,
    pub name: String,
    pub hidden: bool,
    /// `None` for a chart sheet or another kind without cells.
    pub part: Option<String>,
}

/// What reading one sheet produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SheetRead {
    Cells(Sheet),
    NoCells,
    /// Too large to read; the detail says which part and which cap.
    Skipped(String),
}

impl SheetRead {
    pub fn cells(self) -> Option<Sheet> {
        match self {
            SheetRead::Cells(sheet) => Some(sheet),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sheet {
    pub name: String,
    pub rows: Vec<Row>,
    pub max_row: u32,
    pub max_col: u32,
}

/// A row that holds something: its cells with a value, and its formulas.
/// A cell whose formula last evaluated to nothing is still a cell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub r: u32,
    pub cells: Vec<Cell>,
    pub formulas: Vec<Formula>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cell {
    pub col: u32,
    pub reference: String,
    /// What the cell shows: shared text resolved, dates as dates.
    pub value: String,
    /// What the file stores, before any number format: a date's serial,
    /// a time's fraction of a day.
    pub stored: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Formula {
    pub reference: String,
    /// The formula text as saved, without the leading `=`; `None` for a
    /// cell that shares another cell's formula.
    pub formula: Option<String>,
    /// The cell whose formula this one shares, adjusted by Excel for its
    /// own position; the text is not repeated because it would be wrong
    /// for this cell.
    pub shared_with: Option<String>,
    pub value: String,
    /// Whether the file holds a result for the formula at all. A result
    /// can be empty text, as `IF(A2="","",…)` leaves; a file no
    /// spreadsheet program has saved holds none.
    pub stored: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DateStyle {
    No,
    Date,
    Time,
    DateTime,
}

impl Workbook {
    pub fn open(pkg: &mut Package, main_part: &str) -> Result<Self, OfficeError> {
        let text = pkg
            .part(main_part)?
            .ok_or_else(|| OfficeError::Unreadable(format!("the part {main_part} is missing")))?;
        let rels = pkg.rels(main_part)?;
        let by_id: HashMap<&str, &super::Rel> = rels.iter().map(|r| (r.id.as_str(), r)).collect();
        let dir = main_part.rsplit_once('/').map(|(d, _)| d).unwrap_or("xl");
        let mut warnings = Warnings::default();

        let doc = parse_xml(&text)?;
        let root = doc.root_element();
        let date1904 = child(root, "workbookPr")
            .and_then(|p| attr(p, "date1904"))
            .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
        let names = child(root, "definedNames")
            .map(|list| {
                children(list, "definedName")
                    .filter_map(|n| attr(n, "name"))
                    .filter(|n| !n.starts_with("_xlnm."))
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let mut sheets = Vec::new();
        if let Some(list) = child(root, "sheets") {
            for (i, sheet) in children(list, "sheet").enumerate() {
                let name = attr(sheet, "name").unwrap_or("Sheet").to_string();
                let hidden = attr(sheet, "state").is_some_and(|s| s != "visible");
                let target = rel_id(sheet)
                    .and_then(|id| by_id.get(id))
                    .map(|r| r.target.clone());
                let part = match target {
                    Some(t) if t.contains("/worksheets/") || t.starts_with("worksheets/") => {
                        Some(t)
                    }
                    Some(_) => {
                        warnings.note(format!("Sheet '{name}' is a chart sheet and was skipped."));
                        None
                    }
                    None => {
                        warnings.note(format!("Sheet '{name}' has no cells part and was skipped."));
                        None
                    }
                };
                sheets.push(SheetInfo {
                    n: i + 1,
                    name,
                    hidden,
                    part,
                });
            }
        }

        let find = |suffix: &str, fallback: String| {
            rels.iter()
                .find(|r| r.kind.ends_with(suffix))
                .map(|r| r.target.clone())
                .unwrap_or(fallback)
        };
        let shared = match pkg.part(&find("/sharedStrings", format!("{dir}/sharedStrings.xml")))? {
            Some(text) => shared_strings(&text)?,
            None => Vec::new(),
        };
        let (styles, formats) = match pkg.part(&find("/styles", format!("{dir}/styles.xml")))? {
            Some(text) => date_styles(&text)?,
            None => (Vec::new(), HashMap::new()),
        };
        Ok(Self {
            sheets,
            names,
            warnings,
            shared,
            styles,
            formats,
            date1904,
        })
    }

    /// The sheet by name, or by 1-based position when no sheet has that
    /// exact name and the selector is a number.
    pub fn find(&self, selector: &str) -> Option<&SheetInfo> {
        self.sheets.iter().find(|s| s.name == selector).or_else(|| {
            let n: usize = selector.trim().parse().ok()?;
            self.sheets.iter().find(|s| s.n == n)
        })
    }

    /// One sheet's cells, or why there are none: a chart sheet has no
    /// cells, and a sheet too large to read is skipped with the reason
    /// so the rest of the workbook still comes back. The caller decides
    /// what an all-skipped workbook means.
    pub fn sheet(
        &self,
        pkg: &mut Package,
        info: &SheetInfo,
        warnings: &mut Warnings,
    ) -> Result<SheetRead, OfficeError> {
        let Some(part) = &info.part else {
            return Ok(SheetRead::NoCells);
        };
        match self.read_sheet(pkg, info, part, warnings) {
            Err(OfficeError::TooLarge(detail)) => Ok(SheetRead::Skipped(detail)),
            other => other.map(SheetRead::Cells),
        }
    }

    /// What a cell shows, as the reader gives it: shared and inline text
    /// resolved, TRUE and FALSE, and a date where the cell's number format
    /// shows one. The edit tool compares `expect` against the same text.
    pub fn value_of(&self, c: Node) -> String {
        let kind = attr(c, "t").unwrap_or("n");
        let raw = child(c, "v").and_then(|v| v.text()).unwrap_or("");
        match kind {
            "s" => raw
                .parse::<usize>()
                .ok()
                .and_then(|i| self.shared.get(i).cloned())
                .unwrap_or_default(),
            "b" => match raw {
                "1" => "TRUE".to_string(),
                _ => "FALSE".to_string(),
            },
            "inlineStr" => child(c, "is").map(rich_text).unwrap_or_default(),
            "str" | "e" => raw.to_string(),
            _ => number_value(raw, self.style(c), self.date1904),
        }
    }

    fn style(&self, c: Node) -> DateStyle {
        attr(c, "s")
            .and_then(|s| s.parse::<usize>().ok())
            .and_then(|i| self.styles.get(i).copied())
            .unwrap_or(DateStyle::No)
    }

    /// Whether the cell's number format shows a date.
    pub fn shows_date(&self, c: Node) -> bool {
        matches!(self.style(c), DateStyle::Date | DateStyle::DateTime)
    }

    /// Whether the number format with this id shows a date in this book.
    pub fn format_shows_date(&self, id: u32) -> bool {
        matches!(
            self.formats
                .get(&id)
                .copied()
                .unwrap_or_else(|| builtin_format(id)),
            DateStyle::Date | DateStyle::DateTime
        )
    }

    /// The serial a calendar date is stored as in this workbook.
    pub fn date_serial(&self, y: i64, m: u32, d: u32) -> i64 {
        let unix = days_from_civil(y, m, d);
        if self.date1904 {
            unix + UNIX_DAYS_TO_1904_SYSTEM
        } else {
            unix + UNIX_DAYS_TO_1900_SYSTEM
        }
    }

    fn read_sheet(
        &self,
        pkg: &mut Package,
        info: &SheetInfo,
        part: &str,
        warnings: &mut Warnings,
    ) -> Result<Sheet, OfficeError> {
        let text = pkg
            .part(part)?
            .ok_or_else(|| OfficeError::Unreadable(format!("the part {part} is missing")))?;
        let doc = parse_xml(&text)?;
        let mut rows: Vec<Row> = Vec::new();
        let (mut max_row, mut max_col) = (0, 0);
        if let Some(data) = child(doc.root_element(), "sheetData") {
            let mut next_row: u32 = 1;
            for row_node in children(data, "row") {
                let r = attr(row_node, "r")
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(next_row);
                next_row = r.saturating_add(1);
                if r == 0 || r > MAX_ROWS {
                    warnings.note(GRID);
                    continue;
                }
                let mut cells = Vec::new();
                let mut formulas = Vec::new();
                let mut next_col = 1;
                for c in children(row_node, "c") {
                    let (col, reference) = match attr(c, "r").and_then(parse_ref) {
                        Some((col, _)) => (col, attr(c, "r").unwrap_or_default().to_string()),
                        None => (next_col, format!("{}{r}", col_letters(next_col))),
                    };
                    next_col = col.saturating_add(1);
                    if col > MAX_COLS {
                        warnings.note(GRID);
                        continue;
                    }
                    let value = self.value_of(c);
                    let has_formula = if let Some(f) = child(c, "f") {
                        let text = f.text().unwrap_or("").trim();
                        let shared = attr(f, "t") == Some("shared");
                        let si = attr(f, "si").map(str::to_string);
                        // A shared group's master carries the text and
                        // marks the group; the others name the group
                        // and are resolved to the master's reference
                        // once the sheet is read.
                        formulas.push(Formula {
                            reference: reference.clone(),
                            formula: (!text.is_empty()).then(|| text.to_string()),
                            shared_with: match (shared, text.is_empty(), si) {
                                (true, true, Some(si)) => Some(format!("?{si}")),
                                (true, false, Some(si)) => Some(format!("={si}")),
                                _ => None,
                            },
                            value: value.clone(),
                            stored: child(c, "v").is_some(),
                        });
                        true
                    } else {
                        false
                    };
                    if !value.is_empty() || has_formula {
                        max_col = max_col.max(col);
                        cells.push(Cell {
                            col,
                            reference,
                            value,
                            stored: child(c, "v")
                                .and_then(|v| v.text())
                                .unwrap_or("")
                                .to_string(),
                        });
                    }
                }
                if !cells.is_empty() {
                    max_row = max_row.max(r);
                    rows.push(Row { r, cells, formulas });
                }
            }
        }
        // In row order whatever order the file wrote them in: paging and
        // "shown from its first filled row" both read the first row as
        // the lowest.
        rows.sort_by_key(|row| row.r);
        resolve_shared(&mut rows);
        Ok(Sheet {
            name: info.name.clone(),
            rows,
            max_row,
            max_col,
        })
    }
}

/// Shared formulas: the group's master has the text and marks the group
/// with `si`; the others name the master.
fn resolve_shared(rows: &mut [Row]) {
    let masters: HashMap<String, String> = rows
        .iter()
        .flat_map(|row| row.formulas.iter())
        .filter_map(|f| {
            let si = f.shared_with.as_ref()?.strip_prefix('=')?;
            Some((si.to_string(), f.reference.clone()))
        })
        .collect();
    for f in rows.iter_mut().flat_map(|row| row.formulas.iter_mut()) {
        match f.shared_with.take() {
            Some(marker) if marker.starts_with('=') => {}
            Some(marker) => {
                let si = marker.trim_start_matches('?');
                f.shared_with = masters.get(si).cloned();
                if f.shared_with.is_none() {
                    f.formula = Some(String::new());
                }
            }
            None => {}
        }
    }
}

impl Sheet {
    /// The pipe-table header: a blank corner, then the column letters.
    pub fn header_line(&self) -> String {
        let mut cols: Vec<String> = vec![String::new()];
        cols.extend((1..=self.max_col).map(col_letters));
        format!("| {} |\n|{}", cols.join(" | "), " --- |".repeat(cols.len()))
    }

    /// One pipe-table row: the row number, then every column up to the
    /// sheet's width.
    pub fn row_line(&self, row: &Row) -> String {
        let mut cells = vec![String::new(); self.max_col as usize + 1];
        cells[0] = row.r.to_string();
        for c in &row.cells {
            if let Some(slot) = cells.get_mut(c.col as usize) {
                *slot = table_cell(&c.value);
            }
        }
        // A formula no spreadsheet program has computed yet has nothing
        // to show, and an empty cell beside "Total" reads as a total that
        // is missing: the cell shows its formula until it has a result.
        for f in row.formulas.iter().filter(|f| !f.stored) {
            let slot = parse_ref(&f.reference).and_then(|(col, _)| cells.get_mut(col as usize));
            if let (Some(slot), Some(text)) = (slot, &f.formula) {
                *slot = table_cell(&format!("={text}"));
            }
        }
        format!("| {} |", cells.join(" | "))
    }
}

fn shared_strings(text: &str) -> Result<Vec<String>, OfficeError> {
    let doc = parse_xml(text)?;
    Ok(children(doc.root_element(), "si").map(rich_text).collect())
}

/// The text of an `si` or `is`: plain `t`, or the `t` of each run, never
/// the phonetic guide runs.
fn rich_text(node: Node) -> String {
    let mut out = String::new();
    for c in elements(node) {
        match c.tag_name().name() {
            "t" => out.push_str(c.text().unwrap_or("")),
            "r" => {
                if let Some(t) = child(c, "t") {
                    out.push_str(t.text().unwrap_or(""));
                }
            }
            _ => {}
        }
    }
    out
}

/// Per cell style index: does its number format show a date, a time, or
/// both.
type StyleTables = (Vec<DateStyle>, HashMap<u32, DateStyle>);

fn date_styles(text: &str) -> Result<StyleTables, OfficeError> {
    let doc = parse_xml(text)?;
    let root = doc.root_element();
    let custom: HashMap<u32, DateStyle> = child(root, "numFmts")
        .map(|fmts| {
            children(fmts, "numFmt")
                .filter_map(|f| {
                    let id = attr(f, "numFmtId")?.parse().ok()?;
                    Some((id, classify_format(attr(f, "formatCode")?)))
                })
                .collect()
        })
        .unwrap_or_default();
    let styles = child(root, "cellXfs")
        .map(|xfs| {
            children(xfs, "xf")
                .map(|xf| {
                    // A style that says not to apply its number format
                    // shows none.
                    if matches!(attr(xf, "applyNumberFormat"), Some("0" | "false")) {
                        return DateStyle::No;
                    }
                    let id: u32 = attr(xf, "numFmtId")
                        .and_then(|v| v.parse().ok())
                        .unwrap_or(0);
                    custom
                        .get(&id)
                        .copied()
                        .unwrap_or_else(|| builtin_format(id))
                })
                .collect()
        })
        .unwrap_or_default();
    Ok((styles, custom))
}

/// Whether a number format code shows a date.
pub fn code_shows_date(code: &str) -> bool {
    matches!(classify_format(code), DateStyle::Date | DateStyle::DateTime)
}

fn builtin_format(id: u32) -> DateStyle {
    match id {
        14..=17 | 27..=36 | 50..=58 => DateStyle::Date,
        18..=21 | 45..=47 => DateStyle::Time,
        22 => DateStyle::DateTime,
        _ => DateStyle::No,
    }
}

/// A format code shows a date when it has day or year letters, a time
/// when it has hour or second letters; `m` is a month unless a time is
/// present without a date. Quoted text and bracketed conditions do not
/// count.
fn classify_format(code: &str) -> DateStyle {
    let (mut date, mut time, mut month) = (false, false, false);
    let (mut quoted, mut bracket, mut escaped) = (false, false, false);
    for ch in code.chars() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' => escaped = true,
            '"' if !bracket => quoted = !quoted,
            '[' if !quoted => bracket = true,
            ']' if !quoted => bracket = false,
            _ if quoted || bracket => {}
            'y' | 'Y' | 'd' | 'D' => date = true,
            'h' | 'H' | 's' | 'S' => time = true,
            'm' | 'M' => month = true,
            _ => {}
        }
    }
    if month && !time {
        date = true;
    }
    match (date, time) {
        (false, false) => DateStyle::No,
        (true, false) => DateStyle::Date,
        (false, true) => DateStyle::Time,
        (true, true) => DateStyle::DateTime,
    }
}

/// A stored number as a spreadsheet program shows it: to fifteen
/// significant digits. A file holds 93.04 as `93.039999999999992`, the
/// nearest value a computer can store; shown raw, it is a total nobody
/// typed, and one an edit's `expect` of 93.04 does not match. A number
/// already that short is left exactly as stored.
fn shown_number(raw: &str) -> String {
    let mantissa = raw.split(['e', 'E']).next().unwrap_or(raw);
    let digits = mantissa
        .bytes()
        .filter(u8::is_ascii_digit)
        .skip_while(|b| *b == b'0')
        .count();
    if digits <= 15 {
        return raw.to_string();
    }
    raw.parse::<f64>()
        .ok()
        .filter(|n| n.is_finite())
        .and_then(|n| format!("{n:.14e}").parse::<f64>().ok())
        .map_or_else(|| raw.to_string(), |n| n.to_string())
}

fn number_value(raw: &str, style: DateStyle, date1904: bool) -> String {
    if style == DateStyle::No {
        return shown_number(raw);
    }
    let Ok(serial) = raw.parse::<f64>() else {
        return raw.to_string();
    };
    excel_date(serial, date1904, style).unwrap_or_else(|| raw.to_string())
}

/// A serial as a date, a time of day, or both; `None` when the serial is
/// outside what a calendar can show.
fn excel_date(serial: f64, date1904: bool, style: DateStyle) -> Option<String> {
    if !serial.is_finite() || !(0.0..=2_958_465.0).contains(&serial) {
        return None;
    }
    let days = serial.floor() as i64;
    let secs = ((serial - serial.floor()) * 86_400.0).round() as i64;
    let (days, secs) = if secs >= 86_400 {
        (days + 1, 0)
    } else {
        (days, secs)
    };
    let unix_days = if date1904 {
        days - UNIX_DAYS_TO_1904_SYSTEM
    } else if days < 61 {
        // Excel's 1900 calendar has a 29 February that never happened;
        // serials before it sit one day later than the real calendar.
        days - UNIX_DAYS_TO_1900_SYSTEM + 1
    } else {
        days - UNIX_DAYS_TO_1900_SYSTEM
    };
    let (y, m, d) = civil_from_days(unix_days);
    let (hh, mm, ss) = (secs / 3600, (secs % 3600) / 60, secs % 60);
    let time = if ss == 0 {
        format!("{hh:02}:{mm:02}")
    } else {
        format!("{hh:02}:{mm:02}:{ss:02}")
    };
    Some(match style {
        DateStyle::No => return None,
        DateStyle::Date => format!("{y:04}-{m:02}-{d:02}"),
        DateStyle::Time => time,
        DateStyle::DateTime => format!("{y:04}-{m:02}-{d:02} {time}"),
    })
}

/// Days since 1970-01-01 to a calendar date (proleptic Gregorian).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// A calendar date to days since 1970-01-01 (proleptic Gregorian).
pub fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let mp = (u64::from(m) + 9) % 12;
    let doy = (153 * mp + 2) / 5 + u64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe as i64 - 719_468
}

/// "B12" → (2, 12).
pub fn parse_ref(reference: &str) -> Option<(u32, u32)> {
    let letters: String = reference
        .chars()
        .take_while(|c| c.is_ascii_alphabetic())
        .collect();
    let digits = &reference[letters.len()..];
    if letters.is_empty() || digits.is_empty() {
        return None;
    }
    let col = letters.chars().try_fold(0u32, |acc, c| {
        acc.checked_mul(26)?
            .checked_add(c.to_ascii_uppercase() as u32 - 'A' as u32 + 1)
    })?;
    let row = digits.parse().ok()?;
    Some((col, row))
}

/// 1 → "A", 27 → "AA".
pub fn col_letters(mut col: u32) -> String {
    let mut out = Vec::new();
    while col > 0 {
        let rem = (col - 1) % 26;
        out.push((b'A' + rem as u8) as char);
        col = (col - 1) / 26;
    }
    out.iter().rev().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::office::{Deadline, testkit};

    #[test]
    fn references_and_letters_round_trip() {
        assert_eq!(parse_ref("A1"), Some((1, 1)));
        assert_eq!(parse_ref("Z9"), Some((26, 9)));
        assert_eq!(parse_ref("AA10"), Some((27, 10)));
        assert_eq!(parse_ref("10"), None);
        assert_eq!(parse_ref("A"), None);
        assert_eq!(col_letters(1), "A");
        assert_eq!(col_letters(26), "Z");
        assert_eq!(col_letters(27), "AA");
        assert_eq!(col_letters(702), "ZZ");
        assert_eq!(col_letters(703), "AAA");
    }

    #[test]
    fn serial_dates_follow_both_calendars() {
        assert_eq!(
            excel_date(45123.0, false, DateStyle::Date).as_deref(),
            Some("2023-07-16")
        );
        assert_eq!(
            excel_date(1.0, false, DateStyle::Date).as_deref(),
            Some("1900-01-01")
        );
        assert_eq!(
            excel_date(59.0, false, DateStyle::Date).as_deref(),
            Some("1900-02-28")
        );
        assert_eq!(
            excel_date(61.0, false, DateStyle::Date).as_deref(),
            Some("1900-03-01")
        );
        assert_eq!(
            excel_date(0.0, true, DateStyle::Date).as_deref(),
            Some("1904-01-01")
        );
        assert_eq!(
            excel_date(45123.5, false, DateStyle::DateTime).as_deref(),
            Some("2023-07-16 12:00")
        );
        assert_eq!(
            excel_date(0.75, false, DateStyle::Time).as_deref(),
            Some("18:00")
        );
        assert_eq!(
            excel_date(0.000_694_444_444_444_444_4, false, DateStyle::Time).as_deref(),
            Some("00:01")
        );
        assert_eq!(excel_date(-1.0, false, DateStyle::Date), None);
        assert_eq!(excel_date(3_000_000.0, false, DateStyle::Date), None);
    }

    #[test]
    fn format_codes_are_classified_by_their_letters_outside_quotes() {
        assert_eq!(classify_format("General"), DateStyle::No);
        assert_eq!(classify_format("#,##0.00"), DateStyle::No);
        assert_eq!(classify_format("0%"), DateStyle::No);
        assert_eq!(classify_format("yyyy-mm-dd"), DateStyle::Date);
        assert_eq!(classify_format("mmm-yy"), DateStyle::Date);
        assert_eq!(classify_format("h:mm AM/PM"), DateStyle::Time);
        assert_eq!(classify_format("[h]:mm:ss"), DateStyle::Time);
        assert_eq!(classify_format("d/m/yyyy h:mm"), DateStyle::DateTime);
        assert_eq!(classify_format("\"Due on\" 0"), DateStyle::No);
        assert_eq!(classify_format("[$€-2] #,##0.00"), DateStyle::No);
        assert_eq!(classify_format("0.00E+00"), DateStyle::No);
        assert_eq!(builtin_format(14), DateStyle::Date);
        assert_eq!(builtin_format(22), DateStyle::DateTime);
        assert_eq!(builtin_format(46), DateStyle::Time);
        assert_eq!(builtin_format(4), DateStyle::No);
    }

    fn open_book(bytes: &[u8]) -> (tempfile::TempDir, Package, Workbook) {
        let dir = tempfile::TempDir::new().unwrap();
        let path = testkit::write(dir.path(), "t.xlsx", bytes);
        let mut pkg = Package::open(&path, Deadline::none()).unwrap();
        let (format, main) = pkg.office_kind().unwrap().unwrap();
        assert_eq!(format, super::super::Format::Xlsx);
        let book = Workbook::open(&mut pkg, &main).unwrap();
        (dir, pkg, book)
    }

    #[test]
    fn only_a_first_sheet_with_a_formula_missing_its_result_awaits_results() {
        let awaits = |sheets: &[(&str, &str)]| {
            let dir = tempfile::TempDir::new().unwrap();
            let path = testkit::write(dir.path(), "t.xlsx", &testkit::xlsx(sheets, None, None));
            first_sheet_awaits_results(&path, Deadline::none())
        };
        let table = r#"<row r="1"><c r="A1"><v>240</v></c><c r="B1"><v>60</v></c></row>"#;
        let computed =
            r#"<row r="1"><c r="A1"><v>240</v></c><c r="B1"><f>A1*2</f><v>480</v></c></row>"#;
        let unsaved = r#"<row r="1"><c r="A1"><v>240</v></c><c r="B1"><f>A1*2</f></c></row>"#;
        assert!(
            !awaits(&[("Costs", table)]),
            "a plain table has no formulas"
        );
        assert!(
            !awaits(&[("Costs", computed)]),
            "a workbook a spreadsheet program saved holds its results"
        );
        assert!(awaits(&[("Costs", unsaved)]));
        let empty_text =
            r#"<row r="1"><c r="A1" t="str"><f>IF(B1="","",B1*2)</f><v></v></c></row>"#;
        assert!(
            !awaits(&[("Costs", empty_text)]),
            "a stored result that is empty text is still a result"
        );
        assert!(
            !awaits(&[("Costs", table), ("Sums", unsaved)]),
            "the picture is of the first sheet"
        );

        let dir = tempfile::TempDir::new().unwrap();
        let not_a_workbook = testkit::write(dir.path(), "t.xlsx", b"plain text");
        assert!(!first_sheet_awaits_results(
            &not_a_workbook,
            Deadline::none()
        ));
    }

    fn formula<'a>(sheet: &'a Sheet, reference: &str) -> &'a Formula {
        sheet
            .rows
            .iter()
            .flat_map(|row| row.formulas.iter())
            .find(|f| f.reference == reference)
            .unwrap()
    }

    #[test]
    fn cells_carry_cached_values_formula_text_and_shared_formula_pointers() {
        let sheet1 = r#"<row r="1"><c r="A1" t="s"><v>0</v></c><c r="B1" t="s"><v>1</v></c></row>
<row r="2"><c r="A2" t="s"><v>2</v></c><c r="B2"><v>1200</v></c></row>
<row r="3"><c r="A3" t="inlineStr"><is><t>Food</t></is></c><c r="B3"><v>450.5</v></c></row>
<row r="4"><c r="A4" t="str"><f>"Total"&amp;""</f><v>Total</v></c><c r="B4"><f>SUM(B2:B3)</f><v>1650.5</v></c><c r="C4" t="b"><v>1</v></c><c r="D4" t="e"><f>1/0</f><v>#DIV/0!</v></c></row>
<row r="5"><c r="B5"><f t="shared" ref="B5:B6" si="0">B4*2</f><v>3301</v></c></row>
<row r="6"><c r="B6"><f t="shared" si="0"/><v>6602</v></c></row>
<row r="8"><c r="A8" s="1"><v>45123</v></c><c r="B8" s="2"><v>45123.75</v></c><c r="C8" s="0"><v>45123</v></c></row>"#;
        let sheet2 = r#"<row r="1"><c r="A1" t="s"><v>3</v></c></row>"#;
        let shared = r#"<?xml version="1.0"?><sst xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><si><t>Item</t></si><si><t>Cost</t></si><si><r><t>Re</t></r><r><t>nt</t></r><rPh><t>furigana</t></rPh></si><si><t>Second</t></si></sst>"#;
        let styles = r#"<?xml version="1.0"?><styleSheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><numFmts count="1"><numFmt numFmtId="164" formatCode="yyyy-mm-dd h:mm"/></numFmts><cellXfs count="3"><xf numFmtId="0"/><xf numFmtId="14"/><xf numFmtId="164"/></cellXfs></styleSheet>"#;
        let bytes = testkit::xlsx(
            &[("Budget", sheet1), ("Notes", sheet2)],
            Some(shared),
            Some(styles),
        );
        let (_dir, mut pkg, book) = open_book(&bytes);
        assert_eq!(book.sheets.len(), 2);
        assert_eq!(book.find("Notes").map(|s| s.n), Some(2));
        assert_eq!(book.find("2").map(|s| s.name.as_str()), Some("Notes"));
        assert_eq!(book.find("Nope"), None);
        let mut warnings = Warnings::default();
        let sheet = book
            .sheet(&mut pkg, &book.sheets[0], &mut warnings)
            .unwrap()
            .cells()
            .unwrap();
        assert!(warnings.as_slice().is_empty());
        assert_eq!((sheet.max_row, sheet.max_col), (8, 4));
        let cell = |r: &str| {
            sheet
                .rows
                .iter()
                .flat_map(|row| row.cells.iter())
                .find(|c| c.reference == r)
                .map(|c| c.value.clone())
        };
        assert_eq!(cell("A2").as_deref(), Some("Rent"));
        assert_eq!(cell("A3").as_deref(), Some("Food"));
        assert_eq!(cell("B3").as_deref(), Some("450.5"));
        assert_eq!(cell("A4").as_deref(), Some("Total"));
        assert_eq!(cell("C4").as_deref(), Some("TRUE"));
        assert_eq!(cell("D4").as_deref(), Some("#DIV/0!"));
        assert_eq!(cell("A8").as_deref(), Some("2023-07-16"));
        assert_eq!(cell("B8").as_deref(), Some("2023-07-16 18:00"));
        assert_eq!(cell("C8").as_deref(), Some("45123"));
        assert_eq!(formula(&sheet, "B4").formula.as_deref(), Some("SUM(B2:B3)"));
        assert_eq!(formula(&sheet, "B4").value, "1650.5");
        assert_eq!(
            formula(&sheet, "A4").formula.as_deref(),
            Some("\"Total\"&\"\"")
        );
        assert_eq!(formula(&sheet, "B5").formula.as_deref(), Some("B4*2"));
        assert_eq!(formula(&sheet, "B5").shared_with, None);
        assert_eq!(formula(&sheet, "B6").formula, None);
        assert_eq!(formula(&sheet, "B6").shared_with.as_deref(), Some("B5"));
        assert_eq!(formula(&sheet, "B6").value, "6602");
        // Formulas live on their row: no scan of the sheet per row.
        assert_eq!(sheet.rows[3].r, 4);
        assert_eq!(sheet.rows[3].formulas.len(), 3);
        assert_eq!(
            sheet.header_line(),
            "|  | A | B | C | D |\n| --- | --- | --- | --- | --- |"
        );
        assert_eq!(
            sheet.row_line(&sheet.rows[3]),
            "| 4 | Total | 1650.5 | TRUE | #DIV/0! |"
        );
        assert_eq!(sheet.row_line(&sheet.rows[4]), "| 5 |  | 3301 |  |  |");
    }

    #[test]
    fn hidden_and_chart_sheets_are_reported_not_read() {
        let book_xml = r#"<?xml version="1.0"?><workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><workbookPr date1904="1"/><sheets><sheet name="Data" sheetId="1" r:id="rId1"/><sheet name="Old" sheetId="2" state="hidden" r:id="rId2"/><sheet name="Chart" sheetId="3" r:id="rId3"/></sheets></workbook>"#;
        let rels = r#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/><Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="/xl/worksheets/sheet2.xml"/><Relationship Id="rId3" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/chartsheet" Target="chartsheets/sheet1.xml"/></Relationships>"#;
        let sheet = |v: &str| {
            format!(
                r#"<?xml version="1.0"?><worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData><row r="1"><c r="A1" s="1"><v>{v}</v></c></row></sheetData></worksheet>"#
            )
        };
        let styles = r#"<?xml version="1.0"?><styleSheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><cellXfs><xf numFmtId="0"/><xf numFmtId="14"/></cellXfs></styleSheet>"#;
        let bytes = testkit::package(&[
            ("[Content_Types].xml", testkit::CONTENT_TYPES),
            ("_rels/.rels", &testkit::root_rels("xl/workbook.xml")),
            ("xl/workbook.xml", book_xml),
            ("xl/_rels/workbook.xml.rels", rels),
            ("xl/worksheets/sheet1.xml", &sheet("0")),
            ("xl/worksheets/sheet2.xml", &sheet("1")),
            ("xl/chartsheets/sheet1.xml", "<chartsheet/>"),
            ("xl/styles.xml", styles),
        ]);
        let (_dir, mut pkg, book) = open_book(&bytes);
        assert_eq!(
            book.sheets
                .iter()
                .map(|s| (s.name.as_str(), s.hidden, s.part.is_some()))
                .collect::<Vec<_>>(),
            vec![
                ("Data", false, true),
                ("Old", true, true),
                ("Chart", false, false)
            ]
        );
        assert_eq!(
            book.warnings.as_slice(),
            &["Sheet 'Chart' is a chart sheet and was skipped."]
        );
        let mut warnings = Warnings::default();
        assert_eq!(
            book.sheet(&mut pkg, &book.sheets[2], &mut warnings)
                .unwrap(),
            SheetRead::NoCells
        );
        let old = book
            .sheet(&mut pkg, &book.sheets[1], &mut warnings)
            .unwrap()
            .cells()
            .unwrap();
        assert_eq!(old.rows[0].cells[0].value, "1904-01-02");
    }

    /// Live check, 2026-10-10: a total a spreadsheet program saved as
    /// 93.039999999999992 was shown that way, and a model's edit that
    /// expected 93.04 was refused four times.
    #[test]
    fn a_stored_number_is_shown_to_fifteen_digits() {
        assert_eq!(shown_number("93.039999999999992"), "93.04");
        assert_eq!(shown_number("0.30000000000000004"), "0.3");
        assert_eq!(shown_number("-1234.5600000000001"), "-1234.56");
        assert_eq!(shown_number("2.2999999999999998E-2"), "0.023");
        // Short enough already: exactly as the file has it.
        for kept in [
            "1200",
            "450.5",
            "0.1",
            "-3",
            "1.5E-5",
            "123456789012345",
            "0.000123456789012345",
        ] {
            assert_eq!(shown_number(kept), kept);
        }
        assert_eq!(
            shown_number("not a number at all, and long"),
            "not a number at all, and long"
        );
    }

    #[test]
    fn a_row_of_formulas_that_evaluated_to_nothing_is_still_a_row() {
        // The reviewer's sheet: =IF(A5="","",VLOOKUP(...)) cells whose
        // last-saved result was blank vanished, formulas and all.
        let rows = r#"<row r="1"><c r="A1" t="inlineStr"><is><t>Key</t></is></c></row>
<row r="5"><c r="B5" t="str"><f>IF(A5="","",VLOOKUP(A5,D:E,2,0))</f><v></v></c><c r="C5" t="str"><f>IF(A5="","",1)</f></c></row>"#;
        let (_dir, mut pkg, book) = open_book(&testkit::xlsx(&[("Data", rows)], None, None));
        let mut warnings = Warnings::default();
        let sheet = book
            .sheet(&mut pkg, &book.sheets[0], &mut warnings)
            .unwrap()
            .cells()
            .unwrap();
        assert_eq!((sheet.max_row, sheet.max_col), (5, 3));
        assert_eq!(sheet.rows.len(), 2);
        assert_eq!(sheet.rows[1].r, 5);
        assert_eq!(sheet.rows[1].cells.len(), 2);
        assert_eq!(sheet.rows[1].cells[0].value, "");
        assert_eq!(
            formula(&sheet, "B5").formula.as_deref(),
            Some("IF(A5=\"\",\"\",VLOOKUP(A5,D:E,2,0))")
        );
        assert_eq!(formula(&sheet, "C5").value, "");
        // B5 holds a result, an empty one, and shows it; C5 holds none
        // and shows its formula until a spreadsheet program computes it.
        assert_eq!(
            sheet.row_line(&sheet.rows[1]),
            "| 5 |  |  | =IF(A5=\"\",\"\",1) |"
        );
    }

    #[test]
    fn a_reference_past_the_grid_is_ignored_not_used_as_a_size() {
        // The reviewer's cell: r="ZZZZZZ1" made max_col 321 million and
        // the header line a multi-gigabyte allocation.
        let rows = r#"<row r="1"><c r="A1" t="inlineStr"><is><t>near</t></is></c><c r="ZZZZZZ1" t="inlineStr"><is><t>far</t></is></c></row>
<row r="99999999"><c r="A99999999" t="inlineStr"><is><t>deep</t></is></c></row>
<row r="2"><c r="XFD2" t="inlineStr"><is><t>edge</t></is></c></row>"#;
        let (_dir, mut pkg, book) = open_book(&testkit::xlsx(&[("Data", rows)], None, None));
        let mut warnings = Warnings::default();
        let sheet = book
            .sheet(&mut pkg, &book.sheets[0], &mut warnings)
            .unwrap()
            .cells()
            .unwrap();
        assert_eq!((sheet.max_row, sheet.max_col), (2, MAX_COLS));
        assert_eq!(sheet.rows.len(), 2);
        assert_eq!(sheet.rows[0].cells.len(), 1);
        assert_eq!(warnings.as_slice(), &[GRID]);
        // Bounded by the grid, not by the file: the widest possible
        // header is a few hundred kilobytes, never gigabytes.
        let header = sheet.header_line();
        assert!(
            header.ends_with("| XFD |\n") || header.contains("| XFD |\n|"),
            "{}",
            &header[..40]
        );
        assert!(header.len() < 300_000, "{}", header.len());
        assert!(sheet.row_line(&sheet.rows[0]).len() < 100_000);
    }

    #[test]
    fn a_sheet_too_large_to_read_is_skipped_and_the_rest_of_the_workbook_comes_back() {
        // The reviewer's workbook: a 90,000-row sheet inflating past the
        // part cap refused the whole file, small Summary tab and all.
        let padding = " ".repeat((crate::office::MAX_PART_BYTES + 1024) as usize);
        let big =
            format!(r#"<row r="1"><c r="A1" t="inlineStr"><is><t>big</t></is></c></row>{padding}"#);
        let small = r#"<row r="1"><c r="A1" t="inlineStr"><is><t>Summary here</t></is></c></row>"#;
        let (_dir, mut pkg, book) = open_book(&testkit::xlsx(
            &[("Data", &big), ("Summary", small)],
            None,
            None,
        ));
        let mut warnings = Warnings::default();
        assert_eq!(
            book.sheet(&mut pkg, &book.sheets[0], &mut warnings)
                .unwrap(),
            SheetRead::Skipped("the part xl/worksheets/sheet1.xml is over 32 MB".into())
        );
        assert!(warnings.as_slice().is_empty());
        let summary = book
            .sheet(&mut pkg, &book.sheets[1], &mut warnings)
            .unwrap()
            .cells()
            .unwrap();
        assert_eq!(summary.rows[0].cells[0].value, "Summary here");
    }
}
