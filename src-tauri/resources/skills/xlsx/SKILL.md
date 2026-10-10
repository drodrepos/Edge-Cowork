---
name: xlsx
description: Make or change spreadsheets (.xlsx workbooks) - budgets, trackers, lists, schedules, financial models, anything tabular or computed. Use when the user asks for a spreadsheet or workbook, names an .xlsx file, or wants numbers laid out in rows and columns with totals or formulas, and when changing cells in an existing workbook. Do not use for a table inside a Word document or slide, for plain CSV exports (write those as text), or for only reading a spreadsheet (read_document does that on its own).
metadata:
  keywords: "spreadsheet, workbook, xlsx, .xlsx, excel, budget, tracker, formulas"
---

# Spreadsheets

Two tools do the work. `create_xlsx` makes a new workbook from a description of its sheets. `edit_xlsx` changes cells in a workbook that already exists and keeps everything else in it as it was. Neither computes formulas: the user's spreadsheet program computes them when the file is opened. So every formula must be right as written, and the user must be told that the values appear when they open the file.

## 1. Plan the sheet before writing it

- Decide the columns first: a header row, one column per kind of value, one row per item.
- Put inputs (amounts, rates, dates) in their own cells and compute everything else from them with formulas. Never type a number that a formula could compute: a typed total goes stale the moment an input changes.
- Keep assumptions such as a tax rate or a growth rate in one labeled cell and refer to it with an absolute reference like `$B$1`.
- A total row goes directly below the items it adds up, in bold.

## 2. Create a new workbook

Call `create_xlsx` with the path and the sheets. For each sheet:

- `rows`: rows from row 1, each a list of cells from column A. A cell is a number (`1850`, not `"1850"` and not `"$1,850"`), text, `true` or `false`, or `null` for an empty cell.
- Formulas are text starting with `=`: `"=SUM(C2:C5)"`. Separate arguments with commas.
- Dates are text like `"2026-01-15"`; they become real dates.
- `column_widths`: about 12 for numbers, 18 to 30 for labels.
- `number_formats`: by column, such as `{"C:D": "#,##0.00", "E": "0%"}`. Use `"#,##0.00"` for money, `"0%"` or `"0.0%"` for shares, `"yyyy-mm-dd"` for dates.
- `bold_rows`: the header row and any total rows.
- `freeze_rows`: `1` keeps the header in view on long sheets.

The tool refuses to replace a file that exists. Pick a new name, or change the existing file with `edit_xlsx`.

## 3. Formulas that work everywhere

Use the classic functions every spreadsheet program shares:

- Totals and counts: `SUM`, `SUMIF`, `SUMIFS`, `COUNT`, `COUNTA`, `COUNTIF`, `COUNTIFS`, `AVERAGE`, `AVERAGEIF`, `MIN`, `MAX`, `ROUND`
- Logic: `IF`, `IFERROR`, `AND`, `OR`, `NOT`
- Lookups: `INDEX` with `MATCH` (`=INDEX(C:C,MATCH("Rent",A:A,0))`), or `VLOOKUP` with `FALSE` as its last argument
- Dates: `DATE`, `TODAY`, `EOMONTH`, `EDATE`, `YEAR`, `MONTH`, `DAY`, `NETWORKDAYS`
- Text: `CONCATENATE` or `&`, `LEFT`, `RIGHT`, `MID`, `TEXT`, `TRIM`, `UPPER`, `LOWER`
- Money: `PMT`, `FV`, `PV`, `NPV`, `IRR`, `RATE`

Functions whose results spill into neighboring cells - `FILTER`, `SORT`, `UNIQUE`, `XLOOKUP`, `SEQUENCE`, and the like - are refused. Write one formula per cell with the classic functions instead.

Refer to another sheet as `Summary!B2`, and quote a name with spaces: `'Summary 2026'!B2`.

Guard divisions: `=IFERROR(C2/C6,0)` rather than `=C2/C6`, so an empty total shows 0 instead of an error.

Every formula is checked before anything is written. If a formula names a function, sheet, or name that does not exist, or is not complete, the whole call is refused with the reasons. Fix every one and send the whole call again. A formula using syntax the checker does not read (a table reference, an array constant) is written as given and listed under `unchecked_formulas`. Name those formulas to the user and say they could not be checked.

## 4. Change an existing workbook

1. Read it first with `read_document`. The grid shows each cell's value by row number and column letter, a formula with no value yet shows as the formula, and `formulas` lists each formula cell.
2. Call `edit_xlsx` with one entry in `changes` per cell. `expect` is what the cell holds now, exactly as read: its value, or its formula starting with `=`, or `""` for an empty cell. Then give the new `value`, or `clear: true`.
3. To add rows at the bottom of a sheet, use `append`; they go after the last filled row, and each row starts at column A, so put nulls first for a list that starts further right. New cells take the look of the rows above when the list repeats one, and otherwise the look the column declares, so they may come out plain; a date always becomes a date. If a column computes each row with a formula filled down, such as `=B2*C2` in D2, give every new row its own copy, such as `=B7*C7` in D7: new rows get no formulas by themselves.
4. To add an item to a list that ends in a total row, `append` would put it below the total. Instead, when the row below the total is empty, move the total down one row in the same `edit_xlsx` call: write the new item into the total row's cells, and write the total into the row below with its range grown to cover the new item. A total in row 6 summing rows 2 to 5 moves to row 7 as `=SUM(B2:B6)`. Before you do, look through every sheet's `formulas` from `read_document`, and in the same call change:
   - each formula that refers to the total's cell, such as `=B6` or `=Budget!B6`, to point at the total's new cell;
   - each formula whose range ends at the last item row, such as `=AVERAGE(Budget!B2:B5)`, so its range takes in the new item;
   - the new item's own per-row formulas, copied from the row above it, since the total row it is written into had none.

   If the row below the total is not empty, or the list is an Excel table, ask the user to insert a row above the total in their spreadsheet program, then fill it in. This tool cannot see or change charts: if the user mentions a chart of the list, tell them it will not include the new item until they extend it. The new item keeps the total row's look, and the moved total takes the column's own look instead, so if the total row was bold or bordered, tell the user. A formula's range never includes the cell the formula is in.
5. If any cell does not hold what you expected, nothing is changed. Read the sheet again: the user may have changed it.
6. If the tool says the file is open in another program, ask the user to close it there, then try again.

Formatting, other cells, charts, and sheets are kept. Changing a formula that was filled down a column is fine: the other cells keep computing as before.

## Verification

Before telling the user the work is done:

1. Read the file back with `read_document`. Check that every sheet, label, and input is where you meant it to be.
2. For each formula in `formulas`, check that its references point at the right cells: a total covers every item row and no header or blank row, and a copied formula moves with its row.
3. A formula the spreadsheet program has not computed yet shows in its cell as the formula itself, such as `=SUM(C2:C5)`. That is expected and means the formula is there: do not add it again. Do not report computed numbers you did not compute yourself.
4. Tell the user:
   - the file's name and where it is
   - that the formulas compute when they open it in their spreadsheet program
   - any formula listed under `unchecked_formulas`, and that it could not be checked
