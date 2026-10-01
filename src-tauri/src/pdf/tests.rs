use std::path::PathBuf;

use edge_core::office::pdf::details::{Details, with_details};
use edge_core::office::pdf::{Fill, Highlight, Note, Take};
use tempfile::TempDir;

use super::*;

/// A PDF written by hand from its objects, numbered from 1, with a real
/// cross-reference table so PDFKit has nothing to repair. `trailer` is
/// added to the trailer dictionary.
fn pdf_of(objects: &[String], trailer: &str) -> Vec<u8> {
    let mut out = b"%PDF-1.7\n".to_vec();
    let mut offsets = Vec::new();
    for (i, obj) in objects.iter().enumerate() {
        offsets.push(out.len());
        out.extend_from_slice(format!("{} 0 obj\n{obj}\nendobj\n", i + 1).as_bytes());
    }
    let xref = out.len();
    out.extend_from_slice(
        format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).as_bytes(),
    );
    for o in offsets {
        out.extend_from_slice(format!("{o:010} 00000 n \n").as_bytes());
    }
    out.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R{trailer} >>\nstartxref\n{xref}\n%%EOF\n",
            objects.len() + 1
        )
        .as_bytes(),
    );
    out
}

fn stream(content: &str) -> String {
    format!(
        "<< /Length {} >>\nstream\n{content}\nendstream",
        content.len()
    )
}

fn one_page_pdf(text: &str) -> Vec<u8> {
    pdf_of(
        &[
            "<< /Type /Catalog /Pages 2 0 R >>".into(),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 144] /Contents 4 0 R /Resources << /Font << /F1 5 0 R >> >> >>".into(),
            stream(&format!("BT /F1 24 Tf 20 60 Td ({text}) Tj ET")),
            "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".into(),
        ],
        "",
    )
}

/// Two pages of text, a form with a text field, a checkbox, and two
/// radio buttons, a note and a link on page 1, a language, and details.
fn form_pdf(sig_flags: &str) -> Vec<u8> {
    let objects = vec![
        // 1 catalog, 2 pages
        format!("<< /Type /Catalog /Pages 2 0 R /Lang (fr-CA) /AcroForm << /Fields [6 0 R 7 0 R 8 0 R] /DA (/Helv 0 Tf 0 g) /DR << /Font << /Helv 5 0 R >> >>{sig_flags} >> >>"),
        "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>".into(),
        // 3, 4 pages
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 12 0 R /Resources << /Font << /F1 5 0 R >> >> /Annots [6 0 R 7 0 R 9 0 R 10 0 R 11 0 R 13 0 R] >>".into(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 14 0 R /Resources << /Font << /F1 5 0 R >> >> >>".into(),
        // 5 font
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".into(),
        // 6 text field, 7 checkbox
        "<< /Type /Annot /Subtype /Widget /FT /Tx /T (full_name) /V (Ada) /Rect [120 600 320 620] /P 3 0 R /F 4 /DA (/Helv 11 Tf 0 g) >>".into(),
        "<< /Type /Annot /Subtype /Widget /FT /Btn /T (agree) /V /Off /AS /Off /Rect [120 570 135 585] /P 3 0 R /F 4 /AP << /N << /Yes 15 0 R /Off 16 0 R >> >> >>".into(),
        // 8 radio group with widgets 9 and 10
        "<< /FT /Btn /Ff 49152 /T (size) /V /Off /Kids [9 0 R 10 0 R] >>".into(),
        "<< /Type /Annot /Subtype /Widget /Parent 8 0 R /Rect [120 540 135 555] /P 3 0 R /F 4 /AS /Off /AP << /N << /Small 15 0 R /Off 16 0 R >> >> >>".into(),
        "<< /Type /Annot /Subtype /Widget /Parent 8 0 R /Rect [160 540 175 555] /P 3 0 R /F 4 /AS /Off /AP << /N << /Large 15 0 R /Off 16 0 R >> >> >>".into(),
        // 11 note, 12 page 1 content
        "<< /Type /Annot /Subtype /Text /Rect [500 700 520 720] /Contents (A reviewer note) /T (Reviewer) /P 3 0 R >>".into(),
        stream("BT /F1 18 Tf 72 700 Td (Heading one) Tj ET BT /F1 11 Tf 72 650 Td (The forecast holds for two quarters.) Tj ET"),
        // 13 link, 14 page 2 content
        "<< /Type /Annot /Subtype /Link /Rect [72 690 200 715] /Border [0 0 0] /A << /S /URI /URI (https://example.com/) >> >>".into(),
        stream("BT /F1 11 Tf 72 700 Td (Second page text) Tj ET"),
        // 15, 16 appearances
        "<< /Type /XObject /Subtype /Form /BBox [0 0 15 15] /Length 29 >>\nstream\n0 0 m 15 15 l S 0 15 m 15 0 l S\nendstream".into(),
        "<< /Type /XObject /Subtype /Form /BBox [0 0 15 15] /Length 0 >>\nstream\n\nendstream".into(),
        // 17 details
        "<< /Title (Probe) /Creator (Some Editor) /Producer (Some Writer 9) /CreationDate (D:20200101120000Z) >>".into(),
    ];
    pdf_of(&objects, " /Info 17 0 R")
}

