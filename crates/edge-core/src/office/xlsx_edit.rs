//! Targeted changes to a workbook: cells set or cleared, rows appended at
//! the end of a sheet. Only the rows that change are rebuilt; every other
//! byte of the sheet, and every part not named here, is written back as
//! it was. Formulas are checked, never computed: the workbook is marked to
//! recalculate when it is opened, and its calculation chain, which lists
//! the formula cells, is dropped so the program rebuilds it.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::ops::Range;

use roxmltree::Node;

use super::formula::{self, Here, Scope, Verdict};
use super::xlsx::{MAX_COLS, MAX_ROWS, SheetInfo, Workbook, col_letters, parse_ref};
use super::{
    OfficeError, Package, PartChanges, attr, child, children, elements, escape, parse_xml,
    prefix_of, qname, splice, start_tag_end, table_cell,
};

/// The most characters a cell holds, and a formula may run to.
pub const MAX_TEXT_CHARS: usize = 32_767;
pub const MAX_FORMULA_CHARS: usize = 8_192;

/// What a cell is to hold. `Empty` clears it.
#[derive(Debug, Clone, PartialEq)]
pub enum Content {
    Number(String),
    Text(String),
    Bool(bool),
    /// As written, with or without its `=`.
    Formula(String),
    Date {
        y: i64,
        m: u32,
        d: u32,
    },
    Empty,
}

#[derive(Debug, Clone)]
pub struct Change {
    pub sheet: String,
    pub cell: String,
    /// What the cell shows now, or its formula with the `=`.
    pub expect: String,
    pub content: Content,
}

#[derive(Debug, Clone)]
pub struct Append {
    pub sheet: String,
    pub rows: Vec<Vec<Content>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unchecked {
    pub cell: String,
    pub formula: String,
    pub reason: String,
}

#[derive(Debug)]
pub struct Edited {
    pub bytes: Vec<u8>,
    pub cells: usize,
    /// Where each appended block landed: the sheet and its first row.
    pub appended: Vec<(String, u32, usize)>,
    pub unchecked: Vec<Unchecked>,
}

#[derive(Debug)]
pub enum EditError {
    Office(OfficeError),
    /// Nothing was changed; each line says why.
    Refused(Vec<String>),
}

impl From<OfficeError> for EditError {
    fn from(e: OfficeError) -> Self {
        EditError::Office(e)
    }
}

/// A spilling function's classic replacement, for the refusal to name.
fn classic_for(formula: &str) -> &'static str {
    let upper = formula.to_ascii_uppercase();
    if upper.contains("XLOOKUP") {
        "INDEX with MATCH does the same lookup"
    } else {
        "write one formula per cell with the classic functions (SUMIFS, COUNTIFS, INDEX, MATCH, IF) instead"
    }
}

/// Why a formula cannot be written, or its stored text and whether it was
/// checked.
pub fn prepare_formula(
    cell: &str,
    given: &str,
    scope: &Scope,
    here: Here,
) -> Result<(String, Option<Unchecked>), String> {
    let shown = format!("={}", given.trim().trim_start_matches('='));
    if shown.chars().count() > MAX_FORMULA_CHARS {
        return Err(format!(
            "{cell}: the formula is longer than {MAX_FORMULA_CHARS} characters"
        ));
    }
    let checked = formula::check(given, scope, Some(here));
    if checked.spills {
        return Err(format!(
            "{cell}: {shown} uses a function whose result spills into neighboring cells, which this app does not write; {}",
            classic_for(given)
        ));
    }
    match checked.verdict {
        Verdict::Checked => Ok((checked.text, None)),
        Verdict::NotChecked(reason) => Ok((
            checked.text,
            Some(Unchecked {
                cell: cell.to_string(),
                formula: shown,
                reason,
            }),
        )),
        Verdict::Broken(reason) => Err(format!("{cell}: {shown} — {reason}")),
    }
}

/// Characters a cell can hold: XML allows no other control characters.
pub fn check_text(cell: &str, text: &str) -> Result<(), String> {
    if text.chars().count() > MAX_TEXT_CHARS {
        return Err(format!(
            "{cell}: the text is longer than the {MAX_TEXT_CHARS} characters a cell holds"
        ));
    }
    if text
        .chars()
        .any(|c| (c as u32) < 0x20 && !matches!(c, '\t' | '\n' | '\r'))
    {
        return Err(format!(
            "{cell}: the text holds a control character, which a cell cannot hold"
        ));
    }
    Ok(())
}

/// A start tag with one attribute taken out, if it is there.
fn without_attr(tag: &str, name: &str) -> String {
    let bytes = tag.as_bytes();
    let mut quote: Option<u8> = None;
    for (i, &b) in bytes.iter().enumerate() {
        match quote {
            Some(q) if b == q => quote = None,
            Some(_) => {}
            None if b == b'"' || b == b'\'' => quote = Some(b),
            None if b.is_ascii_whitespace() && tag[i + 1..].starts_with(name) => {
                let after = &tag[i + 1 + name.len()..];
                let Some(value) = after.trim_start().strip_prefix('=') else {
                    continue;
                };
                let value = value.trim_start();
                let Some(q) = value.chars().next().filter(|c| *c == '"' || *c == '\'') else {
                    continue;
                };
                let Some(len) = value[1..].find(q) else {
                    continue;
                };
                let end = tag.len() - value.len() + 1 + len + 1;
                return format!("{}{}", &tag[..i], &tag[end..]);
            }
            None => {}
        }
    }
    tag.to_string()
}

fn with_attr(tag: &str, qname: &str, name: &str, value: &str) -> String {
    let tag = without_attr(tag, name);
    let after = 1 + qname.len();
    format!(
        "{} {name}=\"{}\"{}",
        &tag[..after],
        escape(value),
        &tag[after..]
    )
}

struct Existing<'a, 'i> {
    node: Node<'a, 'i>,
    col: u32,
}

