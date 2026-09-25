//! Spreadsheet formulas: checked, never computed.
//!
//! [`check`] reads a formula the way the file stores it and gives one of
//! three verdicts: it parses and everything it names exists; it is
//! definitely broken, with the reason; or it uses syntax outside what
//! this module reads, and is written as given and reported as not
//! checked. It also returns the text to store: function names in capitals
//! with the prefix newer functions carry in the file, and cell references
//! in capitals.

use super::xlsx::{MAX_COLS, MAX_ROWS, col_letters};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    Checked,
    NotChecked(String),
    Broken(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Checked {
    pub verdict: Verdict,
    /// What the file stores: no leading `=`.
    pub text: String,
    /// Uses a function whose result spills into neighboring cells.
    pub spills: bool,
}

/// What a formula may name besides cells: the workbook's sheets and its
/// defined names. Both are matched without regard to case.
pub struct Scope<'a> {
    pub sheets: &'a [String],
    pub names: &'a [String],
}

/// The cell a formula is written in: a formula that reaches its own cell
/// is a circular reference, which spreadsheet programs refuse to compute.
#[derive(Debug, Clone, Copy)]
pub struct Here<'a> {
    pub sheet: &'a str,
    pub col: u32,
    pub row: u32,
}

pub fn check(input: &str, scope: &Scope, here: Option<Here>) -> Checked {
    let body = input.trim().strip_prefix('=').unwrap_or(input.trim());
    let tokens = match lex(body) {
        Ok(tokens) => tokens,
        Err(verdict) => {
            return Checked {
                verdict,
                text: body.to_string(),
                spills: false,
            };
        }
    };
    let text = render(body, &tokens, |r| Some(r.clone()));
    let spills = tokens.iter().any(|t| match &t.tok {
        Tok::Func(name) => lookup(name).is_some_and(|f| f.spills),
        _ => false,
    });
    let verdict = judge(body, &tokens, scope);
    let verdict = match here {
        Some(here) if !matches!(verdict, Verdict::Broken(_)) && reaches(&tokens, here) => {
            Verdict::Broken(format!(
                "it includes {}{}, the cell it is in, which makes a circular reference",
                col_letters(here.col),
                here.row
            ))
        }
        _ => verdict,
    };
    Checked {
        verdict,
        text: text.unwrap_or_else(|| body.to_string()),
        spills,
    }
}

/// Whether any reference, alone or as one end of a range, covers `here`.
fn reaches(tokens: &[Token], here: Here) -> bool {
    let on_sheet = |r: &Reference| {
        r.sheet
            .as_deref()
            .is_none_or(|s| s.eq_ignore_ascii_case(here.sheet))
    };
    let within = |a: u32, b: u32, n: u32| (a.min(b)..=a.max(b)).contains(&n);
    // The functions that read only where a reference is, never its value.
    const POSITION_ONLY: &[&str] = &["ROW", "COLUMN", "ROWS", "COLUMNS"];
    let mut calls: Vec<Option<String>> = Vec::new();
    let mut i = 0;
    while i < tokens.len() {
        match &tokens[i].tok {
            Tok::Func(name) => {
                calls.push(Some(bare(name)));
                i += 2;
                continue;
            }
            Tok::Open => calls.push(None),
            Tok::Close => {
                calls.pop();
            }
            _ => {}
        }
        let Tok::Ref(first) = &tokens[i].tok else {
            i += 1;
            continue;
        };
        if let Some(Some(f)) = calls.last()
            && POSITION_ONLY.contains(&f.as_str())
        {
            i += 1;
            continue;
        }
        let range_end = match (tokens.get(i + 1), tokens.get(i + 2)) {
            (
                Some(Token {
                    tok: Tok::Colon, ..
                }),
                Some(Token {
                    tok: Tok::Ref(second),
                    ..
                }),
            ) => Some(second),
            _ => None,
        };
        let covered = on_sheet(first)
            && match (&first.area, range_end.map(|r| &r.area)) {
                (Area::Cell { col: c1, row: r1 }, Some(Area::Cell { col: c2, row: r2 })) => {
                    within(c1.n, c2.n, here.col) && within(r1.n, r2.n, here.row)
                }
                (Area::Cell { col, row }, _) => col.n == here.col && row.n == here.row,
                (Area::Cols(a, b), _) => within(a.n, b.n, here.col),
                (Area::Rows(a, b), _) => within(a.n, b.n, here.row),
            };
        if covered {
            return true;
        }
        i += if range_end.is_some() { 3 } else { 1 };
    }
    false
}

/// The formula as it reads from a cell `rows` down and `cols` across:
/// relative references move, absolute ones stay. `None` when the formula
/// uses syntax this module does not read, or a reference would leave the
/// grid.
pub fn shift(text: &str, rows: i64, cols: i64) -> Option<String> {
    let tokens = lex(text).ok()?;
    render(text, &tokens, |r| r.shifted(rows, cols))
}

