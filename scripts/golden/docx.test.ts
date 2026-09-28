import { readdirSync, readFileSync, writeFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { describe, expect, it } from "vitest";
import { buildDocx, type DocxSpec } from "../../src/docengine/docx";
import { parts } from "./parts";

// The golden documents the core's tests read: each built here from the
// spec the core sends. `npm run golden` rewrites them.
const dir = fileURLToPath(
  new URL("../../crates/edge-core/tests/golden/docx/", import.meta.url),
);

/** The library names each link's relationship at random. */
function steady(all: Record<string, string>): Record<string, string> {
  return Object.fromEntries(
    Object.entries(all).map(([name, text]) => [
      name,
      text.replace(/rId[A-Za-z0-9_-]{12,}/g, "rIdLINK"),
    ]),
  );
}

describe("golden documents", () => {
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
      ) as DocxSpec;
      const built = await buildDocx(spec);
      if (process.env.GOLDEN) writeFileSync(`${dir}${name}.docx`, built);
      const stored = new Uint8Array(readFileSync(`${dir}${name}.docx`));
      expect(steady(parts(built))).toEqual(steady(parts(stored)));
    });
  }
});