struct RowIndex<'a, 'i> {
    node: Node<'a, 'i>,
    r: u32,
    cells: Vec<Existing<'a, 'i>>,
}

/// A cell as it will be written.
enum Next {
    /// A whole new element.
    Xml(String),
    /// The cell is removed.
    Gone,
}

struct SheetEdit<'a> {
    info: &'a SheetInfo,
    changes: Vec<&'a Change>,
    appends: Vec<&'a Append>,
}

/// An Excel Table on a sheet: its range, its header and totals rows.
struct Table {
    part: String,
    text: String,
    name: String,
    area: (u32, u32, u32, u32),
    header_rows: u32,
    totals_rows: u32,
}

fn tables_of(pkg: &mut Package, sheet_part: &str) -> Result<Vec<Table>, OfficeError> {
    let mut out = Vec::new();
    for rel in pkg.rels(sheet_part)? {
        if rel.external || !rel.kind.ends_with("/table") {
            continue;
        }
        let Some(text) = pkg.part(&rel.target)? else {
            continue;
        };
        let (name, area, header_rows, totals_rows) = {
            let doc = parse_xml(&text)?;
            let root = doc.root_element();
            let area = attr(root, "ref").unwrap_or_default();
            let (a, b) = area.split_once(':').unwrap_or((area, area));
            let (Some((c1, r1)), Some((c2, r2))) = (parse_ref(a), parse_ref(b)) else {
                continue;
            };
            let count = |name: &str, default: u32| {
                attr(root, name)
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(default)
            };
            (
                attr(root, "displayName")
                    .or_else(|| attr(root, "name"))
                    .unwrap_or("Table")
                    .to_string(),
                (c1, r1, c2, r2),
                count("headerRowCount", 1),
                count("totalsRowCount", 0),
            )
        };
        out.push(Table {
            part: rel.target,
            text,
            name,
            area,
            header_rows,
            totals_rows,
        });
    }
    Ok(out)
}

/// The workbook's list of cell styles, to which an edit may add: a style
/// that is another one with a different number format.
struct Styles {
    part: String,
    text: String,
    /// The list element's name as written, and where it sits.
    list_name: String,
    list: Range<usize>,
    /// Each style: the number format it shows (none when it says not to
    /// apply one), what it says, and where it sits.
    xfs: Vec<(u32, String, Range<usize>)>,
    added: Vec<String>,
    made: HashMap<(usize, u32), usize>,
}

/// The standard short date format every spreadsheet program knows.
const DATE_FORMAT: u32 = 14;

impl Styles {
    fn load(pkg: &mut Package, main: &str) -> Result<Option<Self>, OfficeError> {
        let dir = main.rsplit_once('/').map(|(d, _)| d).unwrap_or("xl");
        let part = pkg
            .rels(main)?
            .into_iter()
            .find(|r| r.kind.ends_with("/styles"))
            .map(|r| r.target)
            .unwrap_or_else(|| format!("{dir}/styles.xml"));
        let Some(text) = pkg.part(&part)? else {
            return Ok(None);
        };
        let (list_name, list, xfs) = {
            let doc = parse_xml(&text)?;
            let Some(list) = child(doc.root_element(), "cellXfs") else {
                return Ok(None);
            };
            let xfs: Vec<(u32, String, Range<usize>)> = children(list, "xf")
                .map(|xf| {
                    let applies = !matches!(attr(xf, "applyNumberFormat"), Some("0" | "false"));
                    let id = attr(xf, "numFmtId")
                        .and_then(|v| v.parse().ok())
                        .filter(|_| applies)
                        .unwrap_or(0);
                    (id, xf_meaning(&text[xf.range()]), xf.range())
                })
                .collect();
            if xfs.is_empty() {
                return Ok(None);
            }
            (qname(&text, list).to_string(), list.range(), xfs)
        };
        Ok(Some(Self {
            part,
            text,
            list_name,
            list,
            xfs,
            added: Vec::new(),
            made: HashMap::new(),
        }))
    }

    fn index(style: Option<&str>) -> Option<usize> {
        style.and_then(|s| s.parse::<usize>().ok())
    }

    fn number_format(&self, style: Option<&str>) -> u32 {
        match Self::index(style) {
            Some(i) if i < self.xfs.len() => self.xfs[i].0,
            Some(i) => self
                .added
                .get(i - self.xfs.len())
                .and_then(|xf| {
                    let at = xf.find("numFmtId=\"")? + 10;
                    xf[at..].split('"').next()?.parse().ok()
                })
                .unwrap_or(0),
            None => 0,
        }
    }

    /// The index of a style like `base` (the default style when `None`)
    /// but showing numbers in `format`: an existing one that says the
    /// same, otherwise one added to the list.
    fn with_format(&mut self, base: Option<&str>, format: u32) -> String {
        let base = Self::index(base)
            .filter(|i| *i < self.xfs.len())
            .unwrap_or(0);
        if self.xfs[base].0 == format && format != 0 {
            return base.to_string();
        }
        if let Some(i) = self.made.get(&(base, format)) {
            return i.to_string();
        }
        let xf = self.text[self.xfs[base].2.clone()].to_string();
        let q = xf[1..]
            .split(|c: char| c.is_whitespace() || c == '/' || c == '>')
            .next()
            .unwrap_or("xf")
            .to_string();
        let end = start_tag_end(&xf, 0);
        let tag = with_attr(&xf[..end], &q, "applyNumberFormat", "1");
        let tag = with_attr(&tag, &q, "numFmtId", &format.to_string());
        let wanted = format!("{tag}{}", &xf[end..]);
        let meaning = xf_meaning(&wanted);
        let existing = self.xfs.iter().position(|(_, m, _)| *m == meaning);
        let added = || {
            self.added
                .iter()
                .position(|x| xf_meaning(x) == meaning)
                .map(|k| self.xfs.len() + k)
        };
        let index = match existing.or_else(added) {
            Some(i) => i,
            None => {
                self.added.push(wanted);
                self.xfs.len() + self.added.len() - 1
            }
        };
        self.made.insert((base, format), index);
        index.to_string()
    }

