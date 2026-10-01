use std::collections::BTreeMap;

use tempfile::TempDir;

use super::*;
use crate::office::pdf::details::details_of;
use crate::office::pdf::fake::{FakeFile, FakePdf};
use crate::office::pdf::{FieldKind, PdfError};
use crate::sandbox::PathGuard;
use crate::sandbox::backup::BackupStore;
use crate::sandbox::testutil::MockTrasher;
use crate::tools::Tool;
use crate::tools::document::ReadDocument;

/// A one-pixel PNG.
const DOT: [u8; 70] = [
    0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F, 0x15, 0xC4,
    0x89, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x44, 0x41, 0x54, 0x78, 0xDA, 0x63, 0x64, 0xF8, 0xCF, 0x50,
    0x0F, 0x00, 0x03, 0x86, 0x01, 0x80, 0x5A, 0x34, 0x7D, 0x6B, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45,
    0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
];

fn ctx_with(grant: &TempDir, pdf: Arc<dyn Pdf>) -> ToolCtx {
    ToolCtx {
        guard: PathGuard::new([grant.path().to_path_buf()]).unwrap(),
        trasher: Arc::new(MockTrasher::new(grant.path().join("graveyard"))),
        backup: Arc::new(BackupStore::new(
            grant.path().join("session"),
            vec![grant.path().to_path_buf()],
        )),
        tmp_dir: grant.path().join("tmp"),
        pdf,
    }
}

fn path_of(grant: &TempDir, name: &str) -> String {
    grant.path().join(name).to_string_lossy().into_owned()
}

/// A PDF as its own program wrote it, in the grant.
fn put(grant: &TempDir, name: &str, file: &FakeFile) -> String {
    let path = path_of(grant, name);
    std::fs::write(&path, file.original()).unwrap();
    path
}

fn read(path: &str) -> FakeFile {
    FakeFile::read(&std::fs::read(path).unwrap()).unwrap()
}

async fn run(tool: &dyn Tool, args: Value, ctx: &ToolCtx) -> Result<Value, ToolError> {
    tool.check(&args, ctx).await?;
    tool.execute(args, ctx, &ExecOpts::default()).await
}

fn message(e: ToolError) -> String {
    e.to_string()
}

fn own_details() -> Facts {
    Facts {
        lang: Some("fr-CA".into()),
        details: vec![
            ("Creator".into(), "Some Editor".into()),
            ("Producer".into(), "Some Writer 9".into()),
            ("CreationDate".into(), "D:20200101120000Z".into()),
        ],
        ..Facts::default()
    }
}

fn pages(texts: &[&str]) -> FakeFile {
    FakeFile {
        pages: texts.iter().map(|t| t.to_string()).collect(),
        turns: vec![0; texts.len()],
        facts: own_details(),
        ..FakeFile::default()
    }
}

fn field(name: &str, kind: FieldKind, value: &str, options: &[&str], page: usize) -> Field {
    Field {
        name: name.into(),
        kind,
        value: value.into(),
        options: options.iter().map(|o| o.to_string()).collect(),
        page,
        read_only: false,
    }
}

fn mark(page: usize, kind: &str, text: &str, covers: &str) -> Mark {
    Mark {
        page,
        kind: kind.into(),
        text: text.into(),
        covers: covers.into(),
        author: String::new(),
    }
}

// -------------------------------------------------------------- create_pdf

#[tokio::test]
async fn a_new_pdf_is_printed_read_back_and_names_no_program() {
    let grant = TempDir::new().unwrap();
    std::fs::write(grant.path().join("dot.png"), DOT).unwrap();
    let pdf = Arc::new(FakePdf::files());
    let c = ctx_with(&grant, pdf.clone());
    let path = path_of(&grant, "review.pdf");
    let out = run(
        &CreatePdf,
        json!({
            "path": path,
            "content": "# Quarterly review\n\n1. Pipeline grew\n2. Forecast holds\n\n| Region | Deals |\n|---|---:|\n| North | 12 |\n\n![Chart](dot.png)\n\n\\newpage\n\n## Next steps\n\nHire two engineers.\n",
            "page_size": "a4"
        }),
        &c,
    )
    .await
    .unwrap();
    assert_eq!(out["action"], "created");
    assert_eq!(out["pages"], 2);
    assert_eq!(out["headings"], 2);
    assert_eq!(out["tables"], 1);
    assert_eq!(out["pictures"], 1);

    let html = pdf.html.lock().unwrap()[0].clone();
    assert!(html.contains("data:image/png;base64,"), "{html}");
    assert!(html.contains("<title>Quarterly review</title>"), "{html}");

    let bytes = std::fs::read(&path).unwrap();
    let details: BTreeMap<String, String> = details_of(&bytes).unwrap().into_iter().collect();
    assert!(!details.contains_key("Creator"), "{details:?}");
    assert!(!details.contains_key("Producer"), "{details:?}");
    assert_eq!(details["Title"], "Quarterly review");
    let text = String::from_utf8_lossy(&bytes);
    assert!(
        !text.contains("Quartz") && !text.contains("Edge Cowork"),
        "{text}"
    );
    let file = read(&path);
    assert!(file.pages[1].starts_with("Next steps"), "{:?}", file.pages);
}

