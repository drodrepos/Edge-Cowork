//! `create_pptx` makes a new deck from slides in named layouts, drawn by
//! the document engine in one palette and read back by the core before it
//! is written.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{Map, Value, json};

use super::office_file::{
    Pictures, Scratch, TIMEOUT, already_exists, credit_changes, failed, office_path, picture_raw,
    quoted, refuse_if_open, refused, scratch, text_run_json, without_credit, write_new,
};
use super::{ExecOpts, Tool, ToolCtx, ToolError, display_name, opt_str, req_str};
use crate::docengine::DocEngine;
use crate::office::markdown::{self, Run};
use crate::office::pptx::{self, Content, Deck, Kind};
use crate::office::pptx_edit::{self, Change, Copy, Edited, Expected, Op};
use crate::office::xlsx_edit::EditError;
use crate::office::{Deadline, Format, Package};
use crate::permission::RiskTier;
use crate::protocol::ToolDef;
use crate::tools::fs::schema;

mod palette;

pub const CREATE_PPTX: &str = "create_pptx";
pub const EDIT_PPTX: &str = "edit_pptx";

const MAX_SLIDES: usize = 100;
const MAX_TITLE_CHARS: usize = 120;
const MAX_LINE_CHARS: usize = 300;
const MAX_BULLETS: usize = 8;
const MAX_COLUMN_BULLETS: usize = 6;
const MAX_BULLET_CHARS: usize = 250;
const MAX_TABLE_ROWS: usize = 16;
const MAX_TABLE_COLS: usize = 8;
const MAX_CELL_CHARS: usize = 150;
const MAX_NUMBER_CHARS: usize = 14;
const MAX_CATEGORIES: usize = 30;
/// A pie's slices, one to each of a palette's chart colors.
const MAX_SLICES: usize = 8;
const MAX_SERIES: usize = 6;
const MAX_NOTES_CHARS: usize = 10_000;
/// How deep a bullet can sit under the one before it.
const MAX_BULLET_LEVEL: usize = 2;

fn pptx_path(ctx: &ToolCtx, raw: &str) -> Result<PathBuf, ToolError> {
    office_path(ctx, raw, "pptx")
}

fn exists_already(path: &Path, name: &str) -> Option<ToolError> {
    already_exists(path, name, CREATE_PPTX, EDIT_PPTX)
}

// ------------------------------------------------------------- create_pptx

pub struct CreatePptx {
    pub engine: Option<Arc<dyn DocEngine>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Layout {
    Title,
    Section,
    Bullets,
    TwoColumns,
    Table,
    BigNumber,
    Picture,
    Chart,
    Closing,
}

const LAYOUTS: [Layout; 9] = [
    Layout::Title,
    Layout::Section,
    Layout::Bullets,
    Layout::TwoColumns,
    Layout::Table,
    Layout::BigNumber,
    Layout::Picture,
    Layout::Chart,
    Layout::Closing,
];

impl Layout {
    fn name(self) -> &'static str {
        match self {
            Layout::Title => "title",
            Layout::Section => "section",
            Layout::Bullets => "bullets",
            Layout::TwoColumns => "two_columns",
            Layout::Table => "table",
            Layout::BigNumber => "big_number",
            Layout::Picture => "picture",
            Layout::Chart => "chart",
            Layout::Closing => "closing",
        }
    }

    fn named(name: &str) -> Option<Self> {
        LAYOUTS
            .into_iter()
            .find(|l| l.name().eq_ignore_ascii_case(name.trim()))
    }

    /// Whether a slide in this layout shows `field`.
    fn shows(self, field: Field) -> bool {
        use Field as F;
        use Layout as L;
        matches!(
            (self, field),
            (L::Title | L::Section | L::Closing, F::Subtitle)
                | (L::Bullets, F::Bullets)
                | (L::TwoColumns, F::Columns)
                | (L::Table, F::Table)
                | (L::BigNumber, F::Number)
                | (L::BigNumber | L::Picture | L::Chart, F::Caption)
                | (L::Picture, F::Picture)
                | (L::Chart, F::Chart)
        )
    }
}

/// The fields a slide can carry besides its layout, title, and notes, each
/// shown by some layouts only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Field {
    Subtitle,
    Bullets,
    Columns,
    Table,
    Number,
    Caption,
    Picture,
    Chart,
}

const FIELDS: [Field; 8] = [
    Field::Subtitle,
    Field::Bullets,
    Field::Columns,
    Field::Table,
    Field::Number,
    Field::Caption,
    Field::Picture,
    Field::Chart,
];

impl Field {
    fn key(self) -> &'static str {
        match self {
            Field::Subtitle => "subtitle",
            Field::Bullets => "bullets",
            Field::Columns => "columns",
            Field::Table => "table",
            Field::Number => "number",
            Field::Caption => "caption",
            Field::Picture => "picture",
            Field::Chart => "chart",
        }
    }

    /// Whether the field's value asks for nothing. A chart asks for
    /// something only with a category that has text: its type is one of
    /// three and required, and a model filling every field gives a type,
    /// a blank category, and a zero.
    fn is_empty(self, v: &Value) -> bool {
        match (self, v) {
            (Field::Chart, Value::Object(chart)) => chart.get("categories").is_none_or(is_empty),
            _ => is_empty(v),
        }
    }

    /// Where the field is shown, for the refusal to say.
    fn home(self) -> &'static str {
        match self {
            Field::Subtitle => "a subtitle goes on a title, section, or closing slide",
            Field::Bullets => "bullets go on a bullets slide",
            Field::Columns => "columns go on a two_columns slide",
            Field::Table => "a table goes on a table slide",
            Field::Number => "a number goes on a big_number slide",
            Field::Caption => "a caption goes on a big_number, picture, or chart slide",
            Field::Picture => "a picture goes on a picture slide",
            Field::Chart => "a chart goes on a chart slide",
        }
    }
}

