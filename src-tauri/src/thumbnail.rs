//! A picture of a file's first page, drawn by the system's thumbnail
//! service and held in memory, never on disk.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::mpsc;
use std::time::Duration;

use objc2::AnyThread;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2_app_kit::{NSBitmapImageFileType, NSBitmapImageRep};
use objc2_foundation::{NSDictionary, NSError, NSSize, NSString, NSURL};
use objc2_quick_look_thumbnailing::{
    QLThumbnailGenerationRequest, QLThumbnailGenerationRequestRepresentationTypes,
    QLThumbnailGenerator, QLThumbnailRepresentation,
};

/// The box a page is drawn to fit, in pixels: twice a card's width, for
/// a sharp picture on a dense screen, and room for a tall page's top.
const WIDTH: f64 = 480.0;
const HEIGHT: f64 = 640.0;
const WAIT: Duration = Duration::from_secs(20);
/// How many files' pictures are kept at once.
const KEPT: usize = 120;
/// How long a file the system did not draw is left alone before it is
/// asked for again.
const RETRY: Duration = Duration::from_secs(120);

/// The file kinds a card may open and picture, with the words a card
/// names each by: documents, text, and pictures. Anything a default
/// program would run, and web pages, which load what they name, are
/// left out.
const KINDS: &[(&str, &str)] = &[
    ("docx", "Word document"),
    ("xlsx", "Excel workbook"),
    ("pptx", "PowerPoint presentation"),
    ("pdf", "PDF"),
    ("md", "Markdown text"),
    ("txt", "Text"),
    ("csv", "CSV table"),
    ("tsv", "TSV table"),
    ("rtf", "Rich text"),
    ("png", "PNG picture"),
    ("jpg", "JPEG picture"),
    ("jpeg", "JPEG picture"),
    ("gif", "GIF picture"),
];

fn extension(path: &Path) -> Option<String> {
    Some(path.extension()?.to_str()?.to_ascii_lowercase())
}

fn known(path: &Path) -> Option<&'static str> {
    let ext = extension(path)?;
    KINDS
        .iter()
        .find(|(e, _)| *e == ext)
        .map(|(_, words)| *words)
}

/// Whether a card may open this file and show its first page.
pub fn opens(path: &Path) -> bool {
    known(path).is_some()
}

/// The kind a card names: a kind that opens in words, any other
/// extension in capitals, and "File" for a name with none.
pub fn kind(path: &Path) -> String {
    match (known(path), extension(path)) {
        (Some(words), _) => words.to_string(),
        (None, Some(ext)) => format!("{} file", ext.to_uppercase()),
        (None, None) => "File".to_string(),
    }
}

/// What a card shows of its file.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Picture {
    /// The first page as a PNG, base64. Absent when the system drew
    /// nothing.
    pub picture: Option<String>,
    /// A workbook whose first sheet holds formulas with no stored
    /// results: the picture shows those cells empty.
    pub awaits_results: bool,
    /// Names the file as it was when this picture was drawn. A card
    /// hands it back with its next ask and is told when nothing has
    /// changed. Empty when nothing was drawn, so the next ask is plain.
    pub mark: String,
}

struct Kept {
    path: PathBuf,
    /// The file's modified time and size when it was looked at: a file
    /// changed since, by anything, is drawn again.
    mark: String,
    picture: Picture,
    looked: std::time::Instant,
}

/// The pictures in memory, least recently used first.
struct Pictures {
    kept: Mutex<Vec<Kept>>,
    room: usize,
    retry: Duration,
}

static PICTURES: Pictures = Pictures {
    kept: Mutex::new(Vec::new()),
    room: KEPT,
    retry: RETRY,
};

/// The picture of the file at `path` as it is now, or `None` when the
/// card already holds it (`have` is the mark of the one it holds).
/// Blocks until the service answers; call it off the async workers.
pub fn picture(path: &Path, have: Option<&str>) -> std::io::Result<Option<Picture>> {
    PICTURES.look(path, have, first_page)
}