    /// The style part with every added style in its list, when any was.
    fn finish(self) -> Option<(String, Vec<u8>)> {
        if self.added.is_empty() {
            return None;
        }
        let q = &self.list_name;
        let count = (self.xfs.len() + self.added.len()).to_string();
        let tag_end = start_tag_end(&self.text, self.list.start);
        let open = with_attr(&self.text[self.list.start..tag_end], q, "count", &count);
        let close = self.list.end - format!("</{q}>").len();
        let text = format!(
            "{}{open}{}{}{}",
            &self.text[..self.list.start],
            &self.text[tag_end..close],
            self.added.concat(),
            &self.text[close..]
        );
        Some((self.part, text.into_bytes()))
    }
}

/// What a style element says, whatever order its attributes come in: two
/// styles that say the same are one. A flag that the style applies its
/// number format is what styles say by default and is left out; one that
/// says it does not is kept, since such a style shows no format.
fn xf_meaning(xf: &str) -> String {
    let end = start_tag_end(xf, 0);
    let tag = xf[..end].trim_end_matches('>').trim_end_matches('/');
    let mut attrs: Vec<String> = Vec::new();
    let mut rest = tag
        .split_once(char::is_whitespace)
        .map(|(_, r)| r)
        .unwrap_or("");
    while let Some(eq) = rest.find('=') {
        let name = rest[..eq].trim();
        let after = rest[eq + 1..].trim_start();
        let Some(q) = after.chars().next().filter(|c| *c == '"' || *c == '\'') else {
            break;
        };
        let Some(close) = after[1..].find(q) else {
            break;
        };
        let value = &after[1..1 + close];
        if name != "applyNumberFormat" || value == "0" || value == "false" {
            attrs.push(format!("{name}={value}"));
        }
        rest = &after[close + 2..];
    }
    attrs.sort();
    format!("{}|{}", attrs.join(" "), &xf[end..])
}

/// The table part with its range, and its filter's, running to `last_row`.
fn extend_table(table: &Table, last_row: u32) -> Result<String, OfficeError> {
    let doc = parse_xml(&table.text)?;
    let root = doc.root_element();
    let (c1, r1, c2, _) = table.area;
    let area = format!("{}{r1}:{}{last_row}", col_letters(c1), col_letters(c2));
    let mut splices = Vec::new();
    for node in std::iter::once(root).chain(child(root, "autoFilter")) {
        let q = qname(&table.text, node);
        let range = node.range();
        let end = start_tag_end(&table.text, range.start);
        let tag = with_attr(&table.text[range.start..end], q, "ref", &area);
        splices.push((range.start..end, tag));
    }
    Ok(splice(&table.text, splices))
}

/// The workbook with `changes` and `appends` made, or every reason it
/// cannot be. With `write` false the checks all run and no file is built:
/// the check before a card.
pub fn apply(
    pkg: &mut Package,
    main: &str,
    changes: &[Change],
    appends: &[Append],
    write: bool,
) -> Result<Edited, EditError> {
    let book = Workbook::open(pkg, main)?;
    let sheet_names: Vec<String> = book.sheets.iter().map(|s| s.name.clone()).collect();
    let scope = Scope {
        sheets: &sheet_names,
        names: &book.names,
    };
    let mut refusals = Vec::new();
    let mut by_sheet: BTreeMap<usize, SheetEdit> = BTreeMap::new();
    let find = |name: &str| {
        book.sheets.iter().find(|s| s.name == name).or_else(|| {
            book.sheets
                .iter()
                .find(|s| s.name.eq_ignore_ascii_case(name))
        })
    };
    for (name, change, append) in changes
        .iter()
        .map(|c| (&c.sheet, Some(c), None))
        .chain(appends.iter().map(|a| (&a.sheet, None, Some(a))))
    {
        let Some(info) = find(name) else {
            refusals.push(format!(
                "there is no sheet named '{name}'; the sheets are: {}",
                sheet_names.join(", ")
            ));
            continue;
        };
        if info.part.is_none() {
            refusals.push(format!("'{}' is a chart sheet and has no cells", info.name));
            continue;
        }
        let entry = by_sheet.entry(info.n).or_insert_with(|| SheetEdit {
            info,
            changes: Vec::new(),
            appends: Vec::new(),
        });
        entry.changes.extend(change);
        entry.appends.extend(append);
    }
    if !refusals.is_empty() {
        return Err(EditError::Refused(refusals));
    }

    let styles = RefCell::new(Styles::load(pkg, main)?);
    let mut parts: PartChanges = Vec::new();
    let mut unchecked = Vec::new();
    let mut cells = 0;
    let mut appended = Vec::new();
    for edit in by_sheet.values() {
        let part = edit.info.part.clone().unwrap_or_default();
        let text = pkg
            .part(&part)?
            .ok_or_else(|| OfficeError::Unreadable(format!("the part {part} is missing")))?;
        let tables = tables_of(pkg, &part)?;
        match edit_sheet(&book, &scope, edit, &text, &tables, &styles, pkg.deadline()) {
            Ok(done) => {
                cells += done.cells;
                unchecked.extend(done.unchecked);
                appended.extend(done.appended);
                parts.push((part, Some(done.text.into_bytes())));
                parts.extend(
                    done.tables
                        .into_iter()
                        .map(|(part, text)| (part, Some(text.into_bytes()))),
                );
            }
            Err(EditError::Refused(r)) => refusals.extend(r),
            Err(e) => return Err(e),
        }
    }
    if !refusals.is_empty() {
        return Err(EditError::Refused(refusals));
    }
    if !write {
        return Ok(Edited {
            bytes: Vec::new(),
            cells,
            appended,
            unchecked,
        });
    }
    if let Some((part, bytes)) = styles.into_inner().and_then(Styles::finish) {
        parts.push((part, Some(bytes)));
    }
    parts.extend(recalculate_on_open(pkg, main)?);
    let bytes = pkg.rewrite(&parts)?;
    Ok(Edited {
        bytes,
        cells,
        appended,
        unchecked,
    })
}

