import { describe, expect, it } from "vitest";
import type { ModelConfig } from "@/ipc/types";
import { modelRow } from "./modelRow";

const config = (id: string, tool_use: ModelConfig["tool_use"] = "works") =>
  ({ id, tool_use }) as ModelConfig;

describe("modelRow", () => {
  it("offers Select on every other usable model", () => {
    expect(modelRow(config("b"), "a", null)).toEqual({
      active: false,
      thisTask: false,
      select: true,
    });
    expect(modelRow(config("b", "unsupported"), "a", null).select).toBe(false);
  });

  it("hides Select on the Active row when choosing it changes nothing", () => {
    expect(modelRow(config("a"), "a", null)).toEqual({
      active: true,
      thisTask: false,
      select: false,
    });
    expect(modelRow(config("a"), "a", { modelId: "a" }).select).toBe(false);
  });

  it("offers Select on the Active row when the open task uses another model or none", () => {
    expect(modelRow(config("a"), "a", { modelId: "b" }).select).toBe(true);
    expect(modelRow(config("a"), "a", { modelId: null }).select).toBe(true);
  });

  it("tags the open task's model only when it is not the Active one", () => {
    expect(modelRow(config("b"), "a", { modelId: "b" })).toEqual({
      active: false,
      thisTask: true,
      select: true,
    });
    expect(modelRow(config("a"), "a", { modelId: "a" }).thisTask).toBe(false);
    expect(modelRow(config("b"), "a", null).thisTask).toBe(false);
  });
});
