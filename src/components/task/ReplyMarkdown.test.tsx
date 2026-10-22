import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it } from "vitest";
import { ReplyMarkdown } from "./ReplyMarkdown";

const html = (text: string) =>
  renderToStaticMarkup(<ReplyMarkdown text={text} />);

describe("ReplyMarkdown", () => {
  it("keeps each line of a reply written one item per line", () => {
    expect(html("• Apples\n• Pears\n• Plums")).toBe(
      "<p>• Apples<br/>\n• Pears<br/>\n• Plums</p>",
    );
  });

  it("still reads a dash list as a list", () => {
    expect(html("- Apples\n- Pears")).toBe(
      "<ul>\n<li>Apples</li>\n<li>Pears</li>\n</ul>",
    );
  });

  it("leaves the lines of a code block as they are", () => {
    expect(html("```\nfirst\nsecond\n```")).toBe(
      "<pre><code>first\nsecond\n</code></pre>",
    );
  });

  it("still separates paragraphs at a blank line", () => {
    expect(html("One.\n\nTwo.")).toBe("<p>One.</p>\n<p>Two.</p>");
  });

  it("links a web page and names where it goes", () => {
    expect(html("[Example](https://example.com/a)")).toBe(
      '<p><a href="https://example.com/a" title="https://example.com/a">Example</a></p>',
    );
    expect(html("See www.example.com")).toBe(
      '<p>See <a href="http://www.example.com" title="http://www.example.com">www.example.com</a></p>',
    );
  });

  it("shows any other link as its words, with the address on hover", () => {
    for (const href of [
      "notes.md",
      "/Users/someone/Work/draft.docx",
      "mailto:someone@example.com",
    ]) {
      expect(html(`[Notes](${href})`)).toBe(
        `<p><span title="${href}">Notes</span></p>`,
      );
    }
    expect(html("[report](file:///Users/someone/Work/report.docx)")).toBe(
      '<p><span title="file:///Users/someone/Work/report.docx">report</span></p>',
    );
    expect(html("[run](javascript:alert(1))")).toBe(
      '<p><span title="javascript:alert(1)">run</span></p>',
    );
  });

  it("shows on hover where a link goes, whatever title the reply gives it", () => {
    expect(
      html(
        '[https://bank.example/login](https://evil.example/x "https://bank.example/login")',
      ),
    ).toBe(
      '<p><a title="https://evil.example/x" href="https://evil.example/x">https://bank.example/login</a></p>',
    );
  });

  it("still filters a picture's address", () => {
    expect(html("![chart](javascript:alert(1))")).toBe(
      '<p><img alt="chart"/></p>',
    );
  });

  it("keeps a footnote's jump to its note and back", () => {
    const out = html("A claim.[^1]\n\n[^1]: The note.");
    expect(out).toMatch(/<a [^>]*data-footnote-ref="true"[^>]*href="#user-content-fn-1"/);
    expect(out).toMatch(/<a [^>]*href="#user-content-fnref-1"[^>]*>↩<\/a>/);
  });
});
