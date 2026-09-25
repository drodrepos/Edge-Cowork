use super::*;

fn scope_with<'a>(sheets: &'a [String], names: &'a [String]) -> Scope<'a> {
    Scope { sheets, names }
}

fn sheets() -> Vec<String> {
    vec!["Budget".into(), "Q1 Actuals".into(), "O'Brien".into()]
}

fn verdict(formula: &str) -> Verdict {
    let sheets = sheets();
    let names = vec!["TaxRate".to_string()];
    check(formula, &scope_with(&sheets, &names), None).verdict
}

fn text(formula: &str) -> String {
    let sheets = sheets();
    check(formula, &scope_with(&sheets, &[]), None).text
}

fn broken(formula: &str) -> String {
    match verdict(formula) {
        Verdict::Broken(reason) => reason,
        other => panic!("{formula}: expected broken, got {other:?}"),
    }
}

fn not_checked(formula: &str) -> String {
    match verdict(formula) {
        Verdict::NotChecked(reason) => reason,
        other => panic!("{formula}: expected not checked, got {other:?}"),
    }
}

#[test]
fn ordinary_budget_formulas_check() {
    for f in [
        "=SUM(B2:B10)",
        "=B2*12",
        "=IF(B2>1000,\"High\",\"Low\")",
        "=AVERAGE(Budget!B2:B10)",
        "='Q1 Actuals'!C4-B4",
        "='O''Brien'!A1",
        "=VLOOKUP(A2,$D$2:$E$20,2,FALSE)",
        "=INDEX(B:B,MATCH(\"Rent\",A:A,0))",
        "=SUMIFS(C2:C50,A2:A50,\"Food\",B2:B50,\">=\"&DATE(2026,1,1))",
        "=ROUND(B2*TaxRate,2)",
        "=-B2%",
        "=(B2+B3)/2",
        "=IFERROR(B2/C2,0)",
        "=IF(A1,,1)",
        "=PMT(0.05/12,360,-250000)",
        "=1.5e3+.5",
        "=TODAY()",
        "=SUM(2:2)",
        "=INDEX(A1:C3,1,1):INDEX(A1:C3,2,2)",
        "=A1&\" says \"\"hi\"\"\"",
        "=ISNA(#N/A)",
        "=B2<>C2",
        "=sum(b2:b3)",
        "=STDEV.S(B2:B9)",
        "=_xlfn.STDEV.S(B2:B9)",
    ] {
        assert_eq!(verdict(f), Verdict::Checked, "{f}");
    }
}

#[test]
fn the_stored_text_has_capitals_prefixes_and_no_equals_sign() {
    assert_eq!(text("=sum(b2:b3)"), "SUM(B2:B3)");
    assert_eq!(text("=stdev.s($b$2:b9)"), "_xlfn.STDEV.S($B$2:B9)");
    assert_eq!(text("=_xlfn.stdev.s(B2:B9)"), "_xlfn.STDEV.S(B2:B9)");
    assert_eq!(text("=xlookup(a1,b:b,c:c)"), "_xlfn.XLOOKUP(A1,B:B,C:C)");
    assert_eq!(
        text("=filter(A1:B9,B1:B9>0)"),
        "_xlfn._xlws.FILTER(A1:B9,B1:B9>0)"
    );
    assert_eq!(
        text("='q1 actuals'!c4 + budget!a1"),
        "'q1 actuals'!C4 + budget!A1"
    );
    assert_eq!(text("=\"sum(a1)\""), "\"sum(a1)\"");
    assert_eq!(text("A1+1"), "A1+1");
}

#[test]
fn spilling_functions_are_marked() {
    let sheets = sheets();
    let scope = scope_with(&sheets, &[]);
    assert!(check("=SORT(A1:A9)", &scope, None).spills);
    assert!(check("=XLOOKUP(A1,B:B,C:C)", &scope, None).spills);
    assert!(check("=UNIQUE(A1:A9)", &scope, None).spills);
    assert!(!check("=SUM(A1:A9)", &scope, None).spills);
    // The reviewer's SWITCH: one value, never a spill.
    let switch = check("=switch(A1,1,\"a\",\"b\")", &scope, None);
    assert!(!switch.spills);
    assert_eq!(switch.text, "_xlfn.SWITCH(A1,1,\"a\",\"b\")");
    assert!(!check("=TEXTJOIN(\",\",TRUE,A1:A9)", &scope, None).spills);
}

