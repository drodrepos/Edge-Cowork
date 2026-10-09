use super::*;
use tempfile::TempDir;

fn write(dir: &Path, rel: &str, text: &str) {
    let path = dir.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn skill_text(name: &str, description: &str, keywords: &str) -> String {
    format!(
        "---\nname: {name}\ndescription: {description}\nmetadata:\n  keywords: {keywords}\n---\n\n# {name}\n\nDo the work well.\n"
    )
}

fn dirs(tmp: &TempDir) -> SkillDirs {
    SkillDirs {
        bundled: Some(tmp.path().join("bundled")),
        user: tmp.path().join("user"),
    }
}

#[test]
fn a_header_reads_plain_quoted_and_block_values() {
    let text = "---\n\
        name: weekly-report\n\
        description: >\n  Writes the weekly report\n  from the team's notes.\n\n  Do not use for invoices.\n\
        compatibility: any\n\
        allowed-tools:\n  - read_file\n  - write_file\n\
        metadata:\n  keywords: \"weekly report, status update\"\n  owner: 'Sam''s team'\n\
        ---\nBody here.\n";
    let (header, body) = header::split(text).unwrap();
    assert_eq!(header.name.as_deref(), Some("weekly-report"));
    assert_eq!(
        header.description.as_deref(),
        Some("Writes the weekly report from the team's notes.\nDo not use for invoices.")
    );
    assert_eq!(header.keywords(), vec!["weekly report", "status update"]);
    assert_eq!(
        header.metadata,
        vec![
            (
                "keywords".to_string(),
                "weekly report, status update".to_string()
            ),
            ("owner".to_string(), "Sam's team".to_string()),
        ]
    );
    assert_eq!(body, "Body here.\n");

    let literal = "---\nname: a\ndescription: |\n  one\n  two\n---\n";
    assert_eq!(
        header::split(literal).unwrap().0.description.as_deref(),
        Some("one\ntwo")
    );
    let continued = "---\nname: a\ndescription: starts here\n  and goes on # a note\nmetadata:\n  keywords: a, b,\n    c\n---\n";
    let (h, _) = header::split(continued).unwrap();
    assert_eq!(h.description.as_deref(), Some("starts here and goes on"));
    assert_eq!(h.keywords(), vec!["a", "b", "c"]);
}

#[test]
fn a_header_the_app_cannot_read_says_why() {
    for (text, says) in [
        ("# Title\n", "doesn't start with a header"),
        ("---\nname: a\n", "no closing line"),
        ("---\nname: a\n\tdescription: x\n---\n", "tab"),
        ("---\nname: \"a\n---\n", "isn't closed"),
        ("---\njust words\n---\n", "isn't a `key: value` line"),
        ("---\nmetadata:\n  loose words\n---\n", "under metadata"),
    ] {
        let err = header::split(text).unwrap_err();
        assert!(err.contains(says), "{text:?} gave {err:?}");
    }
}

#[test]
fn a_composed_skill_reads_back_whatever_its_description_holds() {
    let description =
        "Makes \"quoted\" things, C:\\paths, and\nsecond lines: all of it # not a comment";
    let keywords = vec!["make a thing".to_string(), ".thing".to_string()];
    let text = compose(
        "thing-maker",
        description,
        &keywords,
        "\n# Steps\n\n1. Do it.\n\n",
    );
    let (header, body) = header::split(&text).unwrap();
    assert_eq!(header.name.as_deref(), Some("thing-maker"));
    assert_eq!(
        header.description.as_deref(),
        Some("Makes \"quoted\" things, C:\\paths, and second lines: all of it # not a comment")
    );
    assert_eq!(header.keywords(), keywords);
    assert_eq!(body.trim(), "# Steps\n\n1. Do it.");
    assert!(!compose("a", "b", &[], "c").contains("metadata"));
}

#[test]
fn the_users_skill_replaces_the_bundled_one_of_its_name_even_when_broken() {
    let tmp = TempDir::new().unwrap();
    let d = dirs(&tmp);
    let bundled = d.bundled.clone().unwrap();
    write(
        &bundled,
        "create-skill/SKILL.md",
        &skill_text("create-skill", "Bundled.", "make a skill"),
    );
    write(
        &bundled,
        "notes/SKILL.md",
        &skill_text("notes", "Bundled notes.", "notes"),
    );
    write(
        &bundled,
        "report/SKILL.md",
        &skill_text("report", "Bundled report.", "report"),
    );
    write(
        &d.user,
        "create-skill/SKILL.md",
        &skill_text("create-skill", "Mine.", "make a skill"),
    );
    // The user's copy of `notes` is broken: it still replaces the bundled one.
    write(&d.user, "notes/SKILL.md", "no header\n");

    let catalog = load(&d);
    let offered: Vec<(&str, Origin, &str)> = catalog
        .skills
        .iter()
        .map(|s| (s.name.as_str(), s.origin, s.description.as_str()))
        .collect();
    assert_eq!(
        offered,
        vec![
            ("create-skill", Origin::User, "Mine."),
            ("report", Origin::Bundled, "Bundled report."),
        ]
    );
    let rows: Vec<(&str, Origin, bool, bool)> = catalog
        .summaries
        .iter()
        .map(|s| (s.name.as_str(), s.origin, s.replaced, s.problem.is_some()))
        .collect();
    assert_eq!(
        rows,
        vec![
            ("create-skill", Origin::User, false, false),
            ("notes", Origin::User, false, true),
            ("create-skill", Origin::Bundled, true, false),
            ("notes", Origin::Bundled, true, false),
            ("report", Origin::Bundled, false, false),
        ]
    );
}

#[test]
fn a_folder_that_is_not_a_usable_skill_is_listed_with_the_reason_and_not_offered() {
    let tmp = TempDir::new().unwrap();
    let d = dirs(&tmp);
    write(&d.user, "empty/readme.txt", "hi");
    write(
        &d.user,
        "mismatch/SKILL.md",
        &skill_text("other-name", "x", ""),
    );
    write(
        &d.user,
        "Bad_Name/SKILL.md",
        &skill_text("Bad_Name", "x", ""),
    );
    write(
        &d.user,
        "no-description/SKILL.md",
        "---\nname: no-description\n---\n",
    );
    write(
        &d.user,
        "angles/SKILL.md",
        &skill_text("angles", "Use for <b> tags", ""),
    );
    let long = "x".repeat(MAX_DESCRIPTION_CHARS + 1);
    write(&d.user, "long/SKILL.md", &skill_text("long", &long, ""));
    write(
        &d.user,
        "huge/SKILL.md",
        &"x".repeat(MAX_FILE_BYTES as usize + 1),
    );
    std::fs::create_dir_all(d.user.join("binary")).unwrap();
    std::fs::write(d.user.join("binary/SKILL.md"), [0xff, 0xfe, 0x00]).unwrap();
    write(&d.user, ".hidden/SKILL.md", &skill_text(".hidden", "x", ""));
    write(&d.user, "loose-file.md", "not a folder");

    let catalog = load(&d);
    assert!(catalog.skills.is_empty());
    let problems: Vec<(&str, &str)> = catalog
        .summaries
        .iter()
        .map(|s| (s.name.as_str(), s.problem.as_deref().unwrap()))
        .collect();
    let expect = [
        ("Bad_Name", "isn't usable"),
        ("angles", "can't contain < or >"),
        ("binary", "isn't UTF-8 text"),
        ("empty", "There is no SKILL.md"),
        ("huge", "larger than 256 KB"),
        ("long", "longer than 1024"),
        ("mismatch", "doesn't match its folder's name"),
        ("no-description", "no description"),
    ];
    assert_eq!(problems.len(), expect.len(), "{problems:?}");
    for ((name, problem), (want_name, says)) in problems.iter().zip(expect) {
        assert_eq!(*name, want_name);
        assert!(problem.contains(says), "{name}: {problem}");
    }
}

#[test]
fn a_missing_folder_is_an_empty_catalog() {
    let tmp = TempDir::new().unwrap();
    let catalog = load(&SkillDirs {
        bundled: None,
        user: tmp.path().join("nothing"),
    });
    assert!(catalog.skills.is_empty() && catalog.summaries.is_empty());
}

#[test]
fn keywords_match_whole_words_phrases_and_file_extensions() {
    let tmp = TempDir::new().unwrap();
    let d = dirs(&tmp);
    write(
        &d.user,
        "create-skill/SKILL.md",
        &skill_text("create-skill", "x", "make a skill, new skill"),
    );
    write(
        &d.user,
        "sheets/SKILL.md",
        &skill_text("sheets", "x", ".xlsx, spreadsheet"),
    );
    write(&d.user, "a/SKILL.md", &skill_text("a", "x", "report"));
    write(&d.user, "b/SKILL.md", &skill_text("b", "x", "report"));
    write(&d.user, "c/SKILL.md", &skill_text("c", "x", "report"));
    write(&d.user, "d/SKILL.md", &skill_text("d", "x", "report"));
    let catalog = load(&d);

    assert_eq!(
        catalog
            .hints_for("Can you Make A Skill from this?")
            .mentioned,
        vec!["create-skill"]
    );
    assert_eq!(
        catalog.hints_for("fix Budget.XLSX please").mentioned,
        vec!["sheets"]
    );
    assert_eq!(
        catalog
            .hints_for("a spreadsheet, then a new skill")
            .mentioned,
        vec!["create-skill", "sheets"]
    );
    for miss in [
        "my new skillset",
        "spreadsheets.",
        "renew skill",
        "budget.xlsxz",
        "xlsx",
    ] {
        assert!(catalog.hints_for(miss).is_empty(), "{miss}");
    }
    assert_eq!(catalog.hints_for("the report").mentioned.len(), MAX_HINTS);
}

#[test]
fn a_skills_files_are_reachable_and_nothing_outside_it_is() {
    let tmp = TempDir::new().unwrap();
    let d = dirs(&tmp);
    write(&d.user, "deck/SKILL.md", &skill_text("deck", "x", ""));
    write(&d.user, "deck/references/palettes.md", "Navy and sand.");
    write(&d.user, "deck/.draft.md", "hidden");
    write(&d.user, "secret.txt", "outside");
    #[cfg(unix)]
    std::os::unix::fs::symlink(d.user.join("secret.txt"), d.user.join("deck/link.md")).unwrap();
    let catalog = load(&d);
    let skill = catalog.get("deck").unwrap();

    assert_eq!(read_body(skill).unwrap(), "# deck\n\nDo the work well.");
    assert_eq!(
        read_file(skill, "references/palettes.md").unwrap(),
        "Navy and sand."
    );
    assert_eq!(
        read_file(skill, "./references/palettes.md").unwrap(),
        "Navy and sand."
    );
    for refused in [
        "../secret.txt",
        "references/../../secret.txt",
        "/etc/hosts",
        "link.md",
        "references/none.md",
        "",
    ] {
        let err = read_file(skill, refused).unwrap_err();
        assert!(
            err.contains("isn't a file in the deck skill"),
            "{refused}: {err}"
        );
    }
    let listed = other_files(skill);
    assert!(listed.contains(&"references/palettes.md".to_string()));
    assert!(
        !listed
            .iter()
            .any(|f| f == SKILL_FILE || f.contains(".draft"))
    );
}

#[test]
fn a_duplicated_bundled_skill_becomes_the_users_and_never_overwrites_theirs() {
    let tmp = TempDir::new().unwrap();
    let d = dirs(&tmp);
    let bundled = d.bundled.clone().unwrap();
    write(
        &bundled,
        "create-skill/SKILL.md",
        &skill_text("create-skill", "Bundled.", "make a skill"),
    );
    write(&bundled, "create-skill/references/examples.md", "Examples.");

    duplicate_bundled(&d, "create-skill").unwrap();
    assert_eq!(
        std::fs::read_to_string(d.user.join("create-skill/references/examples.md")).unwrap(),
        "Examples."
    );
    let rows: Vec<(Origin, bool)> = listing(&d).iter().map(|s| (s.origin, s.replaced)).collect();
    assert_eq!(rows, vec![(Origin::User, false), (Origin::Bundled, true)]);

    std::fs::write(d.user.join("create-skill/SKILL.md"), "edited").unwrap();
    let err = duplicate_bundled(&d, "create-skill").unwrap_err();
    assert!(err.contains("already have a skill named create-skill"));
    assert_eq!(
        std::fs::read_to_string(d.user.join("create-skill/SKILL.md")).unwrap(),
        "edited"
    );

    assert!(
        duplicate_bundled(&d, "missing")
            .unwrap_err()
            .contains("no built-in skill")
    );
    assert!(duplicate_bundled(&d, "../x").is_err());
    let hidden: Vec<_> = std::fs::read_dir(&d.user)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().starts_with('.'))
        .collect();
    assert!(hidden.is_empty());
}

