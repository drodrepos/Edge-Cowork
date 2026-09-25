import ExcelJS from "exceljs";

/**
 * A cell as the core hands it over: its kind is already decided, and a
 * formula has already been checked and written the way the file stores
 * it. The builder interprets nothing.
 */
export type XlsxCell =
  | null
  | { t: "n"; v: number }
  | { t: "s"; v: string }
  | { t: "b"; v: boolean }
  | { t: "f"; v: string }
  | { t: "d"; v: string; f: string };

export interface XlsxSheet {
  name: string;
  rows: XlsxCell[][];
  /** Width per column from A, in characters; null keeps the default. */
  widths: (number | null)[];
  /** Number formats by 1-based column. */
  formats: { col: number; format: string }[];
  /** 1-based rows shown in bold. */
  bold_rows: number[];
  freeze_rows: number;
}

export interface XlsxSpec {
  sheets: XlsxSheet[];
}

function cellValue(cell: Exclude<XlsxCell, null>): ExcelJS.CellValue {
  switch (cell.t) {
    case "n":
    case "s":
    case "b":
      return cell.v;
    case "f":
      return { formula: cell.v } as ExcelJS.CellFormulaValue;
    case "d": {
      const [y, m, d] = cell.v.split("-").map(Number);
      return new Date(Date.UTC(y, m - 1, d));
    }
  }
}

export async function buildXlsx(spec: XlsxSpec): Promise<Uint8Array> {
  const book = new ExcelJS.Workbook();
  book.calcProperties.fullCalcOnLoad = true;
  for (const sheet of spec.sheets) {
    const ws = book.addWorksheet(
      sheet.name,
      sheet.freeze_rows > 0
        ? { views: [{ state: "frozen", ySplit: sheet.freeze_rows }] }
        : undefined,
    );
    sheet.widths.forEach((width, i) => {
      if (width != null) ws.getColumn(i + 1).width = width;
    });
    const formats = new Map(sheet.formats.map((f) => [f.col, f.format]));
    for (const [col, format] of formats) ws.getColumn(col).numFmt = format;
    const bold = new Set(sheet.bold_rows);
    sheet.rows.forEach((row, r) => {
      row.forEach((cell, c) => {
        if (cell == null) return;
        const target = ws.getCell(r + 1, c + 1);
        target.value = cellValue(cell);
        const format = cell.t === "d" ? cell.f : formats.get(c + 1);
        if (format) target.numFmt = format;
        if (bold.has(r + 1)) target.font = { bold: true };
      });
    });
    for (const r of bold) {
      if (r > sheet.rows.length) ws.getRow(r).font = { bold: true };
    }
  }
  return new Uint8Array(await book.xlsx.writeBuffer());
}
