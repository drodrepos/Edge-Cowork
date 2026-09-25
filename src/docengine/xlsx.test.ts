import { describe, expect, it } from "vitest";
import ExcelJS from "exceljs";
import { buildXlsx, type XlsxSpec } from "./xlsx";

async function reopen(bytes: Uint8Array) {
  const book = new ExcelJS.Workbook();
  await book.xlsx.load(bytes.buffer as ArrayBuffer);
  return book;
}

describe("buildXlsx", () => {
  it("writes every kind of cell where the spec puts it", async () => {
    const spec: XlsxSpec = {
      sheets: [
        {
          name: "Budget",
          rows: [
            [
              { t: "s", v: "Item" },
              { t: "s", v: "Amount" },
              { t: "s", v: "Paid" },
              { t: "s", v: "Due" },
            ],
            [
              { t: "s", v: "Rent" },
              { t: "n", v: 1200 },
              { t: "b", v: true },
              { t: "d", v: "2026-01-15", f: "yyyy-mm-dd" },
            ],
            [null, { t: "f", v: "SUM(B2:B2)" }],
          ],
          widths: [24, null, 8],
          formats: [{ col: 2, format: "#,##0.00" }],
          bold_rows: [1],
          freeze_rows: 1,
        },
        {
          name: "Notes",
          rows: [[{ t: "s", v: "=not a formula" }]],
          widths: [],
          formats: [],
          bold_rows: [],
          freeze_rows: 0,
        },
      ],
    };
    const book = await reopen(await buildXlsx(spec));
    expect(book.worksheets.map((w) => w.name)).toEqual(["Budget", "Notes"]);
    const ws = book.getWorksheet("Budget")!;
    expect(ws.getCell("A2").value).toBe("Rent");
    expect(ws.getCell("B2").value).toBe(1200);
    expect(ws.getCell("B2").numFmt).toBe("#,##0.00");
    expect(ws.getCell("C2").value).toBe(true);
    expect((ws.getCell("D2").value as Date).toISOString()).toBe(
      "2026-01-15T00:00:00.000Z",
    );
    expect(ws.getCell("D2").numFmt).toBe("yyyy-mm-dd");
    expect(ws.getCell("A3").value).toBeNull();
    expect(ws.getCell("B3").value).toEqual({ formula: "SUM(B2:B2)" });
    expect(ws.getCell("A1").font?.bold).toBe(true);
    expect(ws.getCell("A2").font?.bold).toBeFalsy();
    expect(ws.getColumn(1).width).toBe(24);
    expect(ws.views[0]).toMatchObject({ state: "frozen", ySplit: 1 });
    expect(book.getWorksheet("Notes")!.getCell("A1").value).toBe(
      "=not a formula",
    );
  });
});
