use std::sync::Mutex;

use tempfile::TempDir;

use super::*;
use crate::office::testkit;
use crate::sandbox::PathGuard;
use crate::sandbox::backup::BackupStore;
use crate::sandbox::testutil::MockTrasher;
use crate::tools::document::ReadDocument;
use crate::tools::{FileChange, Tool};

fn golden_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden/xlsx")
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

/// Hands back fixed bytes and remembers every spec it was given; can also
/// run something first, like another program writing the target.
struct FakeEngine {
    reply: Result<Vec<u8>, String>,
    seen: Mutex<Vec<Value>>,
    before: Option<Box<dyn Fn() + Send + Sync>>,
}

impl FakeEngine {
    fn returning(bytes: Vec<u8>) -> Arc<Self> {
        Arc::new(Self {
            reply: Ok(bytes),
            seen: Mutex::new(Vec::new()),
            before: None,
        })
    }

    fn calls(&self) -> usize {
        self.seen.lock().unwrap().len()
    }
}

#[async_trait]
impl DocEngine for FakeEngine {
    async fn xlsx_create(&self, spec: &Value) -> Result<Vec<u8>, String> {
        self.seen.lock().unwrap().push(spec.clone());
        if let Some(before) = &self.before {
            before();
        }
        self.reply.clone()
    }
    async fn docx_create(&self, _spec: &Value) -> Result<Vec<u8>, String> {
        Err("not in these tests".into())
    }
    async fn pptx_create(&self, _spec: &Value) -> Result<Vec<u8>, String> {
        Err("not in these tests".into())
    }
}

fn golden(case: &str) -> (Value, Vec<u8>) {
    let dir = golden_dir();
    let args: Value = serde_json::from_str(
        &std::fs::read_to_string(dir.join(format!("{case}.args.json"))).unwrap(),
    )
    .unwrap();
    let bytes = std::fs::read(dir.join(format!("{case}.xlsx"))).unwrap_or_else(|_| {
        panic!("tests/golden/xlsx/{case}.xlsx is missing: run `npm run golden`")
    });
    (args, bytes)
}

fn with_path(args: &Value, path: &Path) -> Value {
    let mut args = args.clone();
    args["path"] = json!(path.to_string_lossy());
    args
}

fn create(engine: &Arc<FakeEngine>) -> CreateXlsx {
    CreateXlsx {
        engine: Some(engine.clone()),
    }
}

async fn run(tool: &dyn Tool, ctx: &ToolCtx, args: Value) -> Result<Value, ToolError> {
    tool.execute(args, ctx, &ExecOpts::default()).await
}

fn message(e: ToolError) -> String {
    e.to_string()
}

fn part(path: &Path, name: &str) -> String {
    let mut pkg = Package::open(path, Deadline::none()).unwrap();
    pkg.part(name).unwrap().unwrap()
}

