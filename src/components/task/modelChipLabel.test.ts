import { describe, expect, it } from "vitest";
import type { ModelConfig } from "@/ipc/types";
import {
  CANNOT_USE_TOOLS,
  canChoose,
  NO_MODEL,
  modelChipLabel,
  modelMenuItems,
} from "./modelChipLabel";

const model = (
  thinking: ModelConfig["thinking"],
  over: Partial<ModelConfig> = {},
): ModelConfig => ({
  id: "m1",
  label: "muse-glimmer",
  kind: "local",
  base_url: "http://127.0.0.1:11434/v1",
  model: "muse-glimmer",
  has_api_key: false,
  temperature: 0.7,
  searches_web: false,
  thinking,
  tool_use: "not_checked",
  ...over,
});

describe("modelChipLabel", () => {
  it("asks for a model when the task has none", () => {
    expect(modelChipLabel(null)).toBe(NO_MODEL);
  });

  it("shows the bare name on Model default", () => {
    expect(modelChipLabel(model("default"))).toBe("muse-glimmer");
  });

  it("adds the level after a middle dot on any other setting", () => {
    expect(modelChipLabel(model("high"))).toBe("muse-glimmer · High");
    expect(modelChipLabel(model("off"))).toBe("muse-glimmer · Off");
    expect(modelChipLabel(model("xhigh"))).toBe("muse-glimmer · Extra high");
  });
});

describe("modelMenuItems", () => {
  const models = [
    model("default", { id: "a", label: "A", tool_use: "works" }),
    model("default", { id: "b", label: "B", tool_use: "not_checked" }),
    model("default", { id: "c", label: "C", tool_use: "answers_in_text" }),
    model("default", { id: "d", label: "D", tool_use: "unsupported" }),
  ];

  it("lists every model in order and ticks the task's own", () => {
    const items = modelMenuItems(models, "c");
    expect(items.map((i) => i.label)).toEqual(["A", "B", "C", "D"]);
    expect(items.filter((i) => i.chosen).map((i) => i.id)).toEqual(["c"]);
  });

  it("refuses only a model whose server refused the app's tools", () => {
    const refused = modelMenuItems(models, null).filter((i) => i.refusal);
    expect(refused.map((i) => [i.id, i.refusal])).toEqual([
      ["d", CANNOT_USE_TOOLS],
    ]);
  });

  it("ticks nothing for a task whose model was removed", () => {
    expect(modelMenuItems(models, "gone").some((i) => i.chosen)).toBe(false);
  });
});

describe("canChoose", () => {
  it("refuses only a model whose server refused the app's tools", () => {
    expect(canChoose(model("default", { tool_use: "works" }))).toBe(true);
    expect(canChoose(model("default", { tool_use: "not_checked" }))).toBe(true);
    expect(canChoose(model("default", { tool_use: "answers_in_text" }))).toBe(true);
    expect(canChoose(model("default", { tool_use: "unsupported" }))).toBe(false);
  });
});
