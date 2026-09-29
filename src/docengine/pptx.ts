import pptxgen from "pptxgenjs";

/**
 * A run as the core hands it over: its text and look are settled.
 */
export type PptxRun =
  | { t: "text"; v: string; b?: boolean; i?: boolean; s?: boolean; code?: boolean; link?: string }
  | { t: "br" };

export interface PptxPara {
  level: number;
  runs: PptxRun[];
}

export type TextSlot =
  | "title"
  | "subtitle"
  | "body"
  | "left_heading"
  | "left"
  | "right_heading"
  | "right"
  | "number"
  | "caption";

export type PptxItem =
  | { slot: TextSlot; paras: PptxPara[] }
  | { slot: "table"; rows: PptxRun[][][] }
  | { slot: "picture"; data: string; type: "png" | "jpg"; w: number; h: number; alt: string }
  | {
      slot: "chart";
      type: "bar" | "line" | "pie";
      categories: string[];
      series: { name: string; values: number[] }[];
    };

export type PptxLayout =
  | "title"
  | "section"
  | "bullets"
  | "two_columns"
  | "table"
  | "big_number"
  | "picture"
  | "chart"
  | "closing";

export interface PptxPalette {
  dark: string;
  light: string;
  ink: string;
  paper: string;
  accent: string;
  accent_on_dark: string;
  muted: string;
  muted_on_dark: string;
  band: string;
  chart: string[];
  heading_font: string;
  body_font: string;
}

export interface PptxSpec {
  title: string;
  palette: PptxPalette;
  slides: { layout: PptxLayout; items: PptxItem[]; notes?: string }[];
}

type TextProps = pptxgen.TextProps;

/** The wide 16:9 page, in inches. */
const W = 13.333;
const H = 7.5;
/** The left edge of a light slide's text, right of its motif. */
const X = 1.05;
const TEXT_W = 11.5;
const BOOKEND_X = 0.9;
const BOOKEND_W = W - 2 * BOOKEND_X;
const CODE_FONT = "Courier New";

interface Box {
  x: number;
  y: number;
  w: number;
  h: number;
}

/** Where each text slot sits in each drawn layout. */
const BOXES: Record<string, Partial<Record<TextSlot, Box>>> = {
  title: {
    title: { x: BOOKEND_X, y: 1.5, w: BOOKEND_W, h: 2.4 },
    subtitle: { x: BOOKEND_X, y: 4.35, w: BOOKEND_W, h: 1.5 },
  },
  section: {
    title: { x: BOOKEND_X + 0.4, y: 2.2, w: BOOKEND_W - 0.4, h: 1.75 },
    subtitle: { x: BOOKEND_X + 0.4, y: 4.05, w: BOOKEND_W - 0.4, h: 1.2 },
  },
  closing: {
    title: { x: BOOKEND_X, y: 1.8, w: BOOKEND_W, h: 2.1 },
    subtitle: { x: BOOKEND_X, y: 4.35, w: BOOKEND_W, h: 1.5 },
  },
  bullets: {
    title: { x: X, y: 0.45, w: TEXT_W, h: 0.95 },
    body: { x: X, y: 1.7, w: TEXT_W, h: 5.05 },
  },
  two_columns_headed: {
    title: { x: X, y: 0.45, w: TEXT_W, h: 0.95 },
    left_heading: { x: X, y: 1.7, w: 5.5, h: 0.6 },
    left: { x: X, y: 2.4, w: 5.5, h: 4.35 },
    right_heading: { x: X + 6.0, y: 1.7, w: 5.5, h: 0.6 },
    right: { x: X + 6.0, y: 2.4, w: 5.5, h: 4.35 },
  },
  two_columns: {
    title: { x: X, y: 0.45, w: TEXT_W, h: 0.95 },
    left: { x: X, y: 1.7, w: 5.5, h: 5.05 },
    right: { x: X + 6.0, y: 1.7, w: 5.5, h: 5.05 },
  },
  table: {
    title: { x: X, y: 0.45, w: TEXT_W, h: 0.95 },
  },
  big_number: {
    title: { x: X, y: 0.45, w: TEXT_W, h: 0.95 },
    number: { x: X, y: 1.8, w: TEXT_W, h: 2.9 },
    caption: { x: X, y: 4.85, w: 10, h: 1.6 },
  },
  picture: {
    title: { x: X, y: 0.45, w: TEXT_W, h: 0.95 },
    caption: { x: X, y: 6.35, w: TEXT_W, h: 0.55 },
  },
  chart: {
    title: { x: X, y: 0.45, w: TEXT_W, h: 0.95 },
    caption: { x: X, y: 6.35, w: TEXT_W, h: 0.55 },
  },
};

