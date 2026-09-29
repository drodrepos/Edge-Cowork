use std::sync::Mutex;

use tempfile::TempDir;

use super::*;
use crate::office::testkit;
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

fn golden_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden/docx")
}

fn ctx(grant: &TempDir) -> ToolCtx {
    ToolCtx {
        guard: PathGuard::new([grant.path().to_path_buf()]).unwrap(),
        trasher: Arc::new(MockTrasher::new(grant.path().join("graveyard"))),
        backup: Arc::new(BackupStore::new(
            grant.path().join("session"),
            vec![grant.path().to_path_buf()],
        )),
        tmp_dir: grant.path().join("tmp"),
        pdf: Arc::new(crate::office::pdf::NoPdf),
    }
}

/// Hands back fixed bytes and remembers every spec it was given.
struct FakeEngine {
    reply: Result<Vec<u8>, String>,
    seen: Mutex<Vec<Value>>,
}

impl FakeEngine {
    fn returning(bytes: Vec<u8>) -> Arc<Self> {
        Arc::new(Self {
            reply: Ok(bytes),
            seen: Mutex::new(Vec::new()),
        })
    }

    fn calls(&self) -> usize {
        self.seen.lock().unwrap().len()
    }
}

#[async_trait]
impl DocEngine for FakeEngine {
    async fn xlsx_create(&self, _spec: &Value) -> Result<Vec<u8>, String> {
        Err("not in these tests".into())
    }
    async fn docx_create(&self, spec: &Value) -> Result<Vec<u8>, String> {
        self.seen.lock().unwrap().push(spec.clone());
        self.reply.clone()
    }
    async fn pptx_create(&self, _spec: &Value) -> Result<Vec<u8>, String> {
        Err("not in these tests".into())
    }
}

fn golden_bytes(case: &str) -> Vec<u8> {
    std::fs::read(golden_dir().join(format!("{case}.docx"))).unwrap_or_else(|_| {
        panic!("tests/golden/docx/{case}.docx is missing: run `npm run golden`")
    })
}

/// The golden case's arguments aimed at a grant holding its picture.
fn golden_args(grant: &TempDir, case: &str) -> Value {
    let mut args: Value = serde_json::from_str(
        &std::fs::read_to_string(golden_dir().join(format!("{case}.args.json"))).unwrap(),
    )
    .unwrap();
    std::fs::write(grant.path().join("dot.png"), DOT).unwrap();
    args["path"] = json!(grant.path().join(format!("{case}.docx")).to_string_lossy());
    args
}

async fn run(tool: &dyn Tool, ctx: &ToolCtx, args: Value) -> Result<Value, ToolError> {
    tool.execute(args, ctx, &ExecOpts::default()).await
}

#[tokio::test]
async fn golden_documents_are_built_from_the_spec_the_core_sends() {
    let grant = TempDir::new().unwrap();
    let c = ctx(&grant);
    let args = golden_args(&grant, "report");
    let planned = plan(&args, &c, opt_str(&args, "path").unwrap()).unwrap();
    let spec_path = golden_dir().join("report.engine.json");
    if std::env::var_os("EDGE_GOLDEN").is_some() {
        std::fs::write(
            &spec_path,
            serde_json::to_string_pretty(&planned.spec).unwrap() + "\n",
        )
        .unwrap();
    }
    let stored: Value = serde_json::from_str(&std::fs::read_to_string(&spec_path).unwrap_or_else(
        |_| panic!("report.engine.json is missing: run `EDGE_GOLDEN=1 cargo test -p edge-core golden`, then `npm run golden`"),
    ))
    .unwrap();
    assert_eq!(
        planned.spec, stored,
        "the spec for report changed: run `EDGE_GOLDEN=1 cargo test -p edge-core golden`, then `npm run golden`"
    );

    let engine = FakeEngine::returning(golden_bytes("report"));
    let tool = CreateDocx {
        engine: Some(engine.clone()),
    };
    let out = run(&tool, &c, args.clone()).await.unwrap();
    assert_eq!(out["action"], "created");
    assert_eq!(out["headings"], 3);
    assert_eq!(out["tables"], 1);
    assert_eq!(out["pictures"], 1);
    assert_eq!(engine.calls(), 1);

    // Read back as the model would: headings, lists, the table, and the
    // author fields empty.
    let path = grant.path().join("report.docx");
    let read = ReadDocument::default()
        .execute(
            json!({"path": path.to_string_lossy()}),
            &c,
            &ExecOpts::default(),
        )
        .await
        .unwrap();
    let content = read["content"].as_str().unwrap();
    for line in [
        "# Quarterly report",
        "## Highlights",
        "- Three new regions",
        "  - North",
        "1. Close the books",
        "| Region | Sales | Change |",
        "| South | 900 | -2% |",
        "total = sum(sales)\nprint(total)",
        "## Next steps",
    ] {
        assert!(content.contains(line), "{line:?} missing from:\n{content}");
    }
    let mut pkg = Package::open(&path, Deadline::none()).unwrap();
    let core = pkg.part("docProps/core.xml").unwrap().unwrap_or_default();
    assert!(!core.contains("<dc:creator>") || core.contains("<dc:creator></dc:creator>"));
    let app = pkg.part("docProps/app.xml").unwrap().unwrap_or_default();
    assert!(!app.contains("<Application>"));

    // The same call again finds the file there and never replaces it.
    let err = tool.check(&args, &c).await.unwrap_err().to_string();
    assert!(
        err.contains("report.docx already exists. create_docx makes new files only"),
        "{err}"
    );
}