#[test]
fn definitely_broken_formulas_say_why() {
    assert_eq!(
        broken("=SUM(B2:B10"),
        "an opening parenthesis is never closed"
    );
    assert_eq!(
        broken("=SUM((B2:B10"),
        "2 opening parentheses are never closed"
    );
    assert_eq!(
        broken("=SUM(B2))"),
        "a closing parenthesis has no opening one"
    );
    assert_eq!(broken("=SUMM(B2:B3)"), "SUMM is not a spreadsheet function");
    assert_eq!(
        broken("=_xlfn.NOPE(1)"),
        "NOPE is not a spreadsheet function"
    );
    assert_eq!(broken("=Expenses!B2"), "there is no sheet named 'Expenses'");
    assert_eq!(
        broken("='Q2 Actuals'!B2"),
        "there is no sheet named 'Q2 Actuals'"
    );
    assert_eq!(
        broken("=B2*Rate"),
        "Rate names nothing: it is not a function, a cell, or a named range in this workbook"
    );
    assert_eq!(
        broken("=SUM(B2;B3)"),
        "arguments are separated by commas, not semicolons"
    );
    assert_eq!(
        broken("=\"open"),
        "a text value is missing its closing quote"
    );
    assert!(broken("=B2+").starts_with("the formula is not complete"));
    assert!(broken("=*B2").starts_with("an operator or separator has nothing on its left"));
    assert_eq!(broken("="), "the formula is empty");
    assert_eq!(
        broken("=ZZZ1"),
        "ZZZ1 is outside the grid, which ends at column XFD and row 1048576"
    );
    assert_eq!(
        broken("=A1048577"),
        "A1048577 is outside the grid, which ends at column XFD and row 1048576"
    );
    assert_eq!(broken("=1+2)3"), "a closing parenthesis has no opening one");
    assert_eq!(
        broken("=A1,B1"),
        "a comma separates a function's arguments and cannot stand outside its parentheses"
    );
    assert_eq!(
        broken("=1 2"),
        "two values stand side by side with no operator between them"
    );
    assert_eq!(
        broken("=5:B2"),
        "':' joins two references, and one side here is a value"
    );
    assert_eq!(broken("=#WHAT"), "#WHAT is not a spreadsheet error value");
    assert_eq!(broken("=3x"), "3x is not a number");
    assert_eq!(
        broken("=1 € 2"),
        "the character '€' has no meaning in a formula"
    );
}

#[test]
fn syntax_outside_the_subset_is_passed_and_named() {
    assert_eq!(not_checked("={1,2;3,4}"), "an array constant ({...})");
    assert_eq!(
        not_checked("=SUM(Sales[Amount])"),
        "a table or external reference ([...])"
    );
    assert_eq!(
        not_checked("=[Book2.xlsx]Sheet1!A1"),
        "a table or external reference ([...])"
    );
    assert_eq!(
        not_checked("=@A1:A9"),
        "the implicit intersection operator (@)"
    );
    assert_eq!(not_checked("=SUM(A1#)"), "a spill reference (#)");
    assert_eq!(
        not_checked("=SUM(Jan:Mar!B2)"),
        "a reference across several sheets"
    );
    assert_eq!(
        not_checked("=SUM('Jan:Mar'!B2)"),
        "a reference across several sheets"
    );
    assert_eq!(
        not_checked("=LET(x,B2*2,x+1)"),
        "LET or LAMBDA, whose names are defined inside the formula"
    );
    assert_eq!(
        not_checked("=SUM(A1:C3 B2:B9)"),
        "a space between two references (their intersection)"
    );
    assert_eq!(
        not_checked("=SUM((A1,B1))"),
        "a union of references inside parentheses"
    );
    assert_eq!(not_checked("=Budget!Total"), "a name scoped to one sheet");
}

