use std::io::Read;

use super::*;
use crate::office::{Deadline, testkit};

const NS: &str = r#"xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships""#;
const TYPES: &str = r#"<?xml version="1.0" encoding="UTF-8"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/xl/calcChain.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.calcChain+xml"/></Types>"#;
const STYLES: &str = r#"<?xml version="1.0"?><styleSheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><cellXfs count="3"><xf numFmtId="0"/><xf numFmtId="4"/><xf numFmtId="14"/></cellXfs></styleSheet>"#;

/// A workbook of one sheet named Budget and a second named Notes, with
/// styles, a calculation chain, and a comment part nothing here touches.
fn book(budget: &str, workbook_extra: &str) -> Vec<u8> {
    let workbook = format!(
        r#"<?xml version="1.0"?><workbook {NS}><sheets><sheet name="Budget" sheetId="1" r:id="rId1"/><sheet name="Notes" sheetId="2" r:id="rId2"/></sheets>{workbook_extra}</workbook>"#
    );
    let rels = r#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/><Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet2.xml"/><Relationship Id="rId3" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles" Target="styles.xml"/><Relationship Id="rId4" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/calcChain" Target="calcChain.xml"/></Relationships>"#;
    testkit::package(&[
        ("[Content_Types].xml", TYPES),
        ("_rels/.rels", &testkit::root_rels("xl/workbook.xml")),
        ("xl/workbook.xml", &workbook),
        ("xl/_rels/workbook.xml.rels", rels),
        ("xl/worksheets/sheet1.xml", budget),
        (
            "xl/worksheets/sheet2.xml",
            &format!(
                r#"<?xml version="1.0"?><worksheet {NS}><sheetData><row r="1"><c r="A1" t="inlineStr"><is><t>note</t></is></c></row></sheetData></worksheet>"#
            ),
        ),
        ("xl/styles.xml", STYLES),
        (
            "xl/calcChain.xml",
            r#"<calcChain><c r="B4" i="1"/></calcChain>"#,
        ),
        ("xl/comments1.xml", "<comments>kept exactly</comments>"),
    ])
}

fn sheet_xml(rows: &str) -> String {
    format!(
        r#"<?xml version="1.0"?><worksheet {NS}><dimension ref="A1:B4"/><sheetData>{rows}</sheetData><pageMargins left="0.7"/></worksheet>"#
    )
}

const BUDGET: &str = r#"<row r="1" spans="1:2"><c r="A1" t="inlineStr"><is><t>Item</t></is></c><c r="B1" t="inlineStr"><is><t>Amount</t></is></c></row><row r="2" spans="1:2"><c r="A2" t="inlineStr"><is><t>Rent</t></is></c><c r="B2" s="1"><v>1200</v></c></row><row r="3" spans="1:2"><c r="A3" t="inlineStr"><is><t>Food</t></is></c><c r="B3" s="1"><v>450.5</v></c></row><row r="4" spans="1:2"><c r="A4" t="inlineStr"><is><t>Total</t></is></c><c r="B4" s="1"><f>SUM(B2:B3)</f><v>1650.5</v></c></row>"#;

struct Opened {
    _dir: tempfile::TempDir,
    pkg: Package,
    main: String,
}

fn open(bytes: &[u8]) -> Opened {
    let dir = tempfile::TempDir::new().unwrap();
    let path = testkit::write(dir.path(), "b.xlsx", bytes);
    let mut pkg = Package::open(&path, Deadline::none()).unwrap();
    let (_, main) = pkg.office_kind().unwrap().unwrap();
    Opened {
        _dir: dir,
        pkg,
        main,
    }
}

fn run(bytes: &[u8], changes: &[Change], appends: &[Append]) -> Result<Edited, EditError> {
    let mut o = open(bytes);
    apply(&mut o.pkg, &o.main, changes, appends, true)
}

fn refused(bytes: &[u8], changes: &[Change], appends: &[Append]) -> Vec<String> {
    match run(bytes, changes, appends) {
        Err(EditError::Refused(r)) => r,
        Err(EditError::Office(e)) => panic!("office error: {e}"),
        Ok(_) => panic!("expected a refusal"),
    }
}

fn set(cell: &str, expect: &str, content: Content) -> Change {
    Change {
        sheet: "Budget".into(),
        cell: cell.into(),
        expect: expect.into(),
        content,
    }
}

/// Every entry: name, compression, and the stored (compressed) bytes.
fn entries(bytes: &[u8]) -> Vec<(String, Vec<u8>)> {
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(bytes.to_vec())).unwrap();
    (0..archive.len())
        .map(|i| {
            let mut e = archive.by_index(i).unwrap();
            let mut text = Vec::new();
            e.read_to_end(&mut text).unwrap();
            (e.name().unwrap().to_string(), text)
        })
        .collect()
}

fn raw_entries(bytes: &[u8]) -> Vec<(String, u32, u64)> {
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(bytes.to_vec())).unwrap();
    (0..archive.len())
        .map(|i| {
            let e = archive.by_index(i).unwrap();
            (
                e.name().unwrap().to_string(),
                e.crc32(),
                e.compressed_size(),
            )
        })
        .collect()
}

fn part(bytes: &[u8], name: &str) -> Option<String> {
    entries(bytes)
        .into_iter()
        .find(|(n, _)| n == name)
        .map(|(_, b)| String::from_utf8(b).unwrap())
}

