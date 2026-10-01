//! The PDF seam. The engine has no PDF parser or writer of its own: the
//! desktop shell supplies them on the platform's frameworks, and tests
//! supply a fake. The shell reads a document's pages, form fields, and
//! annotations, draws new pages from HTML, and builds a changed document
//! from a plan the core has already checked; the core decides everything
//! else, and holds what comes back to the plan.

use std::path::{Path, PathBuf};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum PdfError {
    #[error("is password-protected; remove the password and try again")]
    Locked,
    #[error("could not be read: {0}")]
    Unreadable(String),
    #[error("cannot be read in this build of the app")]
    Unavailable,
    #[error("could not be changed: {0}")]
    Unchanged(String),
}

/// Paper size and margin, in points.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Paper {
    pub width: f64,
    pub height: f64,
    pub margin: f64,
}

pub const LETTER: Paper = Paper {
    width: 612.0,
    height: 792.0,
    margin: 72.0,
};

pub const A4: Paper = Paper {
    width: 595.28,
    height: 841.89,
    margin: 72.0,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FieldKind {
    Text,
    Checkbox,
    /// A group of buttons of one name, one of which is chosen.
    Radio,
    /// A list or a drop-down.
    Choice,
    Signature,
    /// A push button, which holds no value.
    Button,
}

impl FieldKind {
    pub fn word(self) -> &'static str {
        match self {
            FieldKind::Text => "text",
            FieldKind::Checkbox => "checkbox",
            FieldKind::Radio => "radio buttons",
            FieldKind::Choice => "choice",
            FieldKind::Signature => "signature",
            FieldKind::Button => "button",
        }
    }
}

/// A form field, all its widgets taken together.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Field {
    pub name: String,
    pub kind: FieldKind,
    /// The text, the chosen option, or for a checkbox "checked" or
    /// "unchecked".
    pub value: String,
    /// What a radio group or a choice may be set to.
    pub options: Vec<String>,
    /// The 1-based page of its first widget.
    pub page: usize,
    pub read_only: bool,
}

/// An annotation a person added: a note, a highlight, a drawing. Form
/// widgets, links, and the pop-ups that belong to notes are not marks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Mark {
    /// 1-based.
    pub page: usize,
    /// "note", "highlight", "underline", "strikeout", "text box",
    /// "drawing", "shape", "stamp", or the PDF's own name for it.
    pub kind: String,
    /// What was written in it.
    pub text: String,
    /// For a highlight, underline, or strikeout: the page text under it.
    pub covers: String,
    pub author: String,
}

/// What the document is, beyond its pages.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Facts {
    /// Encrypted, though it opened without a password: its owner's
    /// restrictions would not survive a save.
    pub protected: bool,
    /// It carries a digital signature, which any change breaks.
    pub signed: bool,
    /// Its form is also kept in the XML form data that PDFKit cannot
    /// fill.
    pub xml_form: bool,
    /// It carries files attached inside it, which a save drops.
    pub attachments: bool,
    /// The document's language, as readers of it aloud take it.
    pub lang: Option<String>,
    /// The details a save replaces: Creator, Producer, and CreationDate,
    /// each as PDF text (a date as `D:YYYYMMDDHHmmSSZ`).
    pub details: Vec<(String, String)>,
}

/// An opened PDF. Lives on the thread that opened it; the tool never
/// moves one across threads.
pub trait PdfDocument {
    fn page_count(&self) -> usize;
    /// The text of one page, 0-based; empty for a page with no text
    /// layer (a scan) or an index past the end.
    fn page_text(&self, index: usize) -> String;
    /// How far the page is turned clockwise: 0, 90, 180, or 270.
    fn page_turn(&self, index: usize) -> u16;
    /// How many pictures the page draws; the reader does not read them,
    /// and says so.
    fn page_pictures(&self, index: usize) -> usize;
    /// One page's links to web and mail addresses, 0-based; read only
    /// for the pages a reply shows.
    fn page_links(&self, index: usize) -> Vec<crate::office::Link>;
    /// The form's fields, in page order.
    fn fields(&self) -> Vec<Field>;
    /// Every page's marks, page by page, each page's in the order the
    /// page lists them: the order `Build::remove` counts in.
    fn marks(&self) -> Vec<Mark>;
    fn facts(&self) -> Facts;
}

/// A page of the built document: a page of one of the sources, turned
/// clockwise by `turn` degrees more than it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Take {
    pub source: usize,
    /// 0-based.
    pub page: usize,
    pub turn: u16,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FillValue {
    Text(String),
    Check(bool),
    /// A radio group's or a choice's option.
    Choose(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fill {
    pub field: String,
    pub value: FillValue,
}

/// Every place `phrase` appears on the page, highlighted. The phrase is
/// the page's own text, as `page_text` gives it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Highlight {
    /// 0-based, in the first source.
    pub page: usize,
    pub phrase: String,
}

/// A note beside the first place `near` appears on the page, or in the
/// page's top corner when `near` is empty. `near` is the page's own
/// text, as `page_text` gives it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Note {
    /// 0-based, in the first source.
    pub page: usize,
    pub text: String,
    pub near: String,
}

/// A document built from sources: the first is the one changed, and the
/// others lend pages. Fills, marks, and removals apply to the first
/// source's pages before the pages are taken.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Build {
    pub sources: Vec<PathBuf>,
    pub pages: Vec<Take>,
    pub fills: Vec<Fill>,
    pub highlights: Vec<Highlight>,
    pub notes: Vec<Note>,
    /// Marks of the first source to take away, by their place in
    /// `marks()`, 0-based.
    pub remove: Vec<usize>,
}

#[async_trait]
pub trait Pdf: Send + Sync {
    fn open(&self, path: &Path) -> Result<Box<dyn PdfDocument>, PdfError>;
    /// The PDF the platform's web engine prints for `html` on `paper`.
    /// `Err` is a sentence saying why not.
    async fn print(&self, html: String, paper: Paper) -> Result<Vec<u8>, String>;
    /// The bytes of the document `plan` describes.
    fn build(&self, plan: &Build) -> Result<Vec<u8>, PdfError>;
}

/// The PDF side for builds without a platform PDF framework.
pub struct NoPdf;

#[async_trait]
impl Pdf for NoPdf {
    fn open(&self, _path: &Path) -> Result<Box<dyn PdfDocument>, PdfError> {
        Err(PdfError::Unavailable)
    }
    async fn print(&self, _html: String, _paper: Paper) -> Result<Vec<u8>, String> {
        Err("PDFs cannot be made in this build of the app".into())
    }
    fn build(&self, _plan: &Build) -> Result<Vec<u8>, PdfError> {
        Err(PdfError::Unavailable)
    }
}

pub mod details;
#[cfg(test)]
pub(crate) mod fake;
pub mod html;
