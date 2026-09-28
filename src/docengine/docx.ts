import {
  AlignmentType,
  BorderStyle,
  Document,
  ExternalHyperlink,
  HeadingLevel,
  ImageRun,
  LevelFormat,
  Packer,
  PageBreak,
  Paragraph,
  type ParagraphChild,
  ShadingType,
  Table,
  TableCell,
  TableRow,
  TextRun,
  WidthType,
} from "docx";

/**
 * A run as the core hands it over: its text and look are settled, a
 * picture comes as base64 bytes with its size in pixels.
 */
export type DocxRun =
  | {
      t: "text";
      v: string;
      b?: boolean;
      i?: boolean;
      s?: boolean;
      code?: boolean;
      link?: string;
    }
  | { t: "br" }
  | { t: "img"; data: string; type: "png" | "jpg"; w: number; h: number; alt: string };

export type DocxBlock =
  | {
      t: "p";
      style: "normal" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6" | "quote" | "code";
      item: { list: number; level: number } | null;
      indent: number;
      runs: DocxRun[];
    }
  | { t: "table"; align: (string | null)[]; rows: DocxRun[][][] }
  | { t: "pagebreak" }
  | { t: "rule" };

export interface DocxSpec {
  /** Page size and margin in twentieths of a point. */
  page: { width: number; height: number; margin: number };
  lists: { ordered: boolean; start: number }[];
  blocks: DocxBlock[];
}

const BODY_FONT = "Arial";
const CODE_FONT = "Courier New";
const HEADING_COLOR = "1F3864";
const INDENT = 720;
const BULLETS = ["•", "◦", "▪"];

const HEADINGS = {
  h1: HeadingLevel.HEADING_1,
  h2: HeadingLevel.HEADING_2,
  h3: HeadingLevel.HEADING_3,
  h4: HeadingLevel.HEADING_4,
  h5: HeadingLevel.HEADING_5,
  h6: HeadingLevel.HEADING_6,
} as const;

const ALIGN: Record<string, (typeof AlignmentType)[keyof typeof AlignmentType]> = {
  left: AlignmentType.LEFT,
  center: AlignmentType.CENTER,
  right: AlignmentType.RIGHT,
};

function bytes(base64: string): Uint8Array {
  return Uint8Array.from(atob(base64), (c) => c.charCodeAt(0));
}

function heading(size: number, level: number, italics = false) {
  return {
    run: { font: BODY_FONT, size, bold: true, italics, color: HEADING_COLOR },
    paragraph: { spacing: { before: 240, after: 120 }, keepNext: true, outlineLevel: level },
  };
}

function children(runs: DocxRun[], bold = false): ParagraphChild[] {
  return runs.map((r) => {
    switch (r.t) {
      case "br":
        return new TextRun({ break: 1 });
      case "img":
        return new ImageRun({
          type: r.type,
          data: bytes(r.data),
          transformation: { width: r.w, height: r.h },
          altText: { name: "Picture", description: r.alt, title: r.alt },
        });
      case "text": {
        const run = new TextRun({
          text: r.v,
          bold: bold || r.b || undefined,
          italics: r.i || undefined,
          strike: r.s || undefined,
          font: r.code ? CODE_FONT : undefined,
          style: r.link ? "Hyperlink" : undefined,
        });
        return r.link ? new ExternalHyperlink({ link: r.link, children: [run] }) : run;
      }
    }
  });
}

function paragraph(block: Extract<DocxBlock, { t: "p" }>): Paragraph {
  const indent = block.indent > 0 ? { left: INDENT * block.indent } : undefined;
  const common = { children: children(block.runs), indent };
  if (block.item) {
    return new Paragraph({
      ...common,
      numbering: { reference: `list-${block.item.list}`, level: block.item.level },
    });
  }
  switch (block.style) {
    case "normal":
      return new Paragraph(common);
    case "quote":
      return new Paragraph({ ...common, style: "Quote" });
    case "code":
      return new Paragraph({ ...common, style: "Code" });
    default:
      return new Paragraph({ ...common, heading: HEADINGS[block.style] });
  }
}

