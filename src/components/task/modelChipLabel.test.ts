import { describe, expect, it } from "vitest";
import type { ModelConfig } from "@/ipc/types";
import { NO_MODEL, modelChipLabel } from "./modelChipLabel";

const model = (thinking: ModelConfig["thinking"]): ModelConfig => ({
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
});

describe("modelChipLabel", () => {
  it("reads No model with nothing selected", () => {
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