#[tokio::test]
async fn pages_that_lost_text_are_not_written() {
    let grant = TempDir::new().unwrap();
    let pdf = Arc::new(FakePdf {
        printed: Some(Ok(pages(&["Quarterly review"]).saved())),
        ..FakePdf::files()
    });
    let c = ctx_with(&grant, pdf);
    let path = path_of(&grant, "review.pdf");
    let err = run(
        &CreatePdf,
        json!({"path": path, "content": "# Quarterly review\n\nThe pipeline grew.\n", "page_size": "letter"}),
        &c,
    )
    .await
    .unwrap_err();
    assert_eq!(
        message(err),
        "review.pdf was not created: the text \"The pipeline grew.\" is missing from the printed pages. This is a fault in the app, not in the call: sending it again, or changing its content, will not help. Nothing was written. Tell the user what happened."
    );
    assert!(!Path::new(&path).exists());
}

#[tokio::test]
async fn a_new_pdf_never_replaces_a_file_and_needs_the_platform() {
    let grant = TempDir::new().unwrap();
    let path = put(&grant, "old.pdf", &pages(&["old"]));
    let pdf = Arc::new(FakePdf::files());
    let c = ctx_with(&grant, pdf.clone());
    let err = CreatePdf
        .check(&json!({"path": path, "content": "# New"}), &c)
        .await
        .unwrap_err();
    assert_eq!(
        message(err),
        "old.pdf already exists. create_pdf makes new files only: choose another name, or use edit_pdf to change this one."
    );
    assert!(pdf.html.lock().unwrap().is_empty());

    let none = ctx_with(&grant, Arc::new(crate::office::pdf::NoPdf));
    let err = run(
        &CreatePdf,
        json!({"path": path_of(&grant, "new.pdf"), "content": "# New"}),
        &none,
    )
    .await
    .unwrap_err();
    assert_eq!(
        message(err),
        "new.pdf was not created: PDFs cannot be made in this build of the app"
    );
}

#[tokio::test]
async fn what_a_page_cannot_hold_is_refused_before_anything_is_printed() {
    let grant = TempDir::new().unwrap();
    let pdf = Arc::new(FakePdf::files());
    let c = ctx_with(&grant, pdf.clone());
    let err = CreatePdf
        .check(
            &json!({"path": path_of(&grant, "a.pdf"), "content": "Text <b>bold</b>\n\n![x](https://example.com/x.png)\n"}),
            &c,
        )
        .await
        .unwrap_err();
    let text = message(err);
    assert!(text.contains("HTML is not supported"), "{text}");
    assert!(pdf.html.lock().unwrap().is_empty());
}

// ---------------------------------------------------------------- edit_pdf

#[tokio::test]
async fn pages_are_deleted_moved_and_turned_and_the_files_own_details_come_back() {
    let grant = TempDir::new().unwrap();
    let path = put(&grant, "deck.pdf", &pages(&["one", "two", "three", "four"]));
    let c = ctx_with(&grant, Arc::new(FakePdf::files()));
    let out = run(
        &EditPdf,
        json!({
            "path": path,
            "delete": [{"page": 2}],
            "move": [{"pages": [4], "after": 0}],
            "rotate": [{"page": 1, "degrees": 90}],
            "fill": [], "highlight": [], "note": [], "remove": []
        }),
        &c,
    )
    .await
    .unwrap();
    assert_eq!(out["pages"], 3);
    let file = read(&path);
    assert_eq!(file.pages, ["four", "one", "three"]);
    assert_eq!(file.turns, [0, 90, 0]);
    let details: BTreeMap<String, String> = details_of(&std::fs::read(&path).unwrap())
        .unwrap()
        .into_iter()
        .collect();
    assert_eq!(details["Creator"], "Some Editor");
    assert_eq!(details["Producer"], "Some Writer 9");
    assert_eq!(details["CreationDate"], "D:20200101120000Z");
    assert_eq!(file.facts.lang.as_deref(), Some("fr-CA"));
    let text = String::from_utf8_lossy(&std::fs::read(&path).unwrap()).into_owned();
    assert!(
        !text.contains("Quartz") && !text.contains("25G241"),
        "{text}"
    );
}

