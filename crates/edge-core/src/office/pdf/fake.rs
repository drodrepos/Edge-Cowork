//! A PDF side for tests that works on small real PDFs: each carries its
//! pages, fields, and marks as a JSON comment line, so what the fake
//! prints and builds can be opened again, and the core's rewrite of the
//! details runs on it as on a file the platform saved. A file without
//! the comment reads as the pages, fields, and marks the fake was made
//! with.

use std::path::Path;
use std::sync::Mutex;
use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use super::details::{details_of, platform_like};
use super::*;

/// What a fake PDF holds.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FakeFile {
    pub pages: Vec<String>,
    /// Each page's turn, clockwise.
    pub turns: Vec<u16>,
    pub fields: Vec<Field>,
    pub marks: Vec<Mark>,
    pub facts: Facts,
    pub links: Vec<FakeLink>,
    /// Each page's pictures.
    pub pictures: Vec<usize>,
}

/// A link on a fake page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FakeLink {
    /// 1-based.
    pub page: usize,
    pub text: String,
    pub target: String,
}

/// What the platform's save puts in the details.
const SAVED_DETAILS: [(&str, &str); 4] = [
    (
        "Producer",
        "macOS Version 26.7.1 (Build 25G241) Quartz PDFContext",
    ),
    ("Creator", "Edge Cowork"),
    ("CreationDate", "D:20260930171527Z00'00'"),
    ("ModDate", "D:20260930171527Z00'00'"),
];

impl FakeFile {
    /// The file as the platform would save it, its own details replaced
    /// by the save's and its language dropped.
    pub fn saved(&self) -> Vec<u8> {
        let mut plain = self.clone();
        plain.facts.details.clear();
        plain.facts.lang = None;
        let json = serde_json::to_string(&plain).unwrap();
        platform_like(&json, self.pages.len(), &SAVED_DETAILS, "")
    }

    /// The file as its own program wrote it: its details and language
    /// as `facts` says.
    pub fn original(&self) -> Vec<u8> {
        let mut plain = self.clone();
        plain.facts.details.clear();
        let json = serde_json::to_string(&plain).unwrap();
        let details: Vec<(&str, &str)> = self
            .facts
            .details
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        let lang = self
            .facts
            .lang
            .as_ref()
            .map(|l| format!(" /Lang {}", super::details::pdf_text(l)))
            .unwrap_or_default();
        platform_like(&json, self.pages.len(), &details, &lang)
    }

    /// The fake file a PDF's bytes carry, with the details and language
    /// read from the file itself.
    pub fn read(bytes: &[u8]) -> Option<Self> {
        let line = bytes.split(|&b| b == b'\n').nth(1)?;
        let json = line.strip_prefix(b"%")?;
        let mut file: FakeFile = serde_json::from_slice(json).ok()?;
        file.turns.resize(file.pages.len(), 0);
        file.pictures.resize(file.pages.len(), 0);
        let details = details_of(bytes).unwrap_or_default();
        file.facts.details = details
            .into_iter()
            .filter(|(k, _)| ["Creator", "Producer", "CreationDate"].contains(&k.as_str()))
            .collect();
        let text = String::from_utf8_lossy(bytes);
        file.facts.lang = text
            .split("/Lang (")
            .nth(1)
            .and_then(|rest| rest.split(')').next().map(str::to_string));
        Some(file)
    }
}

/// The text a printed page would carry: the HTML's text, a block to a
/// line, split into pages where the HTML breaks them.
fn printed_pages(html: &str) -> Vec<String> {
    let body = html.split("<body>").nth(1).unwrap_or(html);
    let body = body.split("</body>").next().unwrap_or(body);
    let blocks = regex::Regex::new(
        r"</?(p|h[1-6]|li|div|tr|td|th|pre|blockquote|table|hr|br|figure|figcaption)\b[^>]*>",
    )
    .unwrap();
    let tags = regex::Regex::new(r"<[^>]*>").unwrap();
    body.split(super::html::PAGE_BREAK)
        .map(|page| {
            let text = blocks.replace_all(page, "\n");
            let text = tags.replace_all(&text, "");
            let text = text
                .replace("&lt;", "<")
                .replace("&gt;", ">")
                .replace("&quot;", "\"")
                .replace("&#39;", "'")
                .replace("&amp;", "&");
            text.lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .collect::<Vec<_>>()
                .join("\n")
        })
        .collect()
}