impl Pictures {
    fn look(
        &self,
        path: &Path,
        have: Option<&str>,
        draw: impl Fn(&Path) -> Result<Vec<u8>, String>,
    ) -> std::io::Result<Option<Picture>> {
        let meta = std::fs::metadata(path)?;
        let modified = meta
            .modified()?
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let mark = format!("{modified}-{}", meta.len());
        // An ask is a use, whichever way it is answered: what cards on
        // screen hold is the last to go.
        if let Ok(mut kept) = self.kept.lock()
            && let Some(at) = kept.iter().position(|k| k.path == path && k.mark == mark)
            && (kept[at].picture.picture.is_some() || kept[at].looked.elapsed() < self.retry)
        {
            let used = kept.remove(at);
            let picture = used.picture.clone();
            kept.push(used);
            // A card that holds this very picture is sent nothing; one
            // told earlier that nothing was drawn is told so again.
            let held = !picture.mark.is_empty() && have == Some(picture.mark.as_str());
            return Ok((!held).then_some(picture));
        }
        if have == Some(mark.as_str()) {
            return Ok(None);
        }
        let page = draw(path)
            .ok()
            .map(|png| edge_core::office::picture::base64(&png));
        let picture = Picture {
            mark: if page.is_some() {
                mark.clone()
            } else {
                String::new()
            },
            picture: page,
            awaits_results: extension(path).as_deref() == Some("xlsx")
                && edge_core::office::xlsx::first_sheet_awaits_results(
                    path,
                    edge_core::office::Deadline::after(Duration::from_secs(5)),
                ),
        };
        if let Ok(mut kept) = self.kept.lock() {
            kept.retain(|k| k.path != path);
            kept.push(Kept {
                path: path.to_path_buf(),
                mark,
                picture: picture.clone(),
                looked: std::time::Instant::now(),
            });
            if kept.len() > self.room {
                kept.remove(0);
            }
        }
        Ok(Some(picture))
    }
}

/// The first page of the file at `path` as a PNG.
fn first_page(path: &Path) -> Result<Vec<u8>, String> {
    first_page_within(path, WAIT)
}

fn first_page_within(path: &Path, wait: Duration) -> Result<Vec<u8>, String> {
    let url = NSURL::fileURLWithPath(&NSString::from_str(&path.to_string_lossy()));
    let request = unsafe {
        QLThumbnailGenerationRequest::initWithFileAtURL_size_scale_representationTypes(
            QLThumbnailGenerationRequest::alloc(),
            &url,
            NSSize::new(WIDTH, HEIGHT),
            1.0,
            QLThumbnailGenerationRequestRepresentationTypes::Thumbnail,
        )
    };
    let (tx, rx) = mpsc::channel();
    let tx = Mutex::new(Some(tx));
    let done = block2::RcBlock::new(
        move |picture: *mut QLThumbnailRepresentation, error: *mut NSError| {
            let result = match unsafe { picture.as_ref() } {
                Some(picture) => png(picture),
                None => Err(match unsafe { error.as_ref() } {
                    Some(e) => e.localizedDescription().to_string(),
                    None => "no picture came back".to_string(),
                }),
            };
            if let Some(tx) = tx.lock().ok().and_then(|mut t| t.take()) {
                let _ = tx.send(result);
            }
        },
    );
    let generator = unsafe { QLThumbnailGenerator::sharedGenerator() };
    unsafe { generator.generateBestRepresentationForRequest_completionHandler(&request, &done) };
    match rx.recv_timeout(wait) {
        Ok(result) => result,
        Err(_) => {
            unsafe { generator.cancelRequest(&request) };
            Err("the picture took too long to draw".to_string())
        }
    }
}