#[tokio::test]
async fn several_moves_name_pages_by_their_numbers_now() {
    let grant = TempDir::new().unwrap();
    let path = put(&grant, "deck.pdf", &pages(&["p1", "p2", "p3", "p4", "p5"]));
    let c = ctx_with(&grant, Arc::new(FakePdf::files()));
    run(
        &EditPdf,
        json!({"path": path, "move": [{"pages": [5, 4], "after": 1}, {"pages": [1], "after": 3}]}),
        &c,
    )
    .await
    .unwrap();
    assert_eq!(read(&path).pages, ["p5", "p4", "p2", "p3", "p1"]);
}

#[tokio::test]
async fn a_form_is_filled_by_its_fields_names() {
    let grant = TempDir::new().unwrap();
    let mut file = pages(&["Application form"]);
    file.fields = vec![
        field("full_name", FieldKind::Text, "", &[], 1),
        field("agree", FieldKind::Checkbox, "unchecked", &[], 1),
        field("colour", FieldKind::Choice, "Red", &["Red", "Green"], 1),
        field("size", FieldKind::Radio, "", &["Small", "Large"], 1),
    ];
    let path = put(&grant, "form.pdf", &file);
    let c = ctx_with(&grant, Arc::new(FakePdf::files()));
    run(
        &EditPdf,
        json!({"path": path, "fill": [
            {"field": "full_name", "value": "Grace Hopper"},
            {"field": "agree", "value": "checked"},
            {"field": "colour", "value": "green"},
            {"field": "size", "value": "Large"}
        ]}),
        &c,
    )
    .await
    .unwrap();
    let values: Vec<String> = read(&path).fields.into_iter().map(|f| f.value).collect();
    assert_eq!(values, ["Grace Hopper", "checked", "Green", "Large"]);
}

#[tokio::test]
async fn a_fill_the_form_cannot_take_is_refused_with_what_it_can() {
    let grant = TempDir::new().unwrap();
    let mut file = pages(&["Application form"]);
    let mut locked = field("id", FieldKind::Text, "7", &[], 1);
    locked.read_only = true;
    file.fields = vec![
        field("colour", FieldKind::Choice, "Red", &["Red", "Green"], 1),
        field("agree", FieldKind::Checkbox, "unchecked", &[], 1),
        field("sign_here", FieldKind::Signature, "", &[], 1),
        locked,
    ];
    let path = put(&grant, "form.pdf", &file);
    let before = std::fs::read(&path).unwrap();
    let c = ctx_with(&grant, Arc::new(FakePdf::files()));
    let err = EditPdf
        .check(
            &json!({"path": path, "fill": [
                {"field": "colour", "value": "Blue"},
                {"field": "agree", "value": "maybe"},
                {"field": "sign_here", "value": "G. Hopper"},
                {"field": "id", "value": "8"},
                {"field": "Name", "value": "x"}
            ]}),
            &c,
        )
        .await
        .unwrap_err();
    assert_eq!(
        message(err),
        "Nothing was written. Fix these and send the whole call again:\n\
- fill: the field \"colour\" takes one of \"Red\", \"Green\", not \"Blue\"\n\
- fill: the field \"agree\" is a checkbox: its value is \"checked\" or \"unchecked\"\n\
- fill: the field \"sign_here\" is a signature; the user signs it in their own PDF program\n\
- fill: the field \"id\" is read-only\n\
- fill: there is no field \"Name\"; the fields are named as read_document shows them, such as \"colour\", \"agree\", \"sign_here\", \"id\""
    );
    assert_eq!(std::fs::read(&path).unwrap(), before);
}

#[tokio::test]
async fn a_highlight_takes_the_pages_own_quotes_and_line_breaks() {
    let grant = TempDir::new().unwrap();
    let path = put(
        &grant,
        "memo.pdf",
        &pages(&["The “forecast” holds\nfor two quarters."]),
    );
    let pdf = Arc::new(FakePdf::files());
    let c = ctx_with(&grant, pdf.clone());
    run(
        &EditPdf,
        json!({"path": path, "highlight": [{"page": 1, "find": "\"forecast\" holds for two"}]}),
        &c,
    )
    .await
    .unwrap();
    let plan = pdf.plans.lock().unwrap()[0].clone();
    assert_eq!(plan.highlights[0].phrase, "“forecast” holds\nfor two");
    let marks = read(&path).marks;
    assert_eq!(marks.len(), 1);
    assert_eq!(marks[0].kind, "highlight");
}

