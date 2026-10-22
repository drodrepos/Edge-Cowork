use super::*;

fn text(t: &str) -> Run {
    Run::Text {
        text: t.into(),
        bold: false,
        italic: false,
        strike: false,
        code: false,
        link: None,
    }
}

fn para(style: Style, runs: Vec<Run>) -> Block {
    Block::Para(Para {
        style,
        item: None,
        indent: 0,
        runs,
    })
}

#[test]
fn headings_paragraphs_and_inline_formatting_become_runs() {
    let doc = parse(
        "# Plan\n\nFirst **bold** and *italic* and ~~gone~~ and `code`,\nthen [a link](https://example.com).\n\n### Detail",
    )
    .unwrap();
    assert_eq!(doc.blocks[0], para(Style::Heading(1), vec![text("Plan")]));
    let Block::Para(p) = &doc.blocks[1] else {
        panic!()
    };
    assert_eq!(
        runs_text(&p.runs),
        "First bold and italic and gone and code,\nthen a link."
    );
    assert!(
        p.runs
            .iter()
            .any(|r| matches!(r, Run::Text { text, bold: true, .. } if text == "bold"))
    );
    assert!(
        p.runs
            .iter()
            .any(|r| matches!(r, Run::Text { text, italic: true, .. } if text == "italic"))
    );
    assert!(
        p.runs
            .iter()
            .any(|r| matches!(r, Run::Text { text, strike: true, .. } if text == "gone"))
    );
    assert!(
        p.runs
            .iter()
            .any(|r| matches!(r, Run::Text { text, code: true, .. } if text == "code"))
    );
    assert!(p.runs.iter().any(
        |r| matches!(r, Run::Text { text, link: Some(l), .. } if text == "a link" && l == "https://example.com")
    ));
    assert_eq!(doc.blocks[2], para(Style::Heading(3), vec![text("Detail")]));
}

#[test]
fn every_list_numbers_on_its_own_and_nesting_sets_the_level() {
    let doc = parse("- one\n- two\n  1. step\n  2. next\n- three\n\n5. five\n6. six\n").unwrap();
    assert_eq!(
        doc.lists,
        vec![
            List {
                ordered: false,
                start: 1
            },
            List {
                ordered: true,
                start: 1
            },
            List {
                ordered: true,
                start: 5
            },
        ]
    );
    let items: Vec<(String, Option<ListItem>)> = doc
        .blocks
        .iter()
        .map(|b| match b {
            Block::Para(p) => (runs_text(&p.runs), p.item),
            _ => panic!("{b:?}"),
        })
        .collect();
    let at = |list, level| Some(ListItem { list, level });
    assert_eq!(
        items,
        vec![
            ("one".into(), at(0, 0)),
            ("two".into(), at(0, 0)),
            ("step".into(), at(1, 1)),
            ("next".into(), at(1, 1)),
            ("three".into(), at(0, 0)),
            ("five".into(), at(2, 0)),
            ("six".into(), at(2, 0)),
        ]
    );
}

#[test]
fn a_single_line_break_is_kept_as_in_the_chat() {
    let doc = parse("• Apples\n• Pears\n\n- one\n  more\n\n> said\n> twice\n").unwrap();
    assert_eq!(
        doc.blocks[0],
        para(
            Style::Normal,
            vec![text("• Apples"), Run::Break, text("• Pears")]
        )
    );
    let Block::Para(item) = &doc.blocks[1] else {
        panic!()
    };
    assert_eq!(item.runs, vec![text("one"), Run::Break, text("more")]);
    let Block::Para(quote) = &doc.blocks[2] else {
        panic!()
    };
    assert_eq!(quote.runs, vec![text("said"), Run::Break, text("twice")]);
}

#[test]
fn a_list_items_second_paragraph_lines_up_under_it_without_a_marker() {
    let doc = parse("- first\n\n  more about it\n- second\n").unwrap();
    let Block::Para(more) = &doc.blocks[1] else {
        panic!()
    };
    assert_eq!((more.item, more.indent), (None, 1));
    assert_eq!(runs_text(&more.runs), "more about it");
    let Block::Para(second) = &doc.blocks[2] else {
        panic!()
    };
    assert_eq!(second.item, Some(ListItem { list: 0, level: 0 }));
}

#[test]
fn tables_quotes_code_rules_pictures_and_page_breaks() {
    let doc = parse(
        "| Item | Cost |\n|:-----|-----:|\n| **Rent** | 1200 |\n| Food<br>and drink | |\n\n> Said once.\n\n```\nlet a = 1;\n\tb\n```\n\n---\n\n\\newpage\n\n![The logo](logo.png)\n",
    )
    .unwrap();
    let Block::Table { align, rows } = &doc.blocks[0] else {
        panic!("{:?}", doc.blocks[0])
    };
    assert_eq!(align, &vec![Some("left"), Some("right")]);
    let cells: Vec<Vec<String>> = rows
        .iter()
        .map(|r| r.iter().map(|c| runs_text(c)).collect())
        .collect();
    assert_eq!(
        cells,
        vec![
            vec!["Item".to_string(), "Cost".into()],
            vec!["Rent".into(), "1200".into()],
            vec!["Food\nand drink".into(), "".into()],
        ]
    );
    assert_eq!(doc.blocks[1], para(Style::Quote, vec![text("Said once.")]));
    let Block::Para(code) = &doc.blocks[2] else {
        panic!()
    };
    assert_eq!(code.style, Style::Code);
    assert_eq!(runs_text(&code.runs), "let a = 1;\n    b");
    assert_eq!(doc.blocks[3], Block::Rule);
    assert_eq!(doc.blocks[4], Block::PageBreak);
    assert_eq!(
        doc.blocks[5],
        para(
            Style::Normal,
            vec![Run::Image {
                src: "logo.png".into(),
                alt: "The logo".into()
            }]
        )
    );
}

