//! PowerPoint decks: slides in presentation order, each with its title,
//! the text of its shapes, its tables, and its speaker notes.

use std::collections::HashMap;

use roxmltree::Node;

use super::{
    OfficeError, Package, Warnings, attr, child, children, elements, markdown_table, parse_xml,
    rel_id,
};

pub const IMAGES: &str = "Images are not extracted.";
pub const CHARTS: &str = "Charts are not extracted.";
pub const DIAGRAMS: &str = "SmartArt diagrams are not extracted.";
pub const MEDIA: &str = "Audio and video are not extracted.";

/// The deepest outline level a slide paragraph can have; anything the
/// file claims beyond it is treated as this, never used as a size.
const MAX_LEVEL: usize = 8;

pub struct Deck {
    pub slides: Vec<SlideInfo>,
    pub warnings: Warnings,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlideInfo {
    pub n: usize,
    pub part: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Slide {
    pub n: usize,
    pub hidden: bool,
    pub title: Option<String>,
    pub shapes: Vec<Shape>,
    pub notes: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Shape {
    Text {
        /// The placeholder kind ("body", "subTitle"); `None` for a free
        /// text box.
        placeholder: Option<String>,
        lines: Vec<Line>,
    },
    Table {
        rows: Vec<Vec<String>>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Line {
    pub level: usize,
    pub text: String,
}

impl Deck {
    pub fn open(pkg: &mut Package, main_part: &str) -> Result<Self, OfficeError> {
        let text = pkg
            .part(main_part)?
            .ok_or_else(|| OfficeError::Unreadable(format!("the part {main_part} is missing")))?;
        let rels = pkg.rels(main_part)?;
        let by_id: HashMap<&str, &str> = rels
            .iter()
            .map(|r| (r.id.as_str(), r.target.as_str()))
            .collect();
        let doc = parse_xml(&text)?;
        let mut slides = Vec::new();
        if let Some(list) = child(doc.root_element(), "sldIdLst") {
            for id in children(list, "sldId") {
                if let Some(part) = rel_id(id).and_then(|rid| by_id.get(rid)) {
                    slides.push(SlideInfo {
                        n: slides.len() + 1,
                        part: part.to_string(),
                    });
                }
            }
        }
        Ok(Self {
            slides,
            warnings: Warnings::default(),
        })
    }

    pub fn slide(&mut self, pkg: &mut Package, info: &SlideInfo) -> Result<Slide, OfficeError> {
        let text = pkg
            .part(&info.part)?
            .ok_or_else(|| OfficeError::Unreadable(format!("the part {} is missing", info.part)))?;
        let doc = parse_xml(&text)?;
        let root = doc.root_element();
        let hidden =
            attr(root, "show").is_some_and(|s| s == "0" || s.eq_ignore_ascii_case("false"));
        let mut shapes = Vec::new();
        let mut title = None;
        if let Some(tree) = child(root, "cSld").and_then(|c| child(c, "spTree")) {
            self.shapes(tree, &mut shapes, &mut title);
        }
        let notes = pkg
            .rels(&info.part)?
            .into_iter()
            .find(|r| r.kind.ends_with("/notesSlide"))
            .map(|r| r.target);
        let notes = match notes {
            Some(part) => self.notes(pkg, &part)?,
            None => None,
        };
        Ok(Slide {
            n: info.n,
            hidden,
            title,
            shapes,
            notes,
        })
    }

    fn shapes(&mut self, tree: Node, out: &mut Vec<Shape>, title: &mut Option<String>) {
        for node in elements(tree) {
            match node.tag_name().name() {
                "sp" => {
                    let placeholder = placeholder_type(node);
                    let lines = text_body(node);
                    match placeholder.as_deref() {
                        Some("title" | "ctrTitle") => {
                            if title.is_none() && !lines.is_empty() {
                                *title = Some(
                                    lines
                                        .iter()
                                        .map(|l| l.text.as_str())
                                        .collect::<Vec<_>>()
                                        .join(" "),
                                );
                            }
                        }
                        Some("sldNum" | "dt" | "ftr") => {}
                        _ => {
                            if !lines.is_empty() {
                                out.push(Shape::Text { placeholder, lines });
                            }
                        }
                    }
                }
                "grpSp" => self.shapes(node, out, title),
                "graphicFrame" => {
                    let data = child(node, "graphic").and_then(|g| child(g, "graphicData"));
                    let Some(data) = data else {
                        continue;
                    };
                    if let Some(tbl) = child(data, "tbl") {
                        let rows = children(tbl, "tr")
                            .map(|tr| {
                                children(tr, "tc")
                                    .map(|tc| {
                                        text_body(tc)
                                            .iter()
                                            .map(|l| l.text.as_str())
                                            .collect::<Vec<_>>()
                                            .join("\n")
                                    })
                                    .collect()
                            })
                            .collect();
                        out.push(Shape::Table { rows });
                    } else if elements(data).any(|c| c.tag_name().name() == "chart") {
                        self.warnings.note(CHARTS);
                    } else if attr(data, "uri").is_some_and(|u| u.contains("/diagram")) {
                        self.warnings.note(DIAGRAMS);
                    }
                }
                "pic" => {
                    let media = child(node, "nvPicPr")
                        .and_then(|n| child(n, "nvPr"))
                        .is_some_and(|n| {
                            elements(n)
                                .any(|c| matches!(c.tag_name().name(), "videoFile" | "audioFile"))
                        });
                    self.warnings.note(if media { MEDIA } else { IMAGES });
                }
                _ => {}
            }
        }
    }

    fn notes(&mut self, pkg: &mut Package, part: &str) -> Result<Option<String>, OfficeError> {
        let Some(text) = pkg.part(part)? else {
            return Ok(None);
        };
        let doc = parse_xml(&text)?;
        let Some(tree) = child(doc.root_element(), "cSld").and_then(|c| child(c, "spTree")) else {
            return Ok(None);
        };
        let mut lines = Vec::new();
        for node in elements(tree).filter(|n| n.tag_name().name() == "sp") {
            if placeholder_type(node).as_deref() == Some("body") {
                lines.extend(text_body(node).into_iter().map(|l| l.text));
            }
        }
        let joined = lines.join("\n");
        Ok((!joined.trim().is_empty()).then_some(joined))
    }
}

impl Slide {
    /// The slide as markdown: a heading, the text as bullets where it
    /// came from a placeholder, tables, and the notes as a quote.
    pub fn markdown(&self) -> String {
        let mut out = match &self.title {
            Some(t) => format!("## Slide {}: {}", self.n, t),
            None => format!("## Slide {}", self.n),
        };
        if self.hidden {
            out.push_str(" (hidden)");
        }
        for shape in &self.shapes {
            out.push_str("\n\n");
            match shape {
                Shape::Text { placeholder, lines } => {
                    let bullets = placeholder.is_some();
                    let rendered: Vec<String> = lines
                        .iter()
                        .map(|l| {
                            if bullets {
                                format!("{}- {}", "  ".repeat(l.level), l.text)
                            } else {
                                l.text.clone()
                            }
                        })
                        .collect();
                    out.push_str(&rendered.join("\n"));
                }
                Shape::Table { rows } => out.push_str(markdown_table(rows).trim_end()),
            }
        }
        if let Some(notes) = &self.notes {
            out.push_str("\n\n> Notes: ");
            out.push_str(&notes.replace('\n', "\n> "));
        }
        out
    }
}

fn placeholder_type(sp: Node) -> Option<String> {
    let ph = child(sp, "nvSpPr")
        .and_then(|n| child(n, "nvPr"))
        .and_then(|n| child(n, "ph"))?;
    Some(attr(ph, "type").unwrap_or("body").to_string())
}

/// The paragraphs of a shape's or cell's text body, blank ones dropped.
fn text_body(node: Node) -> Vec<Line> {
    let Some(body) = child(node, "txBody") else {
        return Vec::new();
    };
    children(body, "p")
        .filter_map(|p| {
            let level = child(p, "pPr")
                .and_then(|pr| attr(pr, "lvl"))
                .and_then(|l| l.parse::<usize>().ok())
                .unwrap_or(0)
                .min(MAX_LEVEL);
            let mut text = String::new();
            for c in elements(p) {
                match c.tag_name().name() {
                    "r" | "fld" => {
                        if let Some(t) = child(c, "t") {
                            text.push_str(t.text().unwrap_or(""));
                        }
                    }
                    "br" => text.push('\n'),
                    _ => {}
                }
            }
            (!text.trim().is_empty()).then_some(Line { level, text })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::office::{Deadline, testkit};

    #[test]
    fn slides_come_in_presentation_order_with_titles_tables_and_notes() {
        let slide1 = r#"<p:sp><p:nvSpPr><p:cNvPr id="2" name="Title 1"/><p:cNvSpPr/><p:nvPr><p:ph type="ctrTitle"/></p:nvPr></p:nvSpPr><p:txBody><a:p><a:r><a:t>Quarterly </a:t></a:r><a:r><a:t>Review</a:t></a:r></a:p></p:txBody></p:sp>
<p:sp><p:nvSpPr><p:cNvPr id="3" name="Subtitle 2"/><p:cNvSpPr/><p:nvPr><p:ph type="subTitle" idx="1"/></p:nvPr></p:nvSpPr><p:txBody><a:p><a:r><a:t>Q3</a:t></a:r></a:p><a:p><a:endParaRPr/></a:p></p:txBody></p:sp>
<p:sp><p:nvSpPr><p:cNvPr id="4" name="Slide Number"/><p:cNvSpPr/><p:nvPr><p:ph type="sldNum"/></p:nvPr></p:nvSpPr><p:txBody><a:p><a:fld type="slidenum"><a:t>1</a:t></a:fld></a:p></p:txBody></p:sp>"#;
        let slide2 = r#"<p:sp><p:nvSpPr><p:cNvPr id="2" name="Title"/><p:cNvSpPr/><p:nvPr><p:ph type="title"/></p:nvPr></p:nvSpPr><p:txBody><a:p><a:r><a:t>Numbers</a:t></a:r></a:p></p:txBody></p:sp>
<p:sp><p:nvSpPr><p:cNvPr id="3" name="Content"/><p:cNvSpPr/><p:nvPr><p:ph idx="1"/></p:nvPr></p:nvSpPr><p:txBody><a:p><a:r><a:t>Revenue up</a:t></a:r></a:p><a:p><a:pPr lvl="1"/><a:r><a:t>by 12%</a:t></a:r></a:p></p:txBody></p:sp>
<p:graphicFrame><p:nvGraphicFramePr><p:cNvPr id="5" name="Table"/></p:nvGraphicFramePr><a:graphic><a:graphicData uri="http://schemas.openxmlformats.org/drawingml/2006/table"><a:tbl><a:tr><a:tc><a:txBody><a:p><a:r><a:t>Region</a:t></a:r></a:p></a:txBody></a:tc><a:tc><a:txBody><a:p><a:r><a:t>Sales</a:t></a:r></a:p></a:txBody></a:tc></a:tr><a:tr><a:tc><a:txBody><a:p><a:r><a:t>North</a:t></a:r></a:p></a:txBody></a:tc><a:tc><a:txBody><a:p><a:r><a:t>10</a:t></a:r></a:p></a:txBody></a:tc></a:tr></a:tbl></a:graphicData></a:graphic></p:graphicFrame>
<p:pic><p:nvPicPr><p:cNvPr id="6" name="Picture"/><p:cNvPicPr/><p:nvPr/></p:nvPicPr></p:pic>"#;
        let slide3 = r#"<p:grpSp><p:sp><p:nvSpPr><p:cNvPr id="7" name="TextBox"/><p:cNvSpPr txBox="1"/><p:nvPr/></p:nvSpPr><p:txBody><a:p><a:r><a:t>Free text</a:t></a:r><a:br/><a:r><a:t>second line</a:t></a:r></a:p></p:txBody></p:sp></p:grpSp>
<p:graphicFrame><a:graphic><a:graphicData uri="http://schemas.openxmlformats.org/drawingml/2006/chart"><c:chart xmlns:c="http://schemas.openxmlformats.org/drawingml/2006/chart"/></a:graphicData></a:graphic></p:graphicFrame>"#;
        let notes2 = r#"<p:sp><p:nvSpPr><p:cNvPr id="2" name="Slide Image"/><p:cNvSpPr/><p:nvPr><p:ph type="sldImg"/></p:nvPr></p:nvSpPr></p:sp>
<p:sp><p:nvSpPr><p:cNvPr id="3" name="Notes"/><p:cNvSpPr/><p:nvPr><p:ph type="body" idx="1"/></p:nvPr></p:nvSpPr><p:txBody><a:p><a:r><a:t>Mention the outlook.</a:t></a:r></a:p><a:p><a:r><a:t>Then pause.</a:t></a:r></a:p></p:txBody></p:sp>"#;
        let bytes = testkit::pptx(&[
            (slide1, None, false),
            (slide2, Some(notes2), false),
            (slide3, None, true),
        ]);
        let dir = tempfile::TempDir::new().unwrap();
        let path = testkit::write(dir.path(), "t.pptx", &bytes);
        let mut pkg = Package::open(&path, Deadline::none()).unwrap();
        let (format, main) = pkg.office_kind().unwrap().unwrap();
        assert_eq!(format, super::super::Format::Pptx);
        let mut deck = Deck::open(&mut pkg, &main).unwrap();
        assert_eq!(deck.slides.len(), 3);

        let s1 = deck.slide(&mut pkg, &deck.slides[0].clone()).unwrap();
        assert_eq!(s1.title.as_deref(), Some("Quarterly Review"));
        assert_eq!(
            s1.shapes,
            vec![Shape::Text {
                placeholder: Some("subTitle".into()),
                lines: vec![Line {
                    level: 0,
                    text: "Q3".into()
                }]
            }]
        );
        assert_eq!(s1.markdown(), "## Slide 1: Quarterly Review\n\n- Q3");

        let s2 = deck.slide(&mut pkg, &deck.slides[1].clone()).unwrap();
        assert_eq!(
            s2.notes.as_deref(),
            Some("Mention the outlook.\nThen pause.")
        );
        assert_eq!(
            s2.markdown(),
            "## Slide 2: Numbers\n\n- Revenue up\n  - by 12%\n\n| Region | Sales |\n| --- | --- |\n| North | 10 |\n\n> Notes: Mention the outlook.\n> Then pause."
        );

        let s3 = deck.slide(&mut pkg, &deck.slides[2].clone()).unwrap();
        assert!(s3.hidden);
        assert_eq!(s3.title, None);
        assert_eq!(
            s3.markdown(),
            "## Slide 3 (hidden)\n\nFree text\nsecond line"
        );
        assert_eq!(deck.warnings.as_slice(), &[IMAGES, CHARTS]);
    }

    #[test]
    fn a_level_the_file_claims_is_clamped_never_used_as_a_size() {
        // The reviewer's slide: lvl="100000000000" asked for a 200 GB
        // string of indentation.
        let tree = r#"<p:sp><p:nvSpPr><p:cNvPr id="2" name="B"/><p:cNvSpPr/><p:nvPr><p:ph idx="1"/></p:nvPr></p:nvSpPr><p:txBody><a:p><a:pPr lvl="100000000000"/><a:r><a:t>deep</a:t></a:r></a:p><a:p><a:pPr lvl="18446744073709551615"/><a:r><a:t>deeper</a:t></a:r></a:p><a:p><a:pPr lvl="x"/><a:r><a:t>plain</a:t></a:r></a:p></p:txBody></p:sp>"#;
        let bytes = testkit::pptx(&[(tree, None, false)]);
        let dir = tempfile::TempDir::new().unwrap();
        let path = testkit::write(dir.path(), "t.pptx", &bytes);
        let mut pkg = Package::open(&path, Deadline::none()).unwrap();
        let (_, main) = pkg.office_kind().unwrap().unwrap();
        let mut deck = Deck::open(&mut pkg, &main).unwrap();
        let slide = deck.slide(&mut pkg, &deck.slides[0].clone()).unwrap();
        let Shape::Text { lines, .. } = &slide.shapes[0] else {
            panic!()
        };
        assert_eq!(
            lines.iter().map(|l| l.level).collect::<Vec<_>>(),
            vec![8, 8, 0]
        );
        assert_eq!(
            slide.markdown(),
            format!(
                "## Slide 1\n\n{0}- deep\n{0}- deeper\n- plain",
                "  ".repeat(8)
            )
        );
    }
}
