use super::*;
use crate::office::{Deadline, testkit};

const NS: &str = r#"xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships" xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main""#;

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

struct Done {
    before: Vec<(String, Vec<u8>)>,
    after: Vec<(String, Vec<u8>)>,
    slides: Vec<Slide>,
    expected: Vec<Vec<Expected>>,
}

impl Done {
    fn part(&self, name: &str) -> String {
        let bytes = &self.after.iter().find(|(n, _)| n == name).unwrap().1;
        String::from_utf8(bytes.clone()).unwrap()
    }

    /// Every part the change did not name is as it was, byte for byte.
    fn untouched_except(&self, changed: &[&str]) {
        for (name, bytes) in &self.before {
            if changed.contains(&name.as_str()) {
                continue;
            }
            let now = &self.after.iter().find(|(n, _)| n == name).unwrap().1;
            assert_eq!(now, bytes, "{name} changed");
        }
    }
}

fn edit(bytes: Vec<u8>, changes: &[Change], copies: &[Copy]) -> Result<Done, Vec<String>> {
    let dir = tempfile::TempDir::new().unwrap();
    let path = testkit::write(dir.path(), "t.pptx", &bytes);
    let mut pkg = Package::open(&path, Deadline::none()).unwrap();
    // The dry run before the card refuses exactly what the real run does.
    let dry = apply(&mut pkg, "ppt/presentation.xml", changes, copies, false);
    let done = match apply(&mut pkg, "ppt/presentation.xml", changes, copies, true) {
        Ok(done) => done,
        Err(EditError::Refused(lines)) => {
            assert!(matches!(dry, Err(EditError::Refused(ref l)) if *l == lines));
            return Err(lines);
        }
        Err(EditError::Office(e)) => panic!("{e}"),
    };
    assert!(dry.is_ok_and(|d| d.bytes.is_empty()));
    let out = testkit::write(dir.path(), "out.pptx", &done.bytes);
    let mut pkg = Package::open(&out, Deadline::none()).unwrap();
    let mut deck = Deck::open(&mut pkg, "ppt/presentation.xml").unwrap();
    let infos = deck.slides.clone();
    let slides: Vec<Slide> = infos
        .iter()
        .map(|i| deck.slide(&mut pkg, i).unwrap())
        .collect();
    let got: Vec<Vec<Expected>> = slides.iter().map(expected_of).collect();
    assert_eq!(
        got, done.expected,
        "the deck read back is not what was promised"
    );
    Ok(Done {
        before: parts_of(&bytes),
        after: parts_of(&done.bytes),
        slides,
        expected: done.expected,
    })
}