fn png(picture: &QLThumbnailRepresentation) -> Result<Vec<u8>, String> {
    let failed = || "the picture couldn't be converted".to_string();
    let tiff = unsafe { picture.NSImage() }
        .TIFFRepresentation()
        .ok_or_else(failed)?;
    let bitmap: Retained<NSBitmapImageRep> =
        NSBitmapImageRep::imageRepWithData(&tiff).ok_or_else(failed)?;
    let none = NSDictionary::<NSString, AnyObject>::new();
    let data =
        unsafe { bitmap.representationUsingType_properties(NSBitmapImageFileType::PNG, &none) }
            .ok_or_else(failed)?;
    Ok(data.to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_documents_text_and_pictures_open_and_every_kind_has_its_words() {
        for (name, words) in [
            ("Garden plan.docx", "Word document"),
            ("Budget.XLSX", "Excel workbook"),
            ("deck.pptx", "PowerPoint presentation"),
            ("memo.pdf", "PDF"),
            ("notes.md", "Markdown text"),
            ("beds.csv", "CSV table"),
            ("logo.png", "PNG picture"),
        ] {
            assert!(opens(Path::new(name)), "{name}");
            assert_eq!(kind(Path::new(name)), words);
        }
        for (name, words) in [
            ("setup.command", "COMMAND file"),
            ("run.sh", "SH file"),
            ("page.html", "HTML file"),
            ("drawing.svg", "SVG file"),
            ("Tool.app", "APP file"),
            ("macro.xlsm", "XLSM file"),
            ("v1.2/notes", "File"),
            (".md", "File"),
        ] {
            assert!(!opens(Path::new(name)), "{name}");
            assert_eq!(kind(Path::new(name)), words);
        }
    }

    fn pictures(room: usize, retry: Duration) -> Pictures {
        Pictures {
            kept: Mutex::new(Vec::new()),
            room,
            retry,
        }
    }

    #[test]
    fn a_picture_is_drawn_once_until_its_file_changes_and_a_card_holding_it_is_told_so() {
        let dir = tempfile::TempDir::new().unwrap();
        let file = dir.path().join("plan.md");
        std::fs::write(&file, "# Plan").unwrap();
        let draws = std::cell::Cell::new(0);
        let draw = |_: &Path| {
            draws.set(draws.get() + 1);
            Ok(format!("page {}", draws.get()).into_bytes())
        };
        let kept = pictures(8, RETRY);
        let first = kept.look(&file, None, draw).unwrap().unwrap();
        assert!(first.picture.is_some() && !first.awaits_results);
        assert_eq!(kept.look(&file, None, draw).unwrap(), Some(first.clone()));
        assert_eq!(draws.get(), 1, "the same file is drawn once");
        assert_eq!(
            kept.look(&file, Some(&first.mark), draw).unwrap(),
            None,
            "a card that holds this picture is sent nothing"
        );

        // Edited in its own program, by a later turn, or by a command.
        std::fs::write(&file, "# Plan for 2027").unwrap();
        let second = kept.look(&file, Some(&first.mark), draw).unwrap().unwrap();
        assert_ne!(second.picture, first.picture);
        assert_eq!(draws.get(), 2);

        assert!(kept.look(&dir.path().join("gone.md"), None, draw).is_err());
    }

    #[test]
    fn a_file_the_system_did_not_draw_is_left_alone_for_a_while_then_tried_again() {
        let dir = tempfile::TempDir::new().unwrap();
        let file = dir.path().join("damaged.docx");
        std::fs::write(&file, "not a document").unwrap();
        let tries = std::cell::Cell::new(0);
        let fail = |_: &Path| {
            tries.set(tries.get() + 1);
            Err("no picture came back".to_string())
        };
        let patient = pictures(8, RETRY);
        let failed = patient.look(&file, None, fail).unwrap().unwrap();
        assert_eq!(
            (failed.picture.as_deref(), failed.mark.as_str()),
            (None, "")
        );
        // The card hands back the empty mark: still an answer, and no new try.
        assert_eq!(patient.look(&file, Some(""), fail).unwrap(), Some(failed));
        assert_eq!(tries.get(), 1);

        let impatient = pictures(8, Duration::ZERO);
        impatient.look(&file, None, fail).unwrap();
        let drawn = impatient
            .look(&file, None, |_| Ok(b"page".to_vec()))
            .unwrap()
            .unwrap();
        assert!(drawn.picture.is_some(), "tried again once the wait is over");
    }

    #[test]
    fn a_picture_in_use_outlasts_ones_that_are_not() {
        let dir = tempfile::TempDir::new().unwrap();
        let file = |name: &str| {
            let path = dir.path().join(name);
            std::fs::write(&path, name).unwrap();
            path
        };
        let (a, b, c) = (file("a.md"), file("b.md"), file("c.md"));
        let draws = std::cell::RefCell::new(Vec::new());
        let draw = |path: &Path| {
            draws
                .borrow_mut()
                .push(path.file_name().unwrap().to_string_lossy().into_owned());
            Ok(b"page".to_vec())
        };
        let kept = pictures(2, RETRY);
        let held = kept.look(&a, None, draw).unwrap().unwrap().mark;
        kept.look(&b, None, draw).unwrap();
        // A card on screen asks with the mark of the picture it holds.
        assert_eq!(kept.look(&a, Some(&held), draw).unwrap(), None);
        kept.look(&c, None, draw).unwrap();
        // A second card for the same file, or the task opened again.
        kept.look(&a, None, draw).unwrap();
        assert_eq!(*draws.borrow(), ["a.md", "b.md", "c.md"]);
    }

    /// The system's thumbnail service is a separate process that a build
    /// machine may not run: `cargo test -p edge-app -- --ignored first_page`.
    #[test]
    #[ignore = "needs the system's thumbnail service"]
    fn the_first_page_of_a_pdf_and_a_text_file_comes_back_as_a_png() {
        let dir = tempfile::TempDir::new().unwrap();
        let stream = b"BT /F1 28 Tf 72 700 Td (Garden memo) Tj ET";
        let objects: Vec<Vec<u8>> = vec![
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 4 0 R \
              /Resources << /Font << /F1 5 0 R >> >> >>"
                .to_vec(),
            [
                format!("<< /Length {} >>\nstream\n", stream.len()).as_bytes(),
                stream,
                b"\nendstream",
            ]
            .concat(),
            b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
        ];
        let mut pdf = b"%PDF-1.4\n".to_vec();
        let mut offsets = Vec::new();
        for (i, object) in objects.iter().enumerate() {
            offsets.push(pdf.len());
            pdf.extend(format!("{} 0 obj\n", i + 1).as_bytes());
            pdf.extend(object);
            pdf.extend(b"\nendobj\n");
        }
        let xref = pdf.len();
        pdf.extend(b"xref\n0 6\n0000000000 65535 f \n");
        for offset in offsets {
            pdf.extend(format!("{offset:010} 00000 n \n").as_bytes());
        }
        pdf.extend(
            format!("trailer\n<< /Size 6 /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n").as_bytes(),
        );
        let memo = dir.path().join("memo.pdf");
        std::fs::write(&memo, pdf).unwrap();
        let notes = dir.path().join("notes.md");
        std::fs::write(&notes, "# Garden notes\n\nWater on Tuesdays.\n").unwrap();

        // The first Apple-framework call in a test binary lists every
        // file beside the executable, which can take minutes here and
        // nothing in the app.
        let patient = Duration::from_secs(300);
        for file in [&memo, &notes] {
            let started = std::time::Instant::now();
            let png = first_page_within(file, patient).unwrap();
            println!("{file:?}: {:?}", started.elapsed());
            assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"), "{file:?}");
            assert!(png.len() > 1000, "{file:?}: more than an empty picture");
        }
        assert!(first_page(&dir.path().join("nothing.pdf")).is_err());
    }
}