#[tokio::test]
async fn golden_workbooks_are_built_from_the_spec_the_core_sends() {
    let dir = golden_dir();
    for case in ["budget", "formats"] {
        let args: Value = serde_json::from_str(
            &std::fs::read_to_string(dir.join(format!("{case}.args.json"))).unwrap(),
        )
        .unwrap();
        let planned = plan(&args).unwrap();
        let spec_path = dir.join(format!("{case}.engine.json"));
        if std::env::var_os("EDGE_GOLDEN").is_some() {
            std::fs::write(
                &spec_path,
                serde_json::to_string_pretty(&planned.spec).unwrap() + "\n",
            )
            .unwrap();
        }
        let stored: Value = serde_json::from_str(
            &std::fs::read_to_string(&spec_path).unwrap_or_else(|_| {
                panic!("{case}.engine.json is missing: run `EDGE_GOLDEN=1 cargo test -p edge-core golden`, then `npm run golden`")
            }),
        )
        .unwrap();
        assert_eq!(
            planned.spec, stored,
            "the spec for {case} changed: run `EDGE_GOLDEN=1 cargo test -p edge-core golden`, then `npm run golden`"
        );

        let (_, bytes) = golden(case);
        let grant = TempDir::new().unwrap();
        let c = ctx(&grant);
        let engine = FakeEngine::returning(bytes);
        let path = grant.path().join("out").join(format!("{case}.xlsx"));
        let result = run(&create(&engine), &c, with_path(&args, &path))
            .await
            .unwrap_or_else(|e| panic!("{case}: {e}"));
        assert_eq!(engine.seen.lock().unwrap()[0], stored);
        if case != "budget" {
            // The reviewer's formats: a time, a number whose format has
            // date letters in it, and a serial shown as a date all read
            // back as what was stored.
            assert_eq!(result["action"], "created", "{case}");
            // A date in a column formatted for money still shows a date.
            let read = ReadDocument::default()
                .execute(
                    json!({"path": path.to_string_lossy()}),
                    &c,
                    &ExecOpts::default(),
                )
                .await
                .unwrap();
            let content = read["content"].as_str().unwrap();
            assert!(content.contains("| 2026-01-20 |"), "{content}");
            continue;
        }
        assert_eq!(result["action"], "created");
        assert_eq!(result["formulas"], 12);
        assert_eq!(
            result["sheets"],
            json!([{"name": "Budget", "rows": 7, "cols": 5}, {"name": "Summary 2026", "rows": 6, "cols": 2}])
        );
        assert_eq!(
            result["unchecked_formulas"],
            json!([{"cell": "Summary 2026!B5", "formula": "=SUM({1,2,3})", "reason": "an array constant ({...})"}])
        );
        assert!(result["note"].as_str().unwrap().contains("Tell the user"));

        // Nothing in the file names a program or an author.
        let app = part(&path, "docProps/app.xml");
        assert!(!app.contains("<Application"), "{app}");
        let core = part(&path, "docProps/core.xml");
        assert!(core.contains("<dc:creator></dc:creator>"), "{core}");
        assert!(
            core.contains("<cp:lastModifiedBy></cp:lastModifiedBy>"),
            "{core}"
        );
        assert!(!core.contains("Unknown"), "{core}");
        let workbook = part(&path, "xl/workbook.xml");
        assert!(workbook.contains("fullCalcOnLoad=\"1\""), "{workbook}");

        // Read back: every formula as written, none with a value, each
        // shown in its cell of the grid until it has one.
        let read = ReadDocument::default()
            .execute(
                json!({"path": path.to_string_lossy()}),
                &c,
                &ExecOpts::default(),
            )
            .await
            .unwrap();
        let budget = &read["sheets"][0];
        assert_eq!(budget["name"], "Budget");
        let formulas = budget["formulas"].as_array().unwrap();
        assert!(formulas.contains(&json!({"ref": "D2", "value": "", "formula": "=C2*12"})));
        assert!(formulas.contains(&json!({"ref": "C6", "value": "", "formula": "=SUM(C2:C5)"})));
        let content = read["content"].as_str().unwrap();
        assert!(
            content.contains("| 2 | Rent | Housing | 1850 | =C2*12 | 2026-01-01 |"),
            "{content}"
        );
        assert!(content.contains("| 6 | Reviewed | TRUE |"), "{content}");
    }
}

#[tokio::test]
async fn an_existing_file_is_never_replaced() {
    let grant = TempDir::new().unwrap();
    let c = ctx(&grant);
    let (args, bytes) = golden("budget");
    let engine = FakeEngine::returning(bytes);
    let path = testkit::write(grant.path(), "budget.xlsx", b"the user's own file");
    let err = message(
        run(&create(&engine), &c, with_path(&args, &path))
            .await
            .unwrap_err(),
    );
    assert_eq!(
        err,
        "budget.xlsx already exists. create_xlsx makes new files only: choose another name, or use edit_xlsx to change this one."
    );
    assert_eq!(engine.calls(), 0);
    assert_eq!(std::fs::read(&path).unwrap(), b"the user's own file");

    // One that appears while the engine works is not replaced either.
    let late = grant.path().join("late.xlsx");
    let engine = Arc::new(FakeEngine {
        reply: Ok(golden("budget").1),
        seen: Mutex::new(Vec::new()),
        before: Some(Box::new({
            let late = late.clone();
            move || std::fs::write(&late, b"written meanwhile").unwrap()
        })),
    });
    let err = message(
        run(&create(&engine), &c, with_path(&args, &late))
            .await
            .unwrap_err(),
    );
    assert!(err.starts_with("late.xlsx already exists."), "{err}");
    assert_eq!(std::fs::read(&late).unwrap(), b"written meanwhile");
}