/// A PDF side that answers from memory. `print` keeps the HTML it was
/// given and hands back `printed` when set, else the pages it would
/// draw; `build` keeps the plan and hands back `built` when set, else the
/// document the plan describes.
pub struct FakePdf {
    pub pages: Vec<String>,
    pub fields: Vec<Field>,
    pub marks: Vec<Mark>,
    pub facts: Facts,
    pub locked: bool,
    /// How long `open` takes: PDFKit's open cannot be interrupted.
    pub delay: Duration,
    /// How long each page's text takes, for the deadline between pages.
    pub page_delay: Duration,
    pub printed: Option<Result<Vec<u8>, String>>,
    pub html: Mutex<Vec<String>>,
    pub built: Option<Result<Vec<u8>, PdfError>>,
    pub plans: Mutex<Vec<Build>>,
    /// The pages whose links were asked for, 0-based, in order.
    pub link_reads: std::sync::Arc<Mutex<Vec<usize>>>,
}

impl FakePdf {
    pub fn pages(pages: &[&str]) -> Self {
        Self {
            pages: pages.iter().map(|p| p.to_string()).collect(),
            fields: Vec::new(),
            marks: Vec::new(),
            facts: Facts::default(),
            locked: false,
            delay: Duration::ZERO,
            page_delay: Duration::ZERO,
            printed: None,
            html: Mutex::new(Vec::new()),
            built: None,
            plans: Mutex::new(Vec::new()),
            link_reads: Default::default(),
        }
    }

    /// The fake that reads every file from its own bytes.
    pub fn files() -> Self {
        Self::pages(&[])
    }

    fn file_at(&self, path: &Path) -> Result<FakeFile, PdfError> {
        let bytes = std::fs::read(path).map_err(|e| PdfError::Unreadable(e.to_string()))?;
        Ok(FakeFile::read(&bytes).unwrap_or_else(|| FakeFile {
            pages: self.pages.clone(),
            turns: vec![0; self.pages.len()],
            fields: self.fields.clone(),
            marks: self.marks.clone(),
            facts: self.facts.clone(),
            pictures: vec![0; self.pages.len()],
            ..FakeFile::default()
        }))
    }

