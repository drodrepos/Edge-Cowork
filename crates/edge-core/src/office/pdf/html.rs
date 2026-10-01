//! A new PDF's page as HTML, written by the core from the markdown's
//! settled blocks: every character escaped, one stylesheet, pictures
//! inline, no script and nothing fetched. Beside it, the text the printed
//! pages must hold, in order, for the read-back.

use crate::office::markdown::{Block, Doc, Run, Style, runs_text};

use super::Paper;

/// The element that ends a page.
pub const PAGE_BREAK: &str = "<div class=\"page-break\"></div>";

/// A picture as the page takes it.
pub struct Picture {
    /// The file's bytes in base64.
    pub data: String,
    /// "png" or "jpg".
    pub kind: &'static str,
    pub width: u32,
    pub height: u32,
}

/// What the printed pages must hold, in order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Expect {
    /// A block's text; `new_page` when a page break comes before it.
    Text { text: String, new_page: bool },
    /// A table's cells, each somewhere after what came before.
    Cells(Vec<String>),
}

/// Points a list level is indented by.
const INDENT: f64 = 18.0;
/// CSS pixels to points, as WebKit prints them.
const PT_PER_PX: f64 = 0.75;

const STYLE: &str = "\
html { -webkit-print-color-adjust: exact; }
body { margin: 0; font-family: \"Helvetica Neue\", Helvetica, Arial, sans-serif; font-size: 11pt; line-height: 1.4; color: #1a1a1a; font-variant-ligatures: none; overflow-wrap: break-word; }
h1, h2, h3, h4, h5, h6 { line-height: 1.2; margin: 14pt 0 6pt; break-after: avoid; page-break-after: avoid; }
h1 { font-size: 22pt; margin-top: 0; }
h2 { font-size: 17pt; }
h3 { font-size: 14pt; }
h4 { font-size: 12pt; }
h5 { font-size: 11pt; }
h6 { font-size: 11pt; font-weight: normal; font-style: italic; }
p { margin: 0 0 8pt; }
p.li { margin-bottom: 3pt; }
.mark { display: inline-block; width: 18pt; margin-left: -18pt; }
blockquote { margin: 0 0 8pt; padding-left: 10pt; border-left: 3pt solid #c8c8c8; color: #444; }
pre { margin: 0 0 8pt; padding: 6pt 8pt; background: #f2f2f2; font: 9.5pt Menlo, monospace; white-space: pre-wrap; }
code { font: 0.9em Menlo, monospace; background: #f2f2f2; }
pre code { background: none; font-size: 1em; }
a { color: #1a55a8; }
table { border-collapse: collapse; margin: 0 0 10pt; font-size: 10pt; }
th, td { border: 0.75pt solid #999; padding: 3pt 6pt; vertical-align: top; }
th { background: #e8e8e8; font-weight: bold; }
thead { display: table-header-group; }
tr { break-inside: avoid; page-break-inside: avoid; }
hr { border: none; border-top: 0.75pt solid #999; margin: 10pt 0; }
img { max-width: 100%; }
.page-break { break-after: page; page-break-after: always; }
";

fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

struct Writer<'p> {
    pictures: &'p mut dyn FnMut(&str) -> Option<Picture>,
    /// The widest and tallest a picture may be, in CSS pixels.
    max_width: f64,
    max_height: f64,
}

impl Writer<'_> {
    fn runs(&mut self, runs: &[Run], out: &mut String) {
        for run in runs {
            match run {
                Run::Text {
                    text,
                    bold,
                    italic,
                    strike,
                    code,
                    link,
                } => {
                    let mut open = String::new();
                    let mut close = Vec::new();
                    if let Some(href) = link {
                        open.push_str(&format!("<a href=\"{}\">", escape(href)));
                        close.push("</a>");
                    }
                    for (on, tag) in [
                        (bold, "strong"),
                        (italic, "em"),
                        (strike, "s"),
                        (code, "code"),
                    ] {
                        if *on {
                            open.push_str(&format!("<{tag}>"));
                            close.push(match tag {
                                "strong" => "</strong>",
                                "em" => "</em>",
                                "s" => "</s>",
                                _ => "</code>",
                            });
                        }
                    }
                    out.push_str(&open);
                    out.push_str(&escape(text));
                    for c in close.iter().rev() {
                        out.push_str(c);
                    }
                }
                Run::Break => out.push_str("<br>"),
                Run::Image { src, alt } => {
                    if let Some(p) = (self.pictures)(src) {
                        let (w, h) = fit(p.width, p.height, self.max_width, self.max_height);
                        let mime = if p.kind == "png" { "png" } else { "jpeg" };
                        out.push_str(&format!(
                            "<img src=\"data:image/{mime};base64,{}\" alt=\"{}\" style=\"width: {w:.0}px; height: {h:.0}px\">",
                            p.data,
                            escape(alt)
                        ));
                    }
                }
            }
        }
    }
}

/// A picture's size shrunk to fit, never enlarged.
fn fit(width: u32, height: u32, max_width: f64, max_height: f64) -> (f64, f64) {
    let (w, h) = (f64::from(width.max(1)), f64::from(height.max(1)));
    let scale = (max_width / w).min(max_height / h).min(1.0);
    (w * scale, h * scale)
}

/// The list mark of each list item, by the lists' own numbering: a
/// bullet, or the item's number in its list.
fn marks(doc: &Doc) -> Vec<Option<String>> {
    let mut next: Vec<u64> = doc.lists.iter().map(|l| l.start).collect();
    doc.blocks
        .iter()
        .map(|b| match b {
            Block::Para(p) => p.item.map(|item| {
                if doc.lists[item.list].ordered {
                    let n = next[item.list];
                    next[item.list] += 1;
                    format!("{n}.")
                } else {
                    "•".to_string()
                }
            }),
            _ => None,
        })
        .collect()
}

/// The page for `doc` on `paper`, and the text its printed pages must
/// hold. `pictures` gives each picture by the name the markdown used.
pub fn page(
    doc: &Doc,
    title: &str,
    paper: Paper,
    pictures: &mut dyn FnMut(&str) -> Option<Picture>,
) -> (String, Vec<Expect>) {
    let text_width = (paper.width - 2.0 * paper.margin) / PT_PER_PX;
    let text_height = (paper.height - 2.0 * paper.margin) / PT_PER_PX * 0.9;
    let mut w = Writer {
        pictures,
        max_width: text_width,
        max_height: text_height,
    };
    let mut body = String::new();
    let mut expect = Vec::new();
    let mut new_page = false;
    for (block, mark) in doc.blocks.iter().zip(marks(doc)) {
        match block {
            Block::Para(p) => {
                let pad = INDENT * p.item.map_or(p.indent, |i| i.level + 1) as f64;
                let style = if pad > 0.0 {
                    format!(" style=\"padding-left: {pad}pt\"")
                } else {
                    String::new()
                };
                let mut inner = String::new();
                if let Some(mark) = &mark {
                    inner.push_str(&format!("<span class=\"mark\">{}</span>", escape(mark)));
                }
                w.runs(&p.runs, &mut inner);
                let html = match p.style {
                    Style::Heading(n) => format!("<h{n}{style}>{inner}</h{n}>"),
                    Style::Quote => format!("<blockquote{style}>{inner}</blockquote>"),
                    Style::Code => format!(
                        "<pre{style}><code>{}</code></pre>",
                        inner.replace("<br>", "\n")
                    ),
                    Style::Normal if mark.is_some() => {
                        format!("<p class=\"li\"{style}>{inner}</p>")
                    }
                    Style::Normal => format!("<p{style}>{inner}</p>"),
                };
                body.push_str(&html);
                body.push('\n');
                // The list mark is drawn by the stylesheet in the margin;
                // where a reader of the page puts it among the words
                // depends on the layout, so the read-back holds the page
                // to the paragraph's own text.
                expect.push(Expect::Text {
                    text: runs_text(&p.runs),
                    new_page,
                });
                new_page = false;
            }
            Block::Table { align, rows } => {
                let cols = rows.iter().map(Vec::len).max().unwrap_or(0);
                let cell_width = text_width / cols.max(1) as f64;
                let saved = (w.max_width, w.max_height);
                w.max_width = cell_width;
                body.push_str("<table>\n");
                let mut cells = Vec::new();
                for (r, row) in rows.iter().enumerate() {
                    if r == 0 {
                        body.push_str("<thead>");
                    } else if r == 1 {
                        body.push_str("<tbody>");
                    }
                    body.push_str("<tr>");
                    for c in 0..cols {
                        let tag = if r == 0 { "th" } else { "td" };
                        let a = align
                            .get(c)
                            .copied()
                            .flatten()
                            .map(|a| format!(" style=\"text-align: {a}\""))
                            .unwrap_or_default();
                        let mut inner = String::new();
                        if let Some(cell) = row.get(c) {
                            w.runs(cell, &mut inner);
                            cells.push(runs_text(cell));
                        }
                        body.push_str(&format!("<{tag}{a}>{inner}</{tag}>"));
                    }
                    body.push_str("</tr>\n");
                    if r == 0 {
                        body.push_str("</thead>");
                    }
                }
                if rows.len() > 1 {
                    body.push_str("</tbody>");
                }
                body.push_str("</table>\n");
                (w.max_width, w.max_height) = saved;
                expect.push(Expect::Cells(cells));
                new_page = false;
            }
            Block::PageBreak => {
                body.push_str(PAGE_BREAK);
                body.push('\n');
                new_page = true;
            }
            Block::Rule => body.push_str("<hr>\n"),
        }
    }
    let html = format!(
        "<!doctype html>\n<html><head><meta charset=\"utf-8\">\
<meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none'; style-src 'unsafe-inline'; img-src data:\">\
<title>{}</title><style>\n{STYLE}</style></head>\n<body>{body}</body></html>\n",
        escape(title)
    );
    (html, expect)
}

/// Letters and digits only: what survives any way a PDF's text comes
/// back, with its spacing, line wrapping, quotes, and bullets aside.
fn letters(text: &str) -> String {
    text.chars().filter(|c| c.is_alphanumeric()).collect()
}

fn opening(text: &str) -> String {
    let flat: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let short: String = flat.chars().take(60).collect();
    if flat.chars().count() > 60 {
        format!("{short}…")
    } else {
        short
    }
}

/// Whether printed `pages` hold everything `expect` asks for, in order,
/// each page break starting a new page.
pub fn check_printed(pages: &[String], expect: &[Expect]) -> Result<(), String> {
    let mut all = String::new();
    let mut starts = Vec::new();
    for page in pages {
        starts.push(all.len());
        all.push_str(&letters(page));
    }
    let mut cursor = 0;
    for e in expect {
        match e {
            Expect::Text { text, new_page } => {
                let key = letters(text);
                if key.is_empty() {
                    continue;
                }
                let Some(at) = all[cursor..].find(&key).map(|p| p + cursor) else {
                    return Err(format!(
                        "the text \"{}\" is missing from the printed pages",
                        opening(text)
                    ));
                };
                if *new_page && !starts.contains(&at) {
                    return Err(format!(
                        "the page break before \"{}\" did not start a new page",
                        opening(text)
                    ));
                }
                cursor = at + key.len();
            }
            Expect::Cells(cells) => {
                let mut end = cursor;
                for cell in cells {
                    let key = letters(cell);
                    if key.is_empty() {
                        continue;
                    }
                    let Some(at) = all[cursor..].find(&key).map(|p| p + cursor) else {
                        return Err(format!(
                            "the table cell \"{}\" is missing from the printed pages",
                            opening(cell)
                        ));
                    };
                    end = end.max(at + key.len());
                }
                cursor = end;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::office::markdown::parse;
    use crate::office::pdf::LETTER;

    fn made(md: &str) -> (String, Vec<Expect>) {
        page(&parse(md).unwrap(), "T", LETTER, &mut |_| None)
    }

    #[test]
    fn every_character_is_escaped_and_nothing_is_fetched() {
        let (html, _) = made("# A \\<b\\> & b\n\nThe \"quote\" & 'apostrophe' \\<script\\>x\n");
        assert!(!html.contains("<script>"), "{html}");
        assert!(html.contains("&lt;script&gt;x"), "{html}");
        assert!(html.contains("<h1>A &lt;b&gt; &amp; b</h1>"), "{html}");
        assert!(
            html.contains("The &quot;quote&quot; &amp; &#39;apostrophe&#39;"),
            "{html}"
        );
        assert!(html.contains("default-src 'none'"), "{html}");
    }

    #[test]
    fn lists_number_on_their_own_and_nest() {
        let (html, expect) = made("3. three\n4. four\n   - inner\n\n- dot\n");
        assert!(
            html.contains("<span class=\"mark\">3.</span>three"),
            "{html}"
        );
        assert!(
            html.contains("<span class=\"mark\">4.</span>four"),
            "{html}"
        );
        assert!(
            html.contains("padding-left: 36pt\"><span class=\"mark\">•</span>inner"),
            "{html}"
        );
        let texts: Vec<&str> = expect
            .iter()
            .filter_map(|e| match e {
                Expect::Text { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(texts, ["three", "four", "inner", "dot"]);
    }

    #[test]
    fn a_link_and_a_picture_carry_only_what_they_name() {
        let md = "[site](https://example.com/?a=1&b=\"2\") ![a \"cat\"](cat.png)\n";
        let (html, _) = page(&parse(md).unwrap(), "T", LETTER, &mut |src| {
            assert_eq!(src, "cat.png");
            Some(Picture {
                data: "AAAA".into(),
                kind: "png",
                width: 2000,
                height: 1000,
            })
        });
        assert!(
            html.contains("<a href=\"https://example.com/?a=1&amp;b=&quot;2&quot;\">site</a>"),
            "{html}"
        );
        assert!(html.contains("alt=\"a &quot;cat&quot;\""), "{html}");
        assert!(html.contains("width: 624px; height: 312px"), "{html}");
    }

    /// First live run, 2026-09-30: PDFKit read the page back with each
    /// item's number away from its words, and a PDF that printed every
    /// word was refused three times.
    #[test]
    fn a_list_number_read_back_away_from_its_words_is_not_missing_text() {
        let (_, expect) =
            made("## Next steps\n\n1. Confirm next year’s crop plan.\n2. Refresh compost.\n");
        let pages = vec![
            "Next steps\nConfirm next year’s crop plan.\nRefresh compost.\n1.\n2.".to_string(),
        ];
        check_printed(&pages, &expect).unwrap();
    }

    #[test]
    fn the_read_back_holds_the_pages_to_the_text_in_order() {
        let (_, expect) = made(
            "# Title\n\nFirst “para”.\n\n\\newpage\n\nSecond page.\n\n| a | b |\n|---|---|\n| 1 | 2 |\n",
        );
        let good = vec![
            "Title\nFirst \"para\".".to_string(),
            "Second\npage.\na b\n1 2".to_string(),
        ];
        check_printed(&good, &expect).unwrap();

        let lost = vec!["Title\nFirst para.".to_string(), "a b\n1 2".to_string()];
        assert_eq!(
            check_printed(&lost, &expect).unwrap_err(),
            "the text \"Second page.\" is missing from the printed pages"
        );
        let unbroken = vec!["Title First para. Second page. a b 1 2".to_string()];
        assert_eq!(
            check_printed(&unbroken, &expect).unwrap_err(),
            "the page break before \"Second page.\" did not start a new page"
        );
        let cell_lost = vec![
            "Title First para.".to_string(),
            "Second page. a b 1".to_string(),
        ];
        assert_eq!(
            check_printed(&cell_lost, &expect).unwrap_err(),
            "the table cell \"2\" is missing from the printed pages"
        );
    }
}