fn judge(body: &str, tokens: &[Token], scope: &Scope) -> Verdict {
    if body.is_empty() {
        return Verdict::Broken("the formula is empty".into());
    }
    let mut local_names = false;
    for t in tokens {
        match &t.tok {
            Tok::Func(name) => match lookup(name) {
                Some(f) if f.name == "LET" || f.name == "LAMBDA" => local_names = true,
                Some(_) => {}
                None => {
                    return Verdict::Broken(format!(
                        "{} is not a spreadsheet function",
                        bare(name)
                    ));
                }
            },
            Tok::Ref(r) => {
                if let Some(sheet) = &r.sheet
                    && !scope.sheets.iter().any(|s| s.eq_ignore_ascii_case(sheet))
                {
                    if sheet.contains(':') {
                        return Verdict::NotChecked("a reference across several sheets".into());
                    }
                    return Verdict::Broken(format!("there is no sheet named '{sheet}'"));
                }
                if let Some(reason) = r.off_grid() {
                    return Verdict::Broken(reason);
                }
            }
            Tok::SheetName(_) => {
                return Verdict::NotChecked("a name scoped to one sheet".into());
            }
            _ => {}
        }
    }
    if !local_names {
        for t in tokens {
            if let Tok::Name(name) = &t.tok
                && !scope.names.iter().any(|n| n.eq_ignore_ascii_case(name))
            {
                return Verdict::Broken(format!(
                    "{name} names nothing: it is not a function, a cell, or a named range in this workbook"
                ));
            }
        }
    }
    let mut parser = Parser { tokens, at: 0 };
    let verdict = match parser.expr() {
        Ok(_) if parser.at == tokens.len() => Verdict::Checked,
        Ok(kind) => parser.stray(kind),
        Err(v) => v,
    };
    match verdict {
        Verdict::Checked if local_names => {
            Verdict::NotChecked("LET or LAMBDA, whose names are defined inside the formula".into())
        }
        v => v,
    }
}

// ------------------------------------------------------------------ tokens

