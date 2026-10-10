---
name: pdf
description: Make or change PDFs - reports, handouts, briefs, and letters the user wants as a finished PDF; filling in a PDF form; highlighting, adding notes to, or removing notes from a PDF; deleting, turning, or reordering its pages; putting several PDFs together or taking pages out of one. Use when the user asks for a PDF, names a .pdf file to change, or wants a document fixed as it is for printing or sending. Do not use for a document the user will keep editing (docx), spreadsheets (xlsx), slide decks (pptx), or for only reading a PDF (read_document does that on its own).
metadata:
  keywords: "a pdf, as pdf, to pdf, pdf version, pdf into, pdf to word, convert the pdf, from the pdf, pdf form, fill in the form, fill out the form, fill in this form, fill out this form, combine these pdfs, merge these pdfs, combine the pdfs, merge the pdfs, split the pdf, extract pages, annotate, rotate the page"
---

# PDFs

Three tools do the work. `create_pdf` makes a new PDF from markdown. `edit_pdf` changes an existing PDF in place: its pages, its form, and its annotations. `combine_pdf` makes a new PDF from pages of existing ones.

The words printed on an existing PDF's pages cannot be changed. When the user wants different text, read the PDF, write the new version with `create_pdf` (or as a Word document if they will keep editing it: load the docx skill first, which brings `create_docx`), and say it is a new file made from the old one's text.

## 1. Choose the format

- A PDF is for a finished document: to print, send, or file. It looks the same everywhere and is hard to change.
- If the user will keep working on the text, make a Word document instead, or both.
- A PDF cannot be turned into a Word document with its layout. See "Make a new document from a PDF" below.

## 2. Create a new PDF

Call `create_pdf` with the path and the whole document as `content` in markdown:

- `#` to `######` headings: one `#` for the title, `##` for sections, never skipping a level. The first heading becomes the PDF's title.
- `**bold**`, `*italic*`, `~~struck~~`, `` `code` ``, and `[links](https://example.com)` to web or email addresses.
- `- item` and `1. step` lists; indent two spaces to nest.
- Tables with a header row and a `|---|` rule; `:---:` and `---:` center or right-align a column. The header row is shaded and repeats at the top of each page. `<br>` breaks a line inside a cell.
- `> quote`, fenced code blocks, `---` for a line across the page, and `\newpage` on its own line to start a new page. Put a blank line before and after `---` and `\newpage`.
- `![what it shows](chart.png)` places a PNG or JPEG from a working folder, shrunk to fit the page. Always describe the picture in the brackets.
- `page_size`: `"letter"` (the default) or `"a4"`.

The pages have one-inch margins and no page numbers. HTML, footnotes, and links to files are refused with the reasons. The tool refuses to replace a file that exists.

## 3. Change an existing PDF

1. Read it first with `read_document`. Each page shows its text, then whether it is turned, its pictures, links, form fields, and annotations:
   - `Turned:` says a page is shown turned, and by how many degrees clockwise.
   - `Pictures:` says how many pictures the page has. They are not read: you cannot see what they show.
   - Links are in the reply's `pages` list: each page's entry gives its `links`, each with the words it covers and where it goes: `{"text": "Read the full report", "target": "https://example.com/report"}`.
   - `Form fields:` lines give each field's name in quotes, its kind, and its value: `- "full_name" (text): "Ada"`, `- "agree" (checkbox): unchecked`, `- "plan" (choice of "Basic", "Pro"): "Basic"`.
   - `Annotations:` lines give each annotation's number, kind, who made it, and what it says or covers: `- 3: note by Sam: "Check this figure"`, `- 4: highlight on "net sales"`. The numbers run through the whole document.
