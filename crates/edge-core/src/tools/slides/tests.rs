use std::sync::Mutex;

use tempfile::TempDir;

use super::*;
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
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden/pptx")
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
    async fn docx_create(&self, _spec: &Value) -> Result<Vec<u8>, String> {
        Err("not in these tests".into())
    }
    async fn pptx_create(&self, spec: &Value) -> Result<Vec<u8>, String> {
        self.seen.lock().unwrap().push(spec.clone());
        self.reply.clone()
    }
}

fn golden_bytes(case: &str) -> Vec<u8> {
    std::fs::read(golden_dir().join(format!("{case}.pptx"))).unwrap_or_else(|_| {
        panic!("tests/golden/pptx/{case}.pptx is missing: run `npm run golden`")
    })
}

/// The golden case's arguments aimed at a grant holding its picture.
fn golden_args(grant: &TempDir, case: &str) -> Value {
    let mut args: Value = serde_json::from_str(
        &std::fs::read_to_string(golden_dir().join(format!("{case}.args.json"))).unwrap(),
    )
    .unwrap();
    std::fs::write(grant.path().join("dot.png"), DOT).unwrap();
    args["path"] = json!(grant.path().join(format!("{case}.pptx")).to_string_lossy());
    args
}

async fn run(tool: &dyn Tool, ctx: &ToolCtx, args: Value) -> Result<Value, ToolError> {
    tool.execute(args, ctx, &ExecOpts::default()).await
}

fn tool_with(engine: Arc<FakeEngine>) -> CreatePptx {
    CreatePptx {
        engine: Some(engine),
    }
}

/// Every part of the package's text, the chart workbooks' parts included.
fn all_text(bytes: &[u8], dir: &Path) -> Vec<(String, String)> {
    let path = dir.join(format!("{}.zip", ulid::Ulid::new()));
    std::fs::write(&path, bytes).unwrap();
    let mut pkg = Package::open(&path, Deadline::none()).unwrap();
    let names: Vec<String> = pkg.names_under("");
    let mut out = Vec::new();
    for name in names {
        let bytes = pkg.part_bytes(&name).unwrap().unwrap();
        if name.to_ascii_lowercase().ends_with(".xlsx") {
            out.extend(all_text(&bytes, dir));
        } else if let Ok(text) = String::from_utf8(bytes) {
            out.push((name, text));
        }
    }
    out
}

