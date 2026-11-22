import { describe, expect, it } from "vitest";
import text from "../../DISCLAIMER.md?raw";
import { POINT_ICONS } from "@/components/onboarding/pointIcons";
import { inlineParts, parseDisclaimer } from "./disclaimer";

describe("the disclaimer file", () => {
  const doc = parseDisclaimer(text);

  it("reads as a title, an introduction and its points", () => {
    expect(doc.title).toBe("Before you start");
    expect(doc.intro).toMatch(/^Edge Cowork works on files on this Mac/);
    expect(doc.points.map((p) => p.lead)).toEqual([
      "Only the folders you choose.",
      "Deleted files go to the Trash.",
      "Commands can change files directly.",
      "What leaves this Mac.",
      "Check the results.",
      "Provided as is.",
    ]);
  });

  it("has one icon for every point", () => {
    expect(POINT_ICONS).toHaveLength(doc.points.length);
  });

  it("links the full license", () => {
    const parts = inlineParts(doc.points[doc.points.length - 1].text);
    expect(parts[parts.length - 1]).toEqual({
      link: "Read the full license",
      href: "https://www.apache.org/licenses/LICENSE-2.0",
    });
  });
});

describe("parseDisclaimer", () => {
  it("joins a point written over several lines", () => {
    const doc = parseDisclaimer("# T\n\nIntro.\n\n**Lead.** One\ntwo.\n");
    expect(doc.points).toEqual([{ lead: "Lead.", text: "One two." }]);
  });

  it("refuses a paragraph that is not a point", () => {
    expect(() => parseDisclaimer("# T\n\nIntro.\n\nLoose text.")).toThrow();
  });
});

describe("inlineParts", () => {
  it("keeps the text around a link and leaves plain text whole", () => {
    expect(inlineParts("See [this](https://a.example/x) now.")).toEqual([
      { text: "See " },
      { link: "this", href: "https://a.example/x" },
      { text: " now." },
    ]);
    expect(inlineParts("No links.")).toEqual([{ text: "No links." }]);
  });

  it("does not make a link of an address that is not https", () => {
    expect(inlineParts("[x](http://a.example)")).toEqual([
      { text: "[x](http://a.example)" },
    ]);
  });
});