struct SheetDone {
    text: String,
    cells: usize,
    appended: Vec<(String, u32, usize)>,
    unchecked: Vec<Unchecked>,
    /// Table parts whose range grew to take appended rows.
    tables: Vec<(String, String)>,
}

/// How many rows or cells go by between deadline checks.
const CHECK_EVERY: usize = 4096;

fn edit_sheet(
    book: &Workbook,
    scope: &Scope,
    edit: &SheetEdit,
    text: &str,
    tables: &[Table],
    styles: &RefCell<Option<Styles>>,
    deadline: super::Deadline,
) -> Result<SheetDone, EditError> {
    let sheet = &edit.info.name;
    let doc = parse_xml(text)?;
    let root = doc.root_element();
    let Some(data) = child(root, "sheetData") else {
        return Err(EditError::Refused(vec![format!(
            "'{sheet}' has no cell data this tool can change"
        )]));
    };
    let mut rows: Vec<RowIndex> = Vec::new();
    for (i, row) in children(data, "row").enumerate() {
        if i % CHECK_EVERY == 0 {
            deadline.check()?;
        }
        let Some(r) = attr(row, "r").and_then(|v| v.parse::<u32>().ok()) else {
            return Err(EditError::Refused(vec![format!(
                "'{sheet}' was written by a program that numbers its rows by position, which this tool does not change"
            )]));
        };
        let mut next_col = 1;
        let mut cells = Vec::new();
        for c in children(row, "c") {
            let col = attr(c, "r")
                .and_then(parse_ref)
                .map(|(col, _)| col)
                .unwrap_or(next_col);
            next_col = col.saturating_add(1);
            cells.push(Existing { node: c, col });
        }
        rows.push(RowIndex {
            node: row,
            r,
            cells,
        });
    }
    let row_at: HashMap<u32, usize> = rows.iter().enumerate().map(|(i, row)| (row.r, i)).collect();
    let mut cells_at: HashMap<(u32, u32), Node> = HashMap::new();
    let mut by_column: HashMap<u32, Vec<(u32, Node)>> = HashMap::new();
    for row in &rows {
        for c in &row.cells {
            cells_at.insert((c.col, row.r), c.node);
            by_column.entry(c.col).or_default().push((row.r, c.node));
        }
    }
    for column in by_column.values_mut() {
        column.sort_by_key(|(r, _)| *r);
    }
    let cell_at = |col: u32, r: u32| -> Option<Node> { cells_at.get(&(col, r)).copied() };
    let above = |col: u32, r: u32| -> Option<(u32, Node)> {
        let column = by_column.get(&col)?;
        let at = column.partition_point(|(row, _)| *row < r);
        at.checked_sub(1).map(|i| column[i])
    };
    let filled = rows
        .iter()
        .filter(|row| {
            row.cells.iter().any(|c| {
                child(c.node, "v").is_some()
                    || child(c.node, "f").is_some()
                    || child(c.node, "is").is_some()
            })
        })
        .map(|row| row.r)
        .max()
        .unwrap_or(0);
    // The look the sheet declares for each column, which a spreadsheet
    // program gives a new cell typed there.
    let declared: Vec<(u32, u32, String)> = child(root, "cols")
        .map(|cols| {
            children(cols, "col")
                .filter_map(|c| {
                    let min = attr(c, "min")?.parse().ok()?;
                    let max = attr(c, "max")?.parse().ok()?;
                    Some((min, max, attr(c, "style")?.to_string()))
                })
                .collect()
        })
        .unwrap_or_default();
    // A list's repeating look: the two cells above, in consecutive rows,
    // sharing one style.
    let repeating = |col: u32, r: u32| -> Option<String> {
        let column = by_column.get(&col)?;
        let at = column.partition_point(|(row, _)| *row < r);
        let (r1, n1) = *column.get(at.checked_sub(1)?)?;
        let (r2, n2) = *column.get(at.checked_sub(2)?)?;
        let style = attr(n1, "s")?;
        (r2 + 1 == r1 && attr(n2, "s") == Some(style)).then(|| style.to_string())
    };
    let mut starts: Vec<(u32, usize)> = rows
        .iter()
        .map(|row| (row.r, row.node.range().start))
        .collect();
    starts.sort_by_key(|(r, _)| *r);

    // Shared formulas: the group's first cell holds the text; the others
    // name the group. Array formulas cover a range from their first cell.
    let mut masters: HashMap<String, (u32, u32, String)> = HashMap::new();
    let mut members: HashMap<String, Vec<(u32, u32)>> = HashMap::new();
    let mut arrays: Vec<(u32, u32, u32, u32)> = Vec::new();
    for row in &rows {
        for c in &row.cells {
            let Some(f) = child(c.node, "f") else {
                continue;
            };
            match attr(f, "t") {
                Some("shared") => {
                    let si = attr(f, "si").unwrap_or_default().to_string();
                    let body = f.text().unwrap_or("").trim();
                    if body.is_empty() {
                        members.entry(si).or_default().push((c.col, row.r));
                    } else {
                        masters.insert(si, (c.col, row.r, body.to_string()));
                    }
                }
                Some("array" | "dataTable") => {
                    let area = attr(f, "ref").unwrap_or_default();
                    let (a, b) = area.split_once(':').unwrap_or((area, area));
                    if let (Some((c1, r1)), Some((c2, r2))) = (parse_ref(a), parse_ref(b)) {
                        arrays.push((c1, r1, c2, r2));
                    }
                }
                _ => {}
            }
        }
    }
    let formula_of = |col: u32, r: u32, node: Node| -> Option<String> {
        let f = child(node, "f")?;
        let body = f.text().unwrap_or("").trim();
        if !body.is_empty() {
            return Some(body.to_string());
        }
        let si = attr(f, "si")?;
        let (mc, mr, text) = masters.get(si)?;
        formula::shift(
            text,
            i64::from(r) - i64::from(*mr),
            i64::from(col) - i64::from(*mc),
        )
    };

    let mut refusals = Vec::new();
    let mut unchecked = Vec::new();
    let mut next: BTreeMap<(u32, u32), Next> = BTreeMap::new();
    let mut prefix = prefix_of(qname(text, data)).to_string();
    if prefix.is_empty() {
        prefix = prefix_of(qname(text, root)).to_string();
    }
    let mut materialize: Vec<String> = Vec::new();

    let plan = |col: u32,
                r: u32,
                content: &Content,
                existing: Option<Node>,
                refusals: &mut Vec<String>,
                unchecked: &mut Vec<Unchecked>|
     -> Option<Next> {
        let reference = format!("{}{r}", col_letters(col));
        let label = format!("{sheet}!{reference}");
        // A number sent in quotes: what the cell holds now, or failing
        // that the cell above it, says whether a number belongs here.
        // Over a number it is the number, since a total skips text
        // without a word; anywhere else it is the text that was sent.
        // A cell that only carries a look says nothing, so it is passed
        // over, here and above. Asked only for text that reads as a number.
        let over_a_number = || {
            existing
                .filter(|n| has_content(*n))
                .or_else(|| {
                    let column = by_column.get(&col)?;
                    let at = column.partition_point(|(row, _)| *row < r);
                    column[..at]
                        .iter()
                        .rev()
                        .map(|(_, n)| *n)
                        .find(|n| has_content(*n))
                })
                .is_some_and(holds_number)
        };
        let settled;
        let content = match content {
            Content::Text(t) if plain_number(t.trim()) && over_a_number() => {
                settled = Content::Number(t.trim().to_string());
                &settled
            }
            Content::Text(t) if dressed_number(t.trim()) && over_a_number() => {
                refusals.push(format!(
                    "{label}: \"{}\" is a number written as text where a number belongs, and totals skip text. Send the number alone, such as 1850 for \"$1,850\" or 0.45 for \"45%\"; the cell keeps its number format",
                    t.trim()
                ));
                return None;
            }
            other => other,
        };
        if *content == Content::Empty {
            return Some(match existing.and_then(|n| attr(n, "s")) {
                Some(s) => Next::Xml(format!(
                    "<{prefix}c r=\"{reference}\" s=\"{}\"/>",
                    escape(s)
                )),
                None => Next::Gone,
            });
        }
        // A cell keeps its own look. A new one takes its list's repeating
        // look, or else the look its column declares, as it would typed
        // there; with neither it is plain. A date always lands as a date:
        // a look that shows none gains the date format of the cell above
        // it, or the standard one.
        let taken: Option<String> = match existing {
            Some(n) => attr(n, "s").map(str::to_string),
            None => repeating(col, r).or_else(|| {
                declared
                    .iter()
                    .find(|(min, max, _)| (*min..=*max).contains(&col))
                    .map(|(_, _, style)| style.clone())
            }),
        };
        let style: Option<String> = {
            let mut styles = styles.borrow_mut();
            match (styles.as_mut(), content) {
                (Some(st), Content::Date { .. })
                    if !book.format_shows_date(st.number_format(taken.as_deref())) =>
                {
                    let format = match above(col, r).filter(|(_, u)| book.shows_date(*u)) {
                        Some((_, u)) => st.number_format(attr(u, "s")),
                        None => DATE_FORMAT,
                    };
                    Some(st.with_format(taken.as_deref(), format))
                }
                _ => taken,
            }
        };
        let as_date = styles.borrow().is_some();
        let s = style
            .map(|s| format!(" s=\"{}\"", escape(&s)))
            .unwrap_or_default();
        let p = &prefix;
        let xml = match content {
            Content::Empty => return Some(Next::Gone),
            Content::Number(n) => format!("<{p}c r=\"{reference}\"{s}><{p}v>{n}</{p}v></{p}c>"),
            Content::Bool(b) => format!(
                "<{p}c r=\"{reference}\"{s} t=\"b\"><{p}v>{}</{p}v></{p}c>",
                u8::from(*b)
            ),
            Content::Text(t) => {
                if let Err(e) = check_text(&label, t) {
                    refusals.push(e);
                    return None;
                }
                format!(
                    "<{p}c r=\"{reference}\"{s} t=\"inlineStr\"><{p}is><{p}t xml:space=\"preserve\">{}</{p}t></{p}is></{p}c>",
                    escape(t)
                )
            }
            Content::Date { y, m, d } => {
                if as_date {
                    format!(
                        "<{p}c r=\"{reference}\"{s}><{p}v>{}</{p}v></{p}c>",
                        book.date_serial(*y, *m, *d)
                    )
                } else {
                    format!(
                        "<{p}c r=\"{reference}\"{s} t=\"inlineStr\"><{p}is><{p}t>{y:04}-{m:02}-{d:02}</{p}t></{p}is></{p}c>"
                    )
                }
            }
            Content::Formula(given) => {
                match prepare_formula(&label, given, scope, Here { sheet, col, row: r }) {
                    Ok((stored, note)) => {
                        unchecked.extend(note);
                        format!(
                            "<{p}c r=\"{reference}\"{s}><{p}f>{}</{p}f></{p}c>",
                            escape(&stored)
                        )
                    }
                    Err(e) => {
                        refusals.push(e);
                        return None;
                    }
                }
            }
        };
        Some(Next::Xml(xml))
    };

    for change in &edit.changes {
        let label = format!("{sheet}!{}", change.cell);
        let Some((col, r)) = parse_ref(change.cell.trim()).filter(|(c, r)| {
            (1..=MAX_COLS).contains(c)
                && (1..=MAX_ROWS).contains(r)
                && change
                    .cell
                    .trim()
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric())
        }) else {
            refusals.push(format!("{label}: not a cell reference like B4"));
            continue;
        };
        if next.contains_key(&(col, r)) {
            refusals.push(format!("{label}: changed twice in one call"));
            continue;
        }
        if let Some((c1, r1, c2, r2)) = arrays
            .iter()
            .find(|(c1, r1, c2, r2)| (*c1..=*c2).contains(&col) && (*r1..=*r2).contains(&r))
            .copied()
        {
            refusals.push(format!(
                "{label} is part of an array formula over {}{r1}:{}{r2}, which a spreadsheet program changes as a whole",
                col_letters(c1),
                col_letters(c2)
            ));
            continue;
        }
        if let Some(t) = tables.iter().find(|t| {
            let (c1, r1, c2, _) = t.area;
            t.header_rows > 0 && r == r1 && (c1..=c2).contains(&col)
        }) {
            refusals.push(format!(
                "{label} is a column name of the table '{}'; renaming a table's column is done in a spreadsheet program",
                t.name
            ));
            continue;
        }
        let existing = cell_at(col, r);
        let shown = existing.map(|n| book.value_of(n)).unwrap_or_default();
        let formula = existing.and_then(|n| formula_of(col, r, n));
        if !expect_matches(&change.expect, &shown, formula.as_deref()) {
            refusals.push(format!(
                "{label} does not hold what you expected: it shows \"{shown}\"{}; read the sheet again and send what is there now",
                formula
                    .as_ref()
                    .map(|f| format!(" from the formula ={f}"))
                    .unwrap_or_default()
            ));
            continue;
        }
        if let Some(f) = existing.and_then(|n| child(n, "f"))
            && attr(f, "t") == Some("shared")
            && !f.text().unwrap_or("").trim().is_empty()
            && let Some(si) = attr(f, "si")
        {
            materialize.push(si.to_string());
        }
        if let Some(n) = plan(
            col,
            r,
            &change.content,
            existing,
            &mut refusals,
            &mut unchecked,
        ) {
            next.insert((col, r), n);
        }
    }

    // A group whose first cell changes: every other cell in it gets its
    // own copy of the formula first, so it computes as before.
    for si in materialize {
        let Some((mc, mr, master)) = masters.get(&si) else {
            continue;
        };
        for (k, (col, r)) in members.get(&si).into_iter().flatten().enumerate() {
            if k % CHECK_EVERY == 0 {
                deadline.check()?;
            }
            if next.contains_key(&(*col, *r)) {
                continue;
            }
            let Some(own) = formula::shift(
                master,
                i64::from(*r) - i64::from(*mr),
                i64::from(*col) - i64::from(*mc),
            ) else {
                refusals.push(format!(
                    "{sheet}!{}{mr}: its formula is copied to other cells and uses syntax this tool cannot copy for them; change it in a spreadsheet program",
                    col_letters(*mc)
                ));
                break;
            };
            let Some(cell) = cell_at(*col, *r) else {
                continue;
            };
            let Some(f) = child(cell, "f") else {
                continue;
            };
            let range = cell.range();
            let fr = f.range();
            let xml = format!(
                "{}<{prefix}f>{}</{prefix}f>{}",
                &text[range.start..fr.start],
                escape(&own),
                &text[fr.end..range.end]
            );
            next.insert((*col, *r), Next::Xml(xml));
        }
    }

    let mut appended = Vec::new();
    let mut last = filled;
    for append in &edit.appends {
        let first = last + 1;
        for (i, row) in append.rows.iter().enumerate() {
            let r = first + i as u32;
            if r > MAX_ROWS {
                refusals.push(format!(
                    "{sheet}: the rows would run past the last row, {MAX_ROWS}"
                ));
                break;
            }
            if row.len() as u32 > MAX_COLS {
                refusals.push(format!("{sheet}: a row is wider than the last column, XFD"));
                break;
            }
            if i % CHECK_EVERY == 0 {
                deadline.check()?;
            }
            for (j, content) in row.iter().enumerate() {
                if *content == Content::Empty {
                    continue;
                }
                let col = j as u32 + 1;
                if next.contains_key(&(col, r)) {
                    refusals.push(format!(
                        "{sheet}!{}{r}: both changed and appended in one call; send the append on its own once the change is in",
                        col_letters(col)
                    ));
                    continue;
                }
                let existing = cell_at(col, r);
                if let Some(n) = plan(col, r, content, existing, &mut refusals, &mut unchecked) {
                    next.insert((col, r), n);
                }
            }
        }
        last = first + append.rows.len() as u32 - 1;
        appended.push((sheet.clone(), first, append.rows.len()));
    }
    // Rows appended below a table that holds the last filled row belong to
    // it when they fall in its columns, as rows typed there would: its
    // range grows to take them. Rows wholly beside it are not its concern.
    // A totals row closes a table, so rows cannot join it from below.
    let mut grown_tables = Vec::new();
    if last > filled {
        let columns: Vec<u32> = edit
            .appends
            .iter()
            .flat_map(|a| a.rows.iter())
            .flat_map(|row| {
                row.iter()
                    .enumerate()
                    .filter(|(_, c)| **c != Content::Empty)
                    .map(|(j, _)| j as u32 + 1)
            })
            .collect();
        for t in tables {
            let (c1, r1, c2, r2) = t.area;
            if !(r1..=r2).contains(&filled) || !columns.iter().any(|c| (c1..=c2).contains(c)) {
                continue;
            }
            let (c1l, c2l) = (col_letters(c1), col_letters(c2));
            if let Some(stray) = columns.iter().find(|c| !(c1..=c2).contains(c)) {
                refusals.push(format!(
                    "'{sheet}': the rows reach into the table '{}' (columns {c1l} to {c2l}) and also into column {}, outside it; send the table's rows with nulls up to column {c1l} and nothing past column {c2l}, and other rows in their own call",
                    t.name,
                    col_letters(*stray)
                ));
            } else if t.totals_rows > 0 {
                refusals.push(format!(
                    "'{sheet}' ends with the table '{}', whose last row is its totals row; rows are added to it in a spreadsheet program",
                    t.name
                ));
            } else if last > r2 {
                grown_tables.push((t.part.clone(), extend_table(t, last)?));
            }
        }
    }
    if !refusals.is_empty() {
        return Err(EditError::Refused(refusals));
    }

    let cells = next.len();
    let mut splices: Vec<(Range<usize>, String)> = Vec::new();
    let mut by_row: BTreeMap<u32, Vec<(u32, Next)>> = BTreeMap::new();
    for ((col, r), n) in next {
        by_row.entry(r).or_default().push((col, n));
    }
    let mut new_rows: BTreeMap<usize, String> = BTreeMap::new();
    let data_end = if data.has_children() || !text[data.range()].trim_end().ends_with("/>") {
        let range = data.range();
        range.end - format!("</{}>", qname(text, data)).len()
    } else {
        usize::MAX
    };
    for (r, mut changed) in by_row {
        changed.sort_by_key(|(col, _)| *col);
        match row_at.get(&r).map(|i| &rows[*i]) {
            Some(row) => {
                splices.push((row.node.range(), rebuild_row(text, row, changed)));
            }
            None => {
                let at = starts
                    .get(starts.partition_point(|(row, _)| *row <= r))
                    .map(|(_, start)| *start)
                    .unwrap_or(data_end);
                let body: String = changed
                    .into_iter()
                    .filter_map(|(_, n)| match n {
                        Next::Xml(x) => Some(x),
                        Next::Gone => None,
                    })
                    .collect();
                if !body.is_empty() {
                    new_rows
                        .entry(at)
                        .or_default()
                        .push_str(&format!("<{prefix}row r=\"{r}\">{body}</{prefix}row>"));
                }
            }
        }
    }
    for (at, rows_text) in new_rows {
        if at == usize::MAX {
            let q = qname(text, data);
            splices.push((data.range(), format!("<{q}>{rows_text}</{q}>")));
        } else {
            splices.push((at..at, rows_text));
        }
    }
    if let Some(dim) = child(root, "dimension") {
        let q = qname(text, dim);
        let area = attr(dim, "ref").unwrap_or("A1");
        let grown = grow(area, &splices_cells(edit, &rows, last));
        splices.push((dim.range(), format!("<{q} ref=\"{grown}\"/>")));
    }
    Ok(SheetDone {
        text: splice(text, splices),
        cells,
        appended,
        unchecked,
        tables: grown_tables,
    })
}