/// Every skill the app ships reads cleanly and is offered, and the
/// create-skill skill comes to mind when a user asks for one.
#[test]
fn every_bundled_skill_is_usable() {
    let bundled = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../src-tauri/resources/skills");
    let tmp = TempDir::new().unwrap();
    let catalog = load(&SkillDirs {
        bundled: Some(bundled),
        user: tmp.path().join("none"),
    });
    for summary in &catalog.summaries {
        assert_eq!(summary.problem, None, "{}", summary.name);
    }
    assert!(catalog.get("create-skill").is_some());
    assert!(catalog.get("xlsx").is_some());
    for message in ["Make me a budget spreadsheet.", "Add a row to costs.xlsx"] {
        assert_eq!(
            catalog.hints_for(message).mentioned,
            vec!["xlsx"],
            "{message}"
        );
    }
    assert!(catalog.get("docx").is_some());
    for message in [
        "Write this up as a Word document.",
        "Fix the date in plan.docx",
        "Draft a memo to the team.",
    ] {
        assert_eq!(
            catalog.hints_for(message).mentioned,
            vec!["docx"],
            "{message}"
        );
    }
    assert!(catalog.get("pptx").is_some());
    for message in [
        "Make a slide deck for the board meeting.",
        "Change the title in pitch.pptx",
        "Turn this into a presentation.",
    ] {
        assert_eq!(
            catalog.hints_for(message).mentioned,
            vec!["pptx"],
            "{message}"
        );
    }
    assert!(catalog.get("pdf").is_some());
    for message in [
        "Save the summary as a PDF.",
        "Fill out the form in application.pdf",
        "Merge these PDFs into one packet.",
        "Rotate the page that is upside down in scan.pdf",
    ] {
        assert_eq!(
            catalog.hints_for(message).mentioned,
            vec!["pdf"],
            "{message}"
        );
    }
    // A Word document made from a PDF needs the pdf skill's conversion
    // steps as well as the Word skill (live run, 2026-09-30: only the
    // Word skill was offered, and its steps were never read).
    assert_eq!(
        catalog
            .hints_for("Turn brief.pdf into a Word document.")
            .mentioned,
        vec!["docx", "pdf"]
    );
    assert!(
        catalog
            .hints_for("Summarize report.pdf")
            .mentioned
            .is_empty()
    );
    for skill in &catalog.skills {
        let body = read_body(skill).unwrap();
        assert!(body.lines().count() < 500, "{}", skill.name);
        assert!(
            body.contains("## Verification"),
            "{} ends with its checks",
            skill.name
        );
    }
    assert_eq!(
        catalog
            .hints_for("Could you turn this into a skill?")
            .mentioned,
        vec!["create-skill"]
    );
    assert!(catalog.hints_for("What skills do you have?").is_empty());
}

