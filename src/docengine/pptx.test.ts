import { describe, expect, it } from "vitest";
import JSZip from "jszip";
import { buildPptx, type PptxItem, type PptxPalette, type PptxSpec } from "./pptx";

const palette: PptxPalette = {
  dark: "14213D",
  light: "FFFFFF",
  ink: "1B2430",
  paper: "FFFFFF",
  accent: "1F6FB2",
  accent_on_dark: "7FB3E6",
  muted: "5B6573",
  muted_on_dark: "B8C2D1",
  band: "EEF3F8",
  chart: ["1F6FB2", "BE8734", "2A9D8F", "7A8699", "C8553D", "6A4C93", "2F4B26", "8A5A44"],
  heading_font: "Georgia",
  body_font: "Arial",
};

const title = (text: string): PptxItem => ({
  slot: "title",
  paras: [{ level: 0, runs: [{ t: "text", v: text }] }],
});

/** The deck's first part whose name starts with `name`. */
async function part(spec: PptxSpec, name: string): Promise<string> {
  const zip = await JSZip.loadAsync(await buildPptx(spec));
  const file = zip.file(new RegExp(`^${name.replace(/[.]/g, "\\.")}`))[0];
  if (!file) throw new Error(`${name} is missing`);
  return file.async("string");
}

/** The colors a chart's data is drawn in, each once; its labels' text colors left out. */
function colors(chart: string): string[] {
  const series = chart.slice(chart.indexOf("<c:ser>"), chart.lastIndexOf("</c:ser>"));
  const text = new Set([palette.ink, palette.paper]);
  return [...new Set([...series.matchAll(/<a:srgbClr val="([0-9A-F]{6})"/g)].map((m) => m[1]))].filter(
    (c) => !text.has(c),
  );
}

describe("buildPptx", () => {
  it("draws two line breaks in a row as two", async () => {
    const spec: PptxSpec = {
      title: "T",
      palette,
      slides: [
        {
          layout: "title",
          items: [
            {
              slot: "title",
              paras: [
                {
                  level: 0,
                  runs: [
                    { t: "text", v: "Line A" },
                    { t: "br" },
                    { t: "br" },
                    { t: "text", v: "Line B" },
                  ],
                },
              ],
            },
          ],
        },
      ],
    };
    const slide = await part(spec, "ppt/slides/slide1.xml");
    const shape = slide.slice(slide.indexOf("Line A"), slide.indexOf("Line B"));
    expect(shape.match(/<a:br\/>/g)?.length).toBe(2);
  });

  it("draws a one-series bar chart in one color and a pie in one color a slice", async () => {
    const chart = (type: "bar" | "pie", categories: string[]): PptxSpec => ({
      title: "T",
      palette,
      slides: [
        {
          layout: "chart",
          items: [
            title("Chart"),
            {
              slot: "chart",
              type,
              categories,
              series: [{ name: "Sales", values: categories.map((_, i) => i + 1) }],
            },
          ],
        },
      ],
    });
    const bar = await part(chart("bar", ["Q1", "Q2", "Q3", "Q4", "Q5", "Q6"]), "ppt/charts/chart");
    expect(colors(bar)).toEqual(["1F6FB2"]);
    const slices = ["a", "b", "c", "d", "e", "f", "g", "h"];
    const pie = await part(chart("pie", slices), "ppt/charts/chart");
    const sliceColors = [...pie.matchAll(/<c:dPt>[\s\S]*?<a:srgbClr val="([0-9A-F]{6})"/g)].map((m) => m[1]);
    expect(sliceColors).toEqual(palette.chart);
  });
});