/// The cells a sheet's changes reach, for its size marker.
fn splices_cells(edit: &SheetEdit, rows: &[RowIndex], last: u32) -> Vec<(u32, u32)> {
    let mut out: Vec<(u32, u32)> = edit
        .changes
        .iter()
        .filter_map(|c| parse_ref(c.cell.trim()))
        .collect();
    let widest = edit
        .appends
        .iter()
        .flat_map(|a| a.rows.iter().map(Vec::len))
        .max()
        .unwrap_or(0) as u32;
    if widest > 0 {
        out.push((widest, last));
    }
    if let Some(r) = rows.first() {
        out.push((1, r.r));
    }
    out
}

fn grow(area: &str, cells: &[(u32, u32)]) -> String {
    let (a, b) = area.split_once(':').unwrap_or((area, area));
    let (mut c1, mut r1) = parse_ref(a).unwrap_or((1, 1));
    let (mut c2, mut r2) = parse_ref(b).unwrap_or((c1, r1));
    for &(c, r) in cells {
        c1 = c1.min(c);
        r1 = r1.min(r);
        c2 = c2.max(c);
        r2 = r2.max(r);
    }
    if (c1, r1) == (c2, r2) {
        format!("{}{r1}", col_letters(c1))
    } else {
        format!("{}{r1}:{}{r2}", col_letters(c1), col_letters(c2))
    }
}