fn put(dir: &TempDir, name: &str, bytes: &[u8]) -> PathBuf {
    let path = dir.path().join(name);
    std::fs::write(&path, bytes).unwrap();
    path
}

fn reopen(dir: &TempDir, bytes: &[u8]) -> Opened {
    Opened(open_document(&put(dir, "out.pdf", bytes)).unwrap())
}

#[test]
fn pdfkit_reads_a_hand_written_page() {
    let dir = TempDir::new().unwrap();
    let doc = Opened(open_document(&put(&dir, "hello.pdf", &one_page_pdf("Hello PDF"))).unwrap());
    assert_eq!(doc.page_count(), 1);
    assert_eq!(doc.page_text(0).trim(), "Hello PDF");
    assert_eq!(doc.page_text(5), "");
    assert_eq!(doc.page_turn(0), 0);
}

#[test]
fn a_file_that_is_not_a_pdf_is_unreadable_not_a_crash() {
    let dir = TempDir::new().unwrap();
    let err = open_document(&put(&dir, "not.pdf", b"%PDF-1.4\ngarbage")).err();
    let missing = open_document(&dir.path().join("absent.pdf")).err();
    assert!(
        matches!(missing, Some(PdfError::Unreadable(_))),
        "{missing:?}"
    );
    // PDFKit may repair a damaged file into an empty document or
    // refuse it; both are an ordinary result, never a panic.
    if let Some(e) = err {
        assert!(matches!(e, PdfError::Unreadable(_)), "{e:?}");
    }
}

#[test]
fn a_form_its_marks_and_its_facts_are_read() {
    let dir = TempDir::new().unwrap();
    let doc = Opened(open_document(&put(&dir, "form.pdf", &form_pdf(""))).unwrap());
    let fields: Vec<(String, FieldKind, String, Vec<String>, usize)> = doc
        .fields()
        .into_iter()
        .map(|f| (f.name, f.kind, f.value, f.options, f.page))
        .collect();
    assert_eq!(
        fields,
        [
            ("full_name".into(), FieldKind::Text, "Ada".into(), vec![], 1),
            (
                "agree".into(),
                FieldKind::Checkbox,
                "unchecked".into(),
                vec![],
                1
            ),
            (
                "size".into(),
                FieldKind::Radio,
                "".into(),
                vec!["Small".into(), "Large".into()],
                1
            ),
        ]
    );
    let marks = doc.marks();
    assert_eq!(marks.len(), 1, "{marks:?}");
    assert_eq!(marks[0].kind, "note");
    assert_eq!(marks[0].text, "A reviewer note");
    assert_eq!(marks[0].author, "Reviewer");
    let facts = doc.facts();
    assert_eq!(facts.lang.as_deref(), Some("fr-CA"));
    assert!(
        !facts.protected && !facts.signed && !facts.xml_form,
        "{facts:?}"
    );
    assert_eq!(
        facts.details,
        [
            ("Creator".to_string(), "Some Editor".to_string()),
            ("Producer".to_string(), "Some Writer 9".to_string()),
            ("CreationDate".to_string(), "D:20200101120000Z".to_string()),
        ]
    );

    let signed = Opened(
        open_document(&put(
            &dir,
            "signed.pdf",
            &form_pdf(" /SigFlags 3 /XFA [(x) 5 0 R]"),
        ))
        .unwrap(),
    );
    let facts = signed.facts();
    assert!(facts.signed && facts.xml_form, "{facts:?}");
}