2. Call `edit_pdf` with each change in the list for its kind. Leave the other lists empty. Every field of an entry is required.
   - `delete`: `{page}`. Remove a page.
   - `rotate`: `{page, degrees}`. Turn a page clockwise by 90, 180, or 270 degrees.
   - `move`: `{pages, after}`. Put pages, in the order listed, after another page; `after: 0` puts them first.
   - `fill`: `{field, value}`. The field's name exactly as shown. Text fields take any text. Checkboxes take `"checked"` or `"unchecked"`. Radio buttons and choices take one of their listed options.
   - `highlight`: `{page, find}`. Highlight every place the words appear on that page. Copy the words from the page as `read_document` shows them.
   - `note`: `{page, text, near}`. A note with `text`, placed beside the first place the words in `near` appear on the page, or in the page's top corner when `near` is `""`.
   - `remove`: `{annotation, expect}`. Take away an annotation; `expect` is what `read_document` shows it saying, or for a highlight the words it covers.
3. Every page and annotation number is the one `read_document` gave, before any of the changes. Several changes in one call never shift each other's numbers.
4. All the changes are made together or not at all. If anything does not match, nothing is changed and every reason comes back. Read the PDF again: the user may have changed it.

Tell the user, when it applies:

- Page numbers printed on the pages are part of the page: after deleting or moving pages, they no longer run in order.
- A custom page numbering some PDFs show in the viewer's page box (such as i, ii, iii for front matter) is lost when the PDF is changed; the pages themselves are kept.
- A scanned PDF has no text to highlight or find; `read_document` says when a page has none.

What the tools refuse, and what to say:

- A PDF protected against changes, or signed: changing it would remove the protection or break the signature. Tell the user; they can change it in their own PDF program.
- A signed PDF cannot be a part of `combine_pdf` either: its signature would still show in the new file, but would not be valid there. Offer to combine the other files and keep the signed one separate, or say they can combine them in their own PDF program.
- A form that also keeps its data in XML form data: the user fills it in their PDF program.
- A PDF with files attached inside it (an e-invoice's data, a portfolio's documents): saving would remove them. The user makes the change in their own PDF program.
- Signature fields: the user signs in their own PDF program.
- Read-only fields.

## 4. Put PDFs together, or take pages out

Call `combine_pdf` with the new file's path and `parts`, each `{path, pages}` in the order they go. `pages` is `"all"`, or page numbers and ranges such as `"1-3, 5"`. The same file can be a part more than once. The files taken from are left as they are. The new file keeps the first file's bookmarks, title, author, and language, and names no program as its maker. Filled-in form fields keep their values, so two filled copies of one form stay two; fields from the second and later files take new plain names, such as "text5", which `read_document` shows. Read the new file before filling any of them. Files attached inside a PDF are not carried over: say so when a part has any.

- Combine: `parts: [{path: "a.pdf", pages: "all"}, {path: "b.pdf", pages: "all"}]`.
- Take pages out: `parts: [{path: "report.pdf", pages: "4-7"}]`.
- Split: one `combine_pdf` call per new file.

## 5. Make a new document from a PDF

When the user wants a PDF as a Word document, or its text in a new PDF:

1. Read the whole PDF with `read_document`.
2. Write the new document in the PDF's own order, page by page, as `read_document` gives the pages. Do not move a heading or a paragraph from a later page to the top, even one that looks like the document's title.
3. Start each PDF page after the first with `\newpage` on its own line, so the pages break where they did, unless the user asked for one continuous document.
4. Keep the text's structure: headings as headings, lists as lists, tables as tables.
5. Keep every link as a link, with the words and the address `read_document` gave: `[Read the full report](https://example.com/report)`.
6. End your reply with this list, filled in, every time. Keep every line; write "none" where nothing applies:

   Not carried over from the PDF:
   - Pictures: (each page's count from `read_document`, or none)
   - Layout: columns, spacing, and exact positions
   - Highlights and notes: (how many, or none)
   - Turned pages: (which, or none)

   Opening the PDF itself in Word converts it with far more of its layout and its pictures kept.

## Verification

Before telling the user the work is done:

1. Read the file back with `read_document`.
2. Check the pages are the ones meant, in the order meant, and the fields and annotations say what you set.
3. Tell the user:
   - the file's name and where it is
   - anything you could not do, and why