#[tokio::test]
async fn a_spec_with_problems_refuses_the_whole_call_before_the_engine_runs() {
    let grant = TempDir::new().unwrap();
    let c = ctx(&grant);
    let engine = FakeEngine::returning(Vec::new());
    let args = json!({
        "path": grant.path().join("bad.xlsx").to_string_lossy(),
        "sheets": [
            {"name": "Data", "rows": [["a", "=SUMM(A1)"], ["=XLOOKUP(A1,A:A,B:B)", "=Other!A1"], [{"x": 1}]]},
            {"name": "data", "rows": [], "number_formats": {"A": "yyyy-mm-dd", "A:C": "#,##0"}},
            {"name": "What?", "rows": []}
        ]
    });
    let err = message(run(&create(&engine), &c, args).await.unwrap_err());
    assert_eq!(
        err,
        "Nothing was written. Fix these and send the whole call again:\n\
         - sheet name 'data': two sheets have this name\n\
         - sheet name 'What?': it may not contain : \\ / ? * [ or ]\n\
         - Data!B1: =SUMM(A1) — SUMM is not a spreadsheet function\n\
         - Data!A2: =XLOOKUP(A1,A:A,B:B) uses a function whose result spills into neighboring cells, which this app does not write; INDEX with MATCH does the same lookup\n\
         - Data!B2: =Other!A1 — there is no sheet named 'Other'\n\
         - Data!A3: a cell holds a number, text, true or false, or null\n\
         - data: number_formats gives column A more than one format"
    );
    assert_eq!(engine.calls(), 0);
    assert!(!grant.path().join("bad.xlsx").exists());

    let err = message(
        run(
            &create(&engine),
            &c,
            json!({"path": grant.path().join("notes.csv").to_string_lossy(), "sheets": [{"name": "A", "rows": []}]}),
        )
        .await
        .unwrap_err(),
    );
    assert_eq!(err, "invalid arguments: notes.csv does not end in .xlsx");
}

#[tokio::test]
async fn a_file_that_does_not_match_the_spec_is_not_written() {
    let grant = TempDir::new().unwrap();
    let c = ctx(&grant);
    let (_, bytes) = golden("budget");
    let engine = FakeEngine::returning(bytes);
    let path = grant.path().join("other.xlsx");
    let args = json!({
        "path": path.to_string_lossy(),
        "sheets": [{"name": "Budget", "rows": [["Item"]]}, {"name": "Summary 2026", "rows": []}]
    });
    let err = message(run(&create(&engine), &c, args).await.unwrap_err());
    assert!(
        err.starts_with("other.xlsx was not created: the new file did not come out as specified (Budget!B1 holds \"Category\")"),
        "{err}"
    );
    assert!(!path.exists());
    assert_eq!(
        std::fs::read_dir(grant.path().join("tmp")).unwrap().count(),
        0
    );

    let failing = Arc::new(FakeEngine {
        reply: Err("the document engine did not finish within 60 seconds".into()),
        seen: Mutex::new(Vec::new()),
        before: None,
    });
    let err = message(
        run(
            &create(&failing),
            &c,
            json!({"path": path.to_string_lossy(), "sheets": [{"name": "A", "rows": [[1]]}]}),
        )
        .await
        .unwrap_err(),
    );
    assert_eq!(
        err,
        "other.xlsx was not created: the document engine did not finish within 60 seconds"
    );
    let err = message(
        run(
            &CreateXlsx { engine: None },
            &c,
            json!({"path": path.to_string_lossy(), "sheets": [{"name": "A", "rows": [[1]]}]}),
        )
        .await
        .unwrap_err(),
    );
    assert_eq!(
        err,
        "Spreadsheets cannot be created here: the document engine is not running."
    );
    assert!(!path.exists());
}

#[test]
fn both_tools_name_their_file_for_backups_and_the_changed_list() {
    let args = json!({"path": "/w/budget.xlsx"});
    for tool in [&CreateXlsx { engine: None } as &dyn Tool, &EditXlsx] {
        assert_eq!(tool.tier(), RiskTier::Write);
        assert_eq!(tool.mutation_targets(&args), ["/w/budget.xlsx"]);
        assert_eq!(
            tool.file_changes(&args),
            [FileChange::Written("/w/budget.xlsx".into())]
        );
        assert!(tool.run_leaves_a_file());
        assert_eq!(tool.overwrites_whole_file(&args), None);
    }
    assert_eq!(
        CreateXlsx { engine: None }.summarize(&args),
        "Create budget.xlsx"
    );
    assert_eq!(EditXlsx.summarize(&args), "Edit budget.xlsx");
}