#[tokio::test]
async fn what_cannot_be_built_is_refused_before_the_engine_runs() {
    let grant = TempDir::new().unwrap();
    let c = ctx(&grant);
    std::fs::write(grant.path().join("notes.txt"), "not a picture").unwrap();
    let engine = FakeEngine::returning(Vec::new());
    let tool = CreateDocx {
        engine: Some(engine.clone()),
    };
    let args = json!({
        "path": grant.path().join("bad.docx").to_string_lossy(),
        "content": "# Title\n\n<b>bold</b>\n\n![a](notes.txt)\n\n![b](missing.png)\n\n![c](https://example.com/c.png)\n",
    });
    let err = tool.check(&args, &c).await.unwrap_err().to_string();
    assert!(err.starts_with("Nothing was written."), "{err}");
    assert!(err.contains("HTML is not supported"), "{err}");
    // Markdown problems come first; the pictures are looked at once the
    // markdown is sound.
    let args = json!({
        "path": grant.path().join("bad.docx").to_string_lossy(),
        "content": "![a](notes.txt)\n\n![b](missing.png)\n\n![c](https://example.com/c.png)\n",
    });
    let err = tool.check(&args, &c).await.unwrap_err().to_string();
    assert!(
        err.contains("the picture notes.txt is not a PNG or JPEG picture"),
        "{err}"
    );
    assert!(err.contains("the picture missing.png"), "{err}");
    assert!(
        err.contains(
            "the picture https://example.com/c.png: pictures come from files in a working folder"
        ),
        "{err}"
    );
    let args = json!({
        "path": grant.path().join("bad.docx").to_string_lossy(),
        "content": "text",
        "page_size": "legal",
    });
    assert!(
        tool.check(&args, &c)
            .await
            .unwrap_err()
            .to_string()
            .contains("page_size is \"letter\" or \"a4\"")
    );
    let outside = json!({"path": "/tmp/elsewhere.docx", "content": "text"});
    assert!(tool.check(&outside, &c).await.is_err());
    let wrong_kind =
        json!({"path": grant.path().join("x.doc").to_string_lossy(), "content": "text"});
    assert!(
        tool.check(&wrong_kind, &c)
            .await
            .unwrap_err()
            .to_string()
            .contains("x.doc does not end in .docx")
    );
    assert_eq!(engine.calls(), 0);
    assert!(!grant.path().join("bad.docx").exists());
}

