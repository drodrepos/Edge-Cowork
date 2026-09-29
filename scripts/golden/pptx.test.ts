import { readdirSync, readFileSync, writeFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { describe, expect, it } from "vitest";
import { buildPptx, type PptxSpec } from "../../src/docengine/pptx";
import { parts } from "./parts";

// The golden decks the core's tests read: each built here from the spec
// the core sends. `npm run golden` rewrites them.
const dir = fileURLToPath(
  new URL("../../crates/edge-core/tests/golden/pptx/", import.meta.url),
);

/**
 * The library stamps each build with the time and a fresh id, and each
 * chart's data workbook is an archive holding its build time; the core's
 * test reads those workbooks.
 */
function steady(all: Record<string, string>): Record<string, string> {
  return Object.fromEntries(
    Object.entries(all)
      .filter(([name]) => !name.startsWith("ppt/embeddings/"))
      .map(([name, text]) => [
      name,
      text
        .replace(/\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d(\.\d+)?Z/g, "TIME")
        .replace(/\{[0-9A-F]{8}-[0-9A-F]{4}-[0-9A-F]{4}-[0-9A-F]{4}-[0-9A-F]{12}\}/gi, "{ID}"),
    ]),
  );
}

describe("golden decks", () => {
  const cases = readdirSync(dir)
    .filter((f) => f.endsWith(".engine.json"))
    .map((f) => f.replace(".engine.json", ""));

  it("has at least one case", () => {
    expect(cases.length).toBeGreaterThan(0);
  });

  for (const name of cases) {
    it(`${name} is what the builder makes from its spec`, async () => {
      const spec = JSON.parse(
        readFileSync(`${dir}${name}.engine.json`, "utf8"),
      ) as PptxSpec;
      const built = await buildPptx(spec);
      if (process.env.GOLDEN) writeFileSync(`${dir}${name}.pptx`, built);
      const stored = new Uint8Array(readFileSync(`${dir}${name}.pptx`));
      expect(steady(parts(built))).toEqual(steady(parts(stored)));
    });
  }
});