// ---------------------------------------------------------------- edit_xlsx

const BUDGET_ROWS: &str = r#"<row r="1"><c r="A1" t="inlineStr"><is><t>Item</t></is></c><c r="B1" t="inlineStr"><is><t>Amount</t></is></c></row><row r="2"><c r="A2" t="inlineStr"><is><t>Rent</t></is></c><c r="B2"><v>1200</v></c></row><row r="3"><c r="A3" t="inlineStr"><is><t>Total</t></is></c><c r="B3"><f>SUM(B2:B2)</f><v>1200</v></c></row>"#;

fn workbook(grant: &TempDir) -> PathBuf {
    testkit::write(
        grant.path(),
        "budget.xlsx",
        &testkit::xlsx(&[("Budget", BUDGET_ROWS)], None, None),
    )
}

#[test]
fn the_card_shows_each_change_as_the_model_states_it() {
    let args = json!({
        "path": "/w/budget.xlsx",
        "changes": [
            {"sheet": "Budget", "cell": "B2", "expect": 1200, "value": 1350},
            {"sheet": "Budget", "cell": "B4", "expect": "", "value": "=SUM(B2:B3)"},
            {"sheet": "Budget", "cell": "A3", "expect": "Total", "clear": true}
        ],
        "append": [{"sheet": "Budget", "rows": [["Gym", 40, null, "2026-02-01"]]}]
    });
    assert_eq!(
        EditXlsx.preview(&args).unwrap(),
        "/w/budget.xlsx\n\n\
         Budget!B2: 1200 → 1350\n\
         Budget!B4: (empty) → =SUM(B2:B3)\n\
         Budget!A3: Total → (cleared)\n\
         Add 1 row to Budget:\n  \"Gym\" | 40 |  | 2026-02-01"
    );
    assert_eq!(EditXlsx.preview(&json!({"path": "/w/b.xlsx"})), None);
}

#[tokio::test]
async fn an_edit_lands_and_reads_back() {
    let grant = TempDir::new().unwrap();
    let c = ctx(&grant);
    let path = workbook(&grant);
    let result = run(
        &EditXlsx,
        &c,
        json!({
            "path": path.to_string_lossy(),
            "changes": [
                {"sheet": "Budget", "cell": "B2", "expect": "1200", "value": 1350},
                {"sheet": "Budget", "cell": "B3", "expect": "=SUM(B2:B2)", "value": "=B2+B4"}
            ],
            "append": [{"sheet": "Budget", "rows": [["Gym", 40]]}]
        }),
    )
    .await
    .unwrap();
    assert_eq!(result["applied"], 4);
    assert_eq!(
        result["appended"],
        json!([{"sheet": "Budget", "first_row": 4, "rows": 1}])
    );
    let read = ReadDocument::default()
        .execute(
            json!({"path": path.to_string_lossy()}),
            &c,
            &ExecOpts::default(),
        )
        .await
        .unwrap();
    let content = read["content"].as_str().unwrap();
    assert!(content.contains("| 2 | Rent | 1350 |"), "{content}");
    assert!(content.contains("| 4 | Gym | 40 |"), "{content}");
    // Live check, 2026-10-10: a small model read a workbook it had just
    // made, saw the total's cell empty, and added a second total. A
    // formula with no result yet shows as its formula.
    assert!(content.contains("| =B2+B4 |"), "{content}");
    assert_eq!(
        read["sheets"][0]["formulas"],
        json!([{"ref": "B3", "value": "", "formula": "=B2+B4"}])
    );
}

#[tokio::test]
async fn a_refused_edit_leaves_the_file_byte_for_byte() {
    let grant = TempDir::new().unwrap();
    let c = ctx(&grant);
    let path = workbook(&grant);
    let before = std::fs::read(&path).unwrap();
    let err = message(
        run(
            &EditXlsx,
            &c,
            json!({
                "path": path.to_string_lossy(),
                "changes": [
                    {"sheet": "Budget", "cell": "A2", "expect": "Rent", "value": "Mortgage"},
                    {"sheet": "Budget", "cell": "B2", "expect": "999", "value": 1}
                ]
            }),
        )
        .await
        .unwrap_err(),
    );
    assert_eq!(
        err,
        "Nothing was written. Fix these and send the whole call again:\n- Budget!B2 does not hold what you expected: it shows \"1200\"; read the sheet again and send what is there now"
    );
    assert_eq!(std::fs::read(&path).unwrap(), before);

    let err = message(
        run(&EditXlsx, &c, json!({"path": path.to_string_lossy(), "changes": [{"sheet": "Budget", "cell": "A2", "value": 1}]}))
            .await
            .unwrap_err(),
    );
    assert!(err.contains("Budget!A2: 'expect' is required"), "{err}");
}

