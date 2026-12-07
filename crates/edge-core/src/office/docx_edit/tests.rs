use super::*;
use crate::office::{Deadline, testkit};

#[derive(Debug)]
struct Done {
    xml: String,
    blocks: Vec<Block>,
    parts: Vec<(String, Vec<u8>)>,
    expected: Vec<Expected>,
}

fn parts_of(bytes: &[u8]) -> Vec<(String, Vec<u8>)> {
    use std::io::Read as _;
    let mut zip = zip::ZipArchive::new(std::io::Cursor::new(bytes.to_vec())).unwrap();
    (0..zip.len())
        .map(|i| {
            let mut f = zip.by_index(i).unwrap();
            let mut b = Vec::new();
            f.read_to_end(&mut b).unwrap();
            (f.name().unwrap().to_string(), b)
        })
        .collect()
}

fn run(body: &str, extra: &[(&str, &str)], changes: &[Change]) -> Result<Done, Vec<String>> {
    let dir = tempfile::TempDir::new().unwrap();
    let path = testkit::write(dir.path(), "t.docx", &testkit::docx(body, extra));
    let mut pkg = Package::open(&path, Deadline::none()).unwrap();
    // The dry run before the card refuses exactly what the real run does.
    let dry = apply(&mut pkg, "word/document.xml", changes, false);
    let done = match apply(&mut pkg, "word/document.xml", changes, true) {
        Ok(done) => done,
        Err(EditError::Refused(lines)) => {
            assert!(matches!(dry, Err(EditError::Refused(ref l)) if *l == lines));
            return Err(lines);
        }
        Err(EditError::Office(e)) => panic!("{e}"),
    };
    assert!(dry.is_ok_and(|d| d.bytes.is_empty()));
    let out = testkit::write(dir.path(), "out.docx", &done.bytes);
    let mut pkg = Package::open(&out, Deadline::none()).unwrap();
    let xml = pkg.part("word/document.xml").unwrap().unwrap();
    let blocks = docx::read(&mut pkg, "word/document.xml").unwrap().blocks;
    Ok(Done {
        xml,
        blocks,
        parts: parts_of(&done.bytes),
        expected: done.expected,
    })
}

fn change(n: usize, expect: Option<&str>, op: Op) -> Change {
    Change {
        n,
        expect: expect.map(str::to_string),
        op,
    }
}

fn texts(blocks: &[Block]) -> Vec<String> {
    blocks
        .iter()
        .map(|b| match b {
            Block::Paragraph(p) => p.text.clone(),
            Block::Table(t) => format!("{:?}", t.rows),
        })
        .collect()
}

fn as_expected(blocks: &[Block]) -> Vec<Expected> {
    blocks
        .iter()
        .map(|b| match b {
            Block::Paragraph(p) => Expected::Para(p.text.clone()),
            Block::Table(t) => Expected::Table(t.rows.clone()),
        })
        .collect()
}

const LEAD: &str = r#"<w:p w14:paraId="1A2B" xmlns:w14="http://schemas.microsoft.com/office/word/2010/wordml"><w:pPr><w:jc w:val="both"/></w:pPr><w:r><w:rPr><w:b/></w:rPr><w:t xml:space="preserve">Note: </w:t></w:r><w:bookmarkStart w:id="0" w:name="due"/><w:r w:rsidR="00AB"><w:rPr><w:i/></w:rPr><w:t>the rent is due March 1.</w:t></w:r><w:bookmarkEnd w:id="0"/></w:p>"#;
const OTHER: &str = r#"<w:p><w:r><w:t>Untouched.</w:t></w:r></w:p>"#;