/** The names the layouts go by in the presentation program. */
const LAYOUT_NAMES: Record<string, string> = {
  title: "Title",
  section: "Section",
  closing: "Closing",
  bullets: "Title and bullets",
  two_columns_headed: "Two columns with headings",
  two_columns: "Two columns",
  table: "Title and table",
  big_number: "Big number",
  picture: "Title and picture",
  chart: "Title and chart",
};

const PROMPTS: Record<TextSlot, string> = {
  title: "Title",
  subtitle: "Subtitle",
  body: "Text",
  left_heading: "Heading",
  left: "Text",
  right_heading: "Heading",
  right: "Text",
  number: "0",
  caption: "Caption",
};

/** Where a picture or chart may go: under the title, above the caption. */
const AREA: Box = { x: X, y: 1.65, w: TEXT_W, h: 4.55 };

const DARK = new Set(["title", "section", "closing"]);

function plain(runs: PptxRun[]): string {
  return runs.map((r) => (r.t === "text" ? r.v : "\n")).join("");
}

function chars(paras: PptxPara[]): number {
  return paras.reduce((n, p) => n + plain(p.runs).length, 0);
}

/** The body text's size: smaller as the text grows, so it stays on the slide. */
function bodySize(paras: PptxPara[], column: boolean): number {
  const n = paras.length;
  const c = chars(paras);
  if (column) {
    if (n <= 4 && c <= 160) return 20;
    if (n <= 5 && c <= 300) return 18;
    return 16;
  }
  if (n <= 4 && c <= 220) return 24;
  if (n <= 6 && c <= 420) return 20;
  if (c <= 650) return 18;
  return 16;
}

function titleSize(text: string, dark: boolean): number {
  const n = text.length;
  if (dark) return n <= 40 ? 44 : n <= 70 ? 36 : 30;
  return n <= 45 ? 30 : n <= 70 ? 26 : 22;
}

function numberSize(text: string): number {
  const n = text.length;
  return n <= 5 ? 120 : n <= 8 ? 96 : 72;
}

interface Look {
  fontFace: string;
  fontSize: number;
  color: string;
  bold?: boolean;
  italic?: boolean;
  align?: "left" | "center" | "right";
  bullets?: boolean;
}

/**
 * The runs of each paragraph as the library takes them. The paragraph's
 * own options ride on its first run; the last run of every paragraph but
 * the last ends it; each line break becomes a soft break before the run
 * after it, with an empty run carrying each break that has no text after
 * it, so two breaks in a row stay two.
 */
function textProps(paras: PptxPara[], look: Look): TextProps[] {
  const out: TextProps[] = [];
  paras.forEach((p, pi) => {
    const para = look.bullets
      ? { bullet: true, indentLevel: p.level > 0 ? p.level : undefined }
      : { bullet: false as const };
    let first = true;
    const emit = (text: string, run: Partial<Extract<PptxRun, { t: "text" }>>, softBreak: boolean) => {
      out.push({
        text,
        options: {
          fontFace: run.code ? CODE_FONT : look.fontFace,
          fontSize: look.fontSize,
          color: run.link ? undefined : look.color,
          bold: look.bold || run.b || undefined,
          italic: look.italic || run.i || undefined,
          strike: run.s ? "sngStrike" : undefined,
          hyperlink: run.link ? { url: run.link } : undefined,
          softBreakBefore: softBreak || undefined,
          align: look.align,
          ...(first ? para : {}),
        },
      });
      first = false;
    };
    // Breaks waiting for the run after them; all but the last get an
    // empty run of their own.
    let breaks = 0;
    const settle = () => {
      if (breaks === 0) return false;
      if (first) emit("", {}, false);
      for (; breaks > 1; breaks--) emit("", {}, true);
      breaks = 0;
      return true;
    };
    for (const r of p.runs) {
      if (r.t === "br") {
        breaks += 1;
        continue;
      }
      emit(r.v, r, settle());
    }
    if (breaks > 0) {
      if (first) emit("", {}, false);
      for (; breaks > 0; breaks--) emit("", {}, true);
    }
    if (first) emit("", {}, false);
    if (pi < paras.length - 1) out[out.length - 1].options!.breakLine = true;
  });
  return out;
}

function isNumeric(text: string): boolean {
  return /^[\s$€£¥+\-−(]*[\d][\d.,]*\s*[%)kKmMbB]?\s*$/.test(text);
}