/// A slash and a skill's name asks for it, whatever its keywords; the
/// same words inside a path, a longer name, or a file name do not.
#[test]
fn a_slash_and_a_skills_name_asks_for_it_by_name() {
    let tmp = TempDir::new().unwrap();
    let d = dirs(&tmp);
    write(
        &d.user,
        "meeting-notes/SKILL.md",
        &skill_text("meeting-notes", "x", "tidy notes"),
    );
    write(
        &d.user,
        "report/SKILL.md",
        &skill_text("report", "x", "report"),
    );
    let catalog = load(&d);

    for asked in [
        "/meeting-notes",
        "/Meeting-Notes here are my notes",
        "Please use /meeting-notes.",
        "(/meeting-notes) then tidy notes",
        "notes:\n/meeting-notes",
    ] {
        let hints = catalog.hints_for(asked);
        assert_eq!(hints.named, vec!["meeting-notes"], "{asked}");
        assert!(
            hints.mentioned.is_empty(),
            "{asked}: named, so not also mentioned"
        );
    }
    for not_asked in [
        "/Users/me/meeting-notes/today.md",
        "see a/meeting-notes",
        "/meeting-notes-old",
        "/meeting-notes.md",
        "/meeting-notes/2026",
        "/meeting",
    ] {
        assert!(catalog.hints_for(not_asked).named.is_empty(), "{not_asked}");
    }
    let both = catalog.hints_for("/meeting-notes and a report");
    assert_eq!(both.named, vec!["meeting-notes"]);
    assert_eq!(both.mentioned, vec!["report"]);
}