#[test]
fn a_phrase_is_replaced_in_its_runs_look_and_nothing_else_moves() {
    let body = format!("{LEAD}{OTHER}");
    let styles_before = testkit::STYLES.as_bytes().to_vec();
    let done = run(
        &body,
        &[],
        &[change(
            1,
            None,
            Op::Replace {
                find: "March 1".into(),
                with: "April 1".into(),
            },
        )],
    )
    .unwrap();
    assert_eq!(
        texts(&done.blocks),
        vec!["Note: the rent is due April 1.", "Untouched."]
    );
    // The bold lead-in, the bookmark, and the other paragraph are the
    // same bytes; the italic run keeps its own start tag and look.
    assert!(done.xml.contains(r#"<w:r><w:rPr><w:b/></w:rPr><w:t xml:space="preserve">Note: </w:t></w:r><w:bookmarkStart w:id="0" w:name="due"/><w:r w:rsidR="00AB"><w:rPr><w:i/></w:rPr><w:t xml:space="preserve">the rent is due April 1.</w:t></w:r><w:bookmarkEnd w:id="0"/>"#), "{}", done.xml);
    assert!(done.xml.contains(OTHER));
    let styles = done
        .parts
        .iter()
        .find(|(n, _)| n == "word/styles.xml")
        .unwrap();
    assert_eq!(styles.1, styles_before);
    assert_eq!(done.expected, as_expected(&done.blocks));
}

#[test]
fn a_phrase_across_two_runs_takes_the_look_of_the_run_it_starts_in() {
    let done = run(
        LEAD,
        &[],
        &[change(
            1,
            None,
            Op::Replace {
                find: "Note: the".into(),
                with: "Reminder: the".into(),
            },
        )],
    )
    .unwrap();
    assert_eq!(
        texts(&done.blocks),
        vec!["Reminder: the rent is due March 1."]
    );
    assert!(
        done.xml
            .contains(r#"<w:rPr><w:b/></w:rPr><w:t xml:space="preserve">Reminder: the</w:t>"#),
        "{}",
        done.xml
    );
    assert!(
        done.xml.contains(
            r#"<w:rPr><w:i/></w:rPr><w:t xml:space="preserve"> rent is due March 1.</w:t>"#
        ),
        "{}",
        done.xml
    );
    assert_eq!(done.expected, as_expected(&done.blocks));
}

#[test]
fn two_phrases_in_one_paragraph_change_together() {
    let done = run(
        LEAD,
        &[],
        &[
            change(
                1,
                None,
                Op::Replace {
                    find: "rent".into(),
                    with: "deposit".into(),
                },
            ),
            change(
                1,
                None,
                Op::Replace {
                    find: "March".into(),
                    with: "May".into(),
                },
            ),
        ],
    )
    .unwrap();
    assert_eq!(texts(&done.blocks), vec!["Note: the deposit is due May 1."]);
}

#[test]
fn a_rewrite_keeps_the_paragraph_and_its_first_runs_look() {
    let done = run(
        &format!("{LEAD}{OTHER}"),
        &[],
        &[change(
            1,
            Some("Note: the rent is due March 1."),
            Op::Text("All rent\tis due\nnext week & after.".into()),
        )],
    )
    .unwrap();
    assert_eq!(
        texts(&done.blocks),
        vec!["All rent\tis due\nnext week & after.", "Untouched."]
    );
    assert!(done.xml.contains(r#"<w:p w14:paraId="1A2B" xmlns:w14="http://schemas.microsoft.com/office/word/2010/wordml"><w:pPr><w:jc w:val="both"/></w:pPr><w:r><w:rPr><w:b/></w:rPr><w:t xml:space="preserve">All rent</w:t><w:tab/><w:t xml:space="preserve">is due</w:t><w:br/><w:t xml:space="preserve">next week &amp; after.</w:t></w:r><w:bookmarkStart w:id="0" w:name="due"/><w:bookmarkEnd w:id="0"/></w:p>"#), "{}", done.xml);
    assert_eq!(done.expected, as_expected(&done.blocks));
}

#[test]
fn an_empty_paragraph_takes_new_text_in_its_marks_look() {
    let done = run(
        r#"<w:p><w:pPr><w:rPr><w:sz w:val="28"/></w:rPr></w:pPr></w:p><w:p/>"#,
        &[],
        &[
            change(1, Some(""), Op::Text("Filled".into())),
            change(2, Some(""), Op::Text("Also".into())),
        ],
    )
    .unwrap();
    assert_eq!(texts(&done.blocks), vec!["Filled", "Also"]);
    assert!(done.xml.contains(r#"<w:p><w:pPr><w:rPr><w:sz w:val="28"/></w:rPr></w:pPr><w:r><w:rPr><w:sz w:val="28"/></w:rPr><w:t xml:space="preserve">Filled</w:t></w:r></w:p><w:p><w:r><w:t xml:space="preserve">Also</w:t></w:r></w:p>"#), "{}", done.xml);
}

#[test]
fn expect_may_be_the_text_or_the_markdown_line_the_reader_showed() {
    let body = r#"<w:p><w:pPr><w:pStyle w:val="Heading1"/></w:pPr><w:r><w:t>Plan</w:t></w:r></w:p><w:p><w:pPr><w:numPr><w:ilvl w:val="0"/><w:numId w:val="1"/></w:numPr></w:pPr><w:r><w:t>one</w:t></w:r></w:p>"#;
    let done = run(
        body,
        &[],
        &[
            change(1, Some("# Plan"), Op::Text("Budget".into())),
            change(2, Some("- one"), Op::Text("first".into())),
        ],
    )
    .unwrap();
    assert_eq!(done.blocks[0].markdown(), "# Budget");
    assert_eq!(done.blocks[1].markdown(), "- first");
}

#[test]
fn inserts_take_the_anchors_look_or_a_named_style_and_deletes_remove() {
    let body = r#"<w:p><w:pPr><w:pStyle w:val="Heading1"/><w:sectPr><w:pgSz w:w="12240"/></w:sectPr></w:pPr><w:r><w:t>Plan</w:t></w:r></w:p><w:p><w:pPr><w:numPr><w:ilvl w:val="0"/><w:numId w:val="1"/></w:numPr></w:pPr><w:r><w:rPr><w:color w:val="FF0000"/></w:rPr><w:t>one</w:t></w:r></w:p><w:tbl><w:tr><w:tc><w:p><w:r><w:t>A</w:t></w:r></w:p></w:tc></w:tr></w:tbl><w:p><w:r><w:t>Old</w:t></w:r></w:p><w:p><w:r><w:t>End</w:t></w:r></w:p>"#;
    let done = run(
        body,
        &[],
        &[
            change(
                2,
                Some("one"),
                Op::Insert {
                    after: true,
                    paragraphs: vec!["two".into(), "three".into()],
                    style: None,
                },
            ),
            change(
                1,
                Some("Plan"),
                Op::Insert {
                    after: false,
                    paragraphs: vec!["Summary".into()],
                    style: Some("Heading 2".into()),
                },
            ),
            change(
                1,
                Some("Plan"),
                Op::Insert {
                    after: true,
                    paragraphs: vec!["Body text".into()],
                    style: Some("normal".into()),
                },
            ),
            change(4, Some("Old"), Op::Delete),
        ],
    )
    .unwrap();
    assert_eq!(
        done.blocks.iter().map(Block::markdown).collect::<Vec<_>>(),
        vec![
            "## Summary",
            "# Plan",
            "Body text",
            "- one",
            "- two",
            "- three",
            "| A |\n| --- |",
            "End"
        ]
    );
    assert_eq!(done.expected, as_expected(&done.blocks));
    // A copy never carries the anchor's section break; a style is written
    // by id; the default style is written as none; a list item copies its
    // numbering and its first run's look.
    assert_eq!(done.xml.matches("<w:sectPr>").count(), 1);
    assert!(done.xml.contains(r#"<w:p><w:pPr><w:pStyle w:val="Heading2"/></w:pPr><w:r><w:t xml:space="preserve">Summary</w:t></w:r></w:p>"#));
    assert!(
        done.xml
            .contains(r#"<w:p><w:r><w:t xml:space="preserve">Body text</w:t></w:r></w:p>"#)
    );
    assert!(done.xml.contains(r#"<w:p><w:pPr><w:numPr><w:ilvl w:val="0"/><w:numId w:val="1"/></w:numPr></w:pPr><w:r><w:rPr><w:color w:val="FF0000"/></w:rPr><w:t xml:space="preserve">two</w:t></w:r></w:p>"#));
}

#[test]
fn a_table_cell_is_set_in_its_first_paragraphs_look() {
    let body = r#"<w:p><w:r><w:t>Before</w:t></w:r></w:p><w:tbl><w:tr><w:tc><w:p><w:r><w:t>Item</w:t></w:r></w:p></w:tc><w:tc><w:p><w:r><w:t>Cost</w:t></w:r></w:p></w:tc></w:tr><w:tr><w:tc><w:p><w:r><w:t>Rent</w:t></w:r></w:p></w:tc><w:tc><w:tcPr><w:tcW w:w="100"/></w:tcPr><w:p><w:pPr><w:jc w:val="right"/></w:pPr><w:r><w:rPr><w:b/></w:rPr><w:t>1200</w:t></w:r></w:p><w:p><w:r><w:t>monthly</w:t></w:r></w:p></w:tc></w:tr></w:tbl>"#;
    let done = run(
        body,
        &[],
        &[change(
            2,
            // As read_document's table shows it: the cell's two
            // paragraphs with <br> between (the review's reproduction).
            Some("1200<br>monthly"),
            Op::Cell {
                row: 2,
                col: 2,
                text: "1350".into(),
            },
        )],
    )
    .unwrap();
    let Block::Table(t) = &done.blocks[1] else {
        panic!()
    };
    assert_eq!(t.rows[1], vec!["Rent", "1350"]);
    assert!(done.xml.contains(r#"<w:tc><w:tcPr><w:tcW w:w="100"/></w:tcPr><w:p><w:pPr><w:jc w:val="right"/></w:pPr><w:r><w:rPr><w:b/></w:rPr><w:t xml:space="preserve">1350</w:t></w:r></w:p></w:tc>"#), "{}", done.xml);
    assert_eq!(done.expected, as_expected(&done.blocks));
}

#[test]
fn a_link_keeps_its_place_and_a_field_is_left_to_the_word_processor() {
    let body = r#"<w:p><w:r><w:t xml:space="preserve">See </w:t></w:r><w:hyperlink r:id="rId9"><w:r><w:t>the site</w:t></w:r></w:hyperlink><w:r><w:t xml:space="preserve"> on </w:t></w:r><w:r><w:fldChar w:fldCharType="begin"/></w:r><w:r><w:instrText>DATE</w:instrText></w:r><w:r><w:fldChar w:fldCharType="separate"/></w:r><w:r><w:t>9/28/2026</w:t></w:r><w:r><w:fldChar w:fldCharType="end"/></w:r></w:p>"#;
    let done = run(
        body,
        &[],
        &[change(
            1,
            None,
            Op::Replace {
                find: "the site".into(),
                with: "our site".into(),
            },
        )],
    )
    .unwrap();
    assert!(done.xml.contains(r#"<w:hyperlink r:id="rId9"><w:r><w:t xml:space="preserve">our site</w:t></w:r></w:hyperlink>"#));
    assert_eq!(texts(&done.blocks), vec!["See our site on 9/28/2026"]);

    let refused = run(
        body,
        &[],
        &[change(
            1,
            None,
            Op::Replace {
                find: "2026".into(),
                with: "2027".into(),
            },
        )],
    )
    .unwrap_err();
    assert!(
        refused[0].starts_with("paragraph 1: the text to change is inside a field"),
        "{refused:?}"
    );

    // Rewriting the whole paragraph would rewrite the field's text too.
    let refused = run(body, &[], &[change(1, None, Op::Text("New".into()))]).unwrap_err();
    assert!(refused[0].contains("inside a field"));
}

#[test]
fn a_picture_in_the_run_being_changed_is_not_lost_silently() {
    let body = r#"<w:p><w:r><w:t>Logo here</w:t><w:drawing/></w:r></w:p>"#;
    let refused = run(
        body,
        &[],
        &[change(
            1,
            None,
            Op::Replace {
                find: "here".into(),
                with: "above".into(),
            },
        )],
    )
    .unwrap_err();
    assert!(
        refused[0].contains("shares a run with a picture"),
        "{refused:?}"
    );
}

#[test]
fn every_reason_to_refuse_is_given_and_nothing_is_changed() {
    let body = format!(
        "{LEAD}{OTHER}<w:p><w:r><w:t>a and a</w:t></w:r></w:p><w:p><w:pPr><w:sectPr/></w:pPr><w:r><w:t>Section end</w:t></w:r></w:p>"
    );
    let refused = run(
        &body,
        &[],
        &[
            change(2, Some("Changed meanwhile"), Op::Delete),
            change(
                3,
                None,
                Op::Replace {
                    find: "a".into(),
                    with: "b".into(),
                },
            ),
            change(
                3,
                None,
                Op::Replace {
                    find: "zebra".into(),
                    with: "b".into(),
                },
            ),
            change(4, Some("Section end"), Op::Delete),
            change(9, None, Op::Delete),
            change(
                2,
                Some("Untouched."),
                Op::Insert {
                    after: true,
                    paragraphs: vec!["x".into()],
                    style: Some("Fancy".into()),
                },
            ),
            change(2, Some("Untouched."), Op::Text("bell\u{7}".into())),
        ],
    )
    .unwrap_err();
    assert_eq!(
        refused,
        vec![
            "paragraph 2 does not hold what was expected; it holds \"Untouched.\". Read the document again: it may have changed.".to_string(),
            "paragraph 3: \"a\" appears 3 times; give more of the sentence so it appears once".into(),
            "paragraph 3 does not contain \"zebra\"; it holds \"a and a\"".into(),
            "paragraph 4 ends a section of the document, where the page layout changes; deleting it would merge two sections. Ask the user to delete it in their word processor.".into(),
            "there is no paragraph or table 9; the document has 4, numbered as read_document shows them".into(),
            "paragraph 2: the document has no paragraph style named \"Fancy\"; its paragraph styles include: Normal, heading 1, heading 2, Title, List Paragraph".into(),
            "paragraph 2: the text holds a control character, which a document cannot hold".into(),
        ]
    );
}

#[test]
fn tracked_changes_track_changes_on_and_protection_are_refused() {
    let tracked = r#"<w:p><w:ins w:id="1"><w:r><w:t>new</w:t></w:r></w:ins></w:p>"#;
    let edit = [change(1, None, Op::Text("x".into()))];
    assert!(
        run(tracked, &[], &edit).unwrap_err()[0].starts_with("This document has tracked changes.")
    );

    let settings = |inner: &str| {
        format!(
            r#"<?xml version="1.0"?><w:settings xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">{inner}</w:settings>"#
        )
    };
    let on = settings("<w:trackRevisions/>");
    assert!(
        run(OTHER, &[("word/settings.xml", &on)], &edit).unwrap_err()[0]
            .starts_with("Track Changes is on in this document")
    );
    let off = settings(r#"<w:trackRevisions w:val="false"/>"#);
    assert!(run(OTHER, &[("word/settings.xml", &off)], &edit).is_ok());
    let locked = settings(r#"<w:documentProtection w:edit="readOnly" w:enforcement="1"/>"#);
    assert!(
        run(OTHER, &[("word/settings.xml", &locked)], &edit).unwrap_err()[0]
            .starts_with("This document is protected against editing.")
    );
}

#[test]
fn a_table_is_addressed_by_cell_and_a_paragraph_by_text() {
    let body = r#"<w:tbl><w:tr><w:tc><w:p><w:r><w:t>A</w:t></w:r></w:p></w:tc></w:tr></w:tbl><w:p><w:r><w:t>After</w:t></w:r></w:p>"#;
    let refused = run(
        body,
        &[],
        &[
            change(1, None, Op::Text("x".into())),
            change(
                2,
                Some("After"),
                Op::Cell {
                    row: 1,
                    col: 1,
                    text: "x".into(),
                },
            ),
            change(
                1,
                Some("A"),
                Op::Cell {
                    row: 3,
                    col: 1,
                    text: "x".into(),
                },
            ),
        ],
    )
    .unwrap_err();
    assert_eq!(
        refused,
        vec![
            "table 1 is a table: change its text with cells, and insert new paragraphs beside a paragraph".to_string(),
            "paragraph 2 is a paragraph, not a table; change it with rewrite or replace".into(),
            "table 1, row 3, column 1: the table has no such cell; it has 1 rows".into(),
        ]
    );
}

#[test]
fn a_cell_is_matched_as_read_document_shows_it_pipes_and_all() {
    let body =
        r#"<w:tbl><w:tr><w:tc><w:p><w:r><w:t>In|Out</w:t></w:r></w:p></w:tc></w:tr></w:tbl>"#;
    let cell = |expect: &str| {
        change(
            1,
            Some(expect),
            Op::Cell {
                row: 1,
                col: 1,
                text: "Both".into(),
            },
        )
    };
    let done = run(body, &[], &[cell("In\\|Out")]).unwrap();
    assert_eq!(
        done.expected,
        vec![Expected::Table(vec![vec!["Both".into()]])]
    );
    assert!(run(body, &[], &[cell("In|Out")]).is_ok());
}

/// Word turns straight quotes curly and puts non-breaking spaces and
/// dashes where it likes; a model writes the plain forms (the review's
/// reproduction: find "company's plan" against "company’s plan").
#[test]
fn curly_quotes_non_breaking_spaces_and_dashes_match_their_plain_forms() {
    let body = "<w:p><w:r><w:t>The company\u{2019}s plan \u{2013} \u{201C}draft\u{201D}\u{00A0}2</w:t></w:r></w:p>";
    let done = run(
        body,
        &[],
        &[change(
            1,
            None,
            Op::Replace {
                find: "company's plan - \"draft\" 2".into(),
                with: "board's plan".into(),
            },
        )],
    )
    .unwrap();
    assert_eq!(texts(&done.blocks), vec!["The board's plan"]);
    assert!(
        run(
            body,
            &[],
            &[change(
                1,
                Some("The company's plan - \"draft\" 2"),
                Op::Delete
            )]
        )
        .is_ok()
    );
}

/// The live check of 2026-09-28: a cell holding two lines (Return pressed
/// in Word) was read on one line and rewritten as one. It now reads with
/// <br> between the lines, and a change that keeps the <br> keeps two
/// lines, each in its own paragraph and look.
#[test]
fn a_two_line_cell_is_read_and_rewritten_as_two_lines() {
    let body = r#"<w:tbl><w:tr><w:tc><w:tcPr><w:tcW w:w="100"/></w:tcPr><w:p><w:pPr><w:jc w:val="right"/></w:pPr><w:r><w:rPr><w:b/></w:rPr><w:t>Pilot launch</w:t></w:r></w:p><w:p><w:r><w:t>moved</w:t></w:r></w:p></w:tc></w:tr></w:tbl>"#;
    let done = run(
        body,
        &[],
        &[change(
            1,
            Some("Pilot launch<br>moved"),
            Op::Cell {
                row: 1,
                col: 1,
                text: "Proof of concept<br>moved to October".into(),
            },
        )],
    )
    .unwrap();
    assert_eq!(
        done.blocks[0].markdown(),
        "| Proof of concept<br>moved to October |\n| --- |"
    );
    assert_eq!(done.expected, as_expected(&done.blocks));
    // Each line stays in its own paragraph and look: the bold label, and
    // the plain line under it (the review's reproduction: both had come
    // back bold and right-aligned).
    assert!(done.xml.contains(r#"<w:tc><w:tcPr><w:tcW w:w="100"/></w:tcPr><w:p><w:pPr><w:jc w:val="right"/></w:pPr><w:r><w:rPr><w:b/></w:rPr><w:t xml:space="preserve">Proof of concept</w:t></w:r></w:p><w:p><w:r><w:t xml:space="preserve">moved to October</w:t></w:r></w:p></w:tc>"#), "{}", done.xml);

    // A mismatch names the cell the way read_document shows it.
    let refused = run(
        body,
        &[],
        &[change(
            1,
            Some("Pilot launch<br>delayed"),
            Op::Cell {
                row: 1,
                col: 1,
                text: "x".into(),
            },
        )],
    )
    .unwrap_err();
    assert!(
        refused[0].contains("it holds \"Pilot launch<br>moved\""),
        "{refused:?}"
    );
}

/// The review's reproductions for a cell's later lines: a picture alone in
/// the second paragraph is never removed silently, a third line copies
/// the last paragraph's look, and an empty template cell's lines all take
/// its paragraph mark's look.
#[test]
fn a_cells_later_lines_keep_what_they_hold() {
    let cell = |inner: &str| format!("<w:tbl><w:tr><w:tc>{inner}</w:tc></w:tr></w:tbl>");
    let change_to = |expect: &str, text: &str| {
        change(
            1,
            Some(expect),
            Op::Cell {
                row: 1,
                col: 1,
                text: text.into(),
            },
        )
    };
    let picture =
        cell(r#"<w:p><w:r><w:t>Logo:</w:t></w:r></w:p><w:p><w:r><w:drawing/></w:r></w:p>"#);
    let refused = run(&picture, &[], &[change_to("Logo:<br>", "Company logo:")]).unwrap_err();
    assert_eq!(
        refused,
        vec!["table 1, row 1, column 1: its line 2 holds a picture, a field, or a note mark that this change would remove; give the cell at least 2 lines, or ask the user to make this change".to_string()]
    );
    let kept = run(
        &picture,
        &[],
        &[change_to("Logo:<br>", "Company logo:<br>")],
    )
    .unwrap();
    assert!(kept.xml.contains("<w:drawing/>"));

    let grown = run(
        &cell(r#"<w:p><w:r><w:t>One</w:t></w:r></w:p><w:p><w:r><w:rPr><w:i/></w:rPr><w:t>Two</w:t></w:r></w:p>"#),
        &[],
        &[change_to("One<br>Two", "One<br>Two<br>Three")],
    )
    .unwrap();
    assert!(
        grown.xml.contains(
            r#"<w:p><w:r><w:rPr><w:i/></w:rPr><w:t xml:space="preserve">Three</w:t></w:r></w:p>"#
        ),
        "{}",
        grown.xml
    );

    let template = run(
        &cell(r#"<w:p><w:pPr><w:rPr><w:sz w:val="18"/></w:rPr></w:pPr></w:p>"#),
        &[],
        &[change_to("", "Q3<br>on track")],
    )
    .unwrap();
    assert_eq!(
        template
            .xml
            .matches(r#"<w:r><w:rPr><w:sz w:val="18"/></w:rPr>"#)
            .count(),
        2,
        "{}",
        template.xml
    );
}

/// The review's reproduction: a paragraph with a line break (an address)
/// is quoted in a refusal on one line; copied back as expect, it matches.
#[test]
fn a_paragraph_quoted_on_one_line_still_matches() {
    let body = r#"<w:p><w:r><w:t>Acme Ltd</w:t><w:br/><w:t>12 Main St</w:t></w:r></w:p>"#;
    let refused = run(body, &[], &[change(1, Some("Acme"), Op::Delete)]).unwrap_err();
    assert!(
        refused[0].contains("it holds \"Acme Ltd 12 Main St\""),
        "{refused:?}"
    );
    let done = run(
        body,
        &[],
        &[change(
            1,
            Some("Acme Ltd 12 Main St"),
            Op::Text("Acme Inc\n12 Main St".into()),
        )],
    )
    .unwrap();
    assert_eq!(texts(&done.blocks), vec!["Acme Inc\n12 Main St"]);
}

/// The third review's reproductions. A line the change leaves alone is
/// kept exactly, bold label, plain value, field and all; a line break
/// inside a paragraph (Shift-Return) stays a break in that paragraph, and
/// the next paragraph's text stays in its own look.
#[test]
fn a_cell_change_keeps_each_paragraph_as_it_lays_out_its_lines() {
    let cell = |inner: &str| format!("<w:tbl><w:tr><w:tc>{inner}</w:tc></w:tr></w:tbl>");
    let change_to = |expect: &str, text: &str| {
        change(
            1,
            Some(expect),
            Op::Cell {
                row: 1,
                col: 1,
                text: text.into(),
            },
        )
    };
    let total = r#"<w:p><w:r><w:rPr><w:b/></w:rPr><w:t xml:space="preserve">Total:</w:t></w:r><w:r><w:t xml:space="preserve"> 500 on </w:t></w:r><w:fldSimple w:instr="DATE"><w:r><w:t>9/28/2026</w:t></w:r></w:fldSimple></w:p>"#;
    let done = run(
        &cell(&format!("{total}<w:p><w:r><w:t>draft</w:t></w:r></w:p>")),
        &[],
        &[change_to(
            "Total: 500 on 9/28/2026<br>draft",
            "Total: 500 on 9/28/2026<br>final",
        )],
    )
    .unwrap();
    assert!(done.xml.contains(total), "{}", done.xml);
    assert!(
        done.xml
            .contains(r#"<w:t xml:space="preserve">final</w:t>"#)
    );

    let address = r#"<w:p><w:r><w:t>Acme</w:t><w:br/><w:t>12 Main St</w:t></w:r></w:p>"#;
    let done = run(
        &cell(&format!(
            "{address}<w:p><w:r><w:rPr><w:b/></w:rPr><w:t>Signed</w:t></w:r></w:p>"
        )),
        &[],
        &[change_to(
            "Acme<br>12 Main St<br>Signed",
            "Acme<br>12 Main St<br>Approved",
        )],
    )
    .unwrap();
    assert!(done.xml.contains(&format!("{address}<w:p><w:r><w:rPr><w:b/></w:rPr><w:t xml:space=\"preserve\">Approved</w:t></w:r></w:p>")), "{}", done.xml);
    let Block::Table(t) = &done.blocks[0] else {
        panic!()
    };
    assert_eq!(t.rows[0][0], "Acme\n12 Main St\nApproved");

    // A change to the address keeps its break a break.
    let done = run(
        &cell(address),
        &[],
        &[change_to("Acme<br>12 Main St", "Acme<br>14 Main St")],
    )
    .unwrap();
    assert!(done.xml.contains(r#"<w:t xml:space="preserve">Acme</w:t><w:br/><w:t xml:space="preserve">14 Main St</w:t>"#), "{}", done.xml);
    assert_eq!(done.xml.matches("<w:p>").count(), 1);
}

/// The third review's reproduction: a paragraph of plain text whose mark
/// carries bold and a larger size. What is inserted after it looks like
/// its text, not its mark.
#[test]
fn an_insert_takes_the_texts_look_not_the_marks() {
    let body = r#"<w:p><w:pPr><w:rPr><w:b/><w:sz w:val="28"/></w:rPr></w:pPr><w:r><w:t>Plain body text</w:t></w:r></w:p>"#;
    let done = run(
        body,
        &[],
        &[change(
            1,
            Some("Plain body text"),
            Op::Insert {
                after: true,
                paragraphs: vec!["More".into()],
                style: None,
            },
        )],
    )
    .unwrap();
    assert!(
        done.xml
            .contains(r#"<w:r><w:t xml:space="preserve">More</w:t></w:r>"#),
        "{}",
        done.xml
    );
}