#[test]
fn a_broken_function_name_is_found_even_behind_local_names() {
    assert_eq!(
        broken("=LET(x,1,SUMM(x))"),
        "SUMM is not a spreadsheet function"
    );
}

#[test]
fn sheet_and_name_matching_ignores_case() {
    assert_eq!(verdict("=budget!A1"), Verdict::Checked);
    assert_eq!(verdict("=B2*taxrate"), Verdict::Checked);
}

#[test]
fn shifting_moves_relative_parts_only() {
    assert_eq!(shift("B4*2", 1, 0).as_deref(), Some("B5*2"));
    assert_eq!(shift("SUM($B$2:B4)", 2, 1).as_deref(), Some("SUM($B$2:C6)"));
    assert_eq!(shift("B$4+$C5", 3, 2).as_deref(), Some("D$4+$C8"));
    assert_eq!(shift("SUM(A:A)", 5, 1).as_deref(), Some("SUM(B:B)"));
    assert_eq!(shift("SUM(2:3)", 1, 5).as_deref(), Some("SUM(3:4)"));
    assert_eq!(
        shift("'Q1 Actuals'!B4+Budget!C1", 1, 0).as_deref(),
        Some("'Q1 Actuals'!B5+Budget!C2")
    );
    assert_eq!(
        shift("IF(A2=\"B2\",B2,0)", 1, 0).as_deref(),
        Some("IF(A3=\"B2\",B3,0)")
    );
    assert_eq!(
        shift("_xlfn.STDEV.S(B2:B9)", 1, 0).as_deref(),
        Some("_xlfn.STDEV.S(B3:B10)")
    );
    assert_eq!(shift("A1", -1, 0), None);
    assert_eq!(shift("XFD1", 0, 1), None);
    assert_eq!(shift("SUM(Sales[Amount])", 1, 0), None);
}

#[test]
fn a_formula_that_reaches_its_own_cell_is_broken() {
    // Check 7's total (2026-09-24): B6 got =SUM(B3:B7), which the user's
    // program then reported as a circular reference on open.
    let sheets = sheets();
    let scope = scope_with(&sheets, &[]);
    let at = |col, row| {
        Some(Here {
            sheet: "Budget",
            col,
            row,
        })
    };
    let circular = "it includes B6, the cell it is in, which makes a circular reference";
    for f in [
        "=SUM(B3:B7)",
        "=SUM(B7:B3)",
        "=B6+1",
        "=SUM(B:B)",
        "=SUM(6:6)",
        "=Budget!B6*2",
        "=SUM(budget!B1:C9)",
    ] {
        assert_eq!(
            check(f, &scope, at(2, 6)).verdict,
            Verdict::Broken(circular.into()),
            "{f}"
        );
    }
    for f in [
        "=SUM(B3:B5)",
        "=SUM(C:C)",
        "='Q1 Actuals'!B6",
        "=SUM(B7:B9)",
        "=A6&B5",
    ] {
        assert_eq!(check(f, &scope, at(2, 6)).verdict, Verdict::Checked, "{f}");
    }
    // Position is not value: ROW, COLUMN, ROWS, and COLUMNS read only where
    // a reference is (the reviewer's =ROW(C3) in C3).
    for f in [
        "=ROW(B6)",
        "=ROWS(B3:B7)",
        "=COLUMN(B:B)+1",
        "=IF(ROW(B6)>1,1,0)",
    ] {
        assert_eq!(check(f, &scope, at(2, 6)).verdict, Verdict::Checked, "{f}");
    }
    assert_eq!(
        check("=ROW(B6)+B6", &scope, at(2, 6)).verdict,
        Verdict::Broken(circular.into())
    );
    assert_eq!(
        check("=SUM(ROW(B1),B6)", &scope, at(2, 6)).verdict,
        Verdict::Broken(circular.into())
    );
    // A broken formula keeps its own reason.
    assert_eq!(
        check("=SUMM(B6)", &scope, at(2, 6)).verdict,
        Verdict::Broken("SUMM is not a spreadsheet function".into())
    );
}