#[derive(Debug, Clone, PartialEq)]
enum Tok {
    Num,
    Str,
    Bool,
    Error,
    Ref(Reference),
    Func(String),
    Name(String),
    /// `Sheet1!Name`: a name scoped to one sheet.
    SheetName(String),
    Op(&'static str),
    Colon,
    Percent,
    Open,
    Close,
    Comma,
}

#[derive(Debug, Clone)]
struct Token {
    tok: Tok,
    start: usize,
    end: usize,
    space_before: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Part {
    n: u32,
    fixed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Area {
    Cell { col: Part, row: Part },
    Cols(Part, Part),
    Rows(Part, Part),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Reference {
    sheet: Option<String>,
    /// The sheet prefix as written, `!` included; kept byte for byte.
    prefix: String,
    area: Area,
}

impl Reference {
    fn off_grid(&self) -> Option<String> {
        let col = |p: Part| p.n == 0 || p.n > MAX_COLS;
        let row = |p: Part| p.n == 0 || p.n > MAX_ROWS;
        let bad = match self.area {
            Area::Cell { col: c, row: r } => col(c) || row(r),
            Area::Cols(a, b) => col(a) || col(b),
            Area::Rows(a, b) => row(a) || row(b),
        };
        bad.then(|| {
            format!(
                "{} is outside the grid, which ends at column XFD and row {MAX_ROWS}",
                self.render_area()
            )
        })
    }

    fn render_area(&self) -> String {
        let col = |p: Part| format!("{}{}", if p.fixed { "$" } else { "" }, col_letters(p.n));
        let row = |p: Part| format!("{}{}", if p.fixed { "$" } else { "" }, p.n);
        match self.area {
            Area::Cell { col: c, row: r } => format!("{}{}", col(c), row(r)),
            Area::Cols(a, b) => format!("{}:{}", col(a), col(b)),
            Area::Rows(a, b) => format!("{}:{}", row(a), row(b)),
        }
    }

    fn shifted(&self, rows: i64, cols: i64) -> Option<Reference> {
        let mv = |p: Part, by: i64, max: u32| -> Option<Part> {
            if p.fixed {
                return Some(p);
            }
            let n = i64::from(p.n) + by;
            (1..=i64::from(max)).contains(&n).then_some(Part {
                n: n as u32,
                fixed: false,
            })
        };
        let area = match self.area {
            Area::Cell { col, row } => Area::Cell {
                col: mv(col, cols, MAX_COLS)?,
                row: mv(row, rows, MAX_ROWS)?,
            },
            Area::Cols(a, b) => Area::Cols(mv(a, cols, MAX_COLS)?, mv(b, cols, MAX_COLS)?),
            Area::Rows(a, b) => Area::Rows(mv(a, rows, MAX_ROWS)?, mv(b, rows, MAX_ROWS)?),
        };
        Some(Reference {
            area,
            ..self.clone()
        })
    }
}

fn is_name_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '.' || c == '\\'
}

const ERRORS: &[&str] = &[
    "#NULL!",
    "#DIV/0!",
    "#VALUE!",
    "#REF!",
    "#NAME?",
    "#NUM!",
    "#N/A",
    "#GETTING_DATA",
    "#SPILL!",
    "#CALC!",
    "#FIELD!",
    "#BLOCKED!",
    "#BUSY!",
    "#CONNECT!",
    "#UNKNOWN!",
];

fn lex(src: &str) -> Result<Vec<Token>, Verdict> {
    let mut tokens: Vec<Token> = Vec::new();
    let mut i = 0;
    let mut space = false;
    let mut depth: i64 = 0;
    let not_checked = |what: &str| Err(Verdict::NotChecked(what.to_string()));
    while i < src.len() {
        let rest = &src[i..];
        let c = rest.chars().next().unwrap_or(' ');
        if c.is_whitespace() {
            space = true;
            i += c.len_utf8();
            continue;
        }
        let start = i;
        let tok = match c {
            '"' => {
                let mut j = i + 1;
                loop {
                    match src[j..].find('"') {
                        None => {
                            return Err(Verdict::Broken(
                                "a text value is missing its closing quote".into(),
                            ));
                        }
                        Some(k) if src[j + k + 1..].starts_with('"') => j += k + 2,
                        Some(k) => {
                            i = j + k + 1;
                            break;
                        }
                    }
                }
                Tok::Str
            }
            '#' => {
                let upper = rest.to_ascii_uppercase();
                match ERRORS.iter().find(|e| upper.starts_with(**e)) {
                    Some(e) => {
                        i += e.len();
                        Tok::Error
                    }
                    None if matches!(tokens.last().map(|t| &t.tok), Some(Tok::Ref(_))) => {
                        return not_checked("a spill reference (#)");
                    }
                    None => {
                        return Err(Verdict::Broken(format!(
                            "{} is not a spreadsheet error value",
                            rest.split(|c: char| c.is_whitespace() || ",)".contains(c))
                                .next()
                                .unwrap_or(rest)
                        )));
                    }
                }
            }
            '{' => return not_checked("an array constant ({...})"),
            '[' => return not_checked("a table or external reference ([...])"),
            '@' => return not_checked("the implicit intersection operator (@)"),
            '\'' => {
                let (sheet, after) = quoted_sheet(src, i)?;
                let (tok, end) = after_prefix(src, start, after, Some(sheet))?;
                i = end;
                tok
            }
            '(' => {
                depth += 1;
                i += 1;
                Tok::Open
            }
            ')' => {
                depth -= 1;
                if depth < 0 {
                    return Err(Verdict::Broken(
                        "a closing parenthesis has no opening one".into(),
                    ));
                }
                i += 1;
                Tok::Close
            }
            ',' => {
                i += 1;
                Tok::Comma
            }
            ';' => {
                return Err(Verdict::Broken(
                    "arguments are separated by commas, not semicolons".into(),
                ));
            }
            ':' => {
                i += 1;
                Tok::Colon
            }
            '%' => {
                i += 1;
                Tok::Percent
            }
            '+' | '-' | '*' | '/' | '^' | '&' | '=' | '<' | '>' => {
                let op = [
                    "<>", "<=", ">=", "+", "-", "*", "/", "^", "&", "=", "<", ">",
                ]
                .into_iter()
                .find(|op| rest.starts_with(op))
                .unwrap_or("+");
                i += op.len();
                Tok::Op(op)
            }
            _ if c.is_ascii_digit() || c == '.' || c == '$' || is_name_char(c) => {
                if let Some((area, end)) = area_at(src, i) {
                    i = end;
                    Tok::Ref(Reference {
                        sheet: None,
                        prefix: String::new(),
                        area,
                    })
                } else if c.is_ascii_digit() || c == '.' {
                    i = number_end(src, i).ok_or_else(|| {
                        Verdict::Broken(format!("{} is not a number", word(rest)))
                    })?;
                    Tok::Num
                } else if c == '$' {
                    return Err(Verdict::Broken(format!(
                        "{} is not a cell reference",
                        word(rest)
                    )));
                } else {
                    let end = i + rest
                        .char_indices()
                        .find(|(_, ch)| !is_name_char(*ch))
                        .map(|(k, _)| k)
                        .unwrap_or(rest.len());
                    let name = &src[i..end];
                    if src[end..].starts_with('!') {
                        let (tok, after) =
                            after_prefix(src, start, end + 1, Some(name.to_string()))?;
                        i = after;
                        tok
                    } else if src[end..].starts_with(':')
                        && let Some(k) = src[end + 1..].find('!')
                        && src[end + 1..end + 1 + k].chars().all(is_name_char)
                    {
                        return not_checked("a reference across several sheets");
                    } else {
                        i = end;
                        if src[end..].starts_with('(') {
                            Tok::Func(name.to_string())
                        } else if name.eq_ignore_ascii_case("TRUE")
                            || name.eq_ignore_ascii_case("FALSE")
                        {
                            Tok::Bool
                        } else {
                            Tok::Name(name.to_string())
                        }
                    }
                }
            }
            other => {
                return Err(Verdict::Broken(format!(
                    "the character '{other}' has no meaning in a formula"
                )));
            }
        };
        tokens.push(Token {
            tok,
            start,
            end: i,
            space_before: space,
        });
        space = false;
    }
    if depth > 0 {
        return Err(Verdict::Broken(if depth == 1 {
            "an opening parenthesis is never closed".into()
        } else {
            format!("{depth} opening parentheses are never closed")
        }));
    }
    Ok(tokens)
}

fn word(rest: &str) -> &str {
    let end = rest
        .char_indices()
        .skip(1)
        .find(|(_, c)| !(is_name_char(*c) || *c == '$'))
        .map(|(k, _)| k)
        .unwrap_or(rest.len());
    &rest[..end]
}

fn quoted_sheet(src: &str, at: usize) -> Result<(String, usize), Verdict> {
    let mut name = String::new();
    let mut j = at + 1;
    loop {
        match src[j..].find('\'') {
            None => {
                return Err(Verdict::Broken(
                    "a quoted sheet name is missing its closing quote".into(),
                ));
            }
            Some(k) => {
                name.push_str(&src[j..j + k]);
                if src[j + k + 1..].starts_with('\'') {
                    name.push('\'');
                    j += k + 2;
                } else {
                    j += k + 1;
                    break;
                }
            }
        }
    }
    if !src[j..].starts_with('!') {
        return Err(Verdict::Broken(format!(
            "'{name}' is quoted like a sheet name but no ! follows it"
        )));
    }
    Ok((name, j + 1))
}

/// What follows `Sheet!`: a cell, row, or column reference, or a name
/// scoped to that sheet.
fn after_prefix(
    src: &str,
    start: usize,
    at: usize,
    sheet: Option<String>,
) -> Result<(Tok, usize), Verdict> {
    let prefix = src[start..at].to_string();
    if let Some((area, end)) = area_at(src, at) {
        return Ok((
            Tok::Ref(Reference {
                sheet,
                prefix,
                area,
            }),
            end,
        ));
    }
    let end = at
        + src[at..]
            .char_indices()
            .find(|(_, c)| !is_name_char(*c))
            .map(|(k, _)| k)
            .unwrap_or(src.len() - at);
    if end == at {
        return Err(Verdict::Broken(format!(
            "{prefix} is not followed by a cell reference"
        )));
    }
    Ok((Tok::SheetName(src[start..end].to_string()), end))
}

fn part_at(src: &str, at: usize, letters: bool) -> Option<(Part, usize)> {
    let b = src.as_bytes();
    let mut j = at;
    let fixed = b.get(j) == Some(&b'$');
    if fixed {
        j += 1;
    }
    let from = j;
    while j < b.len()
        && (if letters {
            b[j].is_ascii_alphabetic()
        } else {
            b[j].is_ascii_digit()
        })
    {
        j += 1;
    }
    if j == from || (letters && j - from > 3) || (!letters && j - from > 7) {
        return None;
    }
    let text = &src[from..j];
    let n = if letters {
        text.bytes().fold(0u32, |acc, c| {
            acc * 26 + u32::from(c.to_ascii_uppercase() - b'A' + 1)
        })
    } else {
        text.parse().ok()?
    };
    Some((Part { n, fixed }, j))
}

/// A reference starting at `at`: `A1`, `$B$2`, `A:C`, or `1:3`. A range
/// of two cells is two references joined by the `:` operator.
fn area_at(src: &str, at: usize) -> Option<(Area, usize)> {
    let ends_here = |j: usize| {
        !src[j..]
            .chars()
            .next()
            .is_some_and(|c| is_name_char(c) || c == '(' || c == '$' || c == '!')
    };
    if let Some((col, j)) = part_at(src, at, true) {
        if let Some((row, k)) = part_at(src, j, false)
            && ends_here(k)
        {
            return Some((Area::Cell { col, row }, k));
        }
        if src[j..].starts_with(':')
            && let Some((col2, k)) = part_at(src, j + 1, true)
            && ends_here(k)
        {
            return Some((Area::Cols(col, col2), k));
        }
    }
    if let Some((row, j)) = part_at(src, at, false)
        && src[j..].starts_with(':')
        && let Some((row2, k)) = part_at(src, j + 1, false)
        && ends_here(k)
    {
        return Some((Area::Rows(row, row2), k));
    }
    None
}

fn number_end(src: &str, at: usize) -> Option<usize> {
    let b = src.as_bytes();
    let mut j = at;
    let digits = |j: &mut usize| {
        let from = *j;
        while *j < b.len() && b[*j].is_ascii_digit() {
            *j += 1;
        }
        *j > from
    };
    let whole = digits(&mut j);
    let mut frac = false;
    if b.get(j) == Some(&b'.') {
        j += 1;
        frac = digits(&mut j);
    }
    if !whole && !frac {
        return None;
    }
    if matches!(b.get(j), Some(b'e' | b'E')) {
        let mut k = j + 1;
        if matches!(b.get(k), Some(b'+' | b'-')) {
            k += 1;
        }
        if digits(&mut k) {
            j = k;
        } else {
            return None;
        }
    }
    if src[j..].chars().next().is_some_and(is_name_char) {
        return None;
    }
    Some(j)
}

/// The formula with every function name and reference written as the
/// file stores it; `map` may move a reference or refuse (`None`).
fn render(
    src: &str,
    tokens: &[Token],
    map: impl Fn(&Reference) -> Option<Reference>,
) -> Option<String> {
    let mut out = String::with_capacity(src.len() + 8);
    let mut last = 0;
    for t in tokens {
        let replacement = match &t.tok {
            Tok::Func(name) => match lookup(name) {
                Some(f) => format!("{}{}", f.prefix, f.name),
                None => continue,
            },
            Tok::Ref(r) => {
                let r = map(r)?;
                format!("{}{}", r.prefix, r.render_area())
            }
            _ => continue,
        };
        out.push_str(&src[last..t.start]);
        out.push_str(&replacement);
        last = t.end;
    }
    out.push_str(&src[last..]);
    Some(out)
}

// ------------------------------------------------------------------ parser

struct Parser<'t> {
    tokens: &'t [Token],
    at: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Reference,
    Value,
}

impl Parser<'_> {
    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.at)
    }

    fn near(&self) -> String {
        match self.peek() {
            Some(_) => format!("near token {}", self.at + 1),
            None => "at its end".into(),
        }
    }

    fn incomplete(&self) -> Verdict {
        Verdict::Broken(format!("the formula is not complete {}", self.near()))
    }

    /// Something follows a complete expression whose kind is `left`.
    fn stray(&self, left: Kind) -> Verdict {
        let Some(t) = self.peek() else {
            return Verdict::Checked;
        };
        match t.tok {
            Tok::Comma => Verdict::Broken(
                "a comma separates a function's arguments and cannot stand outside its parentheses"
                    .into(),
            ),
            Tok::Close => Verdict::Broken("a closing parenthesis has no opening one".into()),
            _ if t.space_before
                && left == Kind::Reference
                && starts_operand(&t.tok)
                && !matches!(t.tok, Tok::Num | Tok::Str | Tok::Bool | Tok::Error) =>
            {
                Verdict::NotChecked("a space between two references (their intersection)".into())
            }
            _ if starts_operand(&t.tok) => Verdict::Broken(
                "two values stand side by side with no operator between them".into(),
            ),
            _ => self.incomplete(),
        }
    }

    fn expr(&mut self) -> Result<Kind, Verdict> {
        let mut kind = self.unary()?;
        while let Some(t) = self.peek() {
            match t.tok {
                Tok::Op(_) => {
                    self.at += 1;
                    self.unary()?;
                    kind = Kind::Value;
                }
                _ => break,
            }
        }
        Ok(kind)
    }

    fn unary(&mut self) -> Result<Kind, Verdict> {
        let mut signed = false;
        while self
            .peek()
            .is_some_and(|t| matches!(t.tok, Tok::Op("+" | "-")))
        {
            signed = true;
            self.at += 1;
        }
        let kind = self.range()?;
        let mut kind = if signed { Kind::Value } else { kind };
        while self.peek().is_some_and(|t| t.tok == Tok::Percent) {
            self.at += 1;
            kind = Kind::Value;
        }
        Ok(kind)
    }

    fn range(&mut self) -> Result<Kind, Verdict> {
        let first = self.primary()?;
        let mut kind = first;
        while self.peek().is_some_and(|t| t.tok == Tok::Colon) {
            self.at += 1;
            let next = self.primary()?;
            if kind != Kind::Reference || next != Kind::Reference {
                return Err(Verdict::Broken(
                    "':' joins two references, and one side here is a value".into(),
                ));
            }
            kind = Kind::Reference;
        }
        Ok(kind)
    }

    fn primary(&mut self) -> Result<Kind, Verdict> {
        let Some(t) = self.peek().cloned() else {
            return Err(self.incomplete());
        };
        self.at += 1;
        match t.tok {
            Tok::Num | Tok::Str | Tok::Bool | Tok::Error => Ok(Kind::Value),
            Tok::Ref(_) | Tok::Name(_) | Tok::SheetName(_) => Ok(Kind::Reference),
            Tok::Func(_) => {
                // The lexer only makes a function of a name followed by `(`.
                self.at += 1;
                if self.peek().is_some_and(|t| t.tok == Tok::Close) {
                    self.at += 1;
                    return Ok(Kind::Reference);
                }
                loop {
                    let mut arg = Kind::Value;
                    if !matches!(self.peek().map(|t| &t.tok), Some(Tok::Comma | Tok::Close)) {
                        arg = self.expr()?;
                    }
                    match self.peek().map(|t| &t.tok) {
                        Some(Tok::Comma) => self.at += 1,
                        Some(Tok::Close) => {
                            self.at += 1;
                            return Ok(Kind::Reference);
                        }
                        Some(_) => return Err(self.stray(arg)),
                        None => return Err(self.incomplete()),
                    }
                }
            }
            Tok::Open => {
                let kind = self.expr()?;
                match self.peek().map(|t| &t.tok) {
                    Some(Tok::Close) => {
                        self.at += 1;
                        Ok(kind)
                    }
                    Some(Tok::Comma) => Err(Verdict::NotChecked(
                        "a union of references inside parentheses".into(),
                    )),
                    Some(_) => Err(self.stray(kind)),
                    None => Err(self.incomplete()),
                }
            }
            Tok::Op(_) | Tok::Colon | Tok::Percent | Tok::Close | Tok::Comma => {
                self.at -= 1;
                Err(Verdict::Broken(format!(
                    "an operator or separator has nothing on its left {}",
                    self.near()
                )))
            }
        }
    }
}