/// A value that asks for nothing: a model that fills in every field it is
/// offered sends these for the fields a layout does not use. A number is
/// never empty: no field is a number, and a zero in a table is a figure.
fn is_empty(v: &Value) -> bool {
    match v {
        Value::Null => true,
        Value::Bool(b) => !b,
        Value::Number(_) => false,
        Value::String(s) => s.trim().is_empty(),
        Value::Array(items) => items.iter().all(is_empty),
        Value::Object(fields) => fields.values().all(is_empty),
    }
}

/// A shape of the new deck as the reader must find it.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Made {
    Title(String),
    Text(String),
    Table(Vec<Vec<String>>),
    Picture,
    Chart,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct MadeSlide {
    shapes: Vec<Made>,
    notes: Option<String>,
}

struct Planned {
    spec: Value,
    made: Vec<MadeSlide>,
    tables: usize,
    charts: usize,
    pictures: usize,
}

/// Reads one slide's fields into the items the engine draws, keeping every
/// problem for the refusal.
struct Planner<'c> {
    pictures: Pictures<'c>,
    problems: Vec<String>,
    slide: usize,
}

fn text_of(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn runs_json(runs: &[Run]) -> Value {
    json!(runs.iter().filter_map(text_run_json).collect::<Vec<_>>())
}

impl Planner<'_> {
    fn problem(&mut self, text: impl std::fmt::Display) {
        self.problems.push(format!("slide {}: {text}", self.slide));
    }

    /// One piece of text in the inline markdown slides take, within `max`
    /// characters; `None` after a problem.
    fn line(&mut self, what: &str, text: &str, max: usize) -> Option<Vec<Run>> {
        let count = text.chars().count();
        if count > max {
            self.problem(format!(
                "{what} is {count} characters and a slide holds at most {max}; shorten it or split the slide"
            ));
            return None;
        }
        match markdown::inline(text) {
            Ok(runs) => Some(runs),
            Err(found) => {
                for p in found {
                    self.problem(format!("{what}: {p}"));
                }
                None
            }
        }
    }

    /// A text field the layout needs: present, text, and not empty.
    fn required(&mut self, obj: &Map<String, Value>, key: &str, max: usize) -> Option<Vec<Run>> {
        match obj.get(key).and_then(text_of) {
            Some(text) if !text.trim().is_empty() => {
                let runs = self.line(key, text.trim(), max)?;
                if markdown::runs_text(&runs).trim().is_empty() {
                    self.problem(format!("{key} is empty"));
                    return None;
                }
                Some(runs)
            }
            _ => {
                self.problem(format!("give its {key}"));
                None
            }
        }
    }

    /// A text field the layout may leave out.
    fn optional(&mut self, obj: &Map<String, Value>, key: &str, max: usize) -> Option<Vec<Run>> {
        match obj.get(key) {
            Some(v) if !is_empty(v) => match text_of(v) {
                Some(text) => self.line(key, text.trim(), max),
                None => {
                    self.problem(format!("{key} is text"));
                    None
                }
            },
            _ => None,
        }
    }

    /// Bullets from a list of strings: two leading spaces (or a tab) set a
    /// bullet one level under the one before, and a leading dash or dot is
    /// dropped, as the slide draws its own.
    fn bullets(&mut self, what: &str, value: Option<&Value>, max: usize) -> Option<Vec<Value>> {
        let items = match value {
            Some(Value::Array(items)) if !items.is_empty() => items,
            Some(Value::String(s)) if !s.trim().is_empty() => {
                self.problem(format!("{what} is a list of strings, one to a bullet"));
                return None;
            }
            _ => {
                self.problem(format!("give its {what}"));
                return None;
            }
        };
        // Each bullet keeps its number in the list as given, so a refusal
        // names the one the model wrote.
        let items: Vec<(usize, &Value)> = items
            .iter()
            .enumerate()
            .filter(|(_, v)| !is_empty(v))
            .collect();
        if items.len() > max {
            self.problem(format!(
                "{what} has {} bullets and a slide holds at most {max}; split it over two slides",
                items.len()
            ));
            return None;
        }
        let mut paras = Vec::new();
        let mut ok = true;
        for (i, item) in items {
            let Some(text) = text_of(item) else {
                self.problem(format!("{what} {} is not text", i + 1));
                ok = false;
                continue;
            };
            let (level, rest, _) = pptx::bullet_line(&text);
            let level = level.min(MAX_BULLET_LEVEL);
            match self.line(&format!("{what} {}", i + 1), rest, MAX_BULLET_CHARS) {
                Some(runs) if !markdown::runs_text(&runs).trim().is_empty() => {
                    paras.push((level, runs));
                }
                Some(_) => {
                    self.problem(format!("{what} {} is empty", i + 1));
                    ok = false;
                }
                None => ok = false,
            }
        }
        ok.then(|| {
            paras
                .into_iter()
                .map(|(level, runs)| json!({"level": level, "runs": runs_json(&runs)}))
                .collect()
        })
    }

    fn table(&mut self, value: Option<&Value>) -> Option<(Value, Vec<Vec<String>>)> {
        let Some(Value::Array(rows)) = value else {
            self.problem("give its table: rows of cells, the first row the header");
            return None;
        };
        // Each row keeps its number in the table as given, so a refusal
        // names the one the model wrote.
        let rows: Vec<(usize, &Value)> = rows
            .iter()
            .enumerate()
            .filter(|(_, r)| !is_empty(r))
            .collect();
        if rows.len() < 2 {
            self.problem("a table has a header row and at least one row under it");
            return None;
        }
        if rows.len() > MAX_TABLE_ROWS {
            self.problem(format!(
                "the table has {} rows and a slide holds at most {MAX_TABLE_ROWS}, the header included; split it over two slides",
                rows.len()
            ));
            return None;
        }
        let mut cells: Vec<Vec<Vec<Run>>> = Vec::new();
        let mut ok = true;
        for (r, row) in rows {
            let Value::Array(row) = row else {
                self.problem(format!("table row {} is not a list of cells", r + 1));
                ok = false;
                continue;
            };
            if row.len() > MAX_TABLE_COLS {
                self.problem(format!(
                    "table row {} has {} cells and a slide holds at most {MAX_TABLE_COLS} columns",
                    r + 1,
                    row.len()
                ));
                ok = false;
                continue;
            }
            let mut out = Vec::new();
            for (c, cell) in row.iter().enumerate() {
                let text = match cell {
                    Value::Null => String::new(),
                    Value::Bool(b) => b.to_string(),
                    v => match text_of(v) {
                        Some(t) => t,
                        None => {
                            self.problem(format!(
                                "table row {}, cell {} is not text",
                                r + 1,
                                c + 1
                            ));
                            ok = false;
                            continue;
                        }
                    },
                };
                let what = format!("table row {}, cell {}", r + 1, c + 1);
                match self.line(&what, text.trim(), MAX_CELL_CHARS) {
                    Some(runs) => out.push(runs),
                    None => ok = false,
                }
            }
            cells.push(out);
        }
        if !ok {
            return None;
        }
        let cols = cells.iter().map(Vec::len).max().unwrap_or(0).max(1);
        for row in &mut cells {
            row.resize(cols, Vec::new());
        }
        let made = cells
            .iter()
            .map(|row| row.iter().map(|c| markdown::runs_text(c)).collect())
            .collect();
        let spec = json!({
            "slot": "table",
            "rows": cells.iter().map(|row| row.iter().map(|c| runs_json(c)).collect::<Vec<_>>()).collect::<Vec<_>>(),
        });
        Some((spec, made))
    }

    fn chart(&mut self, value: Option<&Value>) -> Option<Value> {
        let Some(Value::Object(chart)) = value else {
            self.problem("give its chart: type, categories, and series");
            return None;
        };
        let kind = chart
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let kind = match kind.to_ascii_lowercase().as_str() {
            k @ ("bar" | "line" | "pie") => k.to_string(),
            _ => {
                self.problem(format!(
                    "the chart's type is \"bar\", \"line\", or \"pie\", not \"{kind}\""
                ));
                return None;
            }
        };
        let categories: Vec<String> = match chart.get("categories") {
            Some(Value::Array(items)) if !items.is_empty() => {
                match items.iter().map(text_of).collect::<Option<Vec<_>>>() {
                    Some(c) => c,
                    None => {
                        self.problem("the chart's categories are text");
                        return None;
                    }
                }
            }
            _ => {
                self.problem(
                    "give the chart's categories: the labels along its axis or of its slices",
                );
                return None;
            }
        };
        if categories.len() > MAX_CATEGORIES {
            self.problem(format!(
                "the chart has {} categories and a slide shows at most {MAX_CATEGORIES}",
                categories.len()
            ));
            return None;
        }
        let series = match chart.get("series") {
            Some(Value::Array(items)) if !items.is_empty() => items,
            _ => {
                self.problem("give the chart's series: each a name and one value per category");
                return None;
            }
        };
        if series.len() > MAX_SERIES {
            self.problem(format!(
                "the chart has {} series and a slide shows at most {MAX_SERIES}",
                series.len()
            ));
            return None;
        }
        if kind == "pie" && categories.len() > MAX_SLICES {
            self.problem(format!(
                "a pie chart shows at most {MAX_SLICES} slices, not {}; put the smallest together as Other, or use a bar chart",
                categories.len()
            ));
            return None;
        }
        if kind == "pie" && series.len() != 1 {
            self.problem(format!(
                "a pie chart has one series, not {}; use a bar chart to compare several",
                series.len()
            ));
            return None;
        }
        let mut out = Vec::new();
        for (i, s) in series.iter().enumerate() {
            let name = s
                .get("name")
                .and_then(text_of)
                .map(|n| n.trim().to_string())
                .filter(|n| !n.is_empty())
                .unwrap_or_else(|| format!("Series {}", i + 1));
            let values = match s.get("values") {
                Some(Value::Array(v)) => v
                    .iter()
                    .map(|n| n.as_f64().filter(|f| f.is_finite()))
                    .collect::<Option<Vec<f64>>>(),
                _ => None,
            };
            let Some(values) = values else {
                self.problem(format!("series {} ({name}): its values are numbers", i + 1));
                return None;
            };
            if values.len() != categories.len() {
                self.problem(format!(
                    "series {} ({name}) has {} values for {} categories; give one value per category",
                    i + 1,
                    values.len(),
                    categories.len()
                ));
                return None;
            }
            if kind == "pie"
                && (values.iter().any(|v| *v < 0.0) || values.iter().sum::<f64>() <= 0.0)
            {
                self.problem("a pie chart's values are shares: none below zero, and not all zero");
                return None;
            }
            out.push(json!({"name": name, "values": values}));
        }
        Some(json!({"slot": "chart", "type": kind, "categories": categories, "series": out}))
    }

    fn picture(&mut self, value: Option<&Value>, alt: &str) -> Option<Value> {
        let Some(src) = value
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            self.problem("give its picture: a PNG or JPEG file in a working folder");
            return None;
        };
        let before = self.pictures.problems.len();
        let loaded = self.pictures.load(src);
        let found: Vec<String> = self.pictures.problems.drain(before..).collect();
        for p in found {
            self.problem(p);
        }
        let loaded = loaded?;
        Some(json!({
            "slot": "picture",
            "data": loaded.data,
            "type": loaded.kind,
            "w": loaded.width,
            "h": loaded.height,
            "alt": alt,
        }))
    }
}

