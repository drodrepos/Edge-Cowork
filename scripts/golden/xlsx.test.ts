import { readdirSync, readFileSync, writeFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { describe, expect, it } from "vitest";
import { buildXlsx, type XlsxSpec } from "../../src/docengine/xlsx";
import { parts } from "./parts";

// The golden workbooks the core's tests read: each built here from the
// spec the core sends. `GOLDEN=1 npm test -- golden` rewrites them.
const dir = fileURLToPath(
  new URL("../../crates/edge-core/tests/golden/xlsx/", import.meta.url),
);

describe("golden workbooks", () => {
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
      ) as XlsxSpec;
      const built = await buildXlsx(spec);
      if (process.env.GOLDEN) writeFileSync(`${dir}${name}.xlsx`, built);
      const stored = new Uint8Array(readFileSync(`${dir}${name}.xlsx`));
      expect(parts(built)).toEqual(parts(stored));
    });
  }
});