#[tokio::test]
async fn a_workbook_open_in_another_program_is_left_alone() {
    let grant = TempDir::new().unwrap();
    let c = ctx(&grant);
    let path = workbook(&grant);
    let before = std::fs::read(&path).unwrap();
    let args = json!({
        "path": path.to_string_lossy(),
        "changes": [{"sheet": "Budget", "cell": "A2", "expect": "Rent", "value": "Mortgage"}]
    });
    for lock in ["~$budget.xlsx", ".~lock.budget.xlsx#"] {
        let lock = testkit::write(grant.path(), lock, b"");
        let err = message(run(&EditXlsx, &c, args.clone()).await.unwrap_err());
        let name = lock.file_name().unwrap().to_string_lossy();
        assert_eq!(
            err,
            format!(
                "budget.xlsx is open in another program: its lock file, {name}, is beside it. Ask the user to close it there, then try again. Do not remove the lock file yourself: if the user says the file is not open anywhere, tell them a program that quit unexpectedly left {name} behind, and that they can remove it."
            )
        );
        assert_eq!(std::fs::read(&path).unwrap(), before);
        std::fs::remove_file(lock).unwrap();
    }
    // Another workbook's lock is not this one's (the reviewer's
    // Q1Budget.xlsx beside an open Budget.xlsx).
    let other = testkit::write(grant.path(), "~$dget.xlsx", b"");
    assert!(run(&EditXlsx, &c, args).await.is_ok());
    std::fs::remove_file(other).unwrap();
}

#[tokio::test]
async fn a_change_made_in_the_users_program_survives_the_next_edit() {
    let grant = TempDir::new().unwrap();
    let c = ctx(&grant);
    let path = workbook(&grant);
    run(
        &EditXlsx,
        &c,
        json!({"path": path.to_string_lossy(), "changes": [{"sheet": "Budget", "cell": "A2", "expect": "Rent", "value": "Mortgage"}]}),
    )
    .await
    .unwrap();
    // The user adds a note in their own program: a part the tools never
    // write, and a cell in a row the next edit does not touch.
    let mut pkg = Package::open(&path, Deadline::none()).unwrap();
    let sheet = pkg.part("xl/worksheets/sheet1.xml").unwrap().unwrap();
    let sheet = sheet.replace(
        "<f>SUM(B2:B2)</f><v>1200</v></c></row>",
        r#"<f>SUM(B2:B2)</f><v>1200</v></c><c r="C3" t="inlineStr"><is><t>user note</t></is></c></row>"#,
    );
    assert!(sheet.contains("user note"));
    let edited = pkg
        .rewrite(&[
            ("xl/worksheets/sheet1.xml".into(), Some(sheet.into_bytes())),
            ("xl/user-part.xml".into(), Some(b"<mine/>".to_vec())),
        ])
        .unwrap();
    std::fs::write(&path, edited).unwrap();

    run(
        &EditXlsx,
        &c,
        json!({"path": path.to_string_lossy(), "changes": [{"sheet": "Budget", "cell": "B2", "expect": "1200", "value": 1300}]}),
    )
    .await
    .unwrap();
    assert!(part(&path, "xl/worksheets/sheet1.xml").contains("user note"));
    assert_eq!(part(&path, "xl/user-part.xml"), "<mine/>");
    assert!(part(&path, "xl/worksheets/sheet1.xml").contains("Mortgage"));
}