function defineLayouts(pres: pptxgen, p: PptxPalette) {
  for (const [key, boxes] of Object.entries(BOXES)) {
    const dark = DARK.has(key);
    const objects: pptxgen.SlideMasterProps["objects"] = [];
    // The one motif: a bar of the accent beside a light slide's title, or
    // under a dark slide's.
    if (key === "section") {
      const t = boxes.title!;
      objects.push({ rect: { x: BOOKEND_X, y: t.y + 0.25, w: 0.1, h: 2.3, fill: { color: p.accent_on_dark } } });
    } else if (dark) {
      const x = key === "closing" ? (W - 1.4) / 2 : BOOKEND_X;
      objects.push({ rect: { x, y: 4.1, w: 1.4, h: 0.07, fill: { color: p.accent_on_dark } } });
    } else {
      objects.push({ rect: { x: 0.75, y: 0.6, w: 0.09, h: 0.65, fill: { color: p.accent } } });
    }
    for (const [slot, box] of Object.entries(boxes) as [TextSlot, Box][]) {
      objects.push({
        placeholder: {
          options: {
            name: slot,
            type: slot === "title" ? "title" : "body",
            ...box,
            ...slotLook(key, slot, p),
            valign: slotValign(key, slot),
          },
          text: PROMPTS[slot],
        },
      });
    }
    pres.defineSlideMaster({
      title: LAYOUT_NAMES[key],
      background: { color: dark ? p.dark : p.light },
      objects,
      slideNumber: dark
        ? undefined
        : { x: W - 1.3, y: H - 0.6, w: 0.8, h: 0.35, fontFace: p.body_font, fontSize: 10, color: p.muted, align: "right" },
    });
  }
}

function slotValign(layout: string, slot: TextSlot): "top" | "middle" | "bottom" {
  if (slot === "title") return DARK.has(layout) ? "bottom" : "middle";
  if (slot === "number") return "bottom";
  if (slot === "left_heading" || slot === "right_heading") return "bottom";
  if (slot === "caption" && layout !== "big_number") return "middle";
  return "top";
}

/** A slot's look before its text is known; the size is the largest it takes. */
function slotLook(layout: string, slot: TextSlot, p: PptxPalette): Look {
  const dark = DARK.has(layout);
  const align = layout === "closing" ? "center" : "left";
  switch (slot) {
    case "title":
      return {
        fontFace: p.heading_font,
        fontSize: dark ? (layout === "section" ? 36 : 44) : 30,
        color: dark ? p.paper : p.ink,
        bold: true,
        align,
      };
    case "subtitle":
      return { fontFace: p.body_font, fontSize: 22, color: p.muted_on_dark, align };
    case "left_heading":
    case "right_heading":
      return { fontFace: p.heading_font, fontSize: 20, color: p.accent, bold: true };
    case "number":
      return { fontFace: p.heading_font, fontSize: 120, color: p.accent, bold: true };
    case "caption":
      return layout === "big_number"
        ? { fontFace: p.body_font, fontSize: 22, color: p.muted }
        : { fontFace: p.body_font, fontSize: 14, color: p.muted, italic: true, align: "center" };
    default:
      return { fontFace: p.body_font, fontSize: 24, color: p.ink, bullets: true };
  }
}

function addTable(slide: pptxgen.Slide, rows: PptxRun[][][], p: PptxPalette) {
  const cols = Math.max(1, ...rows.map((r) => r.length));
  const size = rows.length <= 6 && cols <= 4 ? 16 : rows.length <= 10 ? 14 : 12;
  const rowH = Math.min(size / 72 * 2.1, 5.0 / rows.length);
  const table: pptxgen.TableRow[] = rows.map((row, r) =>
    Array.from({ length: cols }, (_, c) => {
      const runs = row[c] ?? [];
      const header = r === 0;
      const align = !header && isNumeric(plain(runs)) ? "right" : "left";
      return {
        text: textProps([{ level: 0, runs }], {
          fontFace: p.body_font,
          fontSize: size,
          color: header ? p.paper : p.ink,
          bold: header,
          align,
        }),
        options: {
          fill: { color: header ? p.dark : r % 2 === 0 ? p.band : p.light },
          valign: "middle",
          margin: [0.04, 0.1, 0.04, 0.1],
        },
      };
    }),
  );
  slide.addTable(table, {
    x: X,
    y: 1.7,
    w: TEXT_W,
    rowH,
    border: { type: "solid", pt: 0.75, color: p.band },
    autoPage: false,
  });
}