/// Review of 2026-09-23: a block whose later line is indented less than
/// its first was cut at a byte position — a panic on a non-ASCII
/// character there (every send failed), letters lost on an ASCII one.
#[test]
fn a_block_with_a_shallower_later_line_keeps_every_character() {
    for (text, want) in [
        (
            "---\nname: a\ndescription: |\n    first line\n  中文 second\n---\n",
            "first line\n中文 second",
        ),
        (
            "---\nname: a\ndescription: |\n   first\n  é second\n---\n",
            "first\né second",
        ),
        (
            "---\nname: a\ndescription: |\n    first\n  second line\n---\n",
            "first\nsecond line",
        ),
        (
            "---\nname: a\ndescription: >\n    first\n  second line\n---\n",
            "first second line",
        ),
    ] {
        let (header, _) = header::split(text).unwrap();
        assert_eq!(header.description.as_deref(), Some(want), "{text:?}");
    }
}

/// Review of 2026-09-23: a list written at its key's indent — what common
/// YAML writers produce — made the whole skill unusable, and a keywords
/// list under metadata was ignored.
#[test]
fn a_list_at_its_keys_indent_is_read_and_a_keywords_list_is_kept() {
    let text = "---\nname: a\ndescription: d\nallowed-tools:\n- Read\n- Grep\nmetadata:\n  keywords:\n  - tidy notes\n  - meeting notes\n  owner: me\n---\nBody\n";
    let (header, body) = header::split(text).unwrap();
    assert_eq!(header.description.as_deref(), Some("d"));
    assert_eq!(header.keywords(), vec!["tidy notes", "meeting notes"]);
    assert_eq!(
        header.metadata.last().unwrap(),
        &("owner".to_string(), "me".to_string())
    );
    assert_eq!(body, "Body\n");

    let deeper =
        "---\nname: a\ndescription: d\nmetadata:\n  keywords:\n    - one\n    - two\n---\n";
    assert_eq!(
        header::split(deeper).unwrap().0.keywords(),
        vec!["one", "two"]
    );
}

