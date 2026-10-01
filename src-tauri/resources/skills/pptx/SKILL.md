---
name: pptx
description: Make or change PowerPoint decks (.pptx) - presentations, pitch decks, briefings, training slides, quarterly reviews, anything the user wants as slides to show or send, in PowerPoint, Keynote, or Google Slides. Use when the user asks for a presentation, a deck, slides, or a .pptx, names a .pptx file, or wants to change the text of slides in an existing deck or copy a slide. Do not use for Word documents (docx), spreadsheets (xlsx), PDFs, or for only reading a deck (read_document does that on its own).
metadata:
  keywords: "powerpoint, pptx, .pptx, slide deck, slides, presentation, keynote"
---

# Decks

Two tools do the work. `create_pptx` makes a new deck from slides in named layouts, drawn in one palette. `edit_pptx` changes the text of slides in a deck that already exists, or copies a slide, and keeps everything else in it as it was.

## 1. Plan the deck before building it

A deck is read at a glance. Plan it as a story first, then give each slide one job.

- Start with a `title` slide and end with a `closing` slide. They are drawn dark, and so are `section` dividers; the slides between are light. That rhythm is the design, so keep it.
- One idea per slide. The title says the idea as a sentence: "Revenue rose 12% in the third quarter", not "Revenue".
- Keep bullets to six or fewer, one line each. Put the detail in the speaker notes (`notes`), where the presenter can read it.
- A deck of more than eight slides needs `section` slides between its parts.
- Nothing on a slide should need scrolling or squinting. If it does not fit, split it over two slides.

## 2. Choose each slide's layout

| Layout | Use it for | Fields it shows |
|---|---|---|
| `title` | The opening slide | `title`, `subtitle` |
| `section` | A divider between parts | `title`, `subtitle` |
| `bullets` | Points, steps, a short list | `title`, `bullets` (up to 8, aim for 6) |
| `two_columns` | Before and after, pros and cons, two options | `title`, `columns`: exactly two, each `{heading, bullets}` (up to 6) |
| `table` | Figures compared across the same measures | `title`, `table` (rows of cells, the first row the header; up to 16 rows and 8 columns) |
| `big_number` | One figure that makes the point | `title`, `number` ("42%", "$1.2M"), `caption` |
| `picture` | A photo, screenshot, or diagram | `title`, `picture`, `caption` |
| `chart` | A trend, a comparison, or shares | `title`, `chart`, `caption` |
| `closing` | The last slide: thanks, questions, next steps, contact | `title`, `subtitle` |

Every slide has a `title`, and any slide can have `notes`. Give each slide only the fields its layout shows; leave the others empty. A field with content on a layout that does not show it is refused.

- Bullets: one string each. Start a bullet with two spaces to set it under the one before; two levels deep at most.
- Charts: `{type, categories, series}`. `bar` compares amounts across categories, `line` shows a trend over time, and `pie` shows the shares of one whole: one series, at most eight slices (put the smallest together as Other), all its values zero or more. Each series is `{name, values}` with one value per category. The chart is a real chart the user can edit, not a picture of one.
- Pictures: a PNG or JPEG in a working folder. A name without a folder is looked for beside the new deck. The picture is fitted to the slide and never stretched. The caption, or the title when there is none, becomes its description for people who cannot see it.
- Text anywhere takes `**bold**`, `*italic*`, and `[links](https://example.com)`, and no other markdown. Use bold for the key word of a bullet, not whole sentences.

## 3. Choose the palette

One palette colors the whole deck. See `references/palettes.md` for what each suits. Choose by the audience and the subject; when in doubt, `harbor` for business and `slate` for anything technical. Never mix palettes in one deck, and never ask the user to choose unless they care.

The tool refuses to replace a file that exists. Pick a new name, or change the existing deck with `edit_pptx`.

## 4. Change an existing deck

1. Read it first with `read_document`. Each entry in `slides` gives the slide's number and title, and its `shapes`: each shape's number on the slide, its kind (`title`, `subtitle`, `body`, `text box`, `shape`, `table`, `picture`, `chart`, and others), and the opening of its text. Empty placeholders are listed too. A shape with links lists each link's words and address, so a link you wrote can be checked there.
2. Call `edit_pptx` with each change in the list for its kind. Leave the other lists empty. Every field of an entry is required.
   - `replace`: `{slide, shape, find, replace}`. One phrase, kept in the look of the words around it. The phrase must appear exactly once in the shape. Use this for numbers, dates, names, and corrections, and for a table cell: `find` the cell's text. It changes text within one paragraph: write a line break inside the paragraph as `<br>`, as `read_document` shows it. To add a bullet or a line, use `rewrite`.
   - `rewrite`: `{slide, shape, expect, text}`. A text shape's whole new text, written the way `read_document` shows it. Each line is one paragraph, and `<br>` is a line break inside one, as `read_document` shows it. For bullets: `- ` before each bullet and two more spaces for each level down (`  - a sub-point`); each bullet takes the look of the bullets at its level. A bullet that shows `<br>` is one bullet: to replace it, replace the whole line. Lines you leave as they were keep their look exactly, so copy them as read; a changed line keeps the look of the words you do not change, and the file's own quotes and dashes where yours differ only in style. To change quote or dash style, use `replace`. An empty placeholder takes text this way too, with `expect` as `""`.
   - `duplicate`: `{slide, expect, after, texts}`. A copy of a slide placed after slide `after`, in the same layout and look, with any change this call makes to that slide. `expect` is the copied slide's title. `texts` gives new text for the copy's shapes as `{shape, text}`, numbered as on the slide it copies; `[]` keeps its text. Use this to add a slide like one the deck already has.
3. `expect` is the shape's whole text as `read_document` showed it: copy it as shown, with its bullet marks and `<br>`.
4. New text is plain. Blank lines are dropped.
5. All the changes are made together or not at all. Numbers always refer to the deck as you read it.

What the tool refuses, and what to say:

- A deck that asks for a password to change it. Ask the user to remove the password or make the change themselves.
- Text in a field such as a slide number or a date. The presentation program fills those in.
- Copying a slide with a chart, diagram, video, or embedded object. Ask the user to duplicate it in their presentation program.
- A file open in another program. Ask the user to close it there, then try again. Never remove the lock file yourself.

Deleting or reordering slides, changing a chart's numbers, adding pictures, and changing colors or layouts are beyond these tools. Tell the user, and offer to make a new deck with the change instead.

## Verification

Before telling the user the work is done:

1. Read the file back with `read_document`.
2. Check the slides run in the order planned, with the title slide first and the closing slide last.
3. Check each title says its slide's point, and no slide has more than six bullets.
4. Check each change landed on the slide and shape you meant, and the text around it is as it was.
5. Tell the user:
   - the file's name and where it is
   - that charts and pictures cannot be checked from here, so they should look through the deck in their presentation program
   - anything you could not do, and why
