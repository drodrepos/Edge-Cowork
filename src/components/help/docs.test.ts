import { describe, expect, it } from "vitest";
import { DOCS, DOC_FILES } from "./docs";

describe("the help docs", () => {
  it("are the seven docs in order, each titled by its first heading", () => {
    expect(DOCS.map((d) => d.title)).toEqual([
      "Getting started",
      "Working folders",
      "Cards and Always allow",
      "Deleted files and file backups",
      "Tasks, projects and profiles",
      "Skills",
      "Models and what leaves this Mac",
    ]);
  });

  it("link only to each other or to web pages", () => {
    for (const doc of DOCS) {
      for (const [, href] of doc.text.matchAll(/\]\(([^)]+)\)/g)) {
        const known = DOC_FILES.includes(href) || /^https:\/\//.test(href);
        expect(known, `${doc.file} links to ${href}`).toBe(true);
      }
    }
  });
});