#[test]
fn a_build_fills_marks_reorders_and_turns_and_names_no_one() {
    let dir = TempDir::new().unwrap();
    let source = put(&dir, "form.pdf", &form_pdf(""));
    let plan = Build {
        sources: vec![source],
        pages: vec![
            Take {
                source: 0,
                page: 1,
                turn: 90,
            },
            Take {
                source: 0,
                page: 0,
                turn: 0,
            },
        ],
        fills: vec![
            Fill {
                field: "full_name".into(),
                value: FillValue::Text("Grace Hopper".into()),
            },
            Fill {
                field: "agree".into(),
                value: FillValue::Check(true),
            },
            Fill {
                field: "size".into(),
                value: FillValue::Choose("Large".into()),
            },
        ],
        highlights: vec![Highlight {
            page: 0,
            phrase: "forecast holds".into(),
        }],
        notes: vec![Note {
            page: 1,
            text: "Source?".into(),
            near: "Second page".into(),
        }],
        remove: vec![0],
    };
    let bytes = build(&plan).unwrap();
    let doc = reopen(&dir, &bytes);
    assert_eq!(doc.page_count(), 2);
    assert_eq!(doc.page_text(0).trim(), "Second page text");
    assert!(doc.page_text(1).contains("Heading one"));
    assert_eq!((doc.page_turn(0), doc.page_turn(1)), (90, 0));
    let values: Vec<(String, String)> = doc
        .fields()
        .into_iter()
        .map(|f| (f.name, f.value))
        .collect();
    assert_eq!(
        values,
        [
            ("full_name".to_string(), "Grace Hopper".to_string()),
            ("agree".to_string(), "checked".to_string()),
            ("size".to_string(), "Large".to_string()),
        ]
    );
    let marks: Vec<(usize, String, String, String, String)> = doc
        .marks()
        .into_iter()
        .map(|m| (m.page, m.kind, m.text, m.covers, m.author))
        .collect();
    assert_eq!(
        marks,
        [
            (1, "note".into(), "Source?".into(), "".into(), "".into()),
            (
                2,
                "highlight".into(),
                "".into(),
                "forecast holds".into(),
                "".into()
            ),
        ]
    );
    let text = String::from_utf8_lossy(&bytes);
    let me = objc2_foundation::NSFullUserName().to_string();
    assert!(
        me.is_empty() || !text.contains(&me),
        "the user's name is in the file"
    );

    // The core's rewrite of the saved file's details opens again in PDFKit.
    let settled = with_details(
        &bytes,
        &Details {
            drop: vec!["Creator".into(), "Producer".into(), "CreationDate".into()],
            set: doc.facts().details.clone(),
            lang: Some("fr-CA".into()),
        },
    )
    .unwrap();
    let again = reopen(&dir, &settled);
    assert_eq!(again.page_count(), 2);
    assert_eq!(again.facts().lang.as_deref(), Some("fr-CA"));
}

#[test]
fn pages_of_two_files_come_together_and_the_sources_stay_as_they_were() {
    let dir = TempDir::new().unwrap();
    let a = put(&dir, "a.pdf", &form_pdf(""));
    let b = put(&dir, "b.pdf", &one_page_pdf("From the other file"));
    let before = std::fs::read(&b).unwrap();
    let plan = Build {
        sources: vec![a, b.clone()],
        pages: vec![
            Take {
                source: 1,
                page: 0,
                turn: 0,
            },
            Take {
                source: 0,
                page: 1,
                turn: 0,
            },
        ],
        ..Build::default()
    };
    let doc = reopen(&dir, &build(&plan).unwrap());
    assert_eq!(doc.page_count(), 2);
    assert_eq!(doc.page_text(0).trim(), "From the other file");
    assert_eq!(doc.page_text(1).trim(), "Second page text");
    assert_eq!(std::fs::read(&b).unwrap(), before);
}

#[test]
fn a_phrase_not_on_the_page_is_an_error_not_a_silent_skip() {
    let dir = TempDir::new().unwrap();
    let source = put(&dir, "form.pdf", &form_pdf(""));
    let plan = Build {
        sources: vec![source],
        pages: vec![
            Take {
                source: 0,
                page: 0,
                turn: 0,
            },
            Take {
                source: 0,
                page: 1,
                turn: 0,
            },
        ],
        highlights: vec![Highlight {
            page: 1,
            phrase: "forecast holds".into(),
        }],
        ..Build::default()
    };
    assert_eq!(
        build(&plan).unwrap_err(),
        PdfError::Unchanged("the words to highlight were not found on page 2".into())
    );
}