#[test]
fn a_listed_skill_is_shown_whole_whichever_place_it_is_in_and_whether_or_not_it_is_used() {
    let tmp = TempDir::new().unwrap();
    let d = dirs(&tmp);
    let bundled = d.bundled.clone().unwrap();
    write(
        &bundled,
        "weekly-report/SKILL.md",
        &skill_text("weekly-report", "Writes the weekly report.", "report"),
    );
    write(&bundled, "weekly-report/reference/tone.md", "Plain.");
    write(
        &d.user,
        "weekly-report/SKILL.md",
        &format!(
            "{}\nMy own guidance.\n",
            skill_text("weekly-report", "Mine.", "report")
        ),
    );
    write(&d.user, "broken/SKILL.md", "no header here\n");

    let built_in = shown(&d, Origin::Bundled, "weekly-report").unwrap();
    assert_eq!(
        built_in.text, "# weekly-report\n\nDo the work well.",
        "the replaced built-in skill can still be read, header off"
    );
    assert_eq!(built_in.files, vec!["reference/tone.md"]);
    assert_eq!(
        shown(&d, Origin::User, "weekly-report").unwrap().text,
        "# weekly-report\n\nDo the work well.\n\nMy own guidance."
    );
    assert_eq!(
        shown(&d, Origin::User, "broken").unwrap().text,
        "no header here\n",
        "a skill that is not used is shown as its file stands"
    );

    for name in [
        "../bundled/weekly-report",
        "weekly-report/reference",
        ".",
        "",
        ".hidden",
    ] {
        assert!(
            shown(&d, Origin::User, name).is_err(),
            "{name:?} is not a row"
        );
    }
    assert!(shown(&d, Origin::User, "nothing").is_err());
}

#[test]
fn a_folder_with_no_skill_file_can_still_be_found_to_show_in_finder() {
    let tmp = TempDir::new().unwrap();
    let d = dirs(&tmp);
    write(&d.user, "half-made/notes.txt", "to do");
    assert_eq!(
        folder_of(&d, Origin::User, "half-made").unwrap(),
        d.user.join("half-made")
    );
    let unread = shown(&d, Origin::User, "half-made").unwrap_err();
    assert!(unread.contains("couldn't be read"), "{unread}");
}