fn rebuild_row(text: &str, row: &RowIndex, changed: Vec<(u32, Next)>) -> String {
    let range = row.node.range();
    let q = qname(text, row.node);
    let tag_end = start_tag_end(text, range.start);
    let mut tag = text[range.start..tag_end].to_string();
    let self_closing = tag.ends_with("/>");
    if self_closing {
        tag = format!("{}>", tag[..tag.len() - 2].trim_end());
    }
    let adds_cells = changed
        .iter()
        .any(|(col, _)| !row.cells.iter().any(|c| c.col == *col));
    if adds_cells {
        tag = without_attr(&tag, "spans");
    }
    let mut body: Vec<(u32, String)> = Vec::new();
    for c in &row.cells {
        if changed.iter().any(|(col, _)| *col == c.col) {
            continue;
        }
        let cell_text = &text[c.node.range()];
        let cell_text = if attr(c.node, "r").is_none() {
            let cq = qname(text, c.node);
            let reference = format!("{}{}", col_letters(c.col), row.r);
            let end = start_tag_end(cell_text, 0);
            format!(
                "{}{}",
                with_attr(&cell_text[..end], cq, "r", &reference),
                &cell_text[end..]
            )
        } else {
            cell_text.to_string()
        };
        body.push((c.col, cell_text));
    }
    for (col, n) in changed {
        if let Next::Xml(x) = n {
            body.push((col, x));
        }
    }
    body.sort_by_key(|(col, _)| *col);
    let others: String = elements(row.node)
        .filter(|n| n.tag_name().name() != "c")
        .map(|n| text[n.range()].to_string())
        .collect();
    let cells: String = body.into_iter().map(|(_, x)| x).collect();
    format!("{tag}{cells}{others}</{q}>")
}