fn starts_operand(tok: &Tok) -> bool {
    matches!(
        tok,
        Tok::Num
            | Tok::Str
            | Tok::Bool
            | Tok::Error
            | Tok::Ref(_)
            | Tok::Func(_)
            | Tok::Name(_)
            | Tok::SheetName(_)
            | Tok::Open
    )
}

// ----------------------------------------------------------------- catalog

pub struct Function {
    pub name: &'static str,
    /// What the file stores before the name.
    pub prefix: &'static str,
    pub spills: bool,
}

fn bare(name: &str) -> String {
    let upper = name.to_ascii_uppercase();
    let mut s = upper.as_str();
    for p in ["_XLFN.", "_XLWS."] {
        if let Some(rest) = s.strip_prefix(p) {
            s = rest;
        }
    }
    s.to_string()
}

/// A function by name, as written or with its file prefix.
pub fn lookup(name: &str) -> Option<Function> {
    let upper = bare(name);
    let find = |list: &[&'static str]| list.iter().copied().find(|n| *n == upper);
    if let Some(name) = find(CLASSIC) {
        return Some(Function {
            name,
            prefix: "",
            spills: false,
        });
    }
    if let Some(name) = find(WORKSHEET_SPILLING) {
        return Some(Function {
            name,
            prefix: "_xlfn._xlws.",
            spills: true,
        });
    }
    if let Some(name) = find(SPILLING) {
        return Some(Function {
            name,
            prefix: "_xlfn.",
            spills: true,
        });
    }
    find(NEWER).map(|name| Function {
        name,
        prefix: "_xlfn.",
        spills: false,
    })
}

/// Functions every version of the file format knows by their plain name.
const CLASSIC: &[&str] = &[
    "ABS",
    "ACCRINT",
    "ACCRINTM",
    "ACOS",
    "ACOSH",
    "ADDRESS",
    "AMORDEGRC",
    "AMORLINC",
    "AND",
    "AREAS",
    "ASC",
    "ASIN",
    "ASINH",
    "ATAN",
    "ATAN2",
    "ATANH",
    "AVEDEV",
    "AVERAGE",
    "AVERAGEA",
    "AVERAGEIF",
    "AVERAGEIFS",
    "BAHTTEXT",
    "BESSELI",
    "BESSELJ",
    "BESSELK",
    "BESSELY",
    "BETADIST",
    "BETAINV",
    "BIN2DEC",
    "BIN2HEX",
    "BIN2OCT",
    "BINOMDIST",
    "CALL",
    "CEILING",
    "CELL",
    "CHAR",
    "CHIDIST",
    "CHIINV",
    "CHITEST",
    "CHOOSE",
    "CLEAN",
    "CODE",
    "COLUMN",
    "COLUMNS",
    "COMBIN",
    "COMPLEX",
    "CONCATENATE",
    "CONFIDENCE",
    "CONVERT",
    "CORREL",
    "COS",
    "COSH",
    "COUNT",
    "COUNTA",
    "COUNTBLANK",
    "COUNTIF",
    "COUNTIFS",
    "COUPDAYBS",
    "COUPDAYS",
    "COUPDAYSNC",
    "COUPNCD",
    "COUPNUM",
    "COUPPCD",
    "COVAR",
    "CRITBINOM",
    "CUBEKPIMEMBER",
    "CUBEMEMBER",
    "CUBEMEMBERPROPERTY",
    "CUBERANKEDMEMBER",
    "CUBESET",
    "CUBESETCOUNT",
    "CUBEVALUE",
    "CUMIPMT",
    "CUMPRINC",
    "DATE",
    "DATEDIF",
    "DATEVALUE",
    "DAVERAGE",
    "DAY",
    "DAYS360",
    "DB",
    "DBCS",
    "DCOUNT",
    "DCOUNTA",
    "DDB",
    "DEC2BIN",
    "DEC2HEX",
    "DEC2OCT",
    "DEGREES",
    "DELTA",
    "DEVSQ",
    "DGET",
    "DISC",
    "DMAX",
    "DMIN",
    "DOLLAR",
    "DOLLARDE",
    "DOLLARFR",
    "DPRODUCT",
    "DSTDEV",
    "DSTDEVP",
    "DSUM",
    "DURATION",
    "DVAR",
    "DVARP",
    "ECMA.CEILING",
    "EDATE",
    "EFFECT",
    "EOMONTH",
    "ERF",
    "ERFC",
    "ERROR.TYPE",
    "EUROCONVERT",
    "EVEN",
    "EXACT",
    "EXP",
    "EXPONDIST",
    "FACT",
    "FACTDOUBLE",
    "FALSE",
    "FDIST",
    "FIND",
    "FINDB",
    "FINV",
    "FISHER",
    "FISHERINV",
    "FIXED",
    "FLOOR",
    "FORECAST",
    "FREQUENCY",
    "FTEST",
    "FV",
    "FVSCHEDULE",
    "GAMMADIST",
    "GAMMAINV",
    "GAMMALN",
    "GCD",
    "GEOMEAN",
    "GESTEP",
    "GETPIVOTDATA",
    "GROWTH",
    "HARMEAN",
    "HEX2BIN",
    "HEX2DEC",
    "HEX2OCT",
    "HLOOKUP",
    "HOUR",
    "HYPERLINK",
    "HYPGEOMDIST",
    "IF",
    "IFERROR",
    "IMABS",
    "IMAGINARY",
    "IMARGUMENT",
    "IMCONJUGATE",
    "IMCOS",
    "IMDIV",
    "IMEXP",
    "IMLN",
    "IMLOG10",
    "IMLOG2",
    "IMPOWER",
    "IMPRODUCT",
    "IMREAL",
    "IMSIN",
    "IMSQRT",
    "IMSUB",
    "IMSUM",
    "INDEX",
    "INDIRECT",
    "INFO",
    "INT",
    "INTERCEPT",
    "INTRATE",
    "IPMT",
    "IRR",
    "ISBLANK",
    "ISERR",
    "ISERROR",
    "ISEVEN",
    "ISLOGICAL",
    "ISNA",
    "ISNONTEXT",
    "ISNUMBER",
    "ISO.CEILING",
    "ISODD",
    "ISPMT",
    "ISREF",
    "ISTEXT",
    "JIS",
    "KURT",
    "LARGE",
    "LCM",
    "LEFT",
    "LEFTB",
    "LEN",
    "LENB",
    "LINEST",
    "LN",
    "LOG",
    "LOG10",
    "LOGEST",
    "LOGINV",
    "LOGNORMDIST",
    "LOOKUP",
    "LOWER",
    "MATCH",
    "MAX",
    "MAXA",
    "MDETERM",
    "MDURATION",
    "MEDIAN",
    "MID",
    "MIDB",
    "MIN",
    "MINA",
    "MINUTE",
    "MINVERSE",
    "MIRR",
    "MMULT",
    "MOD",
    "MODE",
    "MONTH",
    "MROUND",
    "MULTINOMIAL",
    "N",
    "NA",
    "NEGBINOMDIST",
    "NETWORKDAYS",
    "NETWORKDAYS.INTL",
    "NOMINAL",
    "NORMDIST",
    "NORMINV",
    "NORMSDIST",
    "NORMSINV",
    "NOT",
    "NOW",
    "NPER",
    "NPV",
    "OCT2BIN",
    "OCT2DEC",
    "OCT2HEX",
    "ODD",
    "ODDFPRICE",
    "ODDFYIELD",
    "ODDLPRICE",
    "ODDLYIELD",
    "OFFSET",
    "OR",
    "PEARSON",
    "PERCENTILE",
    "PERCENTRANK",
    "PERMUT",
    "PHONETIC",
    "PI",
    "PMT",
    "POISSON",
    "POWER",
    "PPMT",
    "PRICE",
    "PRICEDISC",
    "PRICEMAT",
    "PROB",
    "PRODUCT",
    "PROPER",
    "PV",
    "QUARTILE",
    "QUOTIENT",
    "RADIANS",
    "RAND",
    "RANDBETWEEN",
    "RANK",
    "RATE",
    "RECEIVED",
    "REGISTER.ID",
    "REPLACE",
    "REPLACEB",
    "REPT",
    "RIGHT",
    "RIGHTB",
    "ROMAN",
    "ROUND",
    "ROUNDDOWN",
    "ROUNDUP",
    "ROW",
    "ROWS",
    "RSQ",
    "RTD",
    "SEARCH",
    "SEARCHB",
    "SECOND",
    "SERIESSUM",
    "SIGN",
    "SIN",
    "SINH",
    "SKEW",
    "SLN",
    "SLOPE",
    "SMALL",
    "SQL.REQUEST",
    "SQRT",
    "SQRTPI",
    "STANDARDIZE",
    "STDEV",
    "STDEVA",
    "STDEVP",
    "STDEVPA",
    "STEYX",
    "SUBSTITUTE",
    "SUBTOTAL",
    "SUM",
    "SUMIF",
    "SUMIFS",
    "SUMPRODUCT",
    "SUMSQ",
    "SUMX2MY2",
    "SUMX2PY2",
    "SUMXMY2",
    "SYD",
    "T",
    "TAN",
    "TANH",
    "TBILLEQ",
    "TBILLPRICE",
    "TBILLYIELD",
    "TDIST",
    "TEXT",
    "TIME",
    "TIMEVALUE",
    "TINV",
    "TODAY",
    "TRANSPOSE",
    "TREND",
    "TRIM",
    "TRIMMEAN",
    "TRUE",
    "TRUNC",
    "TTEST",
    "TYPE",
    "UPPER",
    "USDOLLAR",
    "VALUE",
    "VAR",
    "VARA",
    "VARP",
    "VARPA",
    "VDB",
    "VLOOKUP",
    "WEEKDAY",
    "WEEKNUM",
    "WEIBULL",
    "WORKDAY",
    "WORKDAY.INTL",
    "XIRR",
    "XNPV",
    "YEAR",
    "YEARFRAC",
    "YIELD",
    "YIELDDISC",
    "YIELDMAT",
    "ZTEST",
];

/// Functions added after the original file format, stored as `_xlfn.NAME`.
const NEWER: &[&str] = &[
    "ACOT",
    "ACOTH",
    "AGGREGATE",
    "ARABIC",
    "ARRAYTOTEXT",
    "BASE",
    "BETA.DIST",
    "BETA.INV",
    "BINOM.DIST",
    "BINOM.DIST.RANGE",
    "BINOM.INV",
    "BITAND",
    "BITLSHIFT",
    "BITOR",
    "BITRSHIFT",
    "BITXOR",
    "CEILING.MATH",
    "CEILING.PRECISE",
    "CHISQ.DIST",
    "CHISQ.DIST.RT",
    "CHISQ.INV",
    "CHISQ.INV.RT",
    "CHISQ.TEST",
    "COMBINA",
    "CONCAT",
    "CONFIDENCE.NORM",
    "CONFIDENCE.T",
    "COT",
    "COTH",
    "COVARIANCE.P",
    "COVARIANCE.S",
    "CSC",
    "CSCH",
    "DAYS",
    "DECIMAL",
    "DETECTLANGUAGE",
    "ENCODEURL",
    "ERF.PRECISE",
    "ERFC.PRECISE",
    "EXPON.DIST",
    "F.DIST",
    "F.DIST.RT",
    "F.INV",
    "F.INV.RT",
    "F.TEST",
    "FIELDVALUE",
    "FILTERXML",
    "FLOOR.MATH",
    "FLOOR.PRECISE",
    "FORECAST.ETS",
    "FORECAST.ETS.CONFINT",
    "FORECAST.ETS.SEASONALITY",
    "FORECAST.ETS.STAT",
    "FORECAST.LINEAR",
    "FORMULATEXT",
    "GAMMA",
    "GAMMA.DIST",
    "GAMMA.INV",
    "GAMMALN.PRECISE",
    "GAUSS",
    "HYPGEOM.DIST",
    "IFNA",
    "IFS",
    "IMAGE",
    "IMCOSH",
    "IMCOT",
    "IMCSC",
    "IMCSCH",
    "IMSEC",
    "IMSECH",
    "IMSINH",
    "IMTAN",
    "ISFORMULA",
    "ISOMITTED",
    "ISOWEEKNUM",
    "LET",
    "LOGNORM.DIST",
    "LOGNORM.INV",
    "MAXIFS",
    "MINIFS",
    "MODE.MULT",
    "MODE.SNGL",
    "MUNIT",
    "NEGBINOM.DIST",
    "NORM.DIST",
    "NORM.INV",
    "NORM.S.DIST",
    "NORM.S.INV",
    "NUMBERVALUE",
    "PDURATION",
    "PERCENTILE.EXC",
    "PERCENTILE.INC",
    "PERCENTOF",
    "PERCENTRANK.EXC",
    "PERCENTRANK.INC",
    "PERMUTATIONA",
    "PHI",
    "POISSON.DIST",
    "QUARTILE.EXC",
    "QUARTILE.INC",
    "QUERYSTRING",
    "RANK.AVG",
    "RANK.EQ",
    "REGEXREPLACE",
    "REGEXTEST",
    "RRI",
    "SEC",
    "SECH",
    "SHEET",
    "SHEETS",
    "SINGLE",
    "SKEW.P",
    "STDEV.P",
    "STDEV.S",
    "STOCKHISTORY",
    "SWITCH",
    "T.DIST",
    "T.DIST.2T",
    "T.DIST.RT",
    "T.INV",
    "T.INV.2T",
    "T.TEST",
    "TEXTAFTER",
    "TEXTBEFORE",
    "TEXTJOIN",
    "TRANSLATE",
    "UNICHAR",
    "UNICODE",
    "VALUETOTEXT",
    "VAR.P",
    "VAR.S",
    "WEBSERVICE",
    "WEIBULL.DIST",
    "XMATCH",
    "XOR",
    "Z.TEST",
];

/// Newer functions whose result may spill into neighboring cells; the
/// file marks such a cell as a dynamic array.
const SPILLING: &[&str] = &[
    "ANCHORARRAY",
    "BYCOL",
    "BYROW",
    "CHOOSECOLS",
    "CHOOSEROWS",
    "DROP",
    "EXPAND",
    "GROUPBY",
    "HSTACK",
    "LAMBDA",
    "MAKEARRAY",
    "MAP",
    "PIVOTBY",
    "RANDARRAY",
    "REDUCE",
    "REGEXEXTRACT",
    "SCAN",
    "SEQUENCE",
    "SORTBY",
    "TAKE",
    "TEXTSPLIT",
    "TOCOL",
    "TOROW",
    "TRIMRANGE",
    "UNIQUE",
    "VSTACK",
    "WRAPCOLS",
    "WRAPROWS",
    "XLOOKUP",
];

/// The two spilling functions the file stores as `_xlfn._xlws.NAME`.
const WORKSHEET_SPILLING: &[&str] = &["FILTER", "SORT"];

#[cfg(test)]
mod tests;