    fn apply(&self, plan: &Build) -> Result<Vec<u8>, PdfError> {
        let mut sources = plan
            .sources
            .iter()
            .map(|p| self.file_at(p))
            .collect::<Result<Vec<_>, _>>()?;
        let base = sources
            .first_mut()
            .ok_or(PdfError::Unchanged("no sources".into()))?;
        for fill in &plan.fills {
            let field = base
                .fields
                .iter_mut()
                .find(|f| f.name == fill.field)
                .ok_or_else(|| PdfError::Unchanged(format!("no field {}", fill.field)))?;
            field.value = match &fill.value {
                FillValue::Text(t) | FillValue::Choose(t) => t.clone(),
                FillValue::Check(true) => "checked".into(),
                FillValue::Check(false) => "unchecked".into(),
            };
        }
        let mut removed: Vec<usize> = plan.remove.clone();
        removed.sort_unstable();
        for i in removed.into_iter().rev() {
            if i >= base.marks.len() {
                return Err(PdfError::Unchanged(format!("no mark {i}")));
            }
            base.marks.remove(i);
        }
        for h in &plan.highlights {
            let text = base.pages.get(h.page).cloned().unwrap_or_default();
            let found = text.matches(h.phrase.as_str()).count();
            if found == 0 {
                return Err(PdfError::Unchanged(format!(
                    "\"{}\" was not found on page {}",
                    h.phrase,
                    h.page + 1
                )));
            }
            for _ in 0..found {
                base.marks.push(Mark {
                    page: h.page + 1,
                    kind: "highlight".into(),
                    text: String::new(),
                    covers: h.phrase.clone(),
                    author: String::new(),
                });
            }
        }
        for n in &plan.notes {
            base.marks.push(Mark {
                page: n.page + 1,
                kind: "note".into(),
                text: n.text.clone(),
                covers: String::new(),
                author: String::new(),
            });
        }
        base.marks.sort_by_key(|m| m.page);

        let mut out = FakeFile {
            facts: sources[0].facts.clone(),
            ..FakeFile::default()
        };
        // As PDFKit does: a field keeps its value when its page is taken;
        // one from a later source loses its name and is given a plain one.
        let mut plain = 0;
        for take in &plan.pages {
            let source = sources
                .get(take.source)
                .ok_or_else(|| PdfError::Unchanged("no such source".into()))?;
            let text = source
                .pages
                .get(take.page)
                .ok_or_else(|| PdfError::Unchanged("no such page".into()))?;
            out.pages.push(text.clone());
            out.turns
                .push((source.turns.get(take.page).copied().unwrap_or(0) + take.turn) % 360);
            out.pictures
                .push(source.pictures.get(take.page).copied().unwrap_or(0));
            let at = out.pages.len();
            for f in source.fields.iter().filter(|f| f.page == take.page + 1) {
                let mut f = Field {
                    page: at,
                    ..f.clone()
                };
                if take.source != 0 {
                    plain += 1;
                    f.name = format!("text{plain}");
                }
                out.fields.push(f);
            }
            out.links.extend(
                source
                    .links
                    .iter()
                    .filter(|l| l.page == take.page + 1)
                    .map(|l| FakeLink {
                        page: at,
                        ..l.clone()
                    }),
            );
            if take.source == 0 {
                out.marks
                    .extend(
                        source
                            .marks
                            .iter()
                            .filter(|m| m.page == take.page + 1)
                            .map(|m| Mark {
                                page: at,
                                ..m.clone()
                            }),
                    );
            }
        }
        Ok(out.saved())
    }
}

struct Opened {
    file: FakeFile,
    delay: Duration,
    link_reads: std::sync::Arc<Mutex<Vec<usize>>>,
}

impl PdfDocument for Opened {
    fn page_count(&self) -> usize {
        self.file.pages.len()
    }
    fn page_text(&self, index: usize) -> String {
        std::thread::sleep(self.delay);
        self.file.pages.get(index).cloned().unwrap_or_default()
    }
    fn page_turn(&self, index: usize) -> u16 {
        self.file.turns.get(index).copied().unwrap_or(0)
    }
    fn page_pictures(&self, index: usize) -> usize {
        self.file.pictures.get(index).copied().unwrap_or(0)
    }
    fn page_links(&self, index: usize) -> Vec<crate::office::Link> {
        self.link_reads.lock().unwrap().push(index);
        self.file
            .links
            .iter()
            .filter(|l| l.page == index + 1)
            .map(|l| crate::office::Link {
                text: l.text.clone(),
                target: l.target.clone(),
            })
            .collect()
    }
    fn fields(&self) -> Vec<Field> {
        self.file.fields.clone()
    }
    fn marks(&self) -> Vec<Mark> {
        self.file.marks.clone()
    }
    fn facts(&self) -> Facts {
        self.file.facts.clone()
    }
}

#[async_trait]
impl Pdf for FakePdf {
    fn open(&self, path: &Path) -> Result<Box<dyn PdfDocument>, PdfError> {
        std::thread::sleep(self.delay);
        if self.locked {
            return Err(PdfError::Locked);
        }
        Ok(Box::new(Opened {
            file: self.file_at(path)?,
            delay: self.page_delay,
            link_reads: self.link_reads.clone(),
        }))
    }
    async fn print(&self, html: String, _paper: Paper) -> Result<Vec<u8>, String> {
        let pages = printed_pages(&html);
        self.html.lock().unwrap().push(html);
        if let Some(printed) = &self.printed {
            return printed.clone();
        }
        Ok(FakeFile {
            turns: vec![0; pages.len()],
            pages,
            ..FakeFile::default()
        }
        .saved())
    }
    fn build(&self, plan: &Build) -> Result<Vec<u8>, PdfError> {
        self.plans.lock().unwrap().push(plan.clone());
        if let Some(built) = &self.built {
            return built.clone();
        }
        self.apply(plan)
    }
}