/// A one-paragraph text item and the shape it makes.
fn text(items: &mut Vec<Value>, shapes: &mut Vec<Made>, slot: &str, runs: &[Run]) {
    items.push(text_item(slot, &[(0, runs)]));
    shapes.push(Made::Text(markdown::runs_text(runs)));
}

fn text_item(slot: &str, paras: &[(usize, &[Run])]) -> Value {
    json!({
        "slot": slot,
        "paras": paras.iter().map(|(level, runs)| json!({"level": level, "runs": runs_json(runs)})).collect::<Vec<_>>(),
    })
}

/// The text a list of engine paragraphs reads back as.
fn paras_text(paras: &[Value]) -> String {
    paras
        .iter()
        .map(|p| {
            p["runs"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|r| match r["t"].as_str() {
                    Some("br") => "\n",
                    _ => r["v"].as_str().unwrap_or(""),
                })
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The pictures a deck names, for the paths the call touches.
fn picture_sources(args: &Value) -> Vec<String> {
    args.get("slides")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|s| {
            s.get("layout")
                .and_then(Value::as_str)
                .and_then(Layout::named)
                == Some(Layout::Picture)
        })
        .filter_map(|s| s.get("picture").and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.contains("://"))
        .map(str::to_string)
        .collect()
}

fn plan(args: &Value, ctx: &ToolCtx, deck_raw: &str) -> Result<Planned, ToolError> {
    let palette = match opt_str(args, "palette").map(str::trim) {
        None | Some("") => palette::named(palette::DEFAULT).expect("the default is listed"),
        Some(name) => palette::named(name).ok_or_else(|| {
            ToolError::InvalidArgs(format!(
                "palette is one of {}, not \"{name}\"",
                palette::PALETTES
                    .iter()
                    .map(|p| p.name)
                    .collect::<Vec<_>>()
                    .join(", ")
            ))
        })?,
    };
    let slides = match args.get("slides") {
        Some(Value::Array(slides)) if !slides.is_empty() => slides,
        _ => {
            return Err(ToolError::InvalidArgs(format!(
                "slides is a list of slides, each with its layout and title.{}",
                crate::tools::sent_as_text(args.get("slides"))
            )));
        }
    };
    if slides.len() > MAX_SLIDES {
        return Err(ToolError::InvalidArgs(format!(
            "the deck has {} slides and the limit is {MAX_SLIDES}; split it",
            slides.len()
        )));
    }
    let mut planner = Planner {
        pictures: Pictures::new(ctx, deck_raw),
        problems: Vec::new(),
        slide: 0,
    };
    let (mut tables, mut charts, mut pictures) = (0, 0, 0);
    let mut specs = Vec::new();
    let mut made = Vec::new();
    for (i, slide) in slides.iter().enumerate() {
        planner.slide = i + 1;
        let Some(obj) = slide.as_object() else {
            planner.problem("a slide is an object with its layout and title");
            continue;
        };
        let layout = match obj.get("layout").and_then(Value::as_str) {
            Some(name) => match Layout::named(name) {
                Some(l) => l,
                None => {
                    planner.problem(format!(
                        "layout is one of {}, not \"{name}\"",
                        LAYOUTS.map(Layout::name).join(", ")
                    ));
                    continue;
                }
            },
            None => {
                planner.problem("give its layout");
                continue;
            }
        };
        for field in FIELDS {
            if !layout.shows(field) && obj.get(field.key()).is_some_and(|v| !field.is_empty(v)) {
                planner.problem(format!(
                    "a {} slide does not show {}; {}",
                    layout.name(),
                    field.key(),
                    field.home()
                ));
            }
        }
        let title = planner.required(obj, "title", MAX_TITLE_CHARS);
        let mut items = Vec::new();
        let mut shapes = Vec::new();
        if let Some(runs) = &title {
            items.push(text_item("title", &[(0, runs)]));
            shapes.push(Made::Title(markdown::runs_text(runs)));
        }
        match layout {
            Layout::Title | Layout::Section | Layout::Closing => {
                if let Some(runs) = planner.optional(obj, "subtitle", MAX_LINE_CHARS) {
                    text(&mut items, &mut shapes, "subtitle", &runs);
                }
            }
            Layout::Bullets => {
                if let Some(paras) = planner.bullets("bullets", obj.get("bullets"), MAX_BULLETS) {
                    shapes.push(Made::Text(paras_text(&paras)));
                    items.push(json!({"slot": "body", "paras": paras}));
                }
            }
            Layout::TwoColumns => match obj.get("columns") {
                Some(Value::Array(cols)) if cols.len() == 2 => {
                    for (col, side) in cols.iter().zip(["left", "right"]) {
                        let empty = Map::new();
                        let col = col.as_object().unwrap_or(&empty);
                        if let Some(runs) = planner.optional(col, "heading", MAX_TITLE_CHARS) {
                            text(&mut items, &mut shapes, &format!("{side}_heading"), &runs);
                        }
                        let what = format!("the {side} column's bullets");
                        if let Some(paras) =
                            planner.bullets(&what, col.get("bullets"), MAX_COLUMN_BULLETS)
                        {
                            shapes.push(Made::Text(paras_text(&paras)));
                            items.push(json!({"slot": side, "paras": paras}));
                        }
                    }
                }
                _ => planner.problem(
                    "give its columns: exactly two, each a heading (\"\" for none) and its bullets",
                ),
            },
            Layout::Table => {
                if let Some((spec, rows)) = planner.table(obj.get("table")) {
                    items.push(spec);
                    shapes.push(Made::Table(rows));
                    tables += 1;
                }
            }
            Layout::BigNumber => {
                if let Some(runs) = planner.required(obj, "number", MAX_NUMBER_CHARS) {
                    text(&mut items, &mut shapes, "number", &runs);
                }
                if let Some(runs) = planner.optional(obj, "caption", MAX_LINE_CHARS) {
                    text(&mut items, &mut shapes, "caption", &runs);
                }
            }
            Layout::Picture | Layout::Chart => {
                let caption = planner.optional(obj, "caption", MAX_LINE_CHARS);
                let drawn = if layout == Layout::Picture {
                    let alt = caption
                        .as_deref()
                        .or(title.as_deref())
                        .map(markdown::runs_text)
                        .unwrap_or_default();
                    planner.picture(obj.get("picture"), &alt).map(|spec| {
                        pictures += 1;
                        (spec, Made::Picture)
                    })
                } else {
                    planner.chart(obj.get("chart")).map(|spec| {
                        charts += 1;
                        (spec, Made::Chart)
                    })
                };
                if let Some((spec, shape)) = drawn {
                    items.push(spec);
                    shapes.push(shape);
                }
                if let Some(runs) = caption {
                    text(&mut items, &mut shapes, "caption", &runs);
                }
            }
        }
        let notes = match obj.get("notes") {
            Some(v) if !is_empty(v) => match v.as_str() {
                Some(n) if n.chars().count() > MAX_NOTES_CHARS => {
                    planner.problem(format!(
                        "its notes are longer than {MAX_NOTES_CHARS} characters"
                    ));
                    None
                }
                Some(n) => Some(n.trim().to_string()),
                None => {
                    planner.problem("notes are text");
                    None
                }
            },
            _ => None,
        };
        let mut spec = json!({"layout": layout.name(), "items": items});
        if let Some(n) = &notes {
            spec["notes"] = json!(n);
        }
        specs.push(spec);
        made.push(MadeSlide {
            shapes,
            notes: notes.map(|n| {
                n.lines()
                    .filter(|l| !l.trim().is_empty())
                    .collect::<Vec<_>>()
                    .join("\n")
            }),
        });
    }
    if !planner.problems.is_empty() {
        return Err(refused(planner.problems));
    }
    let title = made
        .first()
        .and_then(|s| s.shapes.first())
        .map(|shape| match shape {
            Made::Title(t) => t.replace('\n', " "),
            _ => String::new(),
        })
        .unwrap_or_default();
    Ok(Planned {
        spec: json!({"title": title, "palette": palette.spec(), "slides": specs}),
        made,
        tables,
        charts,
        pictures,
    })
}

impl CreatePptx {
    /// Everything that can be settled before the engine runs: the name, a
    /// file already there, the slides and their pictures, and an engine.
    fn prepare(
        &self,
        args: &Value,
        ctx: &ToolCtx,
    ) -> Result<(PathBuf, Planned, Arc<dyn DocEngine>), ToolError> {
        let raw = req_str(args, "path")?;
        let path = pptx_path(ctx, raw)?;
        if let Some(e) = exists_already(&path, display_name(raw)) {
            return Err(e);
        }
        let planned = plan(args, ctx, raw)?;
        let engine = self.engine.clone().ok_or_else(|| {
            ToolError::Failed(
                "Decks cannot be created here: the document engine is not running.".into(),
            )
        })?;
        Ok((path, planned, engine))
    }
}

/// Parts whose paragraphs the building library writes.
fn drawn_parts(pkg: &Package) -> Vec<String> {
    [
        "ppt/slides/",
        "ppt/notesSlides/",
        "ppt/slideLayouts/",
        "ppt/slideMasters/",
    ]
    .iter()
    .flat_map(|dir| pkg.names_under(dir))
    .filter(|n| n.to_ascii_lowercase().ends_with(".xml"))
    .collect()
}

/// The engine's deck made ready to write: the credit taken out of it and
/// out of each chart's data workbook, every paragraph's properties put
/// first and once, where the library writes them before each run, the
/// notes a paragraph a line, where it writes them as one run, the notes
/// pages' boxes placed and sized as their master's, where it leaves them
/// to be found there and PowerPoint does not find them, the pages the
/// size their master is laid out for, and no placeholder a slide leaves
/// empty, where it puts every one its layout has on the slide.
fn settled(pkg: &mut Package, nested: &Path) -> Result<Vec<u8>, String> {
    let mut changes: crate::office::PartChanges = credit_changes(pkg).map_err(|e| e.to_string())?;
    for name in pkg.names_under("ppt/embeddings/") {
        if !name.to_ascii_lowercase().ends_with(".xlsx") {
            continue;
        }
        let Some(bytes) = pkg.part_bytes(&name).map_err(|e| e.to_string())? else {
            continue;
        };
        std::fs::write(nested, &bytes).map_err(|e| e.to_string())?;
        let mut inner = Package::open(nested, pkg.deadline()).map_err(|e| e.to_string())?;
        changes.push((
            name,
            Some(without_credit(&mut inner).map_err(|e| e.to_string())?),
        ));
    }
    for name in drawn_parts(pkg) {
        let Some(xml) = pkg.part(&name).map_err(|e| e.to_string())? else {
            continue;
        };
        let lower = name.to_ascii_lowercase();
        let mut text = pptx::one_properties_per_paragraph(&xml).map_err(|e| e.to_string())?;
        type Repair = fn(&str) -> Result<Option<String>, crate::office::OfficeError>;
        if lower.starts_with("ppt/notesslides/") {
            let master = pkg
                .rels(&name)
                .map_err(|e| e.to_string())?
                .into_iter()
                .find(|r| r.kind.ends_with("/notesMaster"))
                .map(|r| r.target);
            if let Some(master) = master
                && let Some(master_xml) = pkg.part(&master).map_err(|e| e.to_string())?
                && let Some(fixed) =
                    pptx::notes_box_from_master(text.as_deref().unwrap_or(&xml), &master_xml)
                        .map_err(|e| e.to_string())?
            {
                text = Some(fixed);
            }
        }
        let more: Option<Repair> = if lower.starts_with("ppt/notesslides/") {
            Some(pptx::lines_as_paragraphs)
        } else if lower.starts_with("ppt/slides/") {
            Some(pptx::without_empty_placeholders)
        } else {
            None
        };
        if let Some(repair) = more
            && let Some(fixed) =
                repair(text.as_deref().unwrap_or(&xml)).map_err(|e| e.to_string())?
        {
            text = Some(fixed);
        }
        if let Some(text) = text {
            changes.push((name, Some(text.into_bytes())));
        }
    }
    if let Some((_, main)) = pkg.office_kind().map_err(|e| e.to_string())?
        && let Some(pres) = pkg.part(&main).map_err(|e| e.to_string())?
        && let Some(fixed) = pptx::standard_notes_page(&pres).map_err(|e| e.to_string())?
    {
        changes.push((main, Some(fixed.into_bytes())));
    }
    pkg.rewrite(&changes).map_err(|e| e.to_string())
}

/// Read the finished deck back with the core's own reader and hold it to
/// the plan: every slide in order with its shapes and their text, and its
/// notes; and every paragraph's properties first and once.
fn verify_made(path: &Path, made: &[MadeSlide]) -> Result<(), String> {
    let off = |what: String| format!("the new file did not come out as specified ({what})");
    let mut pkg = Package::open(path, Deadline::after(TIMEOUT)).map_err(|e| e.to_string())?;
    let Some((Format::Pptx, main)) = pkg.office_kind().map_err(|e| e.to_string())? else {
        return Err(off("it is not a deck".into()));
    };
    let mut deck = Deck::open(&mut pkg, &main).map_err(|e| e.to_string())?;
    if deck.slides.len() != made.len() {
        return Err(off(format!(
            "it has {} slides where {} were asked for",
            deck.slides.len(),
            made.len()
        )));
    }
    for (info, want) in deck.slides.clone().iter().zip(made) {
        let slide = deck.slide(&mut pkg, info).map_err(|e| e.to_string())?;
        let got: Vec<Made> = slide
            .shapes
            .iter()
            .map(|s| match (&s.kind, &s.content) {
                (Kind::Title, _) => Made::Title(s.text().unwrap_or_default()),
                (Kind::Table, Content::Table(rows)) => Made::Table(rows.clone()),
                (Kind::Picture, _) => Made::Picture,
                (Kind::Chart, _) => Made::Chart,
                _ => Made::Text(s.text().unwrap_or_default()),
            })
            .collect();
        if got != want.shapes {
            return Err(off(format!(
                "slide {} holds {got:?} where {:?} was asked for",
                slide.n, want.shapes
            )));
        }
        if slide.notes != want.notes {
            return Err(off(format!("slide {}'s notes differ", slide.n)));
        }
    }
    for name in drawn_parts(&pkg) {
        let Some(xml) = pkg.part(&name).map_err(|e| e.to_string())? else {
            continue;
        };
        if !pptx::paragraph_properties_in_place(&xml).map_err(|e| e.to_string())? {
            return Err(off(format!("a paragraph in {name} is malformed")));
        }
    }
    Ok(())
}

fn create_description() -> String {
    let palettes = palette::PALETTES
        .iter()
        .map(|p| format!("{} ({})", p.name, p.look))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "Create a new PowerPoint deck (.pptx) in a working folder. The file opens in PowerPoint, Keynote, and Google Slides. Each slide names a layout the app draws in the deck's palette: title (the opening slide: title and subtitle), section (a divider between parts), bullets, two_columns (two headed lists side by side), table, big_number (one figure and a caption), picture, chart (bar, line, or pie from numbers; a real chart the user can edit), and closing. Every slide has a title. Give each slide only the fields its layout shows and leave the others empty. Text takes **bold**, *italic*, and [links](https://…), and no other markdown. A picture is a PNG or JPEG in a working folder; a name without a folder is looked for beside the new deck. notes become the slide's speaker notes. Palettes: {palettes}. Makes new files only; to change an existing deck use edit_pptx."
    )
}

#[async_trait]
impl Tool for CreatePptx {
    fn name(&self) -> &'static str {
        CREATE_PPTX
    }
    fn format(&self) -> Option<&'static str> {
        Some("pptx")
    }
    fn tier(&self) -> RiskTier {
        RiskTier::Write
    }
    fn def(&self) -> ToolDef {
        let bullets = json!({"type": "array", "items": {"type": "string"}});
        ToolDef {
            name: self.name().into(),
            description: create_description(),
            parameters: schema(
                json!({
                    "path": {"type": "string", "description": "Absolute path of the new .pptx file inside a working folder"},
                    "palette": {"type": "string", "enum": palette::PALETTES.iter().map(|p| p.name).collect::<Vec<_>>(), "description": format!("The deck's colors and fonts (default {})", palette::DEFAULT)},
                    "slides": {"type": "array", "description": "The slides in order", "items": {"type": "object", "properties": {
                        "layout": {"type": "string", "enum": LAYOUTS.map(Layout::name)},
                        "title": {"type": "string", "description": "Every slide's title"},
                        "subtitle": {"type": "string", "description": "title, section, and closing slides: a line under the title"},
                        "bullets": {"type": "array", "items": {"type": "string"}, "description": format!("bullets slides: up to {MAX_BULLETS}, one line each; two leading spaces set a bullet under the one before")},
                        "columns": {"type": "array", "description": format!("two_columns slides: exactly two, each up to {MAX_COLUMN_BULLETS} bullets"), "items": {"type": "object", "properties": {
                            "heading": {"type": "string", "description": "\"\" for none"},
                            "bullets": bullets
                        }, "required": ["heading", "bullets"]}},
                        "table": {"type": "array", "items": {"type": "array", "items": {"type": "string"}}, "description": format!("table slides: rows of cells, the first row the header; up to {MAX_TABLE_ROWS} rows and {MAX_TABLE_COLS} columns")},
                        "number": {"type": "string", "description": "big_number slides: the figure, such as 42% or $1.2M"},
                        "caption": {"type": "string", "description": "big_number, picture, and chart slides: a line saying what it shows"},
                        "picture": {"type": "string", "description": "picture slides: a PNG or JPEG file in a working folder"},
                        "chart": {"type": "object", "description": "chart slides", "properties": {
                            "type": {"type": "string", "enum": ["bar", "line", "pie"]},
                            "categories": {"type": "array", "items": {"type": "string"}, "description": "The labels along the axis, or of the slices"},
                            "series": {"type": "array", "description": format!("Up to {MAX_SERIES}; a pie has one, with up to {MAX_SLICES} slices"), "items": {"type": "object", "properties": {
                                "name": {"type": "string"},
                                "values": {"type": "array", "items": {"type": "number"}, "description": "One per category"}
                            }, "required": ["name", "values"]}}
                        }, "required": ["type", "categories", "series"]},
                        "notes": {"type": "string", "description": "Speaker notes"}
                    }, "required": ["layout", "title"]}}
                }),
                &["path", "slides"],
            ),
        }
    }
    fn arg_paths(&self, args: &Value) -> Vec<String> {
        let Some(raw) = opt_str(args, "path") else {
            return Vec::new();
        };
        let mut out = vec![raw.to_string()];
        out.extend(picture_sources(args).iter().map(|s| picture_raw(s, raw)));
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
            opt_str(args, "path").map(display_name).unwrap_or("a deck")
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
            .pptx_create(&planned.spec)
            .await
            .map_err(|e| ToolError::Failed(format!("{name} was not created: {e}")))?;

        let first = scratch(ctx, "built", "pptx")?;
        let last = scratch(ctx, "final", "pptx")?;
        let nested = scratch(ctx, "chart-data", "xlsx")?;
        let _cleanup = Scratch(vec![first.clone(), last.clone(), nested.clone()]);
        std::fs::write(&first, &built).map_err(|e| ToolError::Io(e.to_string()))?;
        let bytes = tokio::task::spawn_blocking({
            let (first, last) = (first.clone(), last.clone());
            let made = planned.made.clone();
            move || -> Result<Vec<u8>, String> {
                let mut pkg =
                    Package::open(&first, Deadline::after(TIMEOUT)).map_err(|e| e.to_string())?;
                let bytes = settled(&mut pkg, &nested)?;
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
            "slides": planned.made.len(),
            "tables": planned.tables,
            "charts": planned.charts,
            "pictures": planned.pictures,
        }))
    }
}