#[tokio::test]
async fn notes_are_added_and_annotations_removed_by_number() {
    let grant = TempDir::new().unwrap();
    let mut file = pages(&["Page one text", "The pipeline grew"]);
    file.marks = vec![
        mark(1, "note", "Check this", ""),
        mark(2, "highlight", "", "pipeline"),
    ];
    let path = put(&grant, "memo.pdf", &file);
    let pdf = Arc::new(FakePdf::files());
    let c = ctx_with(&grant, pdf.clone());
    run(
        &EditPdf,
        json!({"path": path,
            "note": [{"page": 2, "text": "Source?", "near": "pipeline"}, {"page": 1, "text": "Top", "near": ""}],
            "remove": [{"annotation": 1, "expect": "Check this"}]}),
        &c,
    )
    .await
    .unwrap();
    let plan = pdf.plans.lock().unwrap()[0].clone();
    assert_eq!(plan.remove, [0]);
    assert_eq!(plan.notes[0].near, "pipeline");
    assert_eq!(plan.notes[1].near, "");
    let got: Vec<(usize, String, String)> = read(&path)
        .marks
        .iter()
        .map(|m| (m.page, m.kind.clone(), mark_shown(m).to_string()))
        .collect();
    assert_eq!(
        got,
        [
            (1, "note".to_string(), "Top".to_string()),
            (2, "highlight".to_string(), "pipeline".to_string()),
            (2, "note".to_string(), "Source?".to_string()),
        ]
    );
}

#[tokio::test]
async fn changes_that_cannot_be_made_are_all_named_at_once() {
    let grant = TempDir::new().unwrap();
    let mut file = pages(&["one", "two", "three"]);
    file.marks = vec![mark(1, "note", "Check this", "")];
    let path = put(&grant, "deck.pdf", &file);
    let c = ctx_with(&grant, Arc::new(FakePdf::files()));
    let err = EditPdf
        .check(
            &json!({"path": path,
                "delete": [{"page": 2}, {"page": 7}],
                "rotate": [{"page": 2, "degrees": 90}, {"page": 1, "degrees": 45}],
                "move": [{"pages": [3], "after": 3}],
                "highlight": [{"page": 1, "find": "four"}],
                "note": [{"page": 3, "text": "x", "near": "nowhere"}],
                "remove": [{"annotation": 1, "expect": "Something else"}, {"annotation": 4, "expect": ""}]}),
            &c,
        )
        .await
        .unwrap_err();
    assert_eq!(
        message(err),
        "Nothing was written. Fix these and send the whole call again:\n\
- delete page 7: there is no page 7; the file has 3 pages\n\
- rotate page 2: page 2 is being deleted\n\
- rotate page 1: degrees is 90, 180, or 270 (clockwise), not 45\n\
- move page 3: a page cannot go after itself\n\
- highlight on page 1: \"four\" is not on page 1; copy the words as read_document shows them\n\
- note on page 3: \"nowhere\" is not on page 3; copy the words as read_document shows them, or give \"\" for the page's top corner\n\
- remove annotation 1: it is a note on page 1 showing \"Check this\", not \"Something else\"\n\
- remove annotation 4: there is no annotation 4; the file has 1"
    );

    let err = EditPdf
        .check(
            &json!({"path": path, "delete": [{"page": 1}, {"page": 2}, {"page": 3}]}),
            &c,
        )
        .await
        .unwrap_err();
    assert!(message(err).contains("that would take every page"));

    let err = EditPdf
        .check(
            &json!({"path": path, "delete": [{"page": 0}], "note": [{"page": 1}]}),
            &c,
        )
        .await
        .unwrap_err();
    assert_eq!(
        message(err),
        "Nothing was written. Fix these and send the whole call again:\n\
- delete 1: give page (its number from read_document)\n\
- note 1: give page (its number from read_document), text (what the note says), and near (words on that page it sits beside, or \"\" for the page's top corner)"
    );
}