/// A page drawing one picture itself and one inside a drawn group that
/// the page draws twice: two pictures, the group counted once.
fn pictures_pdf() -> Vec<u8> {
    let image = "<< /Type /XObject /Subtype /Image /Width 1 /Height 1 /ColorSpace /DeviceGray /BitsPerComponent 8 /Length 1 >>\nstream\n\u{7f}\nendstream".to_string();
    pdf_of(
        &[
            "<< /Type /Catalog /Pages 2 0 R >>".into(),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 300] /Contents 4 0 R /Resources << /XObject << /Im1 5 0 R /G1 6 0 R /G2 6 0 R >> >> >>".into(),
            stream("q 50 0 0 50 10 10 cm /Im1 Do Q /G1 Do /G2 Do"),
            image.clone(),
            "<< /Type /XObject /Subtype /Form /BBox [0 0 100 100] /Resources << /XObject << /Im2 7 0 R >> >> /Length 25 >>\nstream\nq 40 0 0 40 0 0 cm /Im2 Do Q\nendstream".into(),
            image,
        ],
        "",
    )
}

/// Live run, 2026-09-30: a PDF turned into a Word document lost its link
/// and its picture without a word, because the reader showed neither.
#[test]
fn a_pages_links_and_pictures_are_read() {
    let dir = TempDir::new().unwrap();
    let doc = Opened(open_document(&put(&dir, "form.pdf", &form_pdf(""))).unwrap());
    let links: Vec<(String, String)> = doc
        .page_links(0)
        .into_iter()
        .map(|l| (l.text.trim().to_string(), l.target))
        .collect();
    assert_eq!(
        links,
        [(
            "Heading one".to_string(),
            "https://example.com/".to_string()
        )]
    );
    assert!(doc.page_links(1).is_empty() && doc.page_links(9).is_empty());
    assert_eq!(doc.page_pictures(0), 0);

    let pictured = Opened(open_document(&put(&dir, "pictures.pdf", &pictures_pdf())).unwrap());
    assert_eq!(pictured.page_pictures(0), 2);
    assert_eq!(pictured.page_pictures(9), 0);
}

/// A one-page PDF whose catalog carries `extra`, with `objects` numbered
/// from 6 (1 to 5 are the catalog, pages, page, content, and font).
fn with_catalog(extra: &str, objects: &[&str]) -> Vec<u8> {
    let mut all: Vec<String> = vec![
        format!("<< /Type /Catalog /Pages 2 0 R {extra} >>"),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 144] /Contents 4 0 R /Resources << /Font << /F1 5 0 R >> >> >>".into(),
        stream("BT /F1 12 Tf 20 60 Td (Application) Tj ET"),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".into(),
    ];
    all.extend(objects.iter().map(|o| o.to_string()));
    pdf_of(&all, "")
}

fn facts_of(dir: &TempDir, name: &str, bytes: &[u8]) -> Facts {
    Opened(open_document(&put(dir, name, bytes)).unwrap()).facts()
}

/// Review of the PDF unit: SigFlags bit 1 only says a form has a
/// signature field, and most fillable forms have an empty one; /Perms may
/// hold only Reader usage rights. Signed means a signature field that
/// holds a signature, a document saved for signatures only (bit 2), or a
/// certified one.
#[test]
fn only_a_signature_that_is_there_makes_a_pdf_signed() {
    let dir = TempDir::new().unwrap();
    let empty_box = with_catalog(
        "/AcroForm << /Fields [6 0 R] /SigFlags 1 >>",
        &["<< /FT /Sig /T (Signature) /Type /Annot /Subtype /Widget /Rect [0 0 100 20] >>"],
    );
    assert!(!facts_of(&dir, "empty.pdf", &empty_box).signed);

    let signed_kid = with_catalog(
        "/AcroForm << /Fields [6 0 R] /SigFlags 1 >>",
        &[
            "<< /FT /Sig /T (Sign) /Kids [7 0 R] >>",
            "<< /Parent 6 0 R /Type /Annot /Subtype /Widget /Rect [0 0 100 20] /V 8 0 R >>",
            "<< /Type /Sig /Filter /Adobe.PPKLite /Contents <00> >>",
        ],
    );
    assert!(facts_of(&dir, "signed.pdf", &signed_kid).signed);

    let append_only = with_catalog("/AcroForm << /Fields [] /SigFlags 3 >>", &[]);
    assert!(facts_of(&dir, "append.pdf", &append_only).signed);

    let certified = with_catalog("/Perms << /DocMDP 6 0 R >>", &["<< /Type /Sig >>"]);
    assert!(facts_of(&dir, "certified.pdf", &certified).signed);

    let usage_rights = with_catalog("/Perms << /UR3 6 0 R >>", &["<< /Type /Sig >>"]);
    assert!(!facts_of(&dir, "rights.pdf", &usage_rights).signed);
}