fn sp(id: u32, ph: Option<&str>, body: &str) -> String {
    let ph = ph
        .map(|t| format!(r#"<p:ph type="{t}"/>"#))
        .unwrap_or_default();
    format!(
        r#"<p:sp><p:nvSpPr><p:cNvPr id="{id}" name="S{id}"/><p:cNvSpPr/><p:nvPr>{ph}</p:nvPr></p:nvSpPr><p:spPr/>{body}</p:sp>"#
    )
}

fn body(paras: &str) -> String {
    format!("<p:txBody><a:bodyPr/><a:lstStyle/>{paras}</p:txBody>")
}

fn replace(slide: usize, shape: usize, find: &str, with: &str) -> Change {
    Change {
        slide,
        shape,
        op: Op::Replace {
            find: find.into(),
            with: with.into(),
        },
    }
}

fn rewrite(slide: usize, shape: usize, expect: &str, text: &str) -> Change {
    Change {
        slide,
        shape,
        op: Op::Rewrite {
            expect: expect.into(),
            text: text.into(),
        },
    }
}

fn texts(slide: &Slide) -> Vec<Option<String>> {
    slide.shapes.iter().map(|s| s.text()).collect()
}

#[test]
fn a_phrase_is_replaced_in_the_look_of_its_run() {
    let title = sp(
        2,
        Some("title"),
        &body(
            r#"<a:p><a:r><a:rPr lang="en-US" b="1"/><a:t>Revenue </a:t></a:r><a:r><a:rPr lang="en-US" i="1"/><a:t>up 12% this year</a:t></a:r></a:p>"#,
        ),
    );
    let other = sp(
        3,
        Some("body"),
        &body(r#"<a:p><a:r><a:t>Unchanged</a:t></a:r></a:p>"#),
    );
    let deck = testkit::pptx(&[(&format!("{title}{other}"), None, false), ("", None, false)]);
    let done = edit(deck, &[replace(1, 1, "12%", "15%")], &[]).unwrap();
    let xml = done.part("ppt/slides/slide1.xml");
    // The bold run is kept as it was; the italic one holds the new text in
    // its look.
    assert!(xml.contains(r#"<a:r><a:rPr lang="en-US" b="1"/><a:t>Revenue </a:t></a:r><a:r><a:rPr lang="en-US" i="1"/><a:t>up 15% this year</a:t></a:r>"#), "{xml}");
    assert!(xml.contains("<a:t>Unchanged</a:t>"));
    assert_eq!(
        texts(&done.slides[0])[0].as_deref(),
        Some("Revenue up 15% this year")
    );
    done.untouched_except(&["ppt/slides/slide1.xml"]);
}

#[test]
fn a_phrase_in_a_table_cell_is_replaced() {
    let table = r#"<p:graphicFrame><p:nvGraphicFramePr><p:cNvPr id="4" name="T"/><p:cNvGraphicFramePr/><p:nvPr/></p:nvGraphicFramePr><a:graphic><a:graphicData uri="http://schemas.openxmlformats.org/drawingml/2006/table"><a:tbl><a:tr><a:tc><a:txBody><a:bodyPr/><a:p><a:r><a:t>Region</a:t></a:r></a:p></a:txBody></a:tc><a:tc><a:txBody><a:bodyPr/><a:p><a:r><a:t>Sales</a:t></a:r></a:p></a:txBody></a:tc></a:tr><a:tr><a:tc><a:txBody><a:bodyPr/><a:p><a:r><a:t>North</a:t></a:r></a:p></a:txBody></a:tc><a:tc><a:txBody><a:bodyPr/><a:p><a:r><a:rPr sz="1400"/><a:t>1,200</a:t></a:r></a:p></a:txBody></a:tc></a:tr></a:tbl></a:graphicData></a:graphic></p:graphicFrame>"#;
    let deck = testkit::pptx(&[(table, None, false)]);
    let done = edit(deck, &[replace(1, 1, "1,200", "1,350")], &[]).unwrap();
    assert!(
        done.part("ppt/slides/slide1.xml")
            .contains(r#"<a:r><a:rPr sz="1400"/><a:t>1,350</a:t></a:r>"#)
    );
    let Content::Table(rows) = &done.slides[0].shapes[0].content else {
        panic!()
    };
    assert_eq!(rows[1], vec!["North".to_string(), "1,350".to_string()]);
}

#[test]
fn a_phrase_must_be_there_once_and_on_one_line() {
    let shape = sp(
        2,
        Some("body"),
        &body(r#"<a:p><a:r><a:t>up and up</a:t></a:r></a:p><a:p><a:r><a:t>Next</a:t></a:r></a:p>"#),
    );
    let deck = testkit::pptx(&[(&shape, None, false)]);
    let err = edit(
        deck,
        &[
            replace(1, 1, "down", "x"),
            replace(1, 1, "up", "x"),
            replace(1, 1, "up\nNext", "x"),
            replace(1, 2, "a", "b"),
            replace(2, 1, "a", "b"),
        ],
        &[],
    )
    .err()
    .unwrap();
    assert_eq!(
        err,
        vec![
            "there is no slide 2; the deck has 1, numbered as read_document shows them",
            "slide 1, shape 1 does not contain \"down\"; it holds \"- up and up\n- Next\"",
            "slide 1, shape 1: \"up\" appears 2 times; give more of the text so it appears once",
            "slide 1, shape 1: find is text within one paragraph; write a line break inside it as <br>, as read_document shows it",
            "slide 1 has no shape 2; it has 1, numbered as read_document shows them",
        ]
    );
}

#[test]
fn a_rewrite_keeps_each_paragraphs_look_and_level() {
    let paras = concat!(
        r#"<a:p><a:pPr lvl="0"/><a:r><a:rPr sz="2400"/><a:t>First</a:t></a:r></a:p>"#,
        r#"<a:p><a:pPr lvl="1"/><a:r><a:rPr sz="2000"/><a:t>Second</a:t></a:r></a:p>"#,
        r#"<a:p><a:pPr lvl="0"/><a:r><a:rPr sz="2400" b="1"/><a:t>Third</a:t></a:r></a:p>"#,
    );
    let shape = sp(2, Some("body"), &body(paras));
    let deck = testkit::pptx(&[(&shape, None, false)]);
    // expect as the slide's markdown shows it, bullets and all.
    let done = edit(
        deck.clone(),
        &[rewrite(
            1,
            1,
            "- First\n  - Second\n- Third",
            "- First\n  - Changed\n- Third\n- Fourth",
        )],
        &[],
    )
    .unwrap();
    let xml = done.part("ppt/slides/slide1.xml");
    assert!(xml.contains(r#"<a:p><a:pPr lvl="0"/><a:r><a:rPr sz="2400"/><a:t>First</a:t></a:r></a:p><a:p><a:pPr lvl="1"/><a:r><a:rPr sz="2000"/><a:t>Changed</a:t></a:r></a:p><a:p><a:pPr lvl="0"/><a:r><a:rPr sz="2400" b="1"/><a:t>Third</a:t></a:r></a:p><a:p><a:pPr lvl="0"/><a:r><a:rPr sz="2400" b="1"/><a:t>Fourth</a:t></a:r></a:p>"#), "{xml}");

    // Fewer lines: the paragraphs left over go; blank lines are dropped.
    let done = edit(
        deck,
        &[rewrite(1, 1, "First Second Third", "Only\n\n")],
        &[],
    )
    .unwrap();
    let Content::Text(Some(lines)) = &done.slides[0].shapes[0].content else {
        panic!()
    };
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0].text, "Only");
}

#[test]
fn an_empty_placeholder_takes_text_in_its_own_look() {
    let empty = sp(
        2,
        Some("body"),
        &body(r#"<a:p><a:endParaRPr lang="en-US" sz="1800"/></a:p>"#),
    );
    let bare = sp(3, Some("body"), "");
    let deck = testkit::pptx(&[(&format!("{empty}{bare}"), None, false)]);
    let done = edit(
        deck,
        &[
            rewrite(1, 1, "", "Filled"),
            rewrite(1, 2, "", "Also\nfilled"),
        ],
        &[],
    )
    .unwrap();
    let xml = done.part("ppt/slides/slide1.xml");
    assert!(
        xml.contains(r#"<a:p><a:r><a:rPr lang="en-US" sz="1800"/><a:t>Filled</a:t></a:r></a:p>"#),
        "{xml}"
    );
    assert_eq!(
        texts(&done.slides[0]),
        vec![Some("Filled".to_string()), Some("Also\nfilled".to_string())]
    );
}

#[test]
fn what_holds_no_text_or_does_not_match_is_refused() {
    let title = sp(
        2,
        Some("title"),
        &body(r#"<a:p><a:r><a:t>Title</a:t></a:r></a:p>"#),
    );
    let pic =
        r#"<p:pic><p:nvPicPr><p:cNvPr id="5" name="P"/><p:cNvPicPr/><p:nvPr/></p:nvPicPr></p:pic>"#;
    let num = sp(
        6,
        None,
        &body(
            r#"<a:p><a:r><a:t>Page </a:t></a:r><a:fld id="{1}" type="slidenum"><a:t>3</a:t></a:fld></a:p>"#,
        ),
    );
    let table = r#"<p:graphicFrame><a:graphic><a:graphicData uri="http://schemas.openxmlformats.org/drawingml/2006/table"><a:tbl><a:tr><a:tc><a:txBody><a:p><a:r><a:t>A</a:t></a:r></a:p></a:txBody></a:tc></a:tr></a:tbl></a:graphicData></a:graphic></p:graphicFrame>"#;
    let deck = testkit::pptx(&[(&format!("{title}{pic}{num}{table}"), None, false)]);
    let err = edit(
        deck,
        &[
            rewrite(1, 1, "Another title", "New"),
            rewrite(1, 2, "", "x"),
            rewrite(1, 4, "A", "B"),
            rewrite(1, 1, "Title", "Once"),
            replace(1, 1, "Title", "Twice"),
        ],
        &[],
    )
    .err()
    .unwrap();
    assert_eq!(
        err,
        vec![
            "slide 1, shape 1 does not hold what was expected; it holds \"Title\". Read the deck again: it may have changed.",
            "slide 1, shape 2 is a picture, which holds no text to change",
            "slide 1, shape 4 is a table: change a cell's text with replace, giving the cell's text as find",
            "slide 1, shape 1 is changed twice in this call",
        ]
    );
    let deck = testkit::pptx(&[(&format!("{title}{pic}{num}{table}"), None, false)]);
    assert_eq!(
        edit(deck, &[replace(1, 3, "3", "4")], &[]).err().unwrap(),
        vec![
            "slide 1, shape 3: the text to change is a field (such as a slide number or a date), which the presentation program fills in itself; leave it, or ask the user to change it"
        ]
    );
}

#[test]
fn a_copied_slide_takes_its_place_with_new_text_and_leaves_its_notes() {
    let slide = |t: &str| {
        format!(
            "{}{}",
            sp(
                2,
                Some("title"),
                &body(&format!("<a:p><a:r><a:t>{t}</a:t></a:r></a:p>"))
            ),
            sp(
                3,
                Some("body"),
                &body(r#"<a:p><a:r><a:rPr b="1"/><a:t>Point</a:t></a:r></a:p>"#)
            )
        )
    };
    let notes = sp(
        3,
        Some("body"),
        &body("<a:p><a:r><a:t>Say it</a:t></a:r></a:p>"),
    );
    let deck = testkit::pptx(&[
        (&slide("One"), Some(&notes), false),
        (&slide("Two"), None, false),
        (&slide("Three"), None, false),
    ]);
    let done = edit(
        deck,
        &[replace(2, 2, "Point", "Changed")],
        &[
            Copy {
                slide: 1,
                expect: "One".into(),
                after: 2,
                texts: vec![(1, "One, again".into()), (2, "New point".into())],
            },
            Copy {
                slide: 3,
                expect: "Three".into(),
                after: 3,
                texts: vec![],
            },
        ],
    )
    .unwrap();
    let titles: Vec<Option<String>> = done.slides.iter().map(|s| s.title.clone()).collect();
    assert_eq!(
        titles,
        ["One", "Two", "One, again", "Three", "Three"].map(|t| Some(t.to_string()))
    );
    // The copy keeps the look of the slide it came from, not its notes.
    assert!(
        done.part("ppt/slides/slide4.xml")
            .contains(r#"<a:r><a:rPr b="1"/><a:t>New point</a:t></a:r>"#)
    );
    assert_eq!(done.slides[2].notes, None);
    assert_eq!(done.slides[0].notes.as_deref(), Some("Say it"));
    assert_eq!(texts(&done.slides[1])[1].as_deref(), Some("Changed"));
    let pres = done.part("ppt/presentation.xml");
    assert!(pres.contains(r#"<p:sldId id="257" r:id="rId2"/><p:sldId id="259" r:id="rId4"/><p:sldId id="258" r:id="rId3"/><p:sldId id="260" r:id="rId5"/>"#), "{pres}");
    assert!(done.part("[Content_Types].xml").contains(r#"<Override PartName="/ppt/slides/slide4.xml" ContentType="application/vnd.openxmlformats-officedocument.presentationml.slide+xml"/>"#));
    assert!(
        !done
            .part("ppt/slides/_rels/slide4.xml.rels")
            .contains("notesSlide")
    );
    done.untouched_except(&[
        "ppt/slides/slide2.xml",
        "ppt/presentation.xml",
        "ppt/_rels/presentation.xml.rels",
        "[Content_Types].xml",
    ]);
    assert_eq!(done.expected.len(), 5);
}

#[test]
fn a_slide_with_a_chart_is_not_copied_and_a_title_must_match() {
    let chart = r#"<p:graphicFrame><a:graphic><a:graphicData uri="http://schemas.openxmlformats.org/drawingml/2006/chart"><c:chart xmlns:c="http://schemas.openxmlformats.org/drawingml/2006/chart" r:id="rId3"/></a:graphicData></a:graphic></p:graphicFrame>"#;
    let rels = r#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId3" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/chart" Target="../charts/chart1.xml"/></Relationships>"#;
    let deck = testkit::pptx(&[(chart, None, false), ("", None, false)]);
    let mut parts = parts_of(&deck);
    parts.push((
        "ppt/slides/_rels/slide1.xml.rels".into(),
        rels.as_bytes().to_vec(),
    ));
    let refs: Vec<(&str, &[u8])> = parts
        .iter()
        .map(|(n, b)| (n.as_str(), b.as_slice()))
        .collect();
    let deck = testkit::package_bytes(&refs);
    let err = edit(
        deck,
        &[],
        &[
            Copy {
                slide: 1,
                expect: "".into(),
                after: 1,
                texts: vec![],
            },
            Copy {
                slide: 2,
                expect: "Wrong".into(),
                after: 9,
                texts: vec![],
            },
        ],
    )
    .err()
    .unwrap();
    assert_eq!(
        err,
        vec![
            "duplicate 1: slide 1 holds a chart, which a copy cannot share with it; ask the user to duplicate the slide in their presentation program",
            "duplicate 2: after is a slide number from 1 to 2; the copy goes after that slide",
        ]
    );
}

#[test]
fn a_deck_that_asks_for_a_password_to_change_is_refused() {
    let deck = testkit::pptx(&[("", None, false)]);
    let mut parts = parts_of(&deck);
    for (name, bytes) in &mut parts {
        if name == "ppt/presentation.xml" {
            *bytes = format!(
                r#"<?xml version="1.0"?><p:presentation {NS}><p:sldIdLst><p:sldId id="256" r:id="rId1"/></p:sldIdLst><p:modifyVerifier cryptProviderType="rsaAES" hashData="x"/></p:presentation>"#
            )
            .into_bytes();
        }
    }
    let refs: Vec<(&str, &[u8])> = parts
        .iter()
        .map(|(n, b)| (n.as_str(), b.as_slice()))
        .collect();
    let err = edit(
        testkit::package_bytes(&refs),
        &[rewrite(1, 1, "", "x")],
        &[],
    )
    .err()
    .unwrap();
    assert_eq!(
        err,
        vec![
            "This deck asks for a password to change it. Ask the user to remove the password in their presentation program first, then try again."
        ]
    );
}

/// The review's reproductions: a replace whose phrase holds a tab or two
/// spaces, or appears once in a paragraph but also across two, lands as
/// asked and passes the read-back.
#[test]
fn a_replace_is_held_to_the_paragraph_it_changed() {
    let shape = |paras: &str| sp(2, Some("body"), &body(paras));
    let tabbed = shape("<a:p><a:r><a:t>Name\tRole</a:t></a:r></a:p>");
    let done = edit(
        testkit::pptx(&[(&tabbed, None, false)]),
        &[replace(1, 1, "Name\tRole", "Name\tTitle")],
        &[],
    )
    .unwrap();
    assert_eq!(texts(&done.slides[0])[0].as_deref(), Some("Name\tTitle"));

    let spaced = shape("<a:p><a:r><a:t>Done.  Next steps</a:t></a:r></a:p>");
    let done = edit(
        testkit::pptx(&[(&spaced, None, false)]),
        &[replace(1, 1, "Done.  Next", "Done.  Later")],
        &[],
    )
    .unwrap();
    assert_eq!(
        texts(&done.slides[0])[0].as_deref(),
        Some("Done.  Later steps")
    );

    let three = shape(
        "<a:p><a:r><a:t>alpha a</a:t></a:r></a:p><a:p><a:r><a:t>b beta</a:t></a:r></a:p><a:p><a:r><a:t>x a b y</a:t></a:r></a:p>",
    );
    let done = edit(
        testkit::pptx(&[(&three, None, false)]),
        &[replace(1, 1, "a b", "A B")],
        &[],
    )
    .unwrap();
    assert_eq!(
        texts(&done.slides[0])[0].as_deref(),
        Some("alpha a\nb beta\nx A B y")
    );
}

/// The review's reproduction: a phrase across a soft line break is refused
/// with the reason, not with a quote that seems to hold it.
#[test]
fn a_phrase_across_a_line_break_is_refused_with_the_reason() {
    let title = sp(
        2,
        Some("title"),
        &body("<a:p><a:r><a:t>Quarterly</a:t></a:r><a:br/><a:r><a:t>Review</a:t></a:r></a:p>"),
    );
    let err = edit(
        testkit::pptx(&[(&title, None, false)]),
        &[replace(1, 1, "Quarterly Review", "Annual Review")],
        &[],
    )
    .err()
    .unwrap();
    assert_eq!(
        err,
        vec![
            "slide 1, shape 1: \"Quarterly Review\" runs across a line break, which read_document shows as <br>; write the break as <br> in find"
        ]
    );
}

/// The review's reproduction: rewriting a paragraph whose first words are
/// a link does not make the new text a link; a phrase replaced inside a
/// link stays linked.
#[test]
fn rewritten_text_is_not_the_link_its_first_words_were() {
    let para = r#"<a:p><a:r><a:rPr lang="en-US"><a:hlinkClick r:id="rId5"/></a:rPr><a:t>Our site</a:t></a:r><a:r><a:rPr lang="en-US"/><a:t> has the details</a:t></a:r></a:p>"#;
    let shape = sp(2, Some("body"), &body(para));
    let done = edit(
        testkit::pptx(&[(&shape, None, false)]),
        &[rewrite(
            1,
            1,
            "Our site has the details",
            "Call us for the details\nSecond line",
        )],
        &[],
    )
    .unwrap();
    let xml = done.part("ppt/slides/slide1.xml");
    assert!(!xml.contains("hlinkClick"), "{xml}");
    assert!(
        xml.contains(
            r#"<a:r><a:rPr lang="en-US"></a:rPr><a:t>Call us for</a:t></a:r><a:r><a:rPr lang="en-US"/><a:t> the details</a:t></a:r>"#
        ),
        "{xml}"
    );

    let done = edit(
        testkit::pptx(&[(&shape, None, false)]),
        &[replace(1, 1, "Our site", "Our website")],
        &[],
    )
    .unwrap();
    assert!(done.part("ppt/slides/slide1.xml").contains(
        r#"<a:rPr lang="en-US"><a:hlinkClick r:id="rId5"/></a:rPr><a:t>Our website</a:t>"#
    ));
}

/// The review's reproduction: a line added in the middle of a nested list
/// takes the look of its own level, and the lines after it keep theirs.
#[test]
fn a_line_added_mid_list_takes_its_own_levels_look() {
    let paras = concat!(
        r#"<a:p><a:pPr marL="342900"/><a:r><a:rPr sz="2400"/><a:t>A</a:t></a:r></a:p>"#,
        r#"<a:p><a:pPr lvl="1" marL="685800"/><a:r><a:rPr sz="2000"/><a:t>B</a:t></a:r></a:p>"#,
        r#"<a:p><a:pPr marL="342900"/><a:r><a:rPr sz="2400" b="1"/><a:t>C</a:t></a:r></a:p>"#,
    );
    let shape = sp(2, Some("body"), &body(paras));
    let done = edit(
        testkit::pptx(&[(&shape, None, false)]),
        &[rewrite(1, 1, "A B C", "- A\n- New\n  - B\n- C\n    - Deep")],
        &[],
    )
    .unwrap();
    let xml = done.part("ppt/slides/slide1.xml");
    assert!(
        xml.contains(concat!(
            r#"<a:p><a:pPr marL="342900"/><a:r><a:rPr sz="2400"/><a:t>A</a:t></a:r></a:p>"#,
            r#"<a:p><a:pPr marL="342900"/><a:r><a:rPr sz="2400"/><a:t>New</a:t></a:r></a:p>"#,
            r#"<a:p><a:pPr lvl="1" marL="685800"/><a:r><a:rPr sz="2000"/><a:t>B</a:t></a:r></a:p>"#,
            r#"<a:p><a:pPr marL="342900"/><a:r><a:rPr sz="2400" b="1"/><a:t>C</a:t></a:r></a:p>"#,
            r#"<a:p><a:pPr lvl="2"/><a:r><a:rPr sz="2400" b="1"/><a:t>Deep</a:t></a:r></a:p>"#,
        )),
        "{xml}"
    );
    let Content::Text(Some(lines)) = &done.slides[0].shapes[0].content else {
        panic!()
    };
    assert_eq!(
        lines
            .iter()
            .map(|l| (l.level, l.text.as_str()))
            .collect::<Vec<_>>(),
        vec![(0, "A"), (0, "New"), (1, "B"), (0, "C"), (2, "Deep")]
    );
}

/// The review's reproduction: a copy of a slide changed in the same call
/// shows the change.
#[test]
fn a_copy_takes_the_changes_made_in_the_same_call() {
    let slide = format!(
        "{}{}",
        sp(
            2,
            Some("title"),
            &body("<a:p><a:r><a:t>Plan</a:t></a:r></a:p>")
        ),
        sp(
            3,
            Some("body"),
            &body("<a:p><a:r><a:t>2025 plan</a:t></a:r></a:p>")
        )
    );
    let done = edit(
        testkit::pptx(&[(&slide, None, false)]),
        &[rewrite(1, 2, "2025 plan", "2026 plan")],
        &[Copy {
            slide: 1,
            expect: "Plan".into(),
            after: 1,
            texts: vec![],
        }],
    )
    .unwrap();
    assert_eq!(texts(&done.slides[0])[1].as_deref(), Some("2026 plan"));
    assert_eq!(texts(&done.slides[1])[1].as_deref(), Some("2026 plan"));
}

/// Parts of a one-slide deck with `slide` as its first slide's whole XML,
/// `rels` its relationships, and `pres` its presentation part.
fn deck_with(slide: &str, rels: &str, pres: Option<&str>) -> Vec<u8> {
    let mut parts = parts_of(&testkit::pptx(&[("", None, false), ("", None, false)]));
    for (name, bytes) in &mut parts {
        if name == "ppt/slides/slide1.xml" {
            *bytes = slide.as_bytes().to_vec();
        }
        if let (true, Some(pres)) = (name == "ppt/presentation.xml", pres) {
            *bytes = pres.as_bytes().to_vec();
        }
    }
    parts.push((
        "ppt/slides/_rels/slide1.xml.rels".into(),
        rels.as_bytes().to_vec(),
    ));
    let refs: Vec<(&str, &[u8])> = parts
        .iter()
        .map(|(n, b)| (n.as_str(), b.as_slice()))
        .collect();
    testkit::package_bytes(&refs)
}

/// The review's reproduction: a slide with a modern comment is copied
/// without the comment and without the link to it.
#[test]
fn a_copied_slide_leaves_its_comments_and_their_link() {
    let slide = format!(
        r#"<?xml version="1.0"?><p:sld {NS}><p:cSld><p:spTree>{}</p:spTree></p:cSld><p:clrMapOvr><a:masterClrMapping/></p:clrMapOvr><p:extLst><p:ext uri="{{6950BFC3-D8DA-4A85-94F7-54DA5524770B}}"><p188:commentRel xmlns:p188="http://schemas.microsoft.com/office/powerpoint/2018/8/main" r:id="rId3"/></p:ext></p:extLst></p:sld>"#,
        sp(
            2,
            Some("title"),
            &body("<a:p><a:r><a:t>Reviewed</a:t></a:r></a:p>")
        )
    );
    let rels = r#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId3" Type="http://schemas.microsoft.com/office/2018/10/relationships/comments" Target="../comments/modernComment_100.xml"/></Relationships>"#;
    let done = edit(
        deck_with(&slide, rels, None),
        &[],
        &[Copy {
            slide: 1,
            expect: "Reviewed".into(),
            after: 1,
            texts: vec![],
        }],
    )
    .unwrap();
    let copy = done.part("ppt/slides/slide3.xml");
    assert!(!copy.contains("commentRel"), "{copy}");
    assert!(copy.contains("<p:extLst></p:extLst>"), "{copy}");
    assert!(
        !done
            .part("ppt/slides/_rels/slide3.xml.rels")
            .contains("comments")
    );
    assert!(done.part("ppt/slides/slide1.xml").contains("commentRel"));
}

/// The review's reproduction: in a deck with sections, a copy joins the
/// section of the slide it goes after.
#[test]
fn a_copy_joins_the_section_of_the_slide_it_follows() {
    let slide = format!(
        r#"<?xml version="1.0"?><p:sld {NS}><p:cSld><p:spTree>{}</p:spTree></p:cSld></p:sld>"#,
        sp(
            2,
            Some("title"),
            &body("<a:p><a:r><a:t>Intro</a:t></a:r></a:p>")
        )
    );
    let rels = r#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"></Relationships>"#;
    let pres = format!(
        r#"<?xml version="1.0"?><p:presentation {NS}><p:sldIdLst><p:sldId id="256" r:id="rId1"/><p:sldId id="257" r:id="rId2"/></p:sldIdLst><p:extLst><p:ext uri="{{521415D9-36F7-43E2-AB2F-B90AF26B5E84}}"><p14:sectionLst xmlns:p14="http://schemas.microsoft.com/office/powerpoint/2010/main"><p14:section name="Intro" id="{{A}}"><p14:sldIdLst><p14:sldId id="256"/></p14:sldIdLst></p14:section><p14:section name="Rest" id="{{B}}"><p14:sldIdLst><p14:sldId id="257"/></p14:sldIdLst></p14:section></p14:sectionLst></p:ext></p:extLst></p:presentation>"#
    );
    let done = edit(
        deck_with(&slide, rels, Some(&pres)),
        &[],
        &[Copy {
            slide: 1,
            expect: "Intro".into(),
            after: 1,
            texts: vec![],
        }],
    )
    .unwrap();
    let pres = done.part("ppt/presentation.xml");
    assert!(
        pres.contains(r#"<p14:section name="Intro" id="{A}"><p14:sldIdLst><p14:sldId id="256"/><p14:sldId id="258"/></p14:sldIdLst></p14:section>"#),
        "{pres}"
    );
    assert!(pres.contains(r#"<p:sldId id="256" r:id="rId1"/><p:sldId id="258" r:id="rId3"/><p:sldId id="257" r:id="rId2"/>"#), "{pres}");
}

/// The second review's reproduction: a line the model echoes with plain
/// typography and no trailing space is the same line, kept with its bold
/// word and its curly apostrophe.
#[test]
fn a_line_echoed_loosely_is_kept_as_it_is() {
    let first = r#"<a:p><a:r><a:t>We’re on </a:t></a:r><a:r><a:rPr b="1"/><a:t>track</a:t></a:r><a:r><a:t> </a:t></a:r></a:p>"#;
    let second = r#"<a:p><a:r><a:t>See the </a:t></a:r><a:r><a:rPr><a:hlinkClick r:id="rId5"/></a:rPr><a:t>plan</a:t></a:r></a:p>"#;
    let shape = sp(2, Some("body"), &body(&format!("{first}{second}")));
    let done = edit(
        testkit::pptx(&[(&shape, None, false)]),
        &[rewrite(
            1,
            1,
            "- We're on track\n- See the plan",
            "- We're on track\n- See the new plan",
        )],
        &[],
    )
    .unwrap();
    assert!(done.part("ppt/slides/slide1.xml").contains(first));
}

/// The second review's reproduction: a bullet with a line break inside it
/// is one bullet in the text as read_document shows it, and the bullets
/// after it keep their own text and look.
#[test]
fn a_bullet_with_a_line_break_stays_one_bullet() {
    let p1 = "<a:p><a:r><a:t>Revenue</a:t></a:r><a:br/><a:r><a:t>up 12%</a:t></a:r></a:p>";
    let p2 = r#"<a:p><a:r><a:t>Costs </a:t></a:r><a:r><a:rPr b="1"/><a:t>flat</a:t></a:r></a:p>"#;
    let p3 = "<a:p><a:r><a:t>Hiring paused</a:t></a:r></a:p>";
    let shape = sp(2, Some("body"), &body(&format!("{p1}{p2}{p3}")));
    let deck = testkit::pptx(&[(&shape, None, false)]);
    let shown = {
        let dir = tempfile::TempDir::new().unwrap();
        let path = testkit::write(dir.path(), "s.pptx", &deck);
        let mut pkg = Package::open(&path, Deadline::none()).unwrap();
        let mut d = Deck::open(&mut pkg, "ppt/presentation.xml").unwrap();
        let s = d.slide(&mut pkg, &d.slides[0].clone()).unwrap();
        s.shapes[0].shown().unwrap()
    };
    assert_eq!(shown, "- Revenue<br>up 12%\n- Costs flat\n- Hiring paused");
    let done = edit(
        deck,
        &[rewrite(
            1,
            1,
            &shown,
            "- Revenue<br>up 12%\n- Costs flat\n- Hiring resumed",
        )],
        &[],
    )
    .unwrap();
    let xml = done.part("ppt/slides/slide1.xml");
    assert!(xml.contains(&format!("{p1}{p2}")), "{xml}");
    assert!(xml.contains("<a:t>Hiring resumed</a:t>"), "{xml}");
}

/// The second review's reproductions: a text box shows no levels, so its
/// lines are taken back paragraph by paragraph as they lie now, sub-levels
/// and leading spaces kept; a two-line title keeps its line break.
#[test]
fn a_text_box_and_a_title_keep_their_layout_in_a_rewrite() {
    let text_box = format!(
        r#"<p:sp><p:nvSpPr><p:cNvPr id="4" name="Box"/><p:cNvSpPr txBox="1"/><p:nvPr/></p:nvSpPr><p:spPr/>{}</p:sp>"#,
        body(concat!(
            r#"<a:p><a:r><a:t>Agenda</a:t></a:r></a:p>"#,
            r#"<a:p><a:pPr lvl="1"/><a:r><a:rPr sz="1400"/><a:t>Point one</a:t></a:r></a:p>"#,
            r#"<a:p><a:r><a:t>  Note</a:t></a:r></a:p>"#,
        ))
    );
    let title = sp(
        2,
        Some("title"),
        &body("<a:p><a:r><a:t>Quarterly</a:t></a:r><a:br/><a:r><a:t>Review</a:t></a:r></a:p>"),
    );
    let deck = testkit::pptx(&[(&format!("{title}{text_box}"), None, false)]);
    let done = edit(
        deck,
        &[
            rewrite(1, 1, "Quarterly<br>Review", "Annual<br>Review"),
            rewrite(
                1,
                2,
                "Agenda\nPoint one\n  Note",
                "Agenda\nPoint one\n  Note\nPoint two",
            ),
        ],
        &[],
    )
    .unwrap();
    let xml = done.part("ppt/slides/slide1.xml");
    assert!(
        xml.contains("<a:r><a:t>Annual</a:t></a:r><a:br/><a:r><a:t>Review</a:t></a:r>"),
        "{xml}"
    );
    assert!(
        xml.contains(concat!(
            r#"<a:p><a:pPr lvl="1"/><a:r><a:rPr sz="1400"/><a:t>Point one</a:t></a:r></a:p>"#,
            r#"<a:p><a:r><a:t>  Note</a:t></a:r></a:p>"#,
            r#"<a:p><a:r><a:t>Point two</a:t></a:r></a:p>"#,
        )),
        "{xml}"
    );
}

/// The second review's reproduction: a slide that links to another slide
/// is copied with its link; add-in data is refused in plain words.
#[test]
fn a_copy_keeps_links_to_slides_and_refuses_add_in_data() {
    let slide = format!(
        r#"<?xml version="1.0"?><p:sld {NS}><p:cSld><p:spTree>{}</p:spTree></p:cSld></p:sld>"#,
        sp(
            2,
            Some("title"),
            &body("<a:p><a:r><a:t>Agenda</a:t></a:r></a:p>")
        )
    );
    let linked = r#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId4" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/slide" Target="slide2.xml"/></Relationships>"#;
    let copy = Copy {
        slide: 1,
        expect: "Agenda".into(),
        after: 2,
        texts: vec![],
    };
    let done = edit(
        deck_with(&slide, linked, None),
        &[],
        std::slice::from_ref(&copy),
    )
    .unwrap();
    assert!(
        done.part("ppt/slides/_rels/slide3.xml.rels")
            .contains(r#"Target="slide2.xml""#)
    );
    let tagged = r#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId4" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/tags" Target="../tags/tag1.xml"/></Relationships>"#;
    assert_eq!(
        edit(deck_with(&slide, tagged, None), &[], &[copy])
            .err()
            .unwrap(),
        vec![
            "duplicate 1: slide 1 holds data an add-in keeps with it, which a copy cannot share with it; ask the user to duplicate the slide in their presentation program"
        ]
    );
}

/// The live run's case: the last bullet holds a line break; asked to read
/// Hiring resumed, the whole bullet does, both of its lines replaced, and
/// the bullets before it are kept exactly.
#[test]
fn a_bullet_shown_with_its_line_break_is_replaced_whole() {
    let kept = r#"<a:p><a:r><a:rPr b="1"/><a:t>Momentum</a:t></a:r><a:r><a:t>: Revenue up</a:t></a:r></a:p>"#;
    let last = "<a:p><a:r><a:t>Forecast confidence improved</a:t></a:r><a:br/><a:r><a:t>Incent forward deployed engineers</a:t></a:r></a:p>";
    let shape = sp(2, Some("body"), &body(&format!("{kept}{last}")));
    let shown = "- Momentum: Revenue up\n- Forecast confidence improved<br>Incent forward deployed engineers";
    let done = edit(
        testkit::pptx(&[(&shape, None, false)]),
        &[rewrite(
            1,
            1,
            shown,
            "- Momentum: Revenue up\n- Hiring resumed",
        )],
        &[],
    )
    .unwrap();
    let xml = done.part("ppt/slides/slide1.xml");
    assert!(xml.contains(kept), "{xml}");
    assert!(!xml.contains("Incent"), "{xml}");
    assert_eq!(
        texts(&done.slides[0])[0].as_deref(),
        Some("Momentum: Revenue up\nHiring resumed")
    );
}

/// A changed line rebuilds only the part that differs: the line break and
/// the bold words it keeps are kept exactly.
#[test]
fn a_changed_line_keeps_the_part_it_does_not_change() {
    let para = r#"<a:p><a:r><a:t>Forecast confidence improved</a:t></a:r><a:br/><a:r><a:rPr b="1"/><a:t>Incent</a:t></a:r><a:r><a:t> forward deployed engineers</a:t></a:r></a:p>"#;
    let shape = sp(2, Some("body"), &body(para));
    let done = edit(
        testkit::pptx(&[(&shape, None, false)]),
        &[rewrite(
            1,
            1,
            "- Forecast confidence improved<br>Incent forward deployed engineers",
            "- Hiring resumed<br>Incent forward deployed engineers",
        )],
        &[],
    )
    .unwrap();
    let xml = done.part("ppt/slides/slide1.xml");
    assert!(
        xml.contains(r#"<a:r><a:t>Hiring resumed</a:t></a:r><a:br/><a:r><a:rPr b="1"/><a:t>Incent</a:t></a:r><a:r><a:t> forward deployed engineers</a:t></a:r>"#),
        "{xml}"
    );
}

/// A bullet added in the middle leaves the bullets after it exactly as
/// they were, bold words and all.
#[test]
fn an_added_bullet_leaves_the_ones_after_it_alone() {
    let a = "<a:p><a:r><a:t>Revenue up</a:t></a:r></a:p>";
    let b = r#"<a:p><a:r><a:t>Costs </a:t></a:r><a:r><a:rPr b="1"/><a:t>flat</a:t></a:r></a:p>"#;
    let c = r#"<a:p><a:r><a:t>Hiring </a:t></a:r><a:r><a:rPr i="1"/><a:t>paused</a:t></a:r></a:p>"#;
    let shape = sp(2, Some("body"), &body(&format!("{a}{b}{c}")));
    let done = edit(
        testkit::pptx(&[(&shape, None, false)]),
        &[rewrite(
            1,
            1,
            "- Revenue up\n- Costs flat\n- Hiring paused",
            "- Revenue up\n- Margins held\n- Costs flat\n- Hiring paused",
        )],
        &[],
    )
    .unwrap();
    let xml = done.part("ppt/slides/slide1.xml");
    assert!(
        xml.contains(&format!(
            "{a}<a:p><a:r><a:t>Margins held</a:t></a:r></a:p>{b}{c}"
        )),
        "{xml}"
    );
}

/// The live check as it was meant: a bullet added after a bullet holding
/// a Shift-Return line leaves that bullet whole, both lines in it, and the
/// new bullet comes after it with no line of its own taken.
#[test]
fn a_bullet_added_after_a_two_line_bullet_leaves_it_whole() {
    let first = r#"<a:p><a:r><a:t>Customer </a:t></a:r><a:r><a:rPr b="1"/><a:t>retention</a:t></a:r><a:r><a:t> improved</a:t></a:r></a:p>"#;
    let two_lines = "<a:p><a:r><a:t>Forecast confidence improved</a:t></a:r><a:br/><a:r><a:t>Incent forward deployed engineers</a:t></a:r></a:p>";
    let shape = sp(2, Some("body"), &body(&format!("{first}{two_lines}")));
    let shown = "- Customer retention improved\n- Forecast confidence improved<br>Incent forward deployed engineers";
    let done = edit(
        testkit::pptx(&[(&shape, None, false)]),
        &[rewrite(1, 1, shown, &format!("{shown}\n- Hiring resumed"))],
        &[],
    )
    .unwrap();
    let xml = done.part("ppt/slides/slide1.xml");
    assert!(
        xml.contains(&format!(
            "{first}{two_lines}<a:p><a:r><a:t>Hiring resumed</a:t></a:r></a:p>"
        )),
        "{xml}"
    );
    assert_eq!(
        texts(&done.slides[0])[0].as_deref(),
        Some(
            "Customer retention improved\nForecast confidence improved\nIncent forward deployed engineers\nHiring resumed"
        )
    );
}

/// The live run's calls, as the model sent them. The first rewrite quotes
/// the shape as read_document showed it, without its bullet marks and with
/// a line break's <br>, trailing one included: it matches, the two-line
/// bullet stays whole, and the new bullet comes after it.
#[test]
fn the_shape_as_shown_is_the_shape_as_taken() {
    let lines = [
        "Momentum: Revenue reached a new quarterly high",
        "Next-quarter focus: convert demand into durable growth",
    ];
    let two = "<a:p><a:r><a:t>Forecast confidence improved</a:t></a:r><a:br/><a:r><a:t>Incent forward deployed engineers</a:t></a:r><a:br/></a:p>";
    let paras: String = lines
        .iter()
        .map(|l| format!("<a:p><a:r><a:t>{l}</a:t></a:r></a:p>"))
        .collect();
    let shape = sp(2, Some("body"), &body(&format!("{paras}{two}")));
    let deck = testkit::pptx(&[(&shape, None, false)]);
    let expect = "Momentum: Revenue reached a new quarterly high\nNext-quarter focus: convert demand into durable growth\nForecast confidence improved<br>Incent forward deployed engineers<br>";
    let text = "- Momentum: Revenue reached a new quarterly high\n- Next-quarter focus: convert demand into durable growth\n- Forecast confidence improved<br>Incent forward deployed engineers<br>\n- Hiring resumed";
    let done = edit(deck.clone(), &[rewrite(1, 1, expect, text)], &[]).unwrap();
    let xml = done.part("ppt/slides/slide1.xml");
    assert!(
        xml.contains(&format!(
            "{paras}{two}<a:p><a:r><a:t>Hiring resumed</a:t></a:r></a:p>"
        )),
        "{xml}"
    );

    // A line break in find and replace is <br>, as shown.
    let done = edit(
        deck.clone(),
        &[replace(1, 1, "improved<br>Incent", "improved<br>Hire")],
        &[],
    )
    .unwrap();
    assert!(done
        .part("ppt/slides/slide1.xml")
        .contains("<a:t>Forecast confidence improved</a:t></a:r><a:br/><a:r><a:t>Hire forward deployed engineers</a:t>"));

    // A new line in replace would have made a line break, never a bullet:
    // it is refused with the way to add one; a refusal quotes the shape as
    // read_document shows it.
    let err = edit(
        deck,
        &[
            replace(
                1,
                1,
                "Forecast confidence improved",
                "Forecast confidence improved\nHiring resumed",
            ),
            replace(1, 1, "Hiring paused", "Hiring resumed"),
        ],
        &[],
    )
    .err()
    .unwrap();
    assert_eq!(
        err,
        vec![
            "slide 1, shape 1: replace changes text within one paragraph, so its new text cannot start a new bullet or line; rewrite the shape to add one, or write <br> for a line break inside the paragraph",
            "slide 1, shape 1 does not contain \"Hiring paused\"; it holds \"- Momentum: Revenue reached a new quarterly high\n- Next-quarter focus: convert demand into durable growth\n- Forecast confidence improved<br>Incent forward deployed engineers<br>\"",
        ]
    );
}

/// The third high review's probes, one for each finding fixed.
mod third_review {
    use super::*;

    fn one_shape(paras: &str) -> Vec<u8> {
        testkit::pptx(&[(&sp(2, Some("body"), &body(paras)), None, false)])
    }

    /// A plain apostrophe written for the file's curly one is the same
    /// character: the change is only where the words differ, so the bold
    /// word and the curly apostrophe stay.
    #[test]
    fn typography_does_not_widen_a_change() {
        let para = r#"<a:p><a:r><a:t>We’re </a:t></a:r><a:r><a:rPr b="1"/><a:t>growing</a:t></a:r><a:r><a:t> fast</a:t></a:r></a:p>"#;
        let done = edit(
            one_shape(para),
            &[rewrite(1, 1, "We’re growing fast", "We're growing faster")],
            &[],
        )
        .unwrap();
        let xml = done.part("ppt/slides/slide1.xml");
        assert!(
            xml.contains(r#"<a:r><a:t>We’re </a:t></a:r><a:r><a:rPr b="1"/><a:t>growing</a:t></a:r><a:r><a:t> faster</a:t></a:r>"#),
            "{xml}"
        );
    }

    /// A title's line break is shown as <br>, heading and index alike, and
    /// a rewrite copied from it keeps the break.
    #[test]
    fn a_title_shows_its_line_break_and_keeps_it() {
        let title = sp(
            2,
            Some("title"),
            &body(
                "<a:p><a:r><a:t>Quarterly Results</a:t></a:r><a:br/><a:r><a:t>2026</a:t></a:r></a:p>",
            ),
        );
        let deck = testkit::pptx(&[(&title, None, false)]);
        let dir = tempfile::TempDir::new().unwrap();
        let path = testkit::write(dir.path(), "s.pptx", &deck);
        let mut pkg = Package::open(&path, Deadline::none()).unwrap();
        let mut d = Deck::open(&mut pkg, "ppt/presentation.xml").unwrap();
        let slide = d.slide(&mut pkg, &d.slides[0].clone()).unwrap();
        assert_eq!(
            slide.markdown(),
            "## Slide 1: Quarterly Results 2026\n\nQuarterly Results<br>2026"
        );
        let done = edit(
            deck,
            &[rewrite(
                1,
                1,
                "Quarterly Results<br>2026",
                "Quarterly Results<br>2027",
            )],
            &[],
        )
        .unwrap();
        assert!(
            done.part("ppt/slides/slide1.xml")
                .contains("<a:t>Quarterly Results</a:t></a:r><a:br/><a:r><a:t>2027</a:t>")
        );
    }

    /// Words added where two runs meet join the run before them: a link
    /// after them keeps its words, and a field after them is untouched.
    #[test]
    fn added_words_join_the_run_before_them() {
        let linked = r#"<a:p><a:r><a:t>See </a:t></a:r><a:r><a:rPr><a:hlinkClick r:id="rId5"/></a:rPr><a:t>docs</a:t></a:r></a:p>"#;
        let done = edit(
            one_shape(linked),
            &[rewrite(1, 1, "See docs", "See the docs")],
            &[],
        )
        .unwrap();
        assert!(done
            .part("ppt/slides/slide1.xml")
            .contains(r#"<a:r><a:t>See the </a:t></a:r><a:r><a:rPr><a:hlinkClick r:id="rId5"/></a:rPr><a:t>docs</a:t></a:r>"#));

        let field = r#"<a:p><a:r><a:t>Slide </a:t></a:r><a:fld id="{1}" type="slidenum"><a:t>5</a:t></a:fld></a:p>"#;
        let done = edit(
            one_shape(field),
            &[rewrite(1, 1, "Slide 5", "Slide no. 5")],
            &[],
        )
        .unwrap();
        assert!(done
            .part("ppt/slides/slide1.xml")
            .contains(r#"<a:r><a:t>Slide no. </a:t></a:r><a:fld id="{1}" type="slidenum"><a:t>5</a:t></a:fld>"#));
    }

    /// A phrase that is not in one paragraph is refused with the way that
    /// works for where it runs: across a line break, two paragraphs, a
    /// cell's two paragraphs, or two cells. A find with <br> is quoted as
    /// shown.
    #[test]
    fn a_phrase_across_lines_is_refused_with_the_way_that_works() {
        let lines =
            "<a:p><a:r><a:t>Line one</a:t></a:r></a:p><a:p><a:r><a:t>Line two</a:t></a:r></a:p>";
        let table = r#"<p:graphicFrame><a:graphic><a:graphicData uri="http://schemas.openxmlformats.org/drawingml/2006/table"><a:tbl><a:tr><a:tc><a:txBody><a:p><a:r><a:t>Alpha</a:t></a:r></a:p><a:p><a:r><a:t>Beta</a:t></a:r></a:p></a:txBody></a:tc><a:tc><a:txBody><a:p><a:r><a:t>Gamma</a:t></a:r></a:p></a:txBody></a:tc></a:tr></a:tbl></a:graphicData></a:graphic></p:graphicFrame>"#;
        let twice = "<a:p><a:r><a:t>x</a:t></a:r><a:br/><a:r><a:t>y and x</a:t></a:r><a:br/><a:r><a:t>y</a:t></a:r></a:p>";
        let deck = testkit::pptx(&[(
            &format!(
                "{}{table}{}",
                sp(2, Some("body"), &body(lines)),
                sp(3, Some("body"), &body(twice))
            ),
            None,
            false,
        )]);
        let err = edit(
            deck,
            &[
                replace(1, 1, "one Line", "one, Line"),
                replace(1, 2, "Alpha<br>Beta", "Alpha Beta"),
                replace(1, 2, "Beta Gamma", "B G"),
                replace(1, 3, "x<br>y", "z"),
            ],
            &[],
        )
        .err()
        .unwrap();
        assert_eq!(
            err,
            vec![
                "slide 1, shape 1: \"one Line\" runs across two paragraphs, two lines as read_document shows them; change the part in each on its own, or rewrite the shape",
                "slide 1, shape 2: \"Alpha<br>Beta\" runs across two paragraphs of a table cell; change the part in each on its own",
                "slide 1, shape 2: \"Beta Gamma\" runs across two table cells; change each cell on its own",
                "slide 1, shape 3: \"x<br>y\" appears 2 times; give more of the text so it appears once",
            ]
        );
    }

    /// A paragraph that holds only an equation is not blank: a rewrite
    /// that would drop it is refused.
    #[test]
    fn an_equation_paragraph_is_not_dropped() {
        let paras = r#"<a:p><a:r><a:t>A</a:t></a:r></a:p><a:p><a14:m xmlns:a14="http://schemas.microsoft.com/office/drawing/2010/main"/></a:p><a:p><a:r><a:t>B</a:t></a:r></a:p>"#;
        let err = edit(one_shape(paras), &[rewrite(1, 1, "- A\n- B", "- A")], &[])
            .err()
            .unwrap();
        assert_eq!(
            err,
            vec![
                "slide 1, shape 1: a paragraph holds an equation or other content this change would remove; keep the lines around it, or ask the user to make this change"
            ]
        );
    }

    /// A copy's new text is checked against the shape as shown, so a line
    /// that starts with a literal dash is not refused.
    #[test]
    fn a_copy_of_a_bullet_starting_with_a_dash_is_not_refused() {
        let slide = format!(
            "{}{}",
            sp(
                2,
                Some("title"),
                &body("<a:p><a:r><a:t>Plan</a:t></a:r></a:p>")
            ),
            sp(
                3,
                Some("body"),
                &body("<a:p><a:r><a:t>- to do</a:t></a:r></a:p>")
            )
        );
        let done = edit(
            testkit::pptx(&[(&slide, None, false)]),
            &[],
            &[Copy {
                slide: 1,
                expect: "Plan".into(),
                after: 1,
                texts: vec![(2, "- - done".into())],
            }],
        )
        .unwrap();
        assert_eq!(texts(&done.slides[1])[1].as_deref(), Some("- done"));
    }
}

/// The fourth high review's probes, and the check that ties the rebuild to
/// the one definition of what a paragraph reads as after its changes.
mod fourth_review {
    use super::*;

    const DRAWING_NS: &str = r#"xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships""#;

    fn one_shape(paras: &str) -> Vec<u8> {
        testkit::pptx(&[(&sp(2, Some("body"), &body(paras)), None, false)])
    }

    /// Every place text can be added and every run of text that can be
    /// replaced, in a paragraph of plain text, a link, a line break, and a
    /// field: the rebuilt paragraph reads exactly as `replaced` says, or
    /// the change is refused because it touches the field.
    #[test]
    fn the_rebuild_reads_as_the_changes_say_everywhere() {
        let para = r#"<a:p><a:r><a:t>Ab </a:t></a:r><a:r><a:rPr><a:hlinkClick r:id="rId5"/></a:rPr><a:t>cd</a:t></a:r><a:r><a:t> ef</a:t></a:r><a:br/><a:fld id="{1}" type="slidenum"><a:t>7</a:t></a:fld><a:r><a:t>gh</a:t></a:r></a:p>"#;
        let xml = format!("<a:txBody {DRAWING_NS}>{para}</a:txBody>");
        let doc = crate::office::parse_xml(&xml).unwrap();
        let p = doc
            .descendants()
            .find(|n| n.has_tag_name((DRAWING, "p")))
            .unwrap();
        let now = para_text(p);
        assert_eq!(now, "Ab cd ef\n7gh");
        let len = now.chars().count();
        let field = 9..10;
        let mut spans = Vec::new();
        for s in 0..=len {
            spans.push((s, s, "Z".to_string()));
            for e in s + 1..=len {
                spans.push((s, e, "Z".to_string()));
            }
        }
        for keep_links in [true, false] {
            for span in &spans {
                let touches_field = span.0 < field.end && field.start < span.1;
                match rebuild_paragraph(&xml, p, "t", std::slice::from_ref(span), keep_links) {
                    Ok(rebuilt) => {
                        assert!(!touches_field, "{span:?} changed the field");
                        let wrapped = format!("<a:txBody {DRAWING_NS}>{rebuilt}</a:txBody>");
                        let d = crate::office::parse_xml(&wrapped).unwrap();
                        let q = d
                            .descendants()
                            .find(|n| n.has_tag_name((DRAWING, "p")))
                            .unwrap();
                        assert_eq!(
                            para_text(q),
                            replaced(&now, std::slice::from_ref(span)),
                            "{span:?} keep_links={keep_links}"
                        );
                        // Every run the change does not reach is kept as it
                        // was, byte for byte.
                        for r in para_runs(p) {
                            let end = r.start + r.text.chars().count();
                            let reached = if span.0 == span.1 {
                                r.start <= span.0 && span.0 <= end
                            } else {
                                r.start < span.1 && span.0 < end
                            };
                            if !reached {
                                assert!(
                                    rebuilt.contains(source(&xml, r.node)),
                                    "{span:?} changed the run {:?}",
                                    r.text
                                );
                            }
                        }
                    }
                    Err(_) => assert!(touches_field, "{span:?} was refused"),
                }
            }
        }
    }

    /// Words added at the end of a paragraph land, and the read-back
    /// expects them.
    #[test]
    fn words_added_at_a_paragraphs_end_land() {
        let done = edit(
            one_shape("<a:p><a:r><a:t>Q3 Results</a:t></a:r></a:p>"),
            &[replace(1, 1, "Results", "Results 2025")],
            &[],
        )
        .unwrap();
        assert_eq!(
            texts(&done.slides[0])[0].as_deref(),
            Some("Q3 Results 2025")
        );
    }

    /// A change glued to a word takes in the whole word, in that word's own
    /// look, never the look of the bold label before it.
    #[test]
    fn a_changed_value_keeps_its_own_look() {
        let para =
            r#"<a:p><a:r><a:rPr b="1"/><a:t>Revenue: </a:t></a:r><a:r><a:t>5M</a:t></a:r></a:p>"#;
        let kept = r#"<a:r><a:rPr b="1"/><a:t>Revenue: </a:t></a:r><a:r><a:t>15M</a:t></a:r>"#;
        let done = edit(one_shape(para), &[replace(1, 1, "5M", "15M")], &[]).unwrap();
        assert!(done.part("ppt/slides/slide1.xml").contains(kept));
        let done = edit(
            one_shape(para),
            &[rewrite(1, 1, "Revenue: 5M", "Revenue: 15M")],
            &[],
        )
        .unwrap();
        assert!(done.part("ppt/slides/slide1.xml").contains(kept));
    }

    /// Words added after a link are a run of their own: the link keeps its
    /// words, and the new ones are not linked.
    #[test]
    fn words_added_after_a_link_leave_it_alone() {
        let link =
            r#"<a:r><a:rPr lang="en-US"><a:hlinkClick r:id="rId5"/></a:rPr><a:t>docs</a:t></a:r>"#;
        let para = format!("<a:p><a:r><a:t>See </a:t></a:r>{link}</a:p>");
        let after = format!(r#"{link}<a:r><a:rPr lang="en-US"></a:rPr><a:t> today</a:t></a:r>"#);
        let done = edit(
            one_shape(&para),
            &[rewrite(1, 1, "See docs", "See docs today")],
            &[],
        )
        .unwrap();
        assert!(done.part("ppt/slides/slide1.xml").contains(&after));
        let done = edit(
            one_shape(&para),
            &[replace(1, 1, "docs", "docs today")],
            &[],
        )
        .unwrap();
        assert!(done.part("ppt/slides/slide1.xml").contains(&after));
    }

    /// Words added before a field that starts its paragraph are a run of
    /// their own; the field is kept.
    #[test]
    fn words_added_before_a_field_leave_it_alone() {
        let para = r#"<a:p><a:fld id="{1}" type="datetime"><a:rPr lang="en-US"/><a:t>5/1/2026</a:t></a:fld></a:p>"#;
        let done = edit(
            one_shape(para),
            &[rewrite(1, 1, "5/1/2026", "Updated 5/1/2026")],
            &[],
        )
        .unwrap();
        assert!(done.part("ppt/slides/slide1.xml").contains(
            r#"<a:r><a:rPr lang="en-US"/><a:t>Updated </a:t></a:r><a:fld id="{1}" type="datetime">"#
        ));
    }

    /// A replace changes quotes and dashes as written: find and its new
    /// text are both the model's.
    #[test]
    fn a_replace_changes_typography_as_asked() {
        let done = edit(
            one_shape("<a:p><a:r><a:t>Ages 10-20</a:t></a:r></a:p>"),
            &[replace(1, 1, "10-20", "10–20")],
            &[],
        )
        .unwrap();
        assert!(
            done.part("ppt/slides/slide1.xml")
                .contains("<a:t>Ages 10–20</a:t>")
        );
    }

    /// A title typed on two paragraphs is shown in the body a paragraph to
    /// a line, as edits take it, and a rewrite from it keeps them two.
    #[test]
    fn a_title_of_two_paragraphs_stays_two() {
        let title = sp(
            2,
            Some("title"),
            &body(
                r#"<a:p><a:r><a:t>Quarterly Results</a:t></a:r></a:p><a:p><a:r><a:rPr sz="2000"/><a:t>2026</a:t></a:r></a:p>"#,
            ),
        );
        let deck = testkit::pptx(&[(&title, None, false)]);
        let dir = tempfile::TempDir::new().unwrap();
        let path = testkit::write(dir.path(), "s.pptx", &deck);
        let mut pkg = Package::open(&path, Deadline::none()).unwrap();
        let mut d = Deck::open(&mut pkg, "ppt/presentation.xml").unwrap();
        let slide = d.slide(&mut pkg, &d.slides[0].clone()).unwrap();
        assert_eq!(
            slide.markdown(),
            "## Slide 1: Quarterly Results 2026\n\nQuarterly Results\n2026"
        );
        let done = edit(
            deck,
            &[rewrite(
                1,
                1,
                "Quarterly Results\n2026",
                "Quarterly Results\n2027",
            )],
            &[],
        )
        .unwrap();
        assert!(done.part("ppt/slides/slide1.xml").contains(r#"<a:p><a:r><a:t>Quarterly Results</a:t></a:r></a:p><a:p><a:r><a:rPr sz="2000"/><a:t>2027</a:t></a:r></a:p>"#));
    }

    /// A find that already writes <br> where the text has a space is not
    /// told to write <br>.
    #[test]
    fn a_find_with_br_is_not_told_to_write_br() {
        let err = edit(
            one_shape("<a:p><a:r><a:t>x y</a:t></a:r></a:p>"),
            &[replace(1, 1, "x<br>y", "z")],
            &[],
        )
        .err()
        .unwrap();
        assert_eq!(
            err,
            vec!["slide 1, shape 1 does not contain \"x<br>y\"; it holds \"- x y\""]
        );
    }
}

/// The live copy's case: a line replaced whole takes the look of most of
/// the text it replaces, not the bold label it started with; a bold word
/// replaced on its own stays bold.
#[test]
fn a_line_replaced_whole_takes_the_look_of_most_of_it() {
    let para = r#"<a:p><a:r><a:rPr b="1"/><a:t>Momentum</a:t></a:r><a:r><a:rPr sz="2000"/><a:t>: Revenue reached a new quarterly high</a:t></a:r></a:p>"#;
    let shape = sp(2, Some("body"), &body(para));
    let deck = testkit::pptx(&[(&shape, None, false)]);
    let done = edit(
        deck.clone(),
        &[rewrite(
            1,
            1,
            "- Momentum: Revenue reached a new quarterly high",
            "- Convert the highest-value pipeline",
        )],
        &[],
    )
    .unwrap();
    let xml = done.part("ppt/slides/slide1.xml");
    assert!(
        xml.contains(r#"<a:p><a:r><a:rPr sz="2000"/><a:t>Convert the highest-value pipeline</a:t></a:r></a:p>"#),
        "{xml}"
    );
    let done = edit(deck, &[replace(1, 1, "Momentum", "Growth")], &[]).unwrap();
    assert!(
        done.part("ppt/slides/slide1.xml")
            .contains(r#"<a:r><a:rPr b="1"/><a:t>Growth</a:t></a:r>"#)
    );
}

/// The fifth high review's probes: a change replaces only the characters
/// that differ, so every run next to it is kept as it was.
mod fifth_review {
    use super::*;

    fn one_shape(paras: &str) -> Vec<u8> {
        testkit::pptx(&[(&sp(2, Some("body"), &body(paras)), None, false)])
    }

    fn slide_xml(done: &Done) -> String {
        done.part("ppt/slides/slide1.xml")
    }

    /// A possessive's curly apostrophe stays when the model writes it
    /// straight: only the character that differs is changed.
    #[test]
    fn a_curly_apostrophe_in_the_changed_word_stays() {
        let done = edit(
            one_shape("<a:p><a:r><a:t>Q3’s revenue</a:t></a:r></a:p>"),
            &[rewrite(1, 1, "Q3’s revenue", "Q4's revenue")],
            &[],
        )
        .unwrap();
        assert!(
            slide_xml(&done).contains("<a:t>Q4’s revenue</a:t>"),
            "{}",
            slide_xml(&done)
        );
    }

    /// A period added after a linked word leaves the link as it was.
    #[test]
    fn punctuation_after_a_link_leaves_it_linked() {
        let link =
            r#"<a:r><a:rPr lang="en-US"><a:hlinkClick r:id="rId5"/></a:rPr><a:t>docs</a:t></a:r>"#;
        let done = edit(
            one_shape(&format!("<a:p><a:r><a:t>See </a:t></a:r>{link}</a:p>")),
            &[rewrite(1, 1, "See docs", "See docs.")],
            &[],
        )
        .unwrap();
        let xml = slide_xml(&done);
        assert!(
            xml.contains(&format!(
                r#"{link}<a:r><a:rPr lang="en-US"></a:rPr><a:t>.</a:t></a:r>"#
            )),
            "{xml}"
        );
    }

    /// A superscript ordinal keeps its superscript when its number changes.
    #[test]
    fn a_superscript_ordinal_keeps_its_look() {
        let sup = r#"<a:r><a:rPr baseline="30000"/><a:t>th</a:t></a:r>"#;
        let para = format!("<a:p><a:r><a:t>10</a:t></a:r>{sup}<a:r><a:t> year</a:t></a:r></a:p>");
        for change in [
            rewrite(1, 1, "10th year", "11th year"),
            replace(1, 1, "10th", "11th"),
        ] {
            let done = edit(one_shape(&para), &[change], &[]).unwrap();
            assert!(
                slide_xml(&done).contains(&format!("<a:r><a:t>11</a:t></a:r>{sup}")),
                "{}",
                slide_xml(&done)
            );
        }
    }

    /// Punctuation glued to a date field is changed without touching the
    /// field.
    #[test]
    fn punctuation_glued_to_a_field_leaves_it_alone() {
        let field = r#"<a:fld id="{1}" type="datetime"><a:t>5/1/2026</a:t></a:fld>"#;
        let done = edit(
            one_shape(&format!("<a:p>{field}<a:r><a:t>, draft</a:t></a:r></a:p>")),
            &[rewrite(1, 1, "5/1/2026, draft", "5/1/2026; draft")],
            &[],
        )
        .unwrap();
        assert!(slide_xml(&done).contains(&format!("{field}<a:r><a:t>; draft</a:t></a:r>")));
    }

    /// Two replaces whose additions come to the same place are refused
    /// with the way to make them one change.
    #[test]
    fn two_additions_at_one_place_are_refused() {
        let err = edit(
            one_shape("<a:p><a:r><a:t>Revenue grew 12%</a:t></a:r></a:p>"),
            &[
                replace(1, 1, "Revenue ", "Revenue in Q3 "),
                replace(1, 1, "grew", "strongly grew"),
            ],
            &[],
        )
        .err()
        .unwrap();
        assert_eq!(
            err,
            vec![
                "slide 1, shape 1: two changes meet at the same place, at \"grew\"; make them one change"
            ]
        );
    }

    /// A one-line title with a less-than sign is shown once, in the
    /// heading.
    #[test]
    fn a_one_line_title_is_shown_once() {
        let title = sp(
            2,
            Some("title"),
            &body("<a:p><a:r><a:t>Latency &lt; 50 ms</a:t></a:r></a:p>"),
        );
        let deck = testkit::pptx(&[(&title, None, false)]);
        let dir = tempfile::TempDir::new().unwrap();
        let path = testkit::write(dir.path(), "s.pptx", &deck);
        let mut pkg = Package::open(&path, Deadline::none()).unwrap();
        let mut d = Deck::open(&mut pkg, "ppt/presentation.xml").unwrap();
        let slide = d.slide(&mut pkg, &d.slides[0].clone()).unwrap();
        assert_eq!(slide.markdown(), "## Slide 1: Latency < 50 ms");
    }
}