#[test]
fn what_a_document_cannot_hold_is_refused_with_every_reason() {
    let problems = parse(
        "<div>raw</div>\n\nA note[^1] and [a file](report.pdf) and <span>x</span>.\n\n[^1]: The note.\n",
    )
    .unwrap_err();
    assert_eq!(
        problems,
        vec![
            "HTML is not supported; write the content as markdown".to_string(),
            "footnotes are not supported; put the note in the text, or in a list at the end".into(),
            "the link to \"report.pdf\": a link goes to a web address (https://…) or an email address (mailto:…); write other references as text".into(),
        ]
    );
    assert_eq!(
        parse("bell\u{7} here").unwrap_err(),
        vec!["the content holds a control character, which a document cannot hold".to_string()]
    );
}

/// The review's reproductions: a macOS screenshot's name has spaces, and
/// CommonMark leaves such a picture as text; a page break joined to the
/// line above it is text too.
#[test]
fn a_picture_or_page_break_left_as_text_is_refused_with_the_form_that_works() {
    let problems = parse(
        "![Chart](Screenshot 2026-09-28 at 10.15.32.png)\n\nSummary text\n\\newpage\n\n`![ok](in code.png)`",
    )
    .unwrap_err();
    assert_eq!(
        problems,
        vec![
            "the picture ![Chart](Screenshot 2026-09-28 at 10.15.32.png) was not taken as a picture: put its file name in angle brackets, as ![Chart](<Screenshot 2026-09-28 at 10.15.32.png>)".to_string(),
            "\\newpage starts a new page only on a line of its own, with a blank line before and after it".into(),
        ]
    );
    let doc = parse("![Chart](<Screenshot 2026-09-28 at 10.15.32.png>)\n\n![Logo](my%20logo.png)")
        .unwrap();
    let srcs: Vec<&str> = doc
        .blocks
        .iter()
        .filter_map(|b| match b {
            Block::Para(p) => match p.runs.as_slice() {
                [Run::Image { src, .. }] => Some(src.as_str()),
                _ => None,
            },
            _ => None,
        })
        .collect();
    assert_eq!(
        srcs,
        vec!["Screenshot 2026-09-28 at 10.15.32.png", "my logo.png"]
    );
}

/// The review's reproduction: a macOS duplicate's name holds a pair of
/// parentheses and spaces; the refusal names the whole path.
#[test]
fn a_picture_named_with_parentheses_is_named_whole_in_the_refusal() {
    assert_eq!(
        parse("![Sales](chart (1).png)").unwrap_err(),
        vec!["the picture ![Sales](chart (1).png) was not taken as a picture: put its file name in angle brackets, as ![Sales](<chart (1).png>)".to_string()]
    );
    let doc = parse("![Sales](<chart (1).png>)").unwrap();
    assert!(matches!(
        &doc.blocks[0],
        Block::Para(p) if matches!(p.runs.as_slice(), [Run::Image { src, .. }] if src == "chart (1).png")
    ));
}

fn text_run(text: &str) -> Run {
    Run::Text {
        text: text.into(),
        bold: false,
        italic: false,
        strike: false,
        code: false,
        link: None,
    }
}

#[test]
fn a_line_of_slide_text_keeps_what_would_start_a_block() {
    for line in [
        "1. Close the books",
        "2) Hire",
        "- a dash",
        "* a star",
        "+ a plus",
        "# not a heading",
        "> not a quote",
        "---",
        "***",
        "```",
    ] {
        assert_eq!(inline(line).unwrap(), vec![text_run(line)], "{line}");
    }
    assert_eq!(inline("#hashtag").unwrap(), vec![text_run("#hashtag")]);
}

#[test]
fn a_line_of_slide_text_takes_emphasis_links_and_breaks() {
    let runs = inline("**Revenue** up [12%](https://example.com)\nsecond").unwrap();
    assert_eq!(runs_text(&runs), "Revenue up 12%\nsecond");
    assert!(matches!(&runs[0], Run::Text { text, bold: true, .. } if text == "Revenue"));
    assert!(matches!(&runs[2], Run::Text { link: Some(l), .. } if l == "https://example.com"));
    assert!(matches!(runs[3], Run::Break));
    assert_eq!(
        inline("    four spaces in").unwrap(),
        vec![text_run("four spaces in")]
    );
    assert_eq!(inline("***both***").unwrap().len(), 1);
}

#[test]
fn a_line_of_slide_text_refuses_html_and_pictures() {
    assert_eq!(
        inline("<b>x</b>").unwrap_err(),
        vec!["HTML is not supported; write the content as markdown".to_string()]
    );
    assert_eq!(
        inline("see ![chart](c.png)").unwrap_err(),
        vec!["the picture c.png: a picture goes on a picture slide, not in text".to_string()]
    );
}