function addPicture(slide: pptxgen.Slide, item: Extract<PptxItem, { slot: "picture" }>) {
  // The picture's own size at 96 pixels an inch, shrunk to the area and
  // never enlarged past twice that, centred in it.
  const natural = { w: item.w / 96, h: item.h / 96 };
  const scale = Math.min(AREA.w / natural.w, AREA.h / natural.h, 2);
  const w = natural.w * scale;
  const h = natural.h * scale;
  slide.addImage({
    data: `image/${item.type === "jpg" ? "jpeg" : "png"};base64,${item.data}`,
    x: AREA.x + (AREA.w - w) / 2,
    y: AREA.y + (AREA.h - h) / 2,
    w,
    h,
    altText: item.alt,
  });
}

function addChart(
  pres: pptxgen,
  slide: pptxgen.Slide,
  item: Extract<PptxItem, { slot: "chart" }>,
  p: PptxPalette,
  title: string,
) {
  const data = item.series.map((s) => ({ name: s.name, labels: item.categories, values: s.values }));
  // One series is one color: the library colors each bar apart when it
  // has several, which reads as groups that are not there.
  const colors = item.type !== "pie" && item.series.length === 1 ? [p.chart[0]] : p.chart;
  const common: pptxgen.IChartOpts = {
    ...AREA,
    chartColors: colors,
    altText: title,
    showTitle: false,
    legendFontFace: p.body_font,
    legendFontSize: 12,
    legendColor: p.ink,
    dataLabelFontFace: p.body_font,
    dataLabelFontSize: 11,
    dataLabelColor: p.ink,
  };
  const axes: pptxgen.IChartOpts = {
    catAxisLabelFontFace: p.body_font,
    catAxisLabelFontSize: 12,
    catAxisLabelColor: p.muted,
    valAxisLabelFontFace: p.body_font,
    valAxisLabelFontSize: 12,
    valAxisLabelColor: p.muted,
    valAxisLineShow: false,
    valGridLine: { color: p.band, size: 1 },
    catGridLine: { style: "none" },
    showLegend: item.series.length > 1,
    legendPos: "b",
  };
  switch (item.type) {
    case "bar":
      slide.addChart(pres.ChartType.bar, data, {
        ...common,
        ...axes,
        barDir: "col",
        barGapWidthPct: 60,
        showValue: item.series.length === 1,
        dataLabelPosition: "outEnd",
      });
      break;
    case "line":
      slide.addChart(pres.ChartType.line, data, {
        ...common,
        ...axes,
        lineSize: 3,
        lineDataSymbol: "circle",
        lineDataSymbolSize: 7,
      });
      break;
    case "pie":
      slide.addChart(pres.ChartType.pie, data, {
        ...common,
        showLegend: true,
        legendPos: "r",
        showPercent: true,
        showValue: false,
        dataLabelPosition: "bestFit",
        dataLabelColor: p.paper,
        dataLabelFontSize: 12,
      });
      break;
  }
}

export async function buildPptx(spec: PptxSpec): Promise<Uint8Array> {
  const p = spec.palette;
  const pres = new pptxgen();
  pres.layout = "LAYOUT_WIDE";
  pres.author = "";
  pres.company = "";
  pres.subject = "";
  pres.title = spec.title;
  pres.theme = { headFontFace: p.heading_font, bodyFontFace: p.body_font };
  defineLayouts(pres, p);

  for (const s of spec.slides) {
    const headed = s.items.some((i) => i.slot === "left_heading" || i.slot === "right_heading");
    const key = s.layout === "two_columns" && headed ? "two_columns_headed" : s.layout;
    const slide = pres.addSlide({ masterName: LAYOUT_NAMES[key] });
    const dark = DARK.has(key);
    const title = s.items.find((i) => i.slot === "title");
    const titleText = title && "paras" in title ? title.paras.map((q) => plain(q.runs)).join(" ") : "";
    for (const item of s.items) {
      switch (item.slot) {
        case "table":
          addTable(slide, item.rows, p);
          break;
        case "picture":
          addPicture(slide, item);
          break;
        case "chart":
          addChart(pres, slide, item, p, titleText);
          break;
        default: {
          const look = slotLook(key, item.slot, p);
          const text = item.paras.map((q) => plain(q.runs)).join("\n");
          if (item.slot === "title") look.fontSize = titleSize(text, dark);
          else if (item.slot === "number") look.fontSize = numberSize(text);
          else if (look.bullets) look.fontSize = bodySize(item.paras, key.startsWith("two_columns"));
          slide.addText(textProps(item.paras, look), {
            placeholder: item.slot,
            paraSpaceAfter: look.bullets ? 8 : undefined,
          });
        }
      }
    }
    if (s.notes) slide.addNotes(s.notes);
  }
  const out = await pres.write({ outputType: "uint8array" });
  return out as Uint8Array;
}