#[tokio::test]
async fn a_protected_or_signed_pdf_is_refused_before_the_card() {
    let grant = TempDir::new().unwrap();
    let mut file = pages(&["one"]);
    file.facts.protected = true;
    let protected = put(&grant, "locked.pdf", &file);
    file.facts.protected = false;
    file.facts.signed = true;
    let signed = put(&grant, "signed.pdf", &file);
    let c = ctx_with(&grant, Arc::new(FakePdf::files()));
    let err = EditPdf
        .check(
            &json!({"path": protected, "rotate": [{"page": 1, "degrees": 90}]}),
            &c,
        )
        .await
        .unwrap_err();
    assert!(message(err).starts_with("locked.pdf is protected against changes"));
    let err = CombinePdf
        .check(&json!({"path": path_of(&grant, "new.pdf"), "parts": [{"path": signed, "pages": "all"}]}), &c)
        .await
        .unwrap_err();
    assert_eq!(
        message(err),
        "signed.pdf is signed. A page taken from it would show the signature in the new file, but it would not be a valid signature there, which could mislead anyone who reads it, so combine_pdf does not take pages from it. Tell the user: they can combine the other files and keep signed.pdf separate, or combine them in their own PDF program."
    );
}

#[tokio::test]
async fn a_save_that_lost_a_page_or_a_note_is_not_written() {
    let grant = TempDir::new().unwrap();
    let path = put(&grant, "deck.pdf", &pages(&["one", "two", "three"]));
    let before = std::fs::read(&path).unwrap();
    let short = Arc::new(FakePdf {
        built: Some(Ok(pages(&["one", "three"]).saved())),
        ..FakePdf::files()
    });
    let err = run(
        &EditPdf,
        json!({"path": path, "rotate": [{"page": 2, "degrees": 180}]}),
        &ctx_with(&grant, short),
    )
    .await
    .unwrap_err();
    assert_eq!(
        message(err),
        "deck.pdf was not changed: it came out with 2 pages where 3 were planned. This is a fault in the app, not in the call: sending it again, or changing its content, will not help. Nothing was written. Tell the user what happened."
    );
    assert_eq!(std::fs::read(&path).unwrap(), before);

    let unnoted = Arc::new(FakePdf {
        built: Some(Ok(pages(&["one", "two", "three"]).saved())),
        ..FakePdf::files()
    });
    let err = run(
        &EditPdf,
        json!({"path": path, "note": [{"page": 2, "text": "Look", "near": ""}]}),
        &ctx_with(&grant, unnoted),
    )
    .await
    .unwrap_err();
    assert_eq!(
        message(err),
        "deck.pdf was not changed: the note on page 2 saying \"Look\" is missing. This is a fault in the app, not in the call: sending it again, or changing its content, will not help. Nothing was written. Tell the user what happened."
    );

    let failing = Arc::new(FakePdf {
        built: Some(Err(PdfError::Unchanged("PDFKit could not write it".into()))),
        ..FakePdf::files()
    });
    let err = run(
        &EditPdf,
        json!({"path": path, "delete": [{"page": 1}]}),
        &ctx_with(&grant, failing),
    )
    .await
    .unwrap_err();
    assert_eq!(
        message(err),
        "deck.pdf could not be changed: PDFKit could not write it"
    );
    assert_eq!(std::fs::read(&path).unwrap(), before);
}

#[test]
fn the_card_lists_every_change() {
    let text = EditPdf
        .preview(&json!({"path": "/w/deck.pdf",
            "delete": [{"page": 2}],
            "move": [{"pages": [4, 5], "after": 0}],
            "fill": [{"field": "name", "value": "Grace"}],
            "note": [{"page": 1, "text": "Check", "near": "total"}],
            "remove": [{"annotation": 3, "expect": "old"}]}))
        .unwrap();
    assert_eq!(
        text,
        "/w/deck.pdf\n\nDelete page 2\nMove pages 4, 5 to the front\nFill \"name\" with \"Grace\"\nAdd a note on page 1 beside \"total\": \"Check\"\nRemove annotation 3: \"old\""
    );
}

// ------------------------------------------------------------- combine_pdf

#[tokio::test]
async fn pages_of_several_files_make_a_new_one() {
    let grant = TempDir::new().unwrap();
    let mut a = pages(&["a1", "a2", "a3"]);
    a.turns = vec![0, 0, 90];
    let a = put(&grant, "a.pdf", &a);
    let b = put(&grant, "b.pdf", &pages(&["b1", "b2"]));
    let pdf = Arc::new(FakePdf::files());
    let c = ctx_with(&grant, pdf.clone());
    let path = path_of(&grant, "packet.pdf");
    let out = run(
        &CombinePdf,
        json!({"path": path, "parts": [{"path": a, "pages": "3, 1"}, {"path": b, "pages": "all"}]}),
        &c,
    )
    .await
    .unwrap();
    assert_eq!(out["pages"], 4);
    assert_eq!(out["files"], 2);
    let file = read(&path);
    assert_eq!(file.pages, ["a3", "a1", "b1", "b2"]);
    assert_eq!(file.turns, [90, 0, 0, 0]);
    let details: BTreeMap<String, String> = details_of(&std::fs::read(&path).unwrap())
        .unwrap()
        .into_iter()
        .collect();
    assert!(
        !details.contains_key("Creator") && !details.contains_key("Producer"),
        "{details:?}"
    );
    assert_eq!(file.facts.lang.as_deref(), Some("fr-CA"));
    assert_eq!(read(&a).pages, ["a1", "a2", "a3"]);
}

