import { readdirSync, readFileSync, writeFileSync } from "node:fs";
import { inflateRawSync } from "node:zlib";
import { fileURLToPath } from "node:url";
import { describe, expect, it } from "vitest";
import { buildXlsx, type XlsxSpec } from "../../src/docengine/xlsx";

// The golden workbooks the core's tests read: each built here from the
// spec the core sends. `GOLDEN=1 npm test -- golden` rewrites them.
const dir = fileURLToPath(
  new URL("../../crates/edge-core/tests/golden/xlsx/", import.meta.url),
);

/**
 * Every part's text except the one holding the time it was built, read
 * from the archive's own directory.
 */
function parts(bytes: Uint8Array): Record<string, string> {
  const buf = Buffer.from(bytes);
  const end = buf.lastIndexOf(Buffer.from([0x50, 0x4b, 0x05, 0x06]));
  const count = buf.readUInt16LE(end + 10);
  let at = buf.readUInt32LE(end + 16);
  const out: Record<string, string> = {};
  for (let i = 0; i < count; i++) {
    const method = buf.readUInt16LE(at + 10);
    const size = buf.readUInt32LE(at + 20);
    const nameLen = buf.readUInt16LE(at + 28);
    const extraLen = buf.readUInt16LE(at + 30);
    const commentLen = buf.readUInt16LE(at + 32);
    const local = buf.readUInt32LE(at + 42);
    const name = buf.toString("utf8", at + 46, at + 46 + nameLen);
    const dataAt =
      local + 30 + buf.readUInt16LE(local + 26) + buf.readUInt16LE(local + 28);
    const data = buf.subarray(dataAt, dataAt + size);
    const text = (method === 8 ? inflateRawSync(data) : data).toString("utf8");
    if (name !== "docProps/core.xml") out[name] = text;
    at += 46 + nameLen + extraLen + commentLen;
  }
  return out;
}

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