/// The review's reproduction: a cell holding an address typed with
/// Alt-Return reads as "12 Main St<br>Springfield"; a model copies that
/// form into the new value, and the cell gets a line break, not "<br>".
#[tokio::test]
async fn a_value_copied_from_the_grid_keeps_its_line_break() {
    let grant = TempDir::new().unwrap();
    let c = ctx(&grant);
    let rows = r#"<row r="1"><c r="A1" t="inlineStr"><is><t xml:space="preserve">12 Main St
Springfield</t></is></c></row>"#;
    let path = testkit::write(
        grant.path(),
        "address.xlsx",
        &testkit::xlsx(&[("Budget", rows)], None, None),
    );
    run(
        &EditXlsx,
        &c,
        json!({
            "path": path.to_string_lossy(),
            "changes": [{"sheet": "Budget", "cell": "A1", "expect": "12 Main St<br>Springfield", "value": "14 Main St<br/>Springfield"}]
        }),
    )
    .await
    .unwrap();
    let sheet = part(&path, "xl/worksheets/sheet1.xml");
    assert!(sheet.contains("14 Main St\nSpringfield"), "{sheet}");
    assert!(!sheet.contains("br"), "{sheet}");
}

/// Live check, 2026-10-10: a small model changed a price with
/// `"value": "9.99"`, the cell became text, the spreadsheet program
/// flagged "Number stored as text", and the total left the item out.
#[tokio::test]
async fn a_number_sent_in_quotes_is_stored_as_a_number() {
    let grant = TempDir::new().unwrap();
    let c = ctx(&grant);
    let path = workbook(&grant);
    run(
        &EditXlsx,
        &c,
        json!({
            "path": path.to_string_lossy(),
            "changes": [{"sheet": "Budget", "cell": "B2", "expect": "1200", "value": "9.99"}]
        }),
    )
    .await
    .unwrap();
    let sheet = part(&path, "xl/worksheets/sheet1.xml");
    assert!(sheet.contains("<v>9.99</v>"), "{sheet}");
    assert!(!sheet.contains(">9.99</t>"), "{sheet}");
}

/// Review of 2026-10-10: the rule first turned every quoted number
/// into a number, which changed a header "2024", an item number "1.10",
/// and a postcode. What the cell holds now decides: a quoted number is a
/// number only over a number.
#[tokio::test]
async fn a_quoted_number_stays_text_where_no_number_was() {
    let grant = TempDir::new().unwrap();
    let c = ctx(&grant);
    let path = workbook(&grant);
    run(
        &EditXlsx,
        &c,
        json!({
            "path": path.to_string_lossy(),
            "changes": [
                {"sheet": "Budget", "cell": "A2", "expect": "Rent", "value": "2024"},
                {"sheet": "Budget", "cell": "D1", "expect": "", "value": "1.10"}
            ]
        }),
    )
    .await
    .unwrap();
    let sheet = part(&path, "xl/worksheets/sheet1.xml");
    assert!(sheet.contains(">2024</t>"), "{sheet}");
    assert!(sheet.contains(">1.10</t>"), "{sheet}");
    assert!(
        !sheet.contains("<v>2024</v>") && !sheet.contains("<v>1.1"),
        "{sheet}"
    );
}

/// A number written with a sign or commas can read two ways, so over a
/// number it is sent back with what to send; the cell keeps its format.
/// Where no number was, it is the text it looks like.
#[tokio::test]
async fn a_dressed_number_is_refused_over_a_number_and_kept_as_text_elsewhere() {
    let grant = TempDir::new().unwrap();
    let c = ctx(&grant);
    let path = workbook(&grant);
    let before = std::fs::read(&path).unwrap();
    let err = message(
        run(
            &EditXlsx,
            &c,
            json!({
                "path": path.to_string_lossy(),
                "changes": [{"sheet": "Budget", "cell": "B2", "expect": "1200", "value": "$1,850"}]
            }),
        )
        .await
        .unwrap_err(),
    );
    assert!(
        err.contains("Budget!B2: \"$1,850\" is a number written as text where a number belongs"),
        "{err}"
    );
    assert!(err.contains("the cell keeps its number format"), "{err}");
    assert_eq!(std::fs::read(&path).unwrap(), before);

    run(
        &EditXlsx,
        &c,
        json!({
            "path": path.to_string_lossy(),
            "changes": [{"sheet": "Budget", "cell": "A2", "expect": "Rent", "value": "45%"}]
        }),
    )
    .await
    .unwrap();
    assert!(part(&path, "xl/worksheets/sheet1.xml").contains(">45%</t>"));
}