#[tokio::test]
async fn parts_that_name_no_pages_or_the_new_file_are_refused() {
    let grant = TempDir::new().unwrap();
    let a = put(&grant, "a.pdf", &pages(&["a1", "a2", "a3"]));
    let c = ctx_with(&grant, Arc::new(FakePdf::files()));
    let err = CombinePdf
        .check(
            &json!({"path": path_of(&grant, "new.pdf"), "parts": [
                {"path": a, "pages": "0"},
                {"path": a, "pages": "2-5"},
                {"path": a, "pages": "3-1"},
                {"path": a, "pages": "1, 1"},
                {"path": a, "pages": "first"}
            ]}),
            &c,
        )
        .await
        .unwrap_err();
    assert_eq!(
        message(err),
        "Nothing was written. Fix these and send the whole call again:\n\
- part 1 (a.pdf): there is no page 0; the file has 3 pages\n\
- part 2 (a.pdf): there is no page 5; the file has 3 pages\n\
- part 3 (a.pdf): 3-1 runs backwards; write it as 1-3\n\
- part 4 (a.pdf): page 1 is listed twice\n\
- part 5 (a.pdf): \"first\" is not a page number"
    );
    let err = CombinePdf
        .check(
            &json!({"path": a, "parts": [{"path": a, "pages": "all"}]}),
            &c,
        )
        .await
        .unwrap_err();
    assert_eq!(
        message(err),
        "a.pdf already exists. combine_pdf makes new files only: choose another name, or use edit_pdf to change this one."
    );
}

// ----------------------------------------------------------- read_document

#[tokio::test]
async fn read_document_shows_fields_and_annotations_as_edit_pdf_takes_them() {
    let grant = TempDir::new().unwrap();
    let mut file = pages(&["Application form", "Terms"]);
    file.fields = vec![
        field("full_name", FieldKind::Text, "Ada", &[], 1),
        field("agree", FieldKind::Checkbox, "unchecked", &[], 2),
        field("colour", FieldKind::Choice, "Red", &["Red", "Green"], 1),
    ];
    file.marks = vec![
        mark(1, "note", "Check  the\nname", ""),
        mark(2, "highlight", "", "Terms"),
    ];
    file.facts.signed = true;
    let path = put(&grant, "form.pdf", &file);
    let c = ctx_with(&grant, Arc::new(FakePdf::files()));
    let out = ReadDocument::default()
        .execute(json!({"path": path}), &c, &ExecOpts::default())
        .await
        .unwrap();
    assert_eq!(
        out["content"],
        "## Page 1\n\nApplication form\n\nForm fields:\n- \"full_name\" (text): \"Ada\"\n- \"colour\" (choice of \"Red\", \"Green\"): \"Red\"\n\nAnnotations:\n- 1: note: \"Check the name\"\n\n## Page 2\n\nTerms\n\nForm fields:\n- \"agree\" (checkbox): unchecked\n\nAnnotations:\n- 2: highlight on \"Terms\""
    );
    assert_eq!(out["pages"][0]["fields"], 2);
    assert_eq!(out["pages"][1]["annotations"], 1);
    let warnings = out["warnings"].to_string();
    assert!(warnings.contains("This PDF is signed"), "{warnings}");

    let one = ReadDocument::default()
        .execute(json!({"path": path, "page": 2}), &c, &ExecOpts::default())
        .await
        .unwrap();
    assert!(
        one["content"]
            .as_str()
            .unwrap()
            .contains("- 2: highlight on \"Terms\"")
    );
}

#[test]
fn page_lists_read_numbers_and_ranges() {
    assert_eq!(page_list("", 3).unwrap(), [1, 2, 3]);
    assert_eq!(page_list(" ALL ", 2).unwrap(), [1, 2]);
    assert_eq!(page_list("2–3, 1", 3).unwrap(), [2, 3, 1]);
    assert_eq!(page_list(" , ", 3).unwrap_err(), "no pages are named");
}