#[tokio::test]
async fn a_file_that_does_not_match_the_content_is_not_written() {
    let grant = TempDir::new().unwrap();
    let c = ctx(&grant);
    let tool = CreateDocx {
        engine: Some(FakeEngine::returning(golden_bytes("report"))),
    };
    let path = grant.path().join("other.docx");
    let err = run(
        &tool,
        &c,
        json!({"path": path.to_string_lossy(), "content": "# Something else\n"}),
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(
        err.starts_with("other.docx was not created: the new file did not come out as specified"),
        "{err}"
    );
    assert!(!path.exists());
}

#[test]
fn the_create_card_names_the_pictures_it_reads() {
    let tool = CreateDocx { engine: None };
    let args =
        json!({"path": "/w/report.docx", "content": "![logo](logo.png)\n\n![b](/w/art/b.jpg)"});
    assert_eq!(
        tool.arg_paths(&args),
        vec!["/w/report.docx", "/w/logo.png", "/w/art/b.jpg"]
    );
    assert_eq!(tool.mutation_targets(&args), vec!["/w/report.docx"]);
}

// ---------------------------------------------------------------- edit_docx

const BODY: &str = r#"<w:p><w:pPr><w:pStyle w:val="Heading1"/></w:pPr><w:r><w:t>Plan</w:t></w:r></w:p><w:p><w:r><w:rPr><w:b/></w:rPr><w:t xml:space="preserve">Note: </w:t></w:r><w:r><w:t>rent is due March 1.</w:t></w:r></w:p><w:tbl><w:tr><w:tc><w:p><w:r><w:t>Item</w:t></w:r></w:p></w:tc><w:tc><w:p><w:r><w:t>Cost</w:t></w:r></w:p></w:tc></w:tr><w:tr><w:tc><w:p><w:r><w:t>Rent</w:t></w:r></w:p></w:tc><w:tc><w:p><w:r><w:t>1200</w:t></w:r></w:p></w:tc></w:tr></w:tbl><w:p><w:r><w:t>Old line</w:t></w:r></w:p>"#;

fn document(grant: &TempDir) -> PathBuf {
    testkit::write(grant.path(), "plan.docx", &testkit::docx(BODY, &[]))
}

fn edit_args(path: &Path) -> Value {
    json!({
        "path": path.to_string_lossy(),
        "replace": [{"paragraph": 2, "find": "March 1", "replace": "April 1"}],
        "delete": [{"paragraph": 4, "expect": "Old line"}],
        "insert": [{"paragraph": 1, "expect": "# Plan", "where": "after", "paragraphs": ["Summary first."], "style": "Normal"}],
        "cells": [{"table": 3, "row": 2, "col": 2, "expect": "1200", "text": "1350"}]
    })
}

#[test]
fn the_edit_card_shows_each_change_as_the_model_states_it() {
    let preview = EditDocx
        .preview(&edit_args(Path::new("/w/plan.docx")))
        .unwrap();
    assert_eq!(
        preview,
        "/w/plan.docx\n\nParagraph 2: \"March 1\" → \"April 1\"\nDelete paragraph 4: \"Old line\"\nAfter paragraph 1, add in the style Normal:\n  \"Summary first.\"\nTable 3, row 2, column 2: \"1200\" → \"1350\""
    );
}

#[tokio::test]
async fn an_edit_lands_and_reads_back() {
    let grant = TempDir::new().unwrap();
    let c = ctx(&grant);
    let path = document(&grant);
    EditDocx.check(&edit_args(&path), &c).await.unwrap();
    let out = run(&EditDocx, &c, edit_args(&path)).await.unwrap();
    assert_eq!(out["applied"], 4);
    let read = ReadDocument::default()
        .execute(
            json!({"path": path.to_string_lossy()}),
            &c,
            &ExecOpts::default(),
        )
        .await
        .unwrap();
    assert_eq!(
        read["content"],
        "# Plan\n\nSummary first.\n\nNote: rent is due April 1.\n\n| Item | Cost |\n| --- | --- |\n| Rent | 1350 |"
    );
}

/// The live run's call (2026-09-28): a model that fills in every field it
/// is offered sent a phrase change carrying `table: 0`, an empty
/// `insert_after`, and an empty `text`, and every retry was refused. Each
/// kind of change now has its own list with every field required, so the
/// same model's call — every list present, the unused ones empty — is
/// exactly what it asks for.
#[tokio::test]
async fn a_model_that_fills_every_field_gets_the_change_it_meant() {
    let grant = TempDir::new().unwrap();
    let c = ctx(&grant);
    let body = r#"<w:p><w:pPr><w:pStyle w:val="Heading1"/></w:pPr><w:r><w:t>Project Update</w:t></w:r></w:p><w:p><w:r><w:t>Project Atlas is progressing on schedule toward the pilot launch.</w:t></w:r></w:p><w:tbl><w:tr><w:tc><w:p><w:r><w:t>Milestone</w:t></w:r></w:p></w:tc><w:tc><w:p><w:r><w:t>Date</w:t></w:r></w:p></w:tc></w:tr><w:tr><w:tc><w:p><w:r><w:t>Prototype complete</w:t></w:r></w:p></w:tc><w:tc><w:p><w:r><w:t>September 11, 2026</w:t></w:r></w:p></w:tc></w:tr><w:tr><w:tc><w:p><w:r><w:t>Pilot launch</w:t></w:r></w:p></w:tc><w:tc><w:p><w:r><w:t>September 30, 2026</w:t></w:r></w:p></w:tc></w:tr></w:tbl>"#;
    let path = testkit::write(grant.path(), "update.docx", &testkit::docx(body, &[]));
    let args = json!({
        "path": path.to_string_lossy(),
        "replace": [{"paragraph": 2, "find": "pilot launch", "replace": "proof of concept launch"}],
        "rewrite": [],
        "delete": [],
        "insert": [],
        "cells": [{"table": 3, "row": 3, "col": 2, "expect": "September 30, 2026", "text": "October 17, 2026"}]
    });
    EditDocx.check(&args, &c).await.unwrap();
    run(&EditDocx, &c, args).await.unwrap();
    let read = ReadDocument::default()
        .execute(
            json!({"path": path.to_string_lossy()}),
            &c,
            &ExecOpts::default(),
        )
        .await
        .unwrap();
    assert_eq!(
        read["content"],
        "# Project Update\n\nProject Atlas is progressing on schedule toward the proof of concept launch.\n\n| Milestone | Date |\n| --- | --- |\n| Prototype complete | September 11, 2026 |\n| Pilot launch | October 17, 2026 |"
    );

    // An insert whose style is left empty takes the paragraph's own look.
    let args = json!({
        "path": path.to_string_lossy(),
        "insert": [{"paragraph": 1, "expect": "Project Update", "where": "after", "paragraphs": ["Second heading"], "style": ""}]
    });
    run(&EditDocx, &c, args).await.unwrap();
    let mut pkg = Package::open(&path, Deadline::none()).unwrap();
    let (_, main) = pkg.office_kind().unwrap().unwrap();
    let blocks = docx::read(&mut pkg, &main).unwrap().blocks;
    assert_eq!(blocks[1].markdown(), "# Second heading");
}

#[tokio::test]
async fn a_refused_edit_leaves_the_file_byte_for_byte() {
    let grant = TempDir::new().unwrap();
    let c = ctx(&grant);
    let path = document(&grant);
    let before = std::fs::read(&path).unwrap();
    let args = json!({
        "path": path.to_string_lossy(),
        "replace": [{"paragraph": 2, "find": "March 1", "replace": "April 1"}],
        "delete": [{"paragraph": 4, "expect": "Something else"}]
    });
    let err = EditDocx.check(&args, &c).await.unwrap_err().to_string();
    assert_eq!(
        err,
        "Nothing was written. Fix these and send the whole call again:\n- paragraph 4 does not hold what was expected; it holds \"Old line\". Read the document again: it may have changed."
    );
    assert!(run(&EditDocx, &c, args).await.is_err());
    assert_eq!(std::fs::read(&path).unwrap(), before);
}

#[tokio::test]
async fn malformed_changes_are_named_before_the_file_is_opened() {
    let grant = TempDir::new().unwrap();
    let c = ctx(&grant);
    let path = document(&grant);
    let args = json!({
        "path": path.to_string_lossy(),
        "replace": [{"paragraph": 2, "find": "March"}, {"paragraph": 0, "find": "a", "replace": "b"}],
        "rewrite": [{"paragraph": 2, "text": "a"}],
        "delete": [{"expect": "x"}],
        "insert": [{"paragraph": 2, "expect": "x", "where": "below", "paragraphs": ["y"], "style": ""}, {"paragraph": 2, "expect": "x", "where": "after", "paragraphs": [], "style": ""}],
        "cells": [{"table": 3, "row": 1, "text": "x", "expect": "Item"}]
    });
    let err = EditDocx.check(&args, &c).await.unwrap_err().to_string();
    assert_eq!(
        err,
        "Nothing was written. Fix these and send the whole call again:\n\
- replace 1: give paragraph (its number from read_document), find, and replace\n\
- replace 2: give paragraph (its number from read_document), find, and replace\n\
- rewrite 1: give paragraph (its number from read_document), expect, and text\n\
- delete 1: give paragraph (its number from read_document) and expect\n\
- insert 1: give paragraph (its number from read_document), expect, where (\"before\" or \"after\"), paragraphs (a list of their text), and style (\"\" for the paragraph's own look)\n\
- insert 2: give paragraph (its number from read_document), expect, where (\"before\" or \"after\"), paragraphs (a list of their text), and style (\"\" for the paragraph's own look)\n\
- cells 1: give table (its number from read_document), row and col (from 1), expect, and text"
    );
    let none = json!({"path": path.to_string_lossy(), "replace": [], "cells": []});
    assert_eq!(
        EditDocx.check(&none, &c).await.unwrap_err().to_string(),
        "invalid arguments: give at least one change in replace, rewrite, delete, insert, or cells"
    );
}

#[tokio::test]
async fn a_document_open_in_word_is_left_alone() {
    let grant = TempDir::new().unwrap();
    let c = ctx(&grant);
    let path = testkit::write(
        grant.path(),
        "quarterly plan.docx",
        &testkit::docx(BODY, &[]),
    );
    let args = |path: &Path| {
        json!({
            "path": path.to_string_lossy(),
            "replace": [{"paragraph": 2, "find": "March 1", "replace": "April 1"}]
        })
    };
    // Word names the lock for a long file name without its first two
    // characters.
    std::fs::write(grant.path().join("~$arterly plan.docx"), "owner").unwrap();
    let err = EditDocx
        .check(&args(&path), &c)
        .await
        .unwrap_err()
        .to_string();
    assert_eq!(
        err,
        "quarterly plan.docx may be open in Word: a Word lock file, ~$arterly plan.docx, is beside it. It belongs to quarterly plan.docx or to another document in the same folder whose name ends the same way. Ask the user to close quarterly plan.docx, or that other document, in Word, then try again. Do not remove the lock file yourself. If the user says neither is open, tell them Word may have left ~$arterly plan.docx behind when it quit unexpectedly: it is a hidden file in that folder, and once they are sure no document in the folder is open in Word, they can remove it."
    );

    // Seven characters lose one; six or fewer keep the whole name.
    let seven = testkit::write(grant.path(), "minutes.docx", &testkit::docx(BODY, &[]));
    std::fs::write(grant.path().join("~$inutes.docx"), "owner").unwrap();
    assert!(EditDocx.check(&args(&seven), &c).await.is_err());
    let six = testkit::write(grant.path(), "budget.docx", &testkit::docx(BODY, &[]));
    std::fs::write(grant.path().join("~$budget.docx"), "owner").unwrap();
    let err = EditDocx
        .check(&args(&six), &c)
        .await
        .unwrap_err()
        .to_string();
    assert!(
        err.starts_with(
            "budget.docx is open in another program: its lock file, ~$budget.docx, is beside it."
        ),
        "{err}"
    );

    // Another document's lock is not this one's: budget.docx is open, and
    // q1 budget.docx's own lock would be ~$ budget.docx.
    let other = testkit::write(grant.path(), "q1 budget.docx", &testkit::docx(BODY, &[]));
    assert!(EditDocx.check(&args(&other), &c).await.is_ok());
}

#[tokio::test]
async fn a_change_made_in_the_users_word_processor_survives_the_next_edit() {
    let grant = TempDir::new().unwrap();
    let c = ctx(&grant);
    // The user's own edit since the last read: a comment's range in
    // paragraph 2, and a part this app never writes.
    let body = BODY.replace(
        "<w:r><w:t>rent is due March 1.</w:t></w:r>",
        r#"<w:commentRangeStart w:id="0"/><w:r><w:t>rent is due March 1.</w:t></w:r><w:commentRangeEnd w:id="0"/>"#,
    );
    let comments = r#"<?xml version="1.0"?><w:comments xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:comment w:id="0"><w:p><w:r><w:t>Check the date</w:t></w:r></w:p></w:comment></w:comments>"#;
    let path = testkit::write(
        grant.path(),
        "plan.docx",
        &testkit::docx(&body, &[("word/comments.xml", comments)]),
    );
    run(
        &EditDocx,
        &c,
        json!({
            "path": path.to_string_lossy(),
            "replace": [{"paragraph": 2, "find": "March 1", "replace": "April 1"}]
        }),
    )
    .await
    .unwrap();
    let mut pkg = Package::open(&path, Deadline::none()).unwrap();
    assert_eq!(pkg.part("word/comments.xml").unwrap().unwrap(), comments);
    let xml = pkg.part("word/document.xml").unwrap().unwrap();
    assert!(xml.contains(r#"<w:commentRangeStart w:id="0"/><w:r><w:t xml:space="preserve">rent is due April 1.</w:t></w:r><w:commentRangeEnd w:id="0"/>"#), "{xml}");
}
