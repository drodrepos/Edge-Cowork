import { describe, expect, it } from "vitest";
import { THINKING_OPTIONS, thinkingName } from "./thinkingLevels";

describe("thinking levels", () => {
  it("lists every rung the setting has, Model default first", () => {
    expect(THINKING_OPTIONS.map(([value]) => value)).toEqual([
      "default",
      "off",
      "low",
      "medium",
      "high",
      "xhigh",
    ]);
  });

  it("names a rung in the app's words", () => {
    expect(thinkingName("xhigh")).toBe("Extra high");
    expect(thinkingName("default")).toBe("Model default");
  });
});