/// A cell that holds something: a value, text, or a formula. One with
/// none of these is there only for its look.
fn has_content(cell: Node) -> bool {
    ["v", "is", "f"]
        .iter()
        .any(|name| child(cell, name).is_some())
}

/// A cell whose stored value is a number, typed or computed.
fn holds_number(cell: Node) -> bool {
    matches!(attr(cell, "t"), None | Some("n"))
        && child(cell, "v")
            .and_then(|v| v.text())
            .is_some_and(|v| v.trim().parse::<f64>().is_ok())
}

/// Digits, with one `.` among them at most and no zero in front of a
/// whole part, few enough for a cell to hold exactly.
fn unsigned_number(s: &str) -> bool {
    let (whole, part) = match s.split_once('.') {
        Some((whole, part)) => (whole, Some(part)),
        None => (s, None),
    };
    let digits = |t: &str| !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit());
    digits(whole)
        && part.is_none_or(digits)
        && (whole == "0" || !whole.starts_with('0'))
        && whole.len() + part.map_or(0, str::len) <= 15
}

/// Text that is one plain number and reads only one way: `9.99`, `-3`,
/// `1200`. Not `00123`, which is a code.
fn plain_number(s: &str) -> bool {
    unsigned_number(s.strip_prefix('-').unwrap_or(s))
}