function table(block: Extract<DocxBlock, { t: "table" }>, textWidth: number): Table {
  const cols = Math.max(1, ...block.rows.map((r) => r.length));
  const width = Math.floor(textWidth / cols);
  const border = { style: BorderStyle.SINGLE, size: 4, color: "BFBFBF" };
  return new Table({
    width: { size: textWidth, type: WidthType.DXA },
    columnWidths: Array.from({ length: cols }, () => width),
    borders: {
      top: border,
      bottom: border,
      left: border,
      right: border,
      insideHorizontal: border,
      insideVertical: border,
    },
    rows: block.rows.map(
      (row, r) =>
        new TableRow({
          tableHeader: r === 0,
          children: Array.from({ length: cols }, (_, c) => {
            const align = block.align[c];
            return new TableCell({
              width: { size: width, type: WidthType.DXA },
              margins: { top: 60, bottom: 60, left: 100, right: 100 },
              shading:
                r === 0 ? { type: ShadingType.CLEAR, color: "auto", fill: "F2F2F2" } : undefined,
              children: [
                new Paragraph({
                  alignment: align ? ALIGN[align] : undefined,
                  spacing: { before: 0, after: 0 },
                  children: children(row[c] ?? [], r === 0),
                }),
              ],
            });
          }),
        }),
    ),
  });
}

export async function buildDocx(spec: DocxSpec): Promise<Uint8Array> {
  const textWidth = spec.page.width - 2 * spec.page.margin;
  const body: (Paragraph | Table)[] = spec.blocks.map((block) => {
    switch (block.t) {
      case "p":
        return paragraph(block);
      case "table":
        return table(block, textWidth);
      case "pagebreak":
        return new Paragraph({ children: [new PageBreak()] });
      case "rule":
        return new Paragraph({ thematicBreak: true });
    }
  });
  const doc = new Document({
    creator: "",
    lastModifiedBy: "",
    styles: {
      default: {
        document: {
          run: { font: BODY_FONT, size: 22 },
          paragraph: { spacing: { after: 160, line: 276 } },
        },
        title: heading(40, 0),
        heading1: heading(40, 0),
        heading2: heading(32, 1),
        heading3: heading(26, 2),
        heading4: heading(24, 3, true),
        heading5: heading(22, 4),
        heading6: heading(22, 5, true),
      },
      paragraphStyles: [
        {
          id: "Quote",
          name: "Quote",
          next: "Normal",
          quickFormat: true,
          run: { italics: true, color: "404040" },
          paragraph: { indent: { left: INDENT } },
        },
        {
          id: "Code",
          name: "Code",
          run: { font: CODE_FONT, size: 20 },
          paragraph: {
            spacing: { before: 0, after: 0, line: 240 },
            shading: { type: ShadingType.CLEAR, color: "auto", fill: "F2F2F2" },
          },
        },
      ],
    },
    numbering: {
      config: spec.lists.map((list, i) => ({
        reference: `list-${i}`,
        levels: Array.from({ length: 9 }, (_, level) => ({
          level,
          format: list.ordered ? LevelFormat.DECIMAL : LevelFormat.BULLET,
          text: list.ordered ? `%${level + 1}.` : BULLETS[level % BULLETS.length],
          start: list.start,
          alignment: AlignmentType.LEFT,
          style: { paragraph: { indent: { left: INDENT * (level + 1), hanging: 360 } } },
        })),
      })),
    },
    sections: [
      {
        properties: {
          page: {
            size: { width: spec.page.width, height: spec.page.height },
            margin: {
              top: spec.page.margin,
              right: spec.page.margin,
              bottom: spec.page.margin,
              left: spec.page.margin,
            },
          },
        },
        children: body,
      },
    ],
  });
  return new Uint8Array(await Packer.toArrayBuffer(doc));
}