// --------------------------------------------------------------- edit_pptx

pub struct EditPptx;

/// The kinds of change, each its own list: every field of an entry is
/// required, so a model that fills in every field it is offered never
/// asks for two kinds of change at once.
const KINDS: [&str; 3] = ["replace", "rewrite", "duplicate"];

/// What an entry of each kind gives, for the refusal to name.
fn fields_of(kind: &str) -> &'static str {
    match kind {
        "replace" => "give slide and shape (their numbers from read_document), find, and replace",
        "rewrite" => "give slide and shape (their numbers from read_document), expect, and text",
        _ => {
            "give slide (its number from read_document), expect (its title), after (the slide the copy goes after), and texts (a list of shape and text, [] for none)"
        }
    }
}

fn number(obj: &Map<String, Value>, key: &str) -> Option<usize> {
    obj.get(key)
        .and_then(Value::as_u64)
        .filter(|n| *n > 0)
        .map(|n| n as usize)
}

fn text_field(obj: &Map<String, Value>, key: &str) -> Option<String> {
    obj.get(key).and_then(Value::as_str).map(str::to_string)
}

fn edits(args: &Value) -> Result<(Vec<Change>, Vec<Copy>), ToolError> {
    let mut changes = Vec::new();
    let mut copies = Vec::new();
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
            let empty = Map::new();
            let obj = item.as_object().unwrap_or(&empty);
            let ok = match kind {
                "replace" => match (
                    number(obj, "slide"),
                    number(obj, "shape"),
                    text_field(obj, "find"),
                    text_field(obj, "replace"),
                ) {
                    (Some(slide), Some(shape), Some(find), Some(with)) => {
                        changes.push(Change {
                            slide,
                            shape,
                            op: Op::Replace { find, with },
                        });
                        true
                    }
                    _ => false,
                },
                "rewrite" => match (
                    number(obj, "slide"),
                    number(obj, "shape"),
                    text_field(obj, "expect"),
                    text_field(obj, "text"),
                ) {
                    (Some(slide), Some(shape), Some(expect), Some(text)) => {
                        changes.push(Change {
                            slide,
                            shape,
                            op: Op::Rewrite { expect, text },
                        });
                        true
                    }
                    _ => false,
                },
                _ => {
                    let texts = match obj.get("texts") {
                        Some(Value::Array(list)) => list
                            .iter()
                            .map(|t| {
                                let t = t.as_object()?;
                                Some((number(t, "shape")?, text_field(t, "text")?))
                            })
                            .collect::<Option<Vec<_>>>(),
                        _ => None,
                    };
                    match (
                        number(obj, "slide"),
                        text_field(obj, "expect"),
                        number(obj, "after"),
                        texts,
                    ) {
                        (Some(slide), Some(expect), Some(after), Some(texts)) => {
                            copies.push(Copy {
                                slide,
                                expect,
                                after,
                                texts,
                            });
                            true
                        }
                        _ => false,
                    }
                }
            };
            if !ok {
                problems.push(format!("{kind} {}: {}", i + 1, fields_of(kind)));
            }
        }
    }
    if !problems.is_empty() {
        return Err(refused(problems));
    }
    if changes.is_empty() && copies.is_empty() {
        return Err(ToolError::InvalidArgs(
            "give at least one change in replace, rewrite, or duplicate".into(),
        ));
    }
    Ok((changes, copies))
}