/// A number dressed as a person would write it: a currency sign, commas
/// between thousands, or a percent sign, as in `$1,850` and `45%`. It
/// can read two ways (`1,850` is 1.85 in much of Europe), so it is sent
/// back, not guessed.
fn dressed_number(s: &str) -> bool {
    let s = s.strip_prefix('-').unwrap_or(s);
    let bare = s.trim_start_matches(['$', '€', '£', '¥']);
    let bare = bare.strip_suffix('%').unwrap_or(bare);
    let whole = bare.split_once('.').map_or(bare, |(whole, _)| whole);
    let mut groups = whole.split(',');
    let first = groups.next().unwrap_or_default();
    let grouped =
        !whole.contains(',') || ((1..=3).contains(&first.len()) && groups.all(|g| g.len() == 3));
    let dressed = bare.len() < s.len() || whole.contains(',');
    dressed && grouped && unsigned_number(&bare.replace(',', ""))
}

fn expect_matches(expect: &str, shown: &str, formula: Option<&str>) -> bool {
    let expect = expect.trim();
    // As the cell holds it, or as read_document's grid shows it: line
    // breaks as <br>, pipes escaped.
    if expect == shown.trim() || expect == table_cell(shown).trim() {
        return true;
    }
    if let Some(f) = formula {
        let given = expect.trim_start_matches('=').trim();
        let bare = |s: &str| s.replace(' ', "").to_ascii_uppercase();
        if expect.starts_with('=') && bare(given) == bare(f) {
            return true;
        }
    }
    matches!(
        (expect.parse::<f64>(), shown.trim().parse::<f64>()),
        (Ok(a), Ok(b)) if a == b
    )
}

/// The workbook marked to recalculate on open, and its calculation chain
/// dropped along with its relationship and content-type entry.
fn recalculate_on_open(pkg: &mut Package, main: &str) -> Result<PartChanges, OfficeError> {
    let mut parts = Vec::new();
    let text = pkg
        .part(main)?
        .ok_or_else(|| OfficeError::Unreadable(format!("the part {main} is missing")))?;
    let doc = parse_xml(&text)?;
    let root = doc.root_element();
    let workbook = match child(root, "calcPr") {
        Some(calc) => {
            let q = qname(&text, calc);
            let range = calc.range();
            let end = start_tag_end(&text, range.start);
            let tag = with_attr(&text[range.start..end], q, "fullCalcOnLoad", "1");
            format!("{}{tag}{}", &text[..range.start], &text[end..])
        }
        None => {
            let p = prefix_of(qname(&text, root));
            let after = elements(root)
                .filter(|n| {
                    matches!(
                        n.tag_name().name(),
                        "sheets" | "functionGroups" | "externalReferences" | "definedNames"
                    )
                })
                .map(|n| n.range().end)
                .max()
                .unwrap_or_else(|| start_tag_end(&text, root.range().start));
            format!(
                "{}<{p}calcPr fullCalcOnLoad=\"1\"/>{}",
                &text[..after],
                &text[after..]
            )
        }
    };
    parts.push((main.to_string(), Some(workbook.into_bytes())));

    let rels_part = super::rels_name(main);
    let chain = pkg
        .rels(main)?
        .into_iter()
        .find(|r| r.kind.ends_with("/calcChain"));
    if let Some(chain) = chain {
        parts.push((chain.target.clone(), None));
        if let Some(rels) = pkg.part(&rels_part)? {
            let doc = parse_xml(&rels)?;
            if let Some(node) =
                elements(doc.root_element()).find(|n| attr(*n, "Id") == Some(chain.id.as_str()))
            {
                let r = node.range();
                parts.push((
                    rels_part,
                    Some(format!("{}{}", &rels[..r.start], &rels[r.end..]).into_bytes()),
                ));
            }
        }
        if let Some(types) = pkg.part("[Content_Types].xml")? {
            let doc = parse_xml(&types)?;
            let wanted = format!("/{}", chain.target);
            if let Some(node) = elements(doc.root_element())
                .find(|n| attr(*n, "PartName").is_some_and(|p| p.eq_ignore_ascii_case(&wanted)))
            {
                let r = node.range();
                parts.push((
                    "[Content_Types].xml".into(),
                    Some(format!("{}{}", &types[..r.start], &types[r.end..]).into_bytes()),
                ));
            }
        }
    }
    Ok(parts)
}

#[cfg(test)]
mod tests;
