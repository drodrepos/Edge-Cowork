import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it } from "vitest";
import { SkillGuide } from "./SkillGuide";

describe("a skill's guide in Settings", () => {
  it("keeps text written in angle brackets", () => {
    const html = renderToStaticMarkup(
      <SkillGuide text={"Save the file as <client>-<month>.docx.\n\nAsk for <your name> first."} />,
    );
    expect(html).toContain("Save the file as &lt;client&gt;-&lt;month&gt;.docx.");
    expect(html).toContain("Ask for &lt;your name&gt; first.");
  });

  it("shows a link's words without making a link", () => {
    const html = renderToStaticMarkup(
      <SkillGuide text={"See [palettes](references/palettes.md) and [the site](https://example.com)."} />,
    );
    expect(html).not.toContain("<a");
    expect(html).not.toContain("href");
    expect(html).toContain("palettes");
    expect(html).toContain("the site");
  });
});