/// The edited deck's bytes, made from the file as it is now and not yet
/// written: the dry run before the card and the real run share it.
async fn prepare_edit(
    args: &Value,
    ctx: &ToolCtx,
    write: bool,
) -> Result<(PathBuf, Edited), ToolError> {
    let raw = req_str(args, "path")?;
    let name = display_name(raw).to_string();
    let path = pptx_path(ctx, raw)?;
    let (changes, copies) = edits(args)?;
    refuse_if_open(&path, &name)?;
    let work_path = path.clone();
    let done = tokio::task::spawn_blocking(move || -> Result<Edited, ToolError> {
        let mut pkg =
            Package::open(&work_path, Deadline::after(TIMEOUT)).map_err(|e| failed(&name, e))?;
        let main = match pkg.office_kind().map_err(|e| failed(&name, e))? {
            Some((Format::Pptx, main)) => main,
            _ => {
                return Err(ToolError::Failed(format!(
                    "{name} is not a deck this tool can change"
                )));
            }
        };
        match pptx_edit::apply(&mut pkg, &main, &changes, &copies, write) {
            Ok(done) => Ok(done),
            Err(EditError::Office(e)) => Err(failed(&name, e)),
            Err(EditError::Refused(lines)) => Err(refused(lines)),
        }
    })
    .await
    .map_err(|e| ToolError::Failed(format!("{} was not changed: {e}", display_name(raw))))??;
    Ok((path, done))
}