#[test]
fn a_value_is_set_in_place_and_every_other_part_is_copied_as_stored() {
    let before = book(&sheet_xml(BUDGET), "");
    let done = run(
        &before,
        &[set("B2", "1200", Content::Number("1350".into()))],
        &[],
    )
    .unwrap();
    assert_eq!(done.cells, 1);
    let after = done.bytes;
    let old = raw_entries(&before);
    let new = raw_entries(&after);
    for name in [
        "_rels/.rels",
        "xl/styles.xml",
        "xl/comments1.xml",
        "xl/worksheets/sheet2.xml",
    ] {
        assert_eq!(
            old.iter().find(|e| e.0 == name),
            new.iter().find(|e| e.0 == name),
            "{name} changed"
        );
    }
    let sheet = part(&after, "xl/worksheets/sheet1.xml").unwrap();
    assert!(
        sheet.contains(r#"<row r="2" spans="1:2"><c r="A2" t="inlineStr"><is><t>Rent</t></is></c><c r="B2" s="1"><v>1350</v></c></row>"#),
        "{sheet}"
    );
    // The rows not changed are the same bytes.
    let untouched = &BUDGET[BUDGET.find(r#"<row r="3""#).unwrap()..];
    assert!(sheet.contains(untouched), "{sheet}");
    assert!(sheet.ends_with("<pageMargins left=\"0.7\"/></worksheet>"));
}

#[test]
fn the_workbook_recalculates_on_open_and_loses_its_calculation_chain() {
    let done = run(
        &book(&sheet_xml(BUDGET), ""),
        &[set("B2", "1200", Content::Number("1".into()))],
        &[],
    )
    .unwrap();
    let names: Vec<String> = entries(&done.bytes).into_iter().map(|e| e.0).collect();
    assert!(
        !names.contains(&"xl/calcChain.xml".to_string()),
        "{names:?}"
    );
    let workbook = part(&done.bytes, "xl/workbook.xml").unwrap();
    assert!(
        workbook.contains(r#"</sheets><calcPr fullCalcOnLoad="1"/></workbook>"#),
        "{workbook}"
    );
    let rels = part(&done.bytes, "xl/_rels/workbook.xml.rels").unwrap();
    assert!(!rels.contains("calcChain"), "{rels}");
    assert!(rels.contains("rId3"));
    let types = part(&done.bytes, "[Content_Types].xml").unwrap();
    assert!(!types.contains("calcChain"), "{types}");

    let existing = run(
        &book(
            &sheet_xml(BUDGET),
            r#"<definedNames><definedName name="Rate">Budget!$B$2</definedName></definedNames><calcPr calcId="191029" fullCalcOnLoad="0"/>"#,
        ),
        &[set("B2", "1200", Content::Number("1".into()))],
        &[],
    )
    .unwrap();
    let workbook = part(&existing.bytes, "xl/workbook.xml").unwrap();
    assert!(
        workbook.contains(r#"<calcPr fullCalcOnLoad="1" calcId="191029"/>"#),
        "{workbook}"
    );
}

#[test]
fn one_mismatch_refuses_the_whole_batch() {
    let reasons = refused(
        &book(&sheet_xml(BUDGET), ""),
        &[
            set("B2", "1200", Content::Number("1".into())),
            set("B3", "999", Content::Number("2".into())),
        ],
        &[],
    );
    assert_eq!(
        reasons,
        [
            "Budget!B3 does not hold what you expected: it shows \"450.5\"; read the sheet again and send what is there now"
        ]
    );
}

#[test]
fn expect_takes_the_value_shown_or_the_formula() {
    for expect in ["1650.5", "=SUM(B2:B3)", "=sum(b2:b3)", "1650.50"] {
        let done = run(
            &book(&sheet_xml(BUDGET), ""),
            &[set("B4", expect, Content::Formula("=SUM(B2:B3)*2".into()))],
            &[],
        );
        assert!(done.is_ok(), "{expect}");
    }
    let reasons = refused(
        &book(&sheet_xml(BUDGET), ""),
        &[set("B4", "=SUM(B2:B9)", Content::Number("1".into()))],
        &[],
    );
    assert!(
        reasons[0].contains("from the formula =SUM(B2:B3)"),
        "{reasons:?}"
    );
    // An empty cell is expected as empty.
    assert!(
        run(
            &book(&sheet_xml(BUDGET), ""),
            &[set("C9", "", Content::Number("1".into()))],
            &[]
        )
        .is_ok()
    );
    assert_eq!(
        refused(
            &book(&sheet_xml(BUDGET), ""),
            &[set("C9", "5", Content::Number("1".into()))],
            &[]
        )
        .len(),
        1
    );
}

#[test]
fn formulas_are_checked_written_as_stored_and_carry_no_value() {
    let done = run(
        &book(&sheet_xml(BUDGET), ""),
        &[
            set(
                "B4",
                "1650.5",
                Content::Formula("=sum(b2:b3)+stdev.s(b2:b3)".into()),
            ),
            set("C1", "", Content::Formula("=SUM(Sales[Amount])".into())),
        ],
        &[],
    )
    .unwrap();
    let sheet = part(&done.bytes, "xl/worksheets/sheet1.xml").unwrap();
    assert!(
        sheet.contains(r#"<c r="B4" s="1"><f>SUM(B2:B3)+_xlfn.STDEV.S(B2:B3)</f></c>"#),
        "{sheet}"
    );
    assert_eq!(
        done.unchecked,
        [Unchecked {
            cell: "Budget!C1".into(),
            formula: "=SUM(Sales[Amount])".into(),
            reason: "a table or external reference ([...])".into(),
        }]
    );
    let reasons = refused(
        &book(&sheet_xml(BUDGET), ""),
        &[
            set("B4", "1650.5", Content::Formula("=SUMM(B2:B3)".into())),
            set(
                "B2",
                "1200",
                Content::Formula("=XLOOKUP(A2,A:A,B:B)".into()),
            ),
            set("B3", "450.5", Content::Formula("=Expenses!A1".into())),
        ],
        &[],
    );
    assert_eq!(
        reasons,
        [
            "Budget!B4: =SUMM(B2:B3) — SUMM is not a spreadsheet function",
            "Budget!B2: =XLOOKUP(A2,A:A,B:B) uses a function whose result spills into neighboring cells, which this app does not write; INDEX with MATCH does the same lookup",
            "Budget!B3: =Expenses!A1 — there is no sheet named 'Expenses'",
        ]
    );
}

#[test]
fn defined_names_count_as_existing() {
    let bytes = book(
        &sheet_xml(BUDGET),
        r#"<definedNames><definedName name="Rate">Budget!$B$2</definedName></definedNames>"#,
    );
    assert!(
        run(
            &bytes,
            &[set("C2", "", Content::Formula("=B2*Rate".into()))],
            &[]
        )
        .is_ok()
    );
}

#[test]
fn a_new_cell_lands_in_column_order_and_the_row_drops_its_span_hint() {
    let done = run(
        &book(&sheet_xml(BUDGET), ""),
        &[set("C2", "", Content::Text("monthly <fixed> & due".into()))],
        &[],
    )
    .unwrap();
    let sheet = part(&done.bytes, "xl/worksheets/sheet1.xml").unwrap();
    assert!(
        sheet.contains(r#"<row r="2"><c r="A2" t="inlineStr"><is><t>Rent</t></is></c><c r="B2" s="1"><v>1200</v></c><c r="C2" t="inlineStr"><is><t xml:space="preserve">monthly &lt;fixed&gt; &amp; due</t></is></c></row>"#),
        "{sheet}"
    );
    assert!(sheet.contains(r#"<dimension ref="A1:C4"/>"#), "{sheet}");
}

#[test]
fn clearing_keeps_a_styled_cell_and_removes_a_plain_one() {
    let done = run(
        &book(&sheet_xml(BUDGET), ""),
        &[
            set("B3", "450.5", Content::Empty),
            set("A3", "Food", Content::Empty),
        ],
        &[],
    )
    .unwrap();
    let sheet = part(&done.bytes, "xl/worksheets/sheet1.xml").unwrap();
    assert!(
        sheet.contains(r#"<row r="3" spans="1:2"><c r="B3" s="1"/></row>"#),
        "{sheet}"
    );
}

#[test]
fn rows_are_appended_after_the_last_filled_row_and_missing_rows_are_made() {
    let rows = format!("{BUDGET}<row r=\"9\" s=\"1\" customFormat=\"1\"/>");
    let done = run(
        &book(&sheet_xml(&rows), ""),
        &[],
        &[Append {
            sheet: "budget".into(),
            rows: vec![
                vec![Content::Text("Gym".into()), Content::Number("40".into())],
                vec![Content::Empty, Content::Formula("=SUM(B2:B5)".into())],
            ],
        }],
    )
    .unwrap();
    assert_eq!(done.appended, [("Budget".to_string(), 5, 2)]);
    let sheet = part(&done.bytes, "xl/worksheets/sheet1.xml").unwrap();
    assert!(
        sheet.contains(r#"<v>1650.5</v></c></row><row r="5"><c r="A5" t="inlineStr"><is><t xml:space="preserve">Gym</t></is></c><c r="B5" s="1"><v>40</v></c></row><row r="6"><c r="B6" s="1"><f>SUM(B2:B5)</f></c></row><row r="9" s="1" customFormat="1"/></sheetData>"#),
        "{sheet}"
    );
    assert!(sheet.contains(r#"<dimension ref="A1:B6"/>"#), "{sheet}");
}

#[test]
fn an_empty_sheet_gains_its_first_rows() {
    let bytes = book(
        &format!(r#"<?xml version="1.0"?><worksheet {NS}><sheetData/></worksheet>"#),
        "",
    );
    let done = run(
        &bytes,
        &[],
        &[Append {
            sheet: "Budget".into(),
            rows: vec![vec![Content::Text("First".into())]],
        }],
    )
    .unwrap();
    let sheet = part(&done.bytes, "xl/worksheets/sheet1.xml").unwrap();
    assert!(
        sheet.contains(r#"<sheetData><row r="1"><c r="A1" t="inlineStr"><is><t xml:space="preserve">First</t></is></c></row></sheetData>"#),
        "{sheet}"
    );
}

#[test]
fn a_formula_copied_down_keeps_computing_when_its_first_cell_changes() {
    // Excel's fill-down: C2 holds the text, C3:C4 name its group.
    let rows = r#"<row r="2"><c r="C2" s="1"><f t="shared" ref="C2:C4" si="0">B2*$E$1</f><v>1</v></c></row><row r="3"><c r="C3" s="1"><f t="shared" si="0"/><v>2</v></c></row><row r="4"><c r="C4"><f t="shared" si="0"/><v>3</v></c></row>"#;
    let done = run(
        &book(&sheet_xml(rows), ""),
        &[set("C2", "=B2*$E$1", Content::Formula("=B2*$E$2".into()))],
        &[],
    )
    .unwrap();
    let sheet = part(&done.bytes, "xl/worksheets/sheet1.xml").unwrap();
    assert!(
        sheet.contains(r#"<c r="C2" s="1"><f>B2*$E$2</f></c>"#),
        "{sheet}"
    );
    assert!(
        sheet.contains(r#"<c r="C3" s="1"><f>B3*$E$1</f><v>2</v></c>"#),
        "{sheet}"
    );
    assert!(
        sheet.contains(r#"<c r="C4"><f>B4*$E$1</f><v>3</v></c>"#),
        "{sheet}"
    );
    assert_eq!(done.cells, 3);

    // A member is expected by its own formula, as the reader shows it
    // shifted to the member's row.
    let member = run(
        &book(&sheet_xml(rows), ""),
        &[set("C4", "=B4*$E$1", Content::Number("0".into()))],
        &[],
    )
    .unwrap();
    let sheet = part(&member.bytes, "xl/worksheets/sheet1.xml").unwrap();
    assert!(sheet.contains(r#"<c r="C4"><v>0</v></c>"#), "{sheet}");
    assert!(sheet.contains(r#"<c r="C3" s="1"><f t="shared" si="0"/><v>2</v></c>"#));
}

#[test]
fn a_cell_inside_an_array_formula_is_refused() {
    let rows = r#"<row r="2"><c r="D2"><f t="array" ref="D2:D3">B2:B3*2</f><v>1</v></c></row><row r="3"><c r="D3"><v>2</v></c></row>"#;
    assert_eq!(
        refused(
            &book(&sheet_xml(rows), ""),
            &[set("D3", "2", Content::Number("5".into()))],
            &[]
        ),
        [
            "Budget!D3 is part of an array formula over D2:D3, which a spreadsheet program changes as a whole"
        ]
    );
}

#[test]
fn a_date_is_always_a_date_and_a_cell_gains_a_date_format_where_it_shows_none() {
    let rows = r#"<row r="1"><c r="A1" s="2"><v>45000</v></c><c r="B1"><v>1</v></c></row>"#;
    let done = run(
        &book(&sheet_xml(rows), ""),
        &[
            set(
                "A1",
                "2023-03-15",
                Content::Date {
                    y: 2026,
                    m: 1,
                    d: 15,
                },
            ),
            set(
                "B1",
                "1",
                Content::Date {
                    y: 2026,
                    m: 1,
                    d: 15,
                },
            ),
        ],
        &[],
    )
    .unwrap();
    let sheet = part(&done.bytes, "xl/worksheets/sheet1.xml").unwrap();
    assert!(
        sheet.contains(r#"<c r="A1" s="2"><v>46037</v></c>"#),
        "{sheet}"
    );
    // B1 showed plain numbers: it now uses the book's date style.
    assert!(
        sheet.contains(r#"<c r="B1" s="2"><v>46037</v></c>"#),
        "{sheet}"
    );
    // No style was added: the book already had one that shows dates.
    assert!(
        part(&done.bytes, "xl/styles.xml")
            .unwrap()
            .contains(r#"<cellXfs count="3">"#)
    );
}

#[test]
fn a_cell_written_without_its_reference_gets_one_when_its_row_changes() {
    let rows = r#"<row r="1"><c t="inlineStr"><is><t>a</t></is></c><c t="inlineStr"><is><t>b</t></is></c></row>"#;
    let done = run(
        &book(&sheet_xml(rows), ""),
        &[set("A1", "a", Content::Text("z".into()))],
        &[],
    )
    .unwrap();
    let sheet = part(&done.bytes, "xl/worksheets/sheet1.xml").unwrap();
    assert!(
        sheet.contains(r#"<c r="A1" t="inlineStr"><is><t xml:space="preserve">z</t></is></c><c r="B1" t="inlineStr"><is><t>b</t></is></c>"#),
        "{sheet}"
    );
}

#[test]
fn a_prefixed_sheet_is_written_with_its_own_prefix() {
    let sheet_xml = r#"<?xml version="1.0"?><x:worksheet xmlns:x="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><x:sheetData><x:row r="1"><x:c r="A1"><x:v>1</x:v></x:c></x:row></x:sheetData></x:worksheet>"#;
    let done = run(
        &book(sheet_xml, ""),
        &[
            set("A1", "1", Content::Number("2".into())),
            set("A2", "", Content::Bool(true)),
        ],
        &[],
    )
    .unwrap();
    let sheet = part(&done.bytes, "xl/worksheets/sheet1.xml").unwrap();
    assert!(
        sheet.contains(r#"<x:row r="1"><x:c r="A1"><x:v>2</x:v></x:c></x:row><x:row r="2"><x:c r="A2" t="b"><x:v>1</x:v></x:c></x:row></x:sheetData>"#),
        "{sheet}"
    );
}

#[test]
fn what_cannot_be_written_is_refused_by_cell() {
    let reasons = refused(
        &book(&sheet_xml(BUDGET), ""),
        &[
            set("B99999999", "", Content::Number("1".into())),
            set("C1", "", Content::Text("bell\u{7}".into())),
            set("C2", "", Content::Text("x".repeat(MAX_TEXT_CHARS + 1))),
            set("C3", "", Content::Number("1".into())),
            set("C3", "", Content::Number("2".into())),
            Change {
                sheet: "Expenses".into(),
                cell: "A1".into(),
                expect: String::new(),
                content: Content::Empty,
            },
        ],
        &[],
    );
    assert_eq!(
        reasons,
        ["there is no sheet named 'Expenses'; the sheets are: Budget, Notes"]
    );
    let reasons = refused(
        &book(&sheet_xml(BUDGET), ""),
        &[
            set("B99999999", "", Content::Number("1".into())),
            set("C1", "", Content::Text("bell\u{7}".into())),
            set("C2", "", Content::Text("x".repeat(MAX_TEXT_CHARS + 1))),
            set("C3", "", Content::Number("1".into())),
            set("C3", "", Content::Number("2".into())),
        ],
        &[],
    );
    assert_eq!(
        reasons,
        [
            "Budget!B99999999: not a cell reference like B4",
            "Budget!C1: the text holds a control character, which a cell cannot hold",
            "Budget!C2: the text is longer than the 32767 characters a cell holds",
            "Budget!C3: changed twice in one call",
        ]
    );
}

#[test]
fn the_edited_workbook_reads_back_with_the_change() {
    let done = run(
        &book(&sheet_xml(BUDGET), ""),
        &[set("A2", "Rent", Content::Text("Mortgage".into()))],
        &[],
    )
    .unwrap();
    let o = open(&done.bytes);
    let mut pkg = o.pkg;
    let wb = Workbook::open(&mut pkg, &o.main).unwrap();
    let mut warnings = crate::office::Warnings::default();
    let read = wb
        .sheet(&mut pkg, &wb.sheets[0], &mut warnings)
        .unwrap()
        .cells()
        .unwrap();
    assert_eq!(read.rows[1].cells[0].value, "Mortgage");
    assert_eq!(
        read.rows[3].formulas[0].formula.as_deref(),
        Some("SUM(B2:B3)")
    );
}

#[test]
fn appended_rows_take_the_lists_repeating_look_so_dates_stay_dates() {
    // The reviewer's expense log: column A shows dates, B text, C money,
    // on two data rows.
    let rows = r#"<row r="1"><c r="A1" t="inlineStr"><is><t>Date</t></is></c><c r="B1" t="inlineStr"><is><t>What</t></is></c><c r="C1" t="inlineStr"><is><t>Cost</t></is></c></row><row r="2"><c r="A2" s="2"><v>46037</v></c><c r="B2" t="inlineStr"><is><t>Lunch</t></is></c><c r="C2" s="1"><v>12</v></c></row><row r="3"><c r="A3" s="2"><v>46038</v></c><c r="B3" t="inlineStr"><is><t>Tea</t></is></c><c r="C3" s="1"><v>3</v></c></row>"#;
    let done = run(
        &book(&sheet_xml(rows), ""),
        &[],
        &[Append {
            sheet: "Budget".into(),
            rows: vec![vec![
                Content::Date {
                    y: 2026,
                    m: 3,
                    d: 2,
                },
                Content::Text("Taxi".into()),
                Content::Number("42".into()),
            ]],
        }],
    )
    .unwrap();
    let sheet = part(&done.bytes, "xl/worksheets/sheet1.xml").unwrap();
    assert!(
        sheet.contains(r#"<row r="4"><c r="A4" s="2"><v>46083</v></c><c r="B4" t="inlineStr"><is><t xml:space="preserve">Taxi</t></is></c><c r="C4" s="1"><v>42</v></c></row>"#),
        "{sheet}"
    );
}

#[test]
fn a_change_and_an_append_on_one_cell_are_refused_not_merged() {
    // The reviewer's probe: the change to A5 was dropped silently.
    let reasons = refused(
        &book(&sheet_xml(BUDGET), ""),
        &[set("A5", "", Content::Text("NOTE FROM CHANGE".into()))],
        &[Append {
            sheet: "Budget".into(),
            rows: vec![vec![
                Content::Text("Extra".into()),
                Content::Number("10".into()),
            ]],
        }],
    );
    assert_eq!(
        reasons,
        [
            "Budget!A5: both changed and appended in one call; send the append on its own once the change is in"
        ]
    );
}

/// The budget book with a Table over A1:B`last` on its first sheet.
fn book_with_table(rows: &str, area: &str, totals: bool) -> Vec<u8> {
    let workbook = format!(
        r#"<?xml version="1.0"?><workbook {NS}><sheets><sheet name="Budget" sheetId="1" r:id="rId1"/></sheets></workbook>"#
    );
    let rels = r#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/></Relationships>"#;
    let sheet_rels = r#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/table" Target="../tables/table1.xml"/></Relationships>"#;
    let totals_attr = if totals { r#" totalsRowCount="1""# } else { "" };
    let table = format!(
        r#"<?xml version="1.0"?><table xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" id="1" name="Costs" displayName="Costs" ref="{area}"{totals_attr}><autoFilter ref="{area}"/><tableColumns count="2"><tableColumn id="1" name="Item"/><tableColumn id="2" name="Amount"/></tableColumns></table>"#
    );
    testkit::package(&[
        ("[Content_Types].xml", testkit::CONTENT_TYPES),
        ("_rels/.rels", &testkit::root_rels("xl/workbook.xml")),
        ("xl/workbook.xml", &workbook),
        ("xl/_rels/workbook.xml.rels", rels),
        ("xl/worksheets/sheet1.xml", &sheet_xml(rows)),
        ("xl/worksheets/_rels/sheet1.xml.rels", sheet_rels),
        ("xl/tables/table1.xml", &table),
    ])
}

#[test]
fn a_tables_column_names_are_left_to_the_spreadsheet_program() {
    // The reviewer's rename: D1 changed alone no longer matched the
    // table's stored column name, and Excel opened with a repair prompt.
    let reasons = refused(
        &book_with_table(BUDGET, "A1:B4", false),
        &[set("B1", "Amount", Content::Text("Amount (USD)".into()))],
        &[],
    );
    assert_eq!(
        reasons,
        [
            "Budget!B1 is a column name of the table 'Costs'; renaming a table's column is done in a spreadsheet program"
        ]
    );
    // The table's rows are ordinary cells.
    assert!(
        run(
            &book_with_table(BUDGET, "A1:B4", false),
            &[set("B2", "1200", Content::Number("1300".into()))],
            &[],
        )
        .is_ok()
    );
}

#[test]
fn rows_appended_below_a_table_join_it() {
    let gym = || Append {
        sheet: "Budget".into(),
        rows: vec![
            vec![Content::Text("Gym".into()), Content::Number("40".into())],
            vec![Content::Text("Books".into()), Content::Number("15".into())],
        ],
    };
    let done = run(&book_with_table(BUDGET, "A1:B4", false), &[], &[gym()]).unwrap();
    let table = part(&done.bytes, "xl/tables/table1.xml").unwrap();
    assert!(table.contains(r#"<table ref="A1:B6" xmlns="#), "{table}");
    assert!(table.contains(r#"<autoFilter ref="A1:B6"/>"#), "{table}");
    assert!(!table.contains("A1:B4"), "{table}");

    // A table whose last row is its totals row takes no rows from below.
    assert_eq!(
        refused(&book_with_table(BUDGET, "A1:B4", true), &[], &[gym()]),
        [
            "'Budget' ends with the table 'Costs', whose last row is its totals row; rows are added to it in a spreadsheet program"
        ]
    );

    // A table higher up the sheet is left as it is.
    let done = run(&book_with_table(BUDGET, "A1:B2", false), &[], &[gym()]).unwrap();
    assert!(
        part(&done.bytes, "xl/tables/table1.xml")
            .unwrap()
            .contains(r#"ref="A1:B2""#)
    );
}

#[test]
fn a_long_filled_down_column_is_edited_in_time() {
    // The reviewer's sheet: a formula filled down a long column, whose
    // first cell changes. Each other cell gets its own copy.
    let n = 60_000;
    let mut rows = String::from(
        r#"<row r="1"><c r="A1"><f t="shared" ref="A1:A60000" si="0">B1*2</f><v>0</v></c></row>"#,
    );
    for r in 2..=n {
        rows.push_str(&format!(
            r#"<row r="{r}"><c r="A{r}"><f t="shared" si="0"/><v>0</v></c></row>"#
        ));
    }
    let started = std::time::Instant::now();
    let done = run(
        &book(&sheet_xml(&rows), ""),
        &[set("A1", "=B1*2", Content::Formula("=B1*3".into()))],
        &[],
    )
    .unwrap();
    assert_eq!(done.cells, n as usize);
    assert!(
        started.elapsed() < std::time::Duration::from_secs(20),
        "{:?}",
        started.elapsed()
    );
}

/// Styles for the reviewer's cases: 3 is a bold header, 4 a bold header
/// over a money column, 5 a bold total label.
const BOLD_STYLES: &str = r#"<?xml version="1.0"?><styleSheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><cellXfs count="6"><xf numFmtId="0"/><xf numFmtId="4"/><xf numFmtId="14"/><xf numFmtId="0" fontId="1" applyFont="1"/><xf numFmtId="4" fontId="1" applyFont="1"/><xf numFmtId="0" fontId="1" applyFont="1" borderId="2"/></cellXfs></styleSheet>"#;

fn bold_book(rows: &str) -> Vec<u8> {
    let bytes = book(&sheet_xml(rows), "");
    let mut o = open(&bytes);
    o.pkg
        .rewrite(&[(
            "xl/styles.xml".into(),
            Some(BOLD_STYLES.as_bytes().to_vec()),
        )])
        .unwrap()
}

#[test]
fn a_new_cell_takes_its_columns_declared_look_never_the_headers() {
    // The reviewer's tracker: only a bold header. Rows added under it once
    // came out bold. Where the sheet declares a column's look, as the
    // files this app creates do, a new cell takes that; otherwise it is
    // plain.
    let header = r#"<row r="1"><c r="A1" s="3" t="inlineStr"><is><t>Item</t></is></c><c r="B1" s="4" t="inlineStr"><is><t>Cost</t></is></c></row>"#;
    let lunch = || Append {
        sheet: "Budget".into(),
        rows: vec![vec![
            Content::Text("Lunch".into()),
            Content::Number("12".into()),
        ]],
    };
    let plain = run(&bold_book(header), &[], &[lunch()]).unwrap();
    assert!(
        part(&plain.bytes, "xl/worksheets/sheet1.xml").unwrap().contains(r#"<row r="2"><c r="A2" t="inlineStr"><is><t xml:space="preserve">Lunch</t></is></c><c r="B2"><v>12</v></c></row>"#)
    );
    let declared = format!(
        r#"<?xml version="1.0"?><worksheet {NS}><cols><col min="2" max="2" width="12" style="1" customWidth="1"/></cols><sheetData>{header}</sheetData></worksheet>"#
    );
    let bytes = book(&declared, "");
    let mut o = open(&bytes);
    let bytes = o
        .pkg
        .rewrite(&[(
            "xl/styles.xml".into(),
            Some(BOLD_STYLES.as_bytes().to_vec()),
        )])
        .unwrap();
    let done = run(&bytes, &[], &[lunch()]).unwrap();
    assert!(
        part(&done.bytes, "xl/worksheets/sheet1.xml").unwrap().contains(r#"<row r="2"><c r="A2" t="inlineStr"><is><t xml:space="preserve">Lunch</t></is></c><c r="B2" s="1"><v>12</v></c></row>"#)
    );
}

#[test]
fn a_date_written_over_a_bold_total_label_is_a_date_that_stays_bold() {
    // The reviewer's case: the skill's move-the-total step writes the new
    // item's date where "Total" was; the label's style showed no dates, so
    // the date was stored as text.
    let rows = r#"<row r="2"><c r="A2" s="2"><v>46037</v></c></row><row r="6"><c r="A6" s="5" t="inlineStr"><is><t>Total</t></is></c></row>"#;
    let done = run(
        &bold_book(rows),
        &[set(
            "A6",
            "Total",
            Content::Date {
                y: 2026,
                m: 3,
                d: 2,
            },
        )],
        &[],
    )
    .unwrap();
    let sheet = part(&done.bytes, "xl/worksheets/sheet1.xml").unwrap();
    assert!(
        sheet.contains(r#"<c r="A6" s="6"><v>46083</v></c>"#),
        "{sheet}"
    );
    let styles = part(&done.bytes, "xl/styles.xml").unwrap();
    assert!(
        styles.contains(r#"<cellXfs count="7">"#)
            && styles.contains(r#"<xf numFmtId="14" applyNumberFormat="1" fontId="1" applyFont="1" borderId="2"/></cellXfs>"#),
        "{styles}"
    );
}

#[test]
fn rows_join_a_table_only_when_they_fall_in_its_columns() {
    // The table sits at D:E beside a list in A:B, both ending on row 2.
    let rows = r#"<row r="1"><c r="A1" t="inlineStr"><is><t>Note</t></is></c><c r="D1" t="inlineStr"><is><t>Item</t></is></c><c r="E1" t="inlineStr"><is><t>Amount</t></is></c></row><row r="2"><c r="A2" t="inlineStr"><is><t>n1</t></is></c><c r="D2" t="inlineStr"><is><t>Rent</t></is></c><c r="E2"><v>1200</v></c></row>"#;
    let bytes = book_with_table(rows, "D1:E2", false);
    let append = |cells: Vec<Content>| Append {
        sheet: "Budget".into(),
        rows: vec![cells],
    };
    let gym = || Content::Text("Gym".into());
    let forty = || Content::Number("40".into());

    // The second reviewer's list beside a table: its rows are its own.
    let done = run(&bytes, &[], &[append(vec![Content::Text("n2".into())])]).unwrap();
    assert!(
        part(&done.bytes, "xl/tables/table1.xml")
            .unwrap()
            .contains(r#"ref="D1:E2""#)
    );

    // Rows in the table's columns join it.
    let done = run(
        &bytes,
        &[],
        &[append(vec![
            Content::Empty,
            Content::Empty,
            Content::Empty,
            gym(),
            forty(),
        ])],
    )
    .unwrap();
    assert!(
        part(&done.bytes, "xl/tables/table1.xml")
            .unwrap()
            .contains(r#"ref="D1:E3""#)
    );

    // Rows that straddle it are refused, naming the column outside it,
    // on either side.
    for (cells, stray) in [
        (
            vec![
                Content::Empty,
                Content::Empty,
                Content::Text("x".into()),
                gym(),
                forty(),
            ],
            "C",
        ),
        (
            vec![
                Content::Empty,
                Content::Empty,
                Content::Empty,
                gym(),
                forty(),
                Content::Text("note".into()),
            ],
            "F",
        ),
    ] {
        assert_eq!(
            refused(&bytes, &[], &[append(cells)]),
            [format!(
                "'Budget': the rows reach into the table 'Costs' (columns D to E) and also into column {stray}, outside it; send the table's rows with nulls up to column D and nothing past column E, and other rows in their own call"
            )]
        );
    }
}

#[test]
fn rows_added_to_a_bordered_list_keep_its_look() {
    // The third reviewer's list: every data row bordered (style 5).
    let rows = r#"<row r="1"><c r="A1" s="3" t="inlineStr"><is><t>Item</t></is></c></row><row r="2"><c r="A2" s="5" t="inlineStr"><is><t>Rent</t></is></c></row><row r="3"><c r="A3" s="5" t="inlineStr"><is><t>Food</t></is></c></row>"#;
    let done = run(
        &bold_book(rows),
        &[],
        &[Append {
            sheet: "Budget".into(),
            rows: vec![vec![Content::Text("Gym".into())]],
        }],
    )
    .unwrap();
    let sheet = part(&done.bytes, "xl/worksheets/sheet1.xml").unwrap();
    assert!(
        sheet.contains(r#"<c r="A4" s="5" t="inlineStr">"#),
        "{sheet}"
    );
    // Nothing was added: an existing style fit.
    assert!(
        part(&done.bytes, "xl/styles.xml")
            .unwrap()
            .contains(r#"<cellXfs count="6">"#)
    );
}

#[test]
fn a_style_that_does_not_apply_its_format_is_not_taken_for_a_date() {
    // The third reviewer's style: date format, but told not to apply it.
    let styles = r#"<?xml version="1.0"?><styleSheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><cellXfs count="2"><xf numFmtId="0"/><xf numFmtId="14" applyNumberFormat="0"/></cellXfs></styleSheet>"#;
    let bytes = book(&sheet_xml(r#"<row r="1"><c r="A1"><v>1</v></c></row>"#), "");
    let mut o = open(&bytes);
    let bytes = o
        .pkg
        .rewrite(&[("xl/styles.xml".into(), Some(styles.as_bytes().to_vec()))])
        .unwrap();
    let done = run(
        &bytes,
        &[set(
            "B1",
            "",
            Content::Date {
                y: 2026,
                m: 3,
                d: 2,
            },
        )],
        &[],
    )
    .unwrap();
    let sheet = part(&done.bytes, "xl/worksheets/sheet1.xml").unwrap();
    assert!(
        sheet.contains(r#"<c r="B1" s="2"><v>46083</v></c>"#),
        "{sheet}"
    );
    assert!(
        part(&done.bytes, "xl/styles.xml")
            .unwrap()
            .contains(r#"<cellXfs count="3">"#)
    );
}

#[test]
fn a_style_list_without_its_relationship_is_found_where_it_usually_is() {
    let workbook = format!(
        r#"<?xml version="1.0"?><workbook {NS}><sheets><sheet name="Budget" sheetId="1" r:id="rId1"/></sheets></workbook>"#
    );
    let rels = r#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/></Relationships>"#;
    let bytes = testkit::package(&[
        ("[Content_Types].xml", testkit::CONTENT_TYPES),
        ("_rels/.rels", &testkit::root_rels("xl/workbook.xml")),
        ("xl/workbook.xml", &workbook),
        ("xl/_rels/workbook.xml.rels", rels),
        ("xl/worksheets/sheet1.xml", &sheet_xml("")),
        ("xl/styles.xml", STYLES),
    ]);
    let done = run(
        &bytes,
        &[set(
            "A1",
            "",
            Content::Date {
                y: 2026,
                m: 3,
                d: 2,
            },
        )],
        &[],
    )
    .unwrap();
    let sheet = part(&done.bytes, "xl/worksheets/sheet1.xml").unwrap();
    assert!(
        sheet.contains(r#"<c r="A1" s="2"><v>46083</v></c>"#),
        "{sheet}"
    );
}

#[test]
fn numbers_under_a_header_of_dates_stay_numbers() {
    // The reviewer's month-per-column budget: B1 is a date.
    let rows = r#"<row r="1"><c r="A1" t="inlineStr"><is><t>Category</t></is></c><c r="B1" s="2"><v>46023</v></c></row>"#;
    let done = run(
        &book(&sheet_xml(rows), ""),
        &[],
        &[Append {
            sheet: "Budget".into(),
            rows: vec![vec![
                Content::Text("Rent".into()),
                Content::Number("1500".into()),
            ]],
        }],
    )
    .unwrap();
    let sheet = part(&done.bytes, "xl/worksheets/sheet1.xml").unwrap();
    assert!(sheet.contains(r#"<c r="B2"><v>1500</v></c>"#), "{sheet}");
}

#[test]
fn a_title_above_the_header_does_not_make_the_header_a_list() {
    // The reviewer's sheet: a bold title in row 1, a blank row, a bold
    // header in row 3, no data yet.
    let rows = r#"<row r="1"><c r="A1" s="3" t="inlineStr"><is><t>Budget 2026</t></is></c></row><row r="3"><c r="A3" s="3" t="inlineStr"><is><t>Item</t></is></c></row>"#;
    let done = run(
        &bold_book(rows),
        &[],
        &[Append {
            sheet: "Budget".into(),
            rows: vec![vec![Content::Text("Rent".into())]],
        }],
    )
    .unwrap();
    let sheet = part(&done.bytes, "xl/worksheets/sheet1.xml").unwrap();
    assert!(sheet.contains(r#"<c r="A4" t="inlineStr">"#), "{sheet}");
}

#[test]
fn a_date_in_a_cell_whose_style_does_not_apply_its_format_is_still_a_date() {
    // The reviewer's style 1: a date format it says not to apply.
    let styles = r#"<?xml version="1.0"?><styleSheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><cellXfs count="2"><xf numFmtId="0"/><xf numFmtId="14" applyNumberFormat="0"/></cellXfs></styleSheet>"#;
    let bytes = book(
        &sheet_xml(r#"<row r="1"><c r="A1" s="1"><v>1</v></c></row>"#),
        "",
    );
    let mut o = open(&bytes);
    let bytes = o
        .pkg
        .rewrite(&[("xl/styles.xml".into(), Some(styles.as_bytes().to_vec()))])
        .unwrap();
    let done = run(
        &bytes,
        &[set(
            "A1",
            "1",
            Content::Date {
                y: 2026,
                m: 3,
                d: 2,
            },
        )],
        &[],
    )
    .unwrap();
    let sheet = part(&done.bytes, "xl/worksheets/sheet1.xml").unwrap();
    assert!(
        sheet.contains(r#"<c r="A1" s="2"><v>46083</v></c>"#),
        "{sheet}"
    );
    let styles = part(&done.bytes, "xl/styles.xml").unwrap();
    assert!(
        styles.contains(r#"<xf numFmtId="14" applyNumberFormat="1"/></cellXfs>"#),
        "{styles}"
    );
}

#[test]
fn an_attribute_is_replaced_whatever_space_comes_before_it() {
    // The reviewer's pretty-printed style: attributes on their own lines.
    let tag = "<xf\n  numFmtId=\"0\"\n\tfontId=\"1\">";
    let done = with_attr(tag, "xf", "numFmtId", "14");
    assert_eq!(done.matches("numFmtId").count(), 1, "{done}");
    assert!(
        done.starts_with("<xf numFmtId=\"14\"") && done.contains("fontId=\"1\""),
        "{done}"
    );
    // A name that only starts the same is not the attribute.
    assert_eq!(
        without_attr(r#"<row r="1" spans="1:2">"#, "s"),
        r#"<row r="1" spans="1:2">"#
    );
}

/// A cell holding a line break (Alt-Return in the spreadsheet program) or
/// a pipe is matched as read_document's grid shows it: <br> between the
/// lines, the pipe escaped.
#[test]
fn a_cell_is_matched_as_the_grid_shows_it() {
    let rows = r#"<row r="1"><c r="A1" t="inlineStr"><is><t xml:space="preserve">Rent
due 1st</t></is></c><c r="B1" t="inlineStr"><is><t>in|out</t></is></c></row>"#;
    let bytes = book(&sheet_xml(rows), "");
    run(
        &bytes,
        &[
            set("A1", "Rent<br>due 1st", Content::Text("Rent".into())),
            set("B1", "in\\|out", Content::Text("both".into())),
        ],
        &[],
    )
    .unwrap();
    assert!(refused(&bytes, &[set("A1", "Rent due 1st", Content::Empty)], &[])[0].contains("A1"));
}

#[test]
fn a_saved_workbook_awaits_its_results_again_once_a_cell_is_changed() {
    use crate::office::xlsx::first_sheet_awaits_results;
    let dir = tempfile::TempDir::new().unwrap();
    // As a spreadsheet program saved it: the total holds its result.
    let saved = book(&sheet_xml(BUDGET), "");
    let before = testkit::write(dir.path(), "saved.xlsx", &saved);
    assert!(!first_sheet_awaits_results(&before, Deadline::none()));

    // The rent changes; the total's stored result is now the old one.
    let done = run(
        &saved,
        &[set("B2", "1200", Content::Number("1300".into()))],
        &[],
    )
    .unwrap();
    let sheet = part(&done.bytes, "xl/worksheets/sheet1.xml").unwrap();
    assert!(sheet.contains("<f>SUM(B2:B3)</f><v>1650.5</v>"), "{sheet}");
    let after = testkit::write(dir.path(), "edited.xlsx", &done.bytes);
    assert!(
        first_sheet_awaits_results(&after, Deadline::none()),
        "a picture of it shows the old total"
    );

    // Marked to recalculate, with no formula on the sheet a picture
    // shows: nothing in the picture is out of date.
    let plain = r#"<row r="1"><c r="A1"><v>240</v></c></row>"#;
    let marked = book(&sheet_xml(plain), r#"<calcPr fullCalcOnLoad="1"/>"#);
    let no_formulas = testkit::write(dir.path(), "plain.xlsx", &marked);
    assert!(!first_sheet_awaits_results(&no_formulas, Deadline::none()));
}

#[test]
fn a_plain_number_reads_one_way_and_a_dressed_one_is_told_apart() {
    for plain in ["9.99", "-3", "1200", "0", "0.5", "123456789012345"] {
        assert!(plain_number(plain), "{plain}");
        assert!(!dressed_number(plain), "{plain}");
    }
    for text in [
        "00123",
        "1.",
        ".5",
        "1e5",
        "12 boxes",
        "1234567890123456",
        "+7",
        "1,2",
    ] {
        assert!(!plain_number(text), "{text}");
        assert!(!dressed_number(text), "{text}");
    }
    for dressed in ["$1,850", "1,850", "$1850", "45%", "-€12.50", "1,234,567.89"] {
        assert!(dressed_number(dressed), "{dressed}");
        assert!(!plain_number(dressed), "{dressed}");
    }
    assert!(!dressed_number("$5 off"));
}

fn text(t: &str) -> Content {
    Content::Text(t.to_string())
}

fn sheet_after(bytes: &[u8], changes: &[Change], appends: &[Append]) -> String {
    let done = run(bytes, changes, appends).unwrap();
    part(&done.bytes, "xl/worksheets/sheet1.xml").unwrap()
}

/// Review of 2026-10-10: a column formatted further down than it is
/// filled. The empty cells carry only a look; the numbers above them say
/// what belongs there.
#[test]
fn a_blank_formatted_cell_does_not_hide_the_numbers_above_it() {
    let rows =
        format!(r#"{BUDGET}<row r="5"><c r="B5" s="1"/></row><row r="6"><c r="B6" s="1"/></row>"#);
    let bytes = book(&sheet_xml(&rows), "");

    // An append lands on row 5, whose B cell is there but empty.
    let sheet = sheet_after(
        &bytes,
        &[],
        &[Append {
            sheet: "Budget".into(),
            rows: vec![vec![text("Gym"), text("40")]],
        }],
    );
    assert!(
        sheet.contains(r#"<c r="B5" s="1"><v>40</v></c>"#),
        "{sheet}"
    );
    assert!(sheet.contains(">Gym</t>"), "{sheet}");

    // A change two rows below the numbers, past an empty formatted cell.
    let sheet = sheet_after(&bytes, &[set("B6", "", text("12.5"))], &[]);
    assert!(sheet.contains("<v>12.5</v>"), "{sheet}");
    assert!(!sheet.contains(">12.5</t>"), "{sheet}");
}

#[test]
fn a_long_dressed_number_is_told_apart_like_a_plain_one() {
    assert!(dressed_number("$123,456,789,012,345"));
    assert!(!dressed_number("$1,234,567,890,123,456"));
}