/// Review of the PDF unit: PDFKit's save drops the files attached inside
/// a PDF (an e-invoice's XML, a portfolio's files), so a PDF that carries
/// any says so.
#[test]
fn a_pdf_with_attached_files_says_so() {
    let dir = TempDir::new().unwrap();
    let named = with_catalog(
        "/Names << /EmbeddedFiles << /Names [(invoice.xml) 6 0 R] >> >>",
        &[
            "<< /Type /Filespec /F (invoice.xml) /EF << /F 7 0 R >> >>",
            &stream("<xml/>"),
        ],
    );
    assert!(facts_of(&dir, "named.pdf", &named).attachments);
    let associated = with_catalog(
        "/AF [6 0 R]",
        &[
            "<< /Type /Filespec /F (data.xml) /EF << /F 7 0 R >> >>",
            &stream("<xml/>"),
        ],
    );
    assert!(facts_of(&dir, "af.pdf", &associated).attachments);
    assert!(!facts_of(&dir, "plain.pdf", &one_page_pdf("Plain")).attachments);
}

/// The form of `form_pdf` with its name field filled in as `name`.
fn filled_form(dir: &TempDir, file: &str, name: &str) -> PathBuf {
    let source = put(dir, &format!("blank-{file}"), &form_pdf(""));
    let bytes = build(&Build {
        sources: vec![source],
        pages: vec![Take {
            source: 0,
            page: 0,
            turn: 0,
        }],
        fills: vec![Fill {
            field: "full_name".into(),
            value: FillValue::Text(name.into()),
        }],
        ..Build::default()
    })
    .unwrap();
    put(dir, file, &bytes)
}

/// Review of the PDF unit: combining two filled copies of one form was
/// said to show the first copy's name twice. PDFKit keeps every value: a
/// field on a page brought in from another file loses its name and is
/// given a plain one when the file is saved. The core holds the values to
/// the parts, page by page.
#[test]
fn filled_copies_of_one_form_keep_their_values_when_combined() {
    let dir = TempDir::new().unwrap();
    let alice = filled_form(&dir, "alice.pdf", "Alice");
    let bob = filled_form(&dir, "bob.pdf", "Bob");
    let doc = reopen(
        &dir,
        &build(&Build {
            sources: vec![alice, bob],
            pages: vec![
                Take {
                    source: 0,
                    page: 0,
                    turn: 0,
                },
                Take {
                    source: 1,
                    page: 0,
                    turn: 0,
                },
            ],
            ..Build::default()
        })
        .unwrap(),
    );
    let texts: Vec<(usize, String)> = doc
        .fields()
        .into_iter()
        .filter(|f| f.kind == FieldKind::Text)
        .map(|f| (f.page, f.value))
        .collect();
    assert_eq!(texts, [(1, "Alice".to_string()), (2, "Bob".to_string())]);
}

/// Live run, 2026-09-30: changing a filled radio group from one option to
/// another left none chosen. Turning a button off clears the group's
/// choice in PDFKit, so the others go off before the chosen one goes on.
#[test]
fn a_radio_group_changes_from_one_choice_to_another() {
    let dir = TempDir::new().unwrap();
    let choose = |source: PathBuf, option: &str| {
        build(&Build {
            sources: vec![source],
            pages: vec![
                Take {
                    source: 0,
                    page: 0,
                    turn: 0,
                },
                Take {
                    source: 0,
                    page: 1,
                    turn: 0,
                },
            ],
            fills: vec![Fill {
                field: "size".into(),
                value: FillValue::Choose(option.into()),
            }],
            ..Build::default()
        })
        .unwrap()
    };
    let first = put(
        &dir,
        "first.pdf",
        &choose(put(&dir, "form.pdf", &form_pdf("")), "Large"),
    );
    for (option, file) in [("Small", "second.pdf"), ("Large", "third.pdf")] {
        let source = if file == "second.pdf" {
            first.clone()
        } else {
            dir.path().join("second.pdf")
        };
        let bytes = choose(source, option);
        put(&dir, file, &bytes);
        let doc = reopen(&dir, &bytes);
        let size = doc.fields().into_iter().find(|f| f.name == "size").unwrap();
        assert_eq!(size.value, option, "after choosing {option}");
    }
}

