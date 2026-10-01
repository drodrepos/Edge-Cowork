---
name: docx
description: Make or change Word documents (.docx) - reports, memos, letters, proposals, briefs, minutes, handouts, anything the user wants as a document file to open in Word, Pages, or Google Docs. Use when the user asks for a Word document or a .docx, names a .docx file, or wants a polished document they can print, send, or keep editing, and when changing paragraphs or table cells in an existing Word document. Do not use for spreadsheets (xlsx), slide decks (pptx), PDFs, notes or drafts the user wants as plain text or markdown, or for only reading a document (read_document does that on its own).
metadata:
  keywords: "word document, word doc, word file, docx, .docx, memo"
---

# Word documents

Two tools do the work. `create_docx` makes a new document from markdown. `edit_docx` changes paragraphs and table cells in a document that already exists and keeps everything else in it as it was: its styles, pictures, headers, comments, and the look of every paragraph it does not touch.

## 1. Plan the document before writing it

- One `#` heading for the title, `##` for sections, `###` for subsections. Never skip a level: a `###` sits under a `##`.
- Short paragraphs, one idea each. Lead with the point, then the detail.
- Use a list for steps (`1.`) or parallel items (`-`), and a table for anything compared across the same attributes.
- A report or proposal usually runs: title, a short summary, the sections, then next steps or a conclusion.

## 2. Create a new document

Call `create_docx` with the path and the whole document as `content` in markdown. What it takes:

- Headings: `#` to `######`. They become Word's heading styles, so they show in the navigation pane and a table of contents.
- Text: `**bold**`, `*italic*`, `~~struck~~`, `` `code` ``, and `[links](https://example.com)` to web or email (`mailto:`) addresses.
- Lists: `- item` and `1. step`; indent two spaces to nest. Each list numbers from its own first number.
- Tables: a header row, a `|---|` rule, then the rows. `:---`, `:---:`, and `---:` align a column left, center, or right. The header row is shaded and repeats on each page. `<br>` breaks a line inside a cell.
- `> quote`, a fenced code block, `---` for a line across the page, and `\newpage` to start a new page. Put a blank line before and after each of those two: `---` right under a line of text turns that line into a heading.
- Pictures: `![what it shows](chart.png)` places a PNG or JPEG from a working folder. A name without a folder is looked for beside the new document. A name with spaces goes in angle brackets: `![Sales by month](<Screenshot 2026-09-28 at 10.15.32.png>)`. Pictures are shrunk to fit the page, never enlarged. The words in brackets describe the picture for people who cannot see it: always write them.
- `page_size`: `"letter"` (the default) or `"a4"`. Use A4 when the user writes from a country that uses it or asks for it.

HTML, footnotes, and links to files are refused with the reasons. Put a note in the text instead of a footnote. Name a file in words instead of linking to it.

The tool refuses to replace a file that exists. Pick a new name, or change the existing file with `edit_docx`.

## 3. A Word document made from a PDF

When the Word document is to be made from a PDF (turned, converted, or rewritten from it), load the `pdf` skill with `use_skill` first and follow its steps for making a new document from a PDF: they keep the PDF's page order and links, and end your reply with what did not carry over.

## 4. Change an existing document

1. Read it first with `read_document`. The reply's `paragraphs` list gives each paragraph's number, style, and opening words, and `tables` gives each table's number. A paragraph or table with links lists each link's words and address, so a link you wrote can be checked there. Paragraphs and tables share one numbering, in order.
2. Call `edit_docx` with each change in the list for its kind. Leave the other lists empty. Every field of an entry is required.
   - `replace`: `{paragraph, find, replace}`. Change one phrase and keep the look of the words around it. The phrase must appear exactly once in the paragraph; give more of the sentence if it appears twice. Use this for corrections, dates, names, and numbers: it is the change least likely to disturb anything.
   - `rewrite`: `{paragraph, expect, text}`. The paragraph's new whole text, in the look of its first words. Bold or italic words inside it become plain, so prefer `replace` when only part of the paragraph changes.
   - `delete`: `{paragraph, expect}`. Remove the paragraph.
   - `insert`: `{paragraph, expect, where, paragraphs, style}`. New paragraphs `"before"` or `"after"` the paragraph. With `style` as `""` they take the paragraph's own look: after a bullet they are bullets in the same list, after a heading they are headings. Give the name of a paragraph style the document has, as read_document shows it, to choose another look: `"Normal"` for body text after a heading, `"Heading 2"` for a new section.
   - `cells`: `{table, row, col, expect, text}`. A table cell's new text. Rows and columns count from 1, and the header row is row 1. A cell with more than one line shows `<br>` between them in `read_document`; put `<br>` between the lines of the new text to keep them as lines.
3. `expect` is the paragraph's or cell's whole text as `read_document` showed it. The markdown line itself (`## Budget`, `- Rent`) is accepted too. `replace` needs no `expect`: the phrase itself is the check.
4. New text is plain: `**` and `#` are written as they are. `\n` starts a new line inside the paragraph.
5. All the changes are made together or not at all. Numbers always refer to the document as you read it, so several changes in one call never shift each other's numbers.
6. If anything does not match, nothing is changed and every reason comes back. Read the document again: the user may have changed it.

What the tool refuses, and what to say:

- A document with tracked changes, with Track Changes on, or protected against editing. Ask the user to accept or reject the changes, turn tracking off, or remove the protection, or to make the change themselves.
- Text inside a field such as a date, a page number, or a table of contents. The word processor fills fields in itself.
- A phrase that shares a run with a picture or a note mark. Change a phrase that avoids it.
- A file open in another program. Ask the user to close it there, then try again. Never remove the lock file yourself.

Adding a table row, changing a table's shape, headers and footers, footnotes, and pictures in an existing document are beyond these tools. Tell the user, and offer to make a new document with the change instead.

## Verification

Before telling the user the work is done:

1. Read the file back with `read_document`.
2. Check the headings run in order: one title, then sections, with no level skipped.
3. Check each change landed where you meant it, and the paragraphs around it are as they were.
4. Check tables have the header row and every row you meant, and lists are nested as intended.
5. Tell the user:
   - the file's name and where it is
   - anything you could not do, and why