#[test]
fn a_phrase_is_found_as_the_page_writes_it() {
    let page = "Net sales — up 4%\nin the ‘core’ markets";
    assert_eq!(
        located(page, "sales - up 4% in the 'core'").as_deref(),
        Some("sales — up 4%\nin the ‘core’")
    );
    assert_eq!(located(page, "(regex) [chars]"), None);
    assert_eq!(located(page, "   "), None);
}

/// Live run, 2026-09-30: a PDF turned into a Word document lost its link
/// and its picture without a word, because the reader showed neither.
/// Each page now says how many pictures it has and lists its links.
#[tokio::test]
async fn read_document_shows_each_pages_turn_pictures_and_links() {
    let grant = TempDir::new().unwrap();
    let mut file = pages(&["Season summary\nRead the full\nreport", "Thank you"]);
    file.pictures = vec![0, 2];
    file.turns = vec![0, 90];
    file.links = vec![crate::office::pdf::fake::FakeLink {
        page: 1,
        text: "Read the full\nreport".into(),
        target: "https://example.com/".into(),
    }];
    let path = put(&grant, "brief.pdf", &file);
    let c = ctx_with(&grant, Arc::new(FakePdf::files()));
    let out = ReadDocument::default()
        .execute(json!({"path": path}), &c, &ExecOpts::default())
        .await
        .unwrap();
    assert_eq!(
        out["content"],
        "## Page 1\n\nSeason summary\nRead the full\nreport\n\n## Page 2\n\nThank you\n\nTurned: 90 degrees clockwise.\n\nPictures: 2 pictures on this page, not read: the app reads a PDF's text, not its pictures."
    );
    assert_eq!(out["pages"][1]["turned"], 90);
    assert_eq!(
        out["pages"][0]["links"],
        json!([{"text": "Read the full report", "target": "https://example.com/"}]),
        "the same shape as a Word paragraph's or a slide shape's links"
    );
    assert_eq!(out["pages"][1]["pictures"], 2);
}

/// Review of the PDF unit: every call gathered every page's links, each
/// costing a selection, before the page loop and outside its time check.
/// A reply reads the links of the pages it shows, and no others.
#[tokio::test]
async fn a_reply_reads_the_links_of_the_pages_it_shows_only() {
    let grant = TempDir::new().unwrap();
    let path = put(&grant, "long.pdf", &pages(&["one", "two", "three", "four"]));
    let pdf = Arc::new(FakePdf::files());
    let c = ctx_with(&grant, pdf.clone());
    ReadDocument::default()
        .execute(json!({"path": path, "page": 3}), &c, &ExecOpts::default())
        .await
        .unwrap();
    assert_eq!(*pdf.link_reads.lock().unwrap(), [2]);
}

/// Review of the PDF unit: PDFKit's save drops the files attached inside
/// a PDF, so an e-invoice highlighted in place lost its data. A PDF that
/// carries any is not changed; a new file made from it says what did not
/// come across.
#[tokio::test]
async fn a_pdf_with_attached_files_is_not_changed_and_combine_says_what_stays_behind() {
    let grant = TempDir::new().unwrap();
    let mut invoice = pages(&["Invoice 1042", "Terms"]);
    invoice.facts.attachments = true;
    let path = put(&grant, "invoice.pdf", &invoice);
    let before = std::fs::read(&path).unwrap();
    let c = ctx_with(&grant, Arc::new(FakePdf::files()));
    let err = EditPdf
        .check(
            &json!({"path": path, "highlight": [{"page": 1, "find": "1042"}]}),
            &c,
        )
        .await
        .unwrap_err();
    assert!(message(err).starts_with("invoice.pdf carries files attached inside it"));
    assert_eq!(std::fs::read(&path).unwrap(), before);

    let out = run(
        &CombinePdf,
        json!({"path": path_of(&grant, "print.pdf"), "parts": [{"path": path, "pages": "1"}]}),
        &c,
    )
    .await
    .unwrap();
    assert_eq!(
        out["note"],
        "The files attached inside invoice.pdf were not carried over; tell the user."
    );
    let read = ReadDocument::default()
        .execute(json!({"path": path}), &c, &ExecOpts::default())
        .await
        .unwrap();
    assert!(read["warnings"].to_string().contains("attached inside it"));
}