#[tokio::test]
async fn golden_decks_are_built_from_the_spec_the_core_sends() {
    let grant = TempDir::new().unwrap();
    let c = ctx(&grant);
    let args = golden_args(&grant, "deck");
    let planned = plan(&args, &c, opt_str(&args, "path").unwrap()).unwrap();
    let spec_path = golden_dir().join("deck.engine.json");
    if std::env::var_os("EDGE_GOLDEN").is_some() {
        std::fs::write(
            &spec_path,
            serde_json::to_string_pretty(&planned.spec).unwrap() + "\n",
        )
        .unwrap();
    }
    let stored: Value = serde_json::from_str(&std::fs::read_to_string(&spec_path).unwrap_or_else(
        |_| panic!("deck.engine.json is missing: run `EDGE_GOLDEN=1 cargo test -p edge-core golden`, then `npm run golden`"),
    ))
    .unwrap();
    assert_eq!(
        planned.spec, stored,
        "the spec for deck changed: run `EDGE_GOLDEN=1 cargo test -p edge-core golden`, then `npm run golden`"
    );

    let engine = FakeEngine::returning(golden_bytes("deck"));
    let tool = tool_with(engine.clone());
    let out = run(&tool, &c, args.clone()).await.unwrap();
    assert_eq!(out["action"], "created");
    assert_eq!(out["slides"], 12);
    assert_eq!(out["tables"], 1);
    assert_eq!(out["charts"], 3);
    assert_eq!(out["pictures"], 1);
    assert_eq!(engine.calls(), 1);

    // Read back as the model would: titles, bullets as bullets, the table,
    // the notes, and each slide's shapes numbered.
    let path = grant.path().join("deck.pptx");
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
        "## Slide 1: Quarterly review",
        "- Third quarter, 2026",
        "> Notes: Welcome everyone.\n> Keep it short.",
        "- Revenue up 12% on the quarter\n- Three new regions\n  - North and South\n  - The coast\n- 1. Hiring is ahead of plan",
        "- Before\n\n- Manual reports\n- Weekly close",
        "| Region | Sales | Change |",
        "| South | 900 | -2% |",
        "- 42%\n\n- of new customers came through referrals",
        "## Slide 12: Thank you",
    ] {
        assert!(content.contains(line), "{line:?} missing from:\n{content}");
    }
    assert_eq!(
        read["slides"][7]["shapes"],
        json!([
            {"n": 1, "kind": "title", "starts": "The new office"},
            {"n": 2, "kind": "picture"},
            {"n": 3, "kind": "body", "starts": "Opened in August"}
        ])
    );
    assert_eq!(
        read["slides"][8]["shapes"][1],
        json!({"n": 2, "kind": "chart"})
    );

    // No program or author named anywhere, the chart workbooks included,
    // and every paragraph's properties first and once.
    let bytes = std::fs::read(&path).unwrap();
    let texts = all_text(&bytes, grant.path());
    assert!(texts.iter().any(|(n, _)| n == "xl/workbook.xml"));
    for (name, text) in &texts {
        assert!(!text.contains("PptxGenJS"), "{name} names the library");
        assert!(!text.contains("<Application>"), "{name} names a program");
        if name.starts_with("ppt/slides/") && name.ends_with(".xml") {
            assert!(pptx::paragraph_properties_in_place(text).unwrap(), "{name}");
        }
    }

    // Notes pages with their boxes placed and sized as their master's:
    // PowerPoint does not find them in the master, and without this the
    // notes ran off the page in one line.
    let notes = &texts
        .iter()
        .find(|(n, _)| n == "ppt/notesSlides/notesSlide1.xml")
        .unwrap()
        .1;
    assert!(notes.contains(r#"<p:ph idx="3" type="body"/></p:nvPr></p:nvSpPr><p:spPr><a:xfrm><a:off x="685800" y="4400550"/><a:ext cx="5486400" cy="3600450"/></a:xfrm></p:spPr>"#), "{notes}");
    let pres = &texts
        .iter()
        .find(|(n, _)| n == "ppt/presentation.xml")
        .unwrap()
        .1;
    assert!(
        pres.contains(r#"<p:notesSz cx="6858000" cy="9144000"/>"#),
        "{pres}"
    );

    // The same call again finds the file there and never replaces it.
    let err = tool.check(&args, &c).await.unwrap_err().to_string();
    assert!(
        err.contains("deck.pptx already exists. create_pptx makes new files only"),
        "{err}"
    );
}

#[tokio::test]
async fn a_deck_the_engine_did_not_build_as_planned_is_not_written() {
    let grant = TempDir::new().unwrap();
    let c = ctx(&grant);
    let mut args = golden_args(&grant, "deck");
    args["slides"][2]["bullets"][1] = json!("Four new regions");
    let tool = tool_with(FakeEngine::returning(golden_bytes("deck")));
    let err = run(&tool, &c, args).await.unwrap_err().to_string();
    assert!(
        err.contains(
            "deck.pptx was not created: the new file did not come out as specified (slide 3 holds"
        ),
        "{err}"
    );
    assert!(!grant.path().join("deck.pptx").exists());
}

/// A model that fills in every field it is offered sends empty values for
/// the fields a layout does not show; those ask for nothing.
#[tokio::test]
async fn empty_fields_a_layout_does_not_show_ask_for_nothing() {
    let grant = TempDir::new().unwrap();
    let c = ctx(&grant);
    let tool = tool_with(FakeEngine::returning(Vec::new()));
    let args = json!({
        "path": grant.path().join("full.pptx").to_string_lossy(),
        "palette": "",
        "slides": [{
            "layout": "bullets",
            "title": "Plan",
            "subtitle": "",
            "bullets": ["One", "Two"],
            "columns": [{"heading": "", "bullets": []}, {"heading": "", "bullets": []}],
            "table": [[]],
            "number": "",
            "caption": "",
            "picture": "",
            "chart": {"type": "", "categories": [], "series": [{"name": "", "values": []}]},
            "notes": ""
        }]
    });
    tool.check(&args, &c).await.unwrap();
}

/// The first live run's call: the schema makes a chart's type required
/// and one of three, so a model filling every field sends a type with no
/// data on every slide. A chart with no categories and no series asks for
/// nothing, whatever its type.
#[tokio::test]
async fn a_chart_with_only_its_type_asks_for_nothing() {
    let grant = TempDir::new().unwrap();
    let c = ctx(&grant);
    let tool = tool_with(FakeEngine::returning(Vec::new()));
    let empty_chart = json!({"categories": [], "series": [], "type": "bar"});
    let args = json!({
        "path": grant.path().join("review.pptx").to_string_lossy(),
        "palette": "harbor",
        "slides": [
            {"layout": "title", "title": "Quarterly Review", "subtitle": "Q3 2026", "chart": empty_chart, "columns": [], "table": [], "picture": "", "number": "", "caption": "", "bullets": []},
            {"layout": "bullets", "title": "Highlights", "bullets": ["One"], "chart": empty_chart, "columns": [], "table": [], "picture": "", "number": "", "caption": "", "subtitle": ""},
            {"layout": "chart", "title": "Sales", "chart": {"categories": ["Q1"], "series": [{"name": "Sales", "values": [1]}], "type": "bar"}, "columns": [], "table": [], "picture": "", "number": "", "caption": "", "subtitle": "", "bullets": []}
        ]
    });
    tool.check(&args, &c).await.unwrap();
    // A chart with data on a slide that does not show it is still refused.
    let mut args = args;
    args["slides"][1]["chart"] = json!({"categories": ["Q1"], "series": [], "type": "bar"});
    let err = tool.check(&args, &c).await.unwrap_err().to_string();
    assert!(
        err.contains("slide 2: a bullets slide does not show chart; a chart goes on a chart slide"),
        "{err}"
    );
}

#[tokio::test]
async fn what_a_slide_cannot_show_is_refused_before_the_engine_runs() {
    let grant = TempDir::new().unwrap();
    let c = ctx(&grant);
    let engine = FakeEngine::returning(Vec::new());
    let tool = tool_with(engine.clone());
    let args = json!({
        "path": grant.path().join("bad.pptx").to_string_lossy(),
        "slides": [
            {"layout": "bullets", "title": "Plan", "bullets": ["One"], "table": [["a"], ["b"]]},
            {"layout": "bullets", "title": "Long", "bullets": ["1", "2", "3", "4", "5", "6", "7", "8", "9"]},
            {"layout": "chart", "title": "Pie", "chart": {"type": "pie", "categories": ["a", "b"], "series": [{"name": "x", "values": [1, 2]}, {"name": "y", "values": [1, 2]}]}},
            {"layout": "chart", "title": "Bar", "chart": {"type": "bar", "categories": ["a", "b"], "series": [{"name": "x", "values": [1]}]}},
            {"layout": "bullets", "bullets": ["No title"]},
            {"layout": "timeline", "title": "T"},
            {"layout": "picture", "title": "Web", "picture": "https://example.com/p.png"},
            {"layout": "bullets", "title": "<b>bold</b>", "bullets": ["x"]}
        ]
    });
    let err = tool.check(&args, &c).await.unwrap_err().to_string();
    for line in [
        "Nothing was written.",
        "slide 1: a bullets slide does not show table; a table goes on a table slide",
        "slide 2: bullets has 9 bullets and a slide holds at most 8; split it over two slides",
        "slide 3: a pie chart has one series, not 2; use a bar chart to compare several",
        "slide 4: series 1 (x) has 1 values for 2 categories; give one value per category",
        "slide 5: give its title",
        "slide 6: layout is one of title, section, bullets, two_columns, table, big_number, picture, chart, closing, not \"timeline\"",
        "slide 7: the picture https://example.com/p.png: pictures come from files in a working folder, not from the web",
        "slide 8: title: HTML is not supported; write the content as markdown",
    ] {
        assert!(err.contains(line), "{line:?} missing from:\n{err}");
    }
    let args = json!({
        "path": grant.path().join("bad.pptx").to_string_lossy(),
        "palette": "neon",
        "slides": [{"layout": "title", "title": "T"}]
    });
    let err = tool.check(&args, &c).await.unwrap_err().to_string();
    assert!(
        err.contains(
            "palette is one of harbor, forest, ember, slate, plum, mono, sky, sand, not \"neon\""
        ),
        "{err}"
    );
    assert_eq!(engine.calls(), 0);

    let none = CreatePptx { engine: None };
    let args = json!({
        "path": grant.path().join("ok.pptx").to_string_lossy(),
        "slides": [{"layout": "title", "title": "T"}]
    });
    let err = none.check(&args, &c).await.unwrap_err().to_string();
    assert!(err.contains("the document engine is not running"), "{err}");
}

#[test]
fn a_bullet_takes_its_level_from_its_indent_and_loses_its_dash() {
    let grant = TempDir::new().unwrap();
    let c = ctx(&grant);
    let mut planner = Planner {
        pictures: Pictures::new(&c, "x.pptx"),
        problems: Vec::new(),
        slide: 1,
    };
    let paras = planner
        .bullets(
            "bullets",
            Some(&json!([
                "- top",
                "  • under",
                "\tunder too",
                "      deepest",
                "",
                "* star"
            ])),
            MAX_BULLETS,
        )
        .unwrap();
    let levels: Vec<(u64, String)> = paras
        .iter()
        .map(|p| {
            (
                p["level"].as_u64().unwrap(),
                paras_text(std::slice::from_ref(p)),
            )
        })
        .collect();
    assert_eq!(
        levels,
        vec![
            (0, "top".into()),
            (1, "under".into()),
            (1, "under too".into()),
            (2, "deepest".into()),
            (0, "star".into()),
        ]
    );
}

/// The golden deck written into the grant, as the create tool leaves it.
async fn created_deck(grant: &TempDir, c: &ToolCtx) -> PathBuf {
    let args = golden_args(grant, "deck");
    run(
        &tool_with(FakeEngine::returning(golden_bytes("deck"))),
        c,
        args,
    )
    .await
    .unwrap();
    grant.path().join("deck.pptx")
}

async fn read(c: &ToolCtx, path: &Path) -> Value {
    ReadDocument::default()
        .execute(
            json!({"path": path.to_string_lossy()}),
            c,
            &ExecOpts::default(),
        )
        .await
        .unwrap()
}

#[tokio::test]
async fn a_deck_the_app_made_is_changed_and_a_slide_copied() {
    let grant = TempDir::new().unwrap();
    let c = ctx(&grant);
    let path = created_deck(&grant, &c).await;
    let before = read(&c, &path).await;
    assert_eq!(
        before["slides"][2]["shapes"],
        json!([
            {"n": 1, "kind": "title", "starts": "Highlights"},
            {"n": 2, "kind": "body", "starts": "Revenue up 12% on the quarter\nThree new regions\nNorth and So", "links": [{"text": "the site", "target": "https://example.com"}]}
        ])
    );
    let args = json!({
        "path": path.to_string_lossy(),
        "replace": [{"slide": 3, "shape": 2, "find": "12%", "replace": "15%"}],
        "rewrite": [{"slide": 1, "shape": 2, "expect": "Third quarter, 2026", "text": "Q3 2026"}],
        "duplicate": [{"slide": 7, "expect": "Customers", "after": 7, "texts": [
            {"shape": 2, "text": "58%"},
            {"shape": 3, "text": "of customers renewed"}
        ]}]
    });
    let tool = EditPptx;
    assert_eq!(
        tool.preview(&args).unwrap(),
        format!(
            "{}\n\nSlide 3, shape 2: \"12%\" → \"15%\"\nSlide 1, shape 2: \"Third quarter, 2026\" → \"Q3 2026\"\nCopy slide 7 (\"Customers\") after slide 7\n  shape 2: \"58%\"\n  shape 3: \"of customers renewed\"",
            path.to_string_lossy()
        )
    );
    tool.check(&args, &c).await.unwrap();
    let out = run(&tool, &c, args).await.unwrap();
    assert_eq!(out["applied"], 3);
    assert_eq!(out["slides"], 13);
    let after = read(&c, &path).await;
    let content = after["content"].as_str().unwrap();
    for line in [
        "## Slide 1: Quarterly review\n\n- Q3 2026",
        "- Revenue up 15% on the quarter",
        "## Slide 7: Customers\n\n- 42%",
        "## Slide 8: Customers\n\n- 58%\n\n- of customers renewed",
        "## Slide 9: The new office",
    ] {
        assert!(content.contains(line), "{line:?} missing from:\n{content}");
    }
}

#[tokio::test]
async fn an_edit_names_what_each_kind_needs_and_refuses_an_open_deck() {
    let grant = TempDir::new().unwrap();
    let c = ctx(&grant);
    let path = created_deck(&grant, &c).await;
    // A model that fills every field: zeros and empty lists name nothing.
    let args = json!({
        "path": path.to_string_lossy(),
        "replace": [{"slide": 0, "shape": 0, "find": "", "replace": ""}],
        "rewrite": [],
        "duplicate": [{"slide": 2, "expect": "Where we stand", "after": 2}]
    });
    let err = EditPptx.check(&args, &c).await.unwrap_err().to_string();
    assert!(
        err.contains(
            "replace 1: give slide and shape (their numbers from read_document), find, and replace"
        ),
        "{err}"
    );
    assert!(err.contains("duplicate 1: give slide (its number from read_document), expect (its title), after (the slide the copy goes after), and texts (a list of shape and text, [] for none)"), "{err}");

    // A chart slide cannot be copied; the reason comes back before any card.
    let args = json!({
        "path": path.to_string_lossy(),
        "duplicate": [{"slide": 9, "expect": "Sales by quarter", "after": 9, "texts": []}]
    });
    let err = EditPptx.check(&args, &c).await.unwrap_err().to_string();
    assert!(
        err.contains("duplicate 1: slide 9 holds a chart, which a copy cannot share with it"),
        "{err}"
    );

    std::fs::write(grant.path().join("~$deck.pptx"), b"lock").unwrap();
    let args = json!({
        "path": path.to_string_lossy(),
        "replace": [{"slide": 3, "shape": 2, "find": "12%", "replace": "15%"}]
    });
    let err = EditPptx.check(&args, &c).await.unwrap_err().to_string();
    assert!(
        err.contains(
            "deck.pptx is open in another program: its lock file, ~$deck.pptx, is beside it"
        ),
        "{err}"
    );
}

/// The review's reproductions: a zero is a figure, never an empty value;
/// a refusal names a bullet by its place in the list as given; a pie has
/// a color for each slice.
#[test]
fn zeros_stay_bullets_keep_their_numbers_and_pies_fit_their_colors() {
    let grant = TempDir::new().unwrap();
    let c = ctx(&grant);
    let args = json!({
        "path": grant.path().join("z.pptx").to_string_lossy(),
        "slides": [
            {"layout": "table", "title": "Sales", "table": [["Region", "Q1"], ["North", 5], ["", 0]]},
            {"layout": "bullets", "title": "Growth", "bullets": ["Growth", 0]}
        ]
    });
    let planned = plan(&args, &c, "z.pptx").unwrap();
    assert_eq!(
        planned.made[0].shapes[1],
        Made::Table(vec![
            vec!["Region".into(), "Q1".into()],
            vec!["North".into(), "5".into()],
            vec!["".into(), "0".into()],
        ])
    );
    assert_eq!(planned.made[1].shapes[1], Made::Text("Growth\n0".into()));

    let args = json!({
        "path": grant.path().join("z.pptx").to_string_lossy(),
        "slides": [
            {"layout": "bullets", "title": "T", "bullets": ["One", "", {"x": 1}]},
            {"layout": "chart", "title": "Pie", "chart": {"type": "pie",
                "categories": ["a", "b", "c", "d", "e", "f", "g", "h", "i"],
                "series": [{"name": "Share", "values": [1, 1, 1, 1, 1, 1, 1, 1, 1]}]}}
        ]
    });
    let err = plan(&args, &c, "z.pptx").err().unwrap().to_string();
    assert!(err.contains("slide 1: bullets 3 is not text"), "{err}");
    assert!(
        err.contains("slide 2: a pie chart shows at most 8 slices, not 9; put the smallest together as Other, or use a bar chart"),
        "{err}"
    );
}

/// The second review's reproduction: a model filling every field sends a
/// chart with a blank category and a zero on every slide; it asks for
/// nothing.
#[tokio::test]
async fn a_default_chart_of_zeros_asks_for_nothing() {
    let grant = TempDir::new().unwrap();
    let c = ctx(&grant);
    let tool = tool_with(FakeEngine::returning(Vec::new()));
    let args = json!({
        "path": grant.path().join("d.pptx").to_string_lossy(),
        "slides": [{"layout": "bullets", "title": "Plan", "bullets": ["One"],
            "chart": {"type": "bar", "categories": [""], "series": [{"name": "", "values": [0]}]}}]
    });
    tool.check(&args, &c).await.unwrap();
}