/// High review of the fix round: a signature field whose /Kids lead back
/// to itself was walked again at every level. A field is visited once.
#[test]
fn a_field_tree_that_loops_back_is_read_once() {
    let dir = TempDir::new().unwrap();
    let looped = with_catalog(
        "/AcroForm << /Fields [6 0 R] >>",
        &["<< /FT /Sig /T (Sign) /Kids [6 0 R 6 0 R 6 0 R] >>"],
    );
    let doc = Opened(open_document(&put(&dir, "looped.pdf", &looped)).unwrap());
    let started = std::time::Instant::now();
    assert!(!doc.facts().signed);
    assert!(
        started.elapsed() < std::time::Duration::from_secs(5),
        "{:?}",
        started.elapsed()
    );
}

/// High review of the fix round: a file attached to a page as a paperclip
/// note is lost to a save as surely as one attached to the document.
#[test]
fn a_file_attached_to_a_page_counts_as_attached() {
    let dir = TempDir::new().unwrap();
    let mut objects = vec![
        "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 144] /Contents 4 0 R /Resources << /Font << /F1 5 0 R >> >> /Annots [6 0 R] >>".into(),
        stream("BT /F1 12 Tf 20 60 Td (Budget review) Tj ET"),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".into(),
        "<< /Type /Annot /Subtype /FileAttachment /Rect [250 100 270 120] /Contents (figures.csv) /FS 7 0 R >>".into(),
        "<< /Type /Filespec /F (figures.csv) /EF << /F 8 0 R >> >>".into(),
    ];
    objects.push(stream("a,b\n1,2"));
    assert!(facts_of(&dir, "clip.pdf", &pdf_of(&objects, "")).attachments);
}

/// High review of the second fix round: does a PDFKit save lose a file
/// attached to a page? It does (2026-09-30): the paperclip stays, but its
/// file entry is written as an empty `<< /F >>`, the file's contents gone.
/// So a page's paperclip counts as an attached file and edit_pdf refuses
/// it. If this test ever fails, the platform keeps the file, and the rule
/// can be looked at again.
#[test]
fn a_save_loses_the_file_a_paperclip_holds() {
    let dir = TempDir::new().unwrap();
    let objects = vec![
        "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 144] /Contents 4 0 R /Resources << /Font << /F1 5 0 R >> >> /Annots [6 0 R] >>".into(),
        stream("BT /F1 12 Tf 20 60 Td (Budget review) Tj ET"),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".into(),
        "<< /Type /Annot /Subtype /FileAttachment /Rect [250 100 270 120] /Contents (figures.csv) /FS 7 0 R >>".into(),
        "<< /Type /Filespec /F (figures.csv) /EF << /F 8 0 R >> >>".into(),
        stream("region,deals\nPAPERCLIP-FILE-CONTENTS"),
    ];
    let source = put(&dir, "clip.pdf", &pdf_of(&objects, ""));
    let saved = build(&Build {
        sources: vec![source],
        pages: vec![Take {
            source: 0,
            page: 0,
            turn: 90,
        }],
        ..Build::default()
    })
    .unwrap();
    let text = String::from_utf8_lossy(&saved);
    assert!(text.contains("/FileAttachment"), "the paperclip stays");
    assert!(
        !text.contains("PAPERCLIP-FILE-CONTENTS") && !text.contains("/EmbeddedFile"),
        "the file it held does not"
    );
}

/// High review of the second fix round: the record of fields looked at
/// skipped a signed field that a malformed list names before the parent
/// that makes it a signature field, so a signed file read as unsigned.
#[test]
fn a_signed_field_listed_before_its_parent_is_still_found() {
    let dir = TempDir::new().unwrap();
    let out_of_order = with_catalog(
        "/AcroForm << /Fields [7 0 R 6 0 R] >>",
        &[
            "<< /FT /Sig /T (Sign) /Kids [7 0 R] >>",
            "<< /Parent 6 0 R /Type /Annot /Subtype /Widget /Rect [0 0 100 20] /V 8 0 R >>",
            "<< /Type /Sig /Filter /Adobe.PPKLite /Contents <00> >>",
        ],
    );
    assert!(facts_of(&dir, "order.pdf", &out_of_order).signed);
}