/// Review of the PDF unit: combining two filled copies of one form. The
/// platform keeps both values, the second under a plain name; the new
/// file is held to every value the parts' pages hold, and a save that
/// lost one is not written.
#[tokio::test]
async fn combined_forms_are_held_to_every_value_their_pages_hold() {
    let grant = TempDir::new().unwrap();
    let form = |name: &str| {
        let mut f = pages(&["Timesheet"]);
        f.fields = vec![field("full_name", FieldKind::Text, name, &[], 1)];
        f
    };
    let alice = put(&grant, "alice.pdf", &form("Alice"));
    let bob = put(&grant, "bob.pdf", &form("Bob"));
    let args = |out: &str| json!({"path": path_of(&grant, out), "parts": [{"path": alice, "pages": "all"}, {"path": bob, "pages": "all"}]});
    let c = ctx_with(&grant, Arc::new(FakePdf::files()));
    run(&CombinePdf, args("both.pdf"), &c).await.unwrap();
    let values: Vec<(usize, String, String)> = read(&path_of(&grant, "both.pdf"))
        .fields
        .into_iter()
        .map(|f| (f.page, f.name, f.value))
        .collect();
    assert_eq!(
        values,
        [
            (1, "full_name".to_string(), "Alice".to_string()),
            (2, "text1".to_string(), "Bob".to_string()),
        ]
    );

    let mut lost = pages(&["Timesheet", "Timesheet"]);
    lost.fields = vec![
        field("full_name", FieldKind::Text, "Alice", &[], 1),
        field("text1", FieldKind::Text, "Alice", &[], 2),
    ];
    let merged = Arc::new(FakePdf {
        built: Some(Ok(lost.saved())),
        ..FakePdf::files()
    });
    let err = run(&CombinePdf, args("merged.pdf"), &ctx_with(&grant, merged))
        .await
        .unwrap_err();
    assert!(message(err).starts_with(
        "merged.pdf was not created: a form field lost its value \"Bob\". This is a fault in the app"
    ));
    assert!(!Path::new(&path_of(&grant, "merged.pdf")).exists());
}

/// High review of the fix round: a field is placed by its first box, so
/// one shown on two pages, with those pages reordered, moved page in the
/// read-back and a good file was refused as an app fault. Values are held
/// without their pages.
#[tokio::test]
async fn a_field_on_reordered_pages_keeps_its_value_wherever_its_first_box_lands() {
    let grant = TempDir::new().unwrap();
    let mut form = pages(&["Page one, Name: Ann", "Page two, Name: Ann"]);
    form.fields = vec![field("Name", FieldKind::Text, "Ann", &[], 1)];
    let path = put(&grant, "form.pdf", &form);
    let mut reordered = pages(&["Page two, Name: Ann", "Page one, Name: Ann"]);
    reordered.fields = vec![field("Name", FieldKind::Text, "Ann", &[], 1)];
    let pdf = Arc::new(FakePdf {
        built: Some(Ok(reordered.saved())),
        ..FakePdf::files()
    });
    let out = run(
        &CombinePdf,
        json!({"path": path_of(&grant, "back.pdf"), "parts": [{"path": path, "pages": "2, 1"}]}),
        &ctx_with(&grant, pdf),
    )
    .await
    .unwrap();
    assert_eq!(out["pages"], 2);
}

/// High review of the second fix round: combine_pdf named only the first
/// signed part, so the model left it out and was refused again for the
/// next. Every part the tool will not take is named at once.
#[tokio::test]
async fn every_signed_part_is_named_in_one_refusal() {
    let grant = TempDir::new().unwrap();
    let brief = put(&grant, "brief.pdf", &pages(&["Brief"]));
    let mut signed = pages(&["Contract"]);
    signed.facts.signed = true;
    let a = put(&grant, "contract-a.pdf", &signed);
    let b = put(&grant, "contract-b.pdf", &signed);
    let c = ctx_with(&grant, Arc::new(FakePdf::files()));
    let err = CombinePdf
        .check(
            &json!({"path": path_of(&grant, "packet.pdf"), "parts": [
                {"path": brief, "pages": "all"}, {"path": a, "pages": "all"}, {"path": b, "pages": "all"}
            ]}),
            &c,
        )
        .await
        .unwrap_err();
    let text = message(err);
    assert!(text.starts_with("contract-a.pdf is signed."), "{text}");
    assert!(text.contains("\ncontract-b.pdf is signed."), "{text}");
}

/// High review of the second fix round: the card named combine_pdf's
/// parts by file name only, so two files of one name in different folders
/// could not be told apart.
#[test]
fn the_combine_card_names_each_part_by_its_path() {
    let text = CombinePdf
        .preview(&json!({"path": "/w/packet.pdf", "parts": [
            {"path": "/w/A/report.pdf", "pages": "all"},
            {"path": "/w/B/report.pdf", "pages": "2-3"}
        ]}))
        .unwrap();
    assert_eq!(
        text,
        "/w/packet.pdf\n\n/w/A/report.pdf — every page\n/w/B/report.pdf — pages 2-3"
    );
}