/// The changed deck read back and held to what the changes promised,
/// before it replaces the file.
fn verify_edit(path: &Path, expected: &[Vec<Expected>]) -> Result<(), String> {
    let mut pkg = Package::open(path, Deadline::after(TIMEOUT)).map_err(|e| e.to_string())?;
    let Some((Format::Pptx, main)) = pkg.office_kind().map_err(|e| e.to_string())? else {
        return Err("the changed file is not a deck".into());
    };
    let mut deck = Deck::open(&mut pkg, &main).map_err(|e| e.to_string())?;
    if deck.slides.len() != expected.len() {
        return Err(format!(
            "the change did not come out as specified (the deck has {} slides where {} were planned)",
            deck.slides.len(),
            expected.len()
        ));
    }
    for (info, want) in deck.slides.clone().iter().zip(expected) {
        let slide = deck.slide(&mut pkg, info).map_err(|e| e.to_string())?;
        if &pptx_edit::expected_of(&slide) != want {
            return Err(format!(
                "the change did not come out as specified (at slide {})",
                slide.n
            ));
        }
    }
    Ok(())
}

#[async_trait]
impl Tool for EditPptx {
    fn name(&self) -> &'static str {
        EDIT_PPTX
    }
    fn format(&self) -> Option<&'static str> {
        Some("pptx")
    }
    fn tier(&self) -> RiskTier {
        RiskTier::Write
    }
    fn def(&self) -> ToolDef {
        ToolDef {
            name: self.name().into(),
            description: "Change an existing PowerPoint deck (.pptx) in a working folder, keeping everything else in it as it is: its design, pictures, charts, notes, and the look of every piece of text not changed. Read it with read_document first: slides are numbered there, and each slide's shapes are numbered in its index entry; each change names a slide and a shape by those numbers. Put each change in the list for its kind; leave the other lists empty. replace: one phrase in a shape or in a table's cells, in the look of the words around it; it must appear exactly once in that shape, and it changes text within one paragraph: <br> in find or replace is a line break inside the paragraph, as read_document shows it, and a new bullet or line needs rewrite. rewrite: a text shape's whole new text, written as read_document shows it. Each line is a paragraph, and <br> is a line break inside one. In a shape shown as bullets, start each bullet with \"- \" and two more spaces for each level down; each bullet takes the look of the bullets at its level. Lines left as they were keep their look exactly, and a changed line keeps the look of the words it does not change. An empty placeholder takes text too. expect is the shape's whole text now, copied as read_document showed it, bullet marks and <br> included or not. duplicate: a copy of a slide, with any change this call makes to it, placed after another, with new text for any of its shapes (numbered as on the slide it copies); a copy leaves its speaker notes and comments behind, and a slide with a chart, diagram, video, or embedded object cannot be copied. New text is plain: no markdown. All the changes are made together or not at all: if anything does not match, nothing is changed and the reasons come back. A deck that asks for a password to change it is refused. The file must not be open in another program.".into(),
            parameters: schema(
                json!({
                    "path": {"type": "string", "description": "Absolute path of the .pptx file inside a working folder"},
                    "replace": {"type": "array", "description": "Phrases to change", "items": {"type": "object", "properties": {
                        "slide": {"type": "integer", "description": "The slide's number from read_document"},
                        "shape": {"type": "integer", "description": "The shape's number on that slide"},
                        "find": {"type": "string", "description": "The phrase as it appears in the shape"},
                        "replace": {"type": "string", "description": "What replaces it"}
                    }, "required": ["slide", "shape", "find", "replace"]}},
                    "rewrite": {"type": "array", "description": "Shapes to give new whole text", "items": {"type": "object", "properties": {
                        "slide": {"type": "integer", "description": "The slide's number from read_document"},
                        "shape": {"type": "integer", "description": "The shape's number on that slide"},
                        "expect": {"type": "string", "description": "The shape's whole text now; \"\" for an empty one"},
                        "text": {"type": "string", "description": "Its new whole text, one line to a paragraph"}
                    }, "required": ["slide", "shape", "expect", "text"]}},
                    "duplicate": {"type": "array", "description": "Slides to copy", "items": {"type": "object", "properties": {
                        "slide": {"type": "integer", "description": "The number from read_document of the slide to copy"},
                        "expect": {"type": "string", "description": "That slide's title now; \"\" for a slide with none"},
                        "after": {"type": "integer", "description": "The number of the slide the copy goes after, as numbered now"},
                        "texts": {"type": "array", "description": "New text for the copy's shapes; [] to keep its text", "items": {"type": "object", "properties": {
                            "shape": {"type": "integer"},
                            "text": {"type": "string"}
                        }, "required": ["shape", "text"]}}
                    }, "required": ["slide", "expect", "after", "texts"]}}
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
            opt_str(args, "path").map(display_name).unwrap_or("a deck")
        )
    }
    /// The changes as the model states them, for the card.
    fn preview(&self, args: &Value) -> Option<String> {
        let path = opt_str(args, "path")?;
        let (changes, copies) = edits(args).ok()?;
        let mut lines = vec![path.to_string(), String::new()];
        for c in &changes {
            lines.push(match &c.op {
                Op::Replace { find, with } => format!(
                    "Slide {}, shape {}: {} → {}",
                    c.slide,
                    c.shape,
                    quoted(find),
                    quoted(with)
                ),
                Op::Rewrite { expect, text } => format!(
                    "Slide {}, shape {}: {} → {}",
                    c.slide,
                    c.shape,
                    quoted(expect),
                    quoted(text)
                ),
            });
        }
        for copy in &copies {
            let mut text = format!(
                "Copy slide {} ({}) after slide {}",
                copy.slide,
                quoted(&copy.expect),
                copy.after
            );
            for (shape, new) in &copy.texts {
                text.push_str(&format!("\n  shape {shape}: {}", quoted(new)));
            }
            lines.push(text);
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
        let check = scratch(ctx, "edited", "pptx")?;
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
            "slides": done.expected.len(),
        }))
    }
}

#[cfg(test)]
mod tests;