/// A row added under a column of numbers: its quoted price is a number,
/// its quoted label under a column of text is text.
#[tokio::test]
async fn an_appended_quoted_number_follows_the_cell_above() {
    let grant = TempDir::new().unwrap();
    let c = ctx(&grant);
    let path = workbook(&grant);
    run(
        &EditXlsx,
        &c,
        json!({
            "path": path.to_string_lossy(),
            "append": [{"sheet": "Budget", "rows": [["2024", "40"]]}]
        }),
    )
    .await
    .unwrap();
    let sheet = part(&path, "xl/worksheets/sheet1.xml");
    assert!(sheet.contains("<v>40</v>"), "{sheet}");
    assert!(sheet.contains(">2024</t>"), "{sheet}");
}

/// A new workbook has no cell to judge by: what is sent in quotes is
/// text, as it was before, and nothing is refused for how it looks.
#[tokio::test]
async fn a_new_workbook_keeps_quoted_values_as_text() {
    let grant = TempDir::new().unwrap();
    let c = ctx(&grant);
    let engine = FakeEngine::returning(Vec::new());
    let path = grant.path().join("years.xlsx");
    let _ = run(
        &create(&engine),
        &c,
        json!({"path": path.to_string_lossy(), "sheets": [{"name": "S", "rows": [["Item", "2024", "10%"], ["Rent", 1850, "$1,850"]]}]}),
    )
    .await;
    let seen = serde_json::to_string(&engine.seen.lock().unwrap()[0]).unwrap();
    assert!(seen.contains(r#"{"t":"s","v":"2024"}"#), "{seen}");
    assert!(seen.contains(r#"{"t":"s","v":"10%"}"#), "{seen}");
    assert!(seen.contains(r#"{"t":"s","v":"$1,850"}"#), "{seen}");
    assert!(seen.contains(r#"{"t":"n","v":1850}"#), "{seen}");
}

/// Live check, 2026-10-10: a small model sent `sheets` inside quotes
/// three times running, told each time only that a list "is required".
#[tokio::test]
async fn a_list_sent_as_text_is_called_that() {
    let grant = TempDir::new().unwrap();
    let c = ctx(&grant);
    let engine = FakeEngine::returning(Vec::new());
    let path = grant.path().join("supplies.xlsx");
    let err = message(
        run(
            &create(&engine),
            &c,
            json!({"path": path.to_string_lossy(), "sheets": "[{\"name\": \"Supplies\", \"rows\": [[None, \"Item\"]]}]"}),
        )
        .await
        .unwrap_err(),
    );
    assert!(
        err.contains("It arrived as text: send the list itself, without quotes around it."),
        "{err}"
    );
    let err = message(
        run(
            &create(&engine),
            &c,
            json!({"path": path.to_string_lossy()}),
        )
        .await
        .unwrap_err(),
    );
    assert!(!err.contains("arrived as text"), "{err}");
}

/// Live check, 2026-10-10, the same total end to end: the grid and the
/// formula list show 93.04, and an edit that expects 93.04 goes through.
#[tokio::test]
async fn a_total_saved_with_a_long_tail_reads_and_matches_as_the_number_it_is() {
    let grant = TempDir::new().unwrap();
    let c = ctx(&grant);
    let rows = r#"<row r="1"><c r="A1" t="inlineStr"><is><t>Pens</t></is></c><c r="B1"><v>63.05</v></c></row><row r="2"><c r="A2" t="inlineStr"><is><t>Paper</t></is></c><c r="B2"><v>29.99</v></c></row><row r="3"><c r="A3" t="inlineStr"><is><t>Total</t></is></c><c r="B3"><f>SUM(B1:B2)</f><v>93.039999999999992</v></c></row>"#;
    let path = testkit::write(
        grant.path(),
        "supplies.xlsx",
        &testkit::xlsx(&[("Supplies", rows)], None, None),
    );
    let read = ReadDocument::default()
        .execute(
            json!({"path": path.to_string_lossy()}),
            &c,
            &ExecOpts::default(),
        )
        .await
        .unwrap();
    let content = read["content"].as_str().unwrap();
    assert!(content.contains("| 3 | Total | 93.04 |"), "{content}");
    assert_eq!(
        read["sheets"][0]["formulas"],
        json!([{"ref": "B3", "value": "93.04", "formula": "=SUM(B1:B2)"}])
    );
    run(
        &EditXlsx,
        &c,
        json!({
            "path": path.to_string_lossy(),
            "changes": [{"sheet": "Supplies", "cell": "B3", "expect": 93.04, "value": "=SUM(B1:B2)*1"}]
        }),
    )
    .await
    .unwrap();
}
