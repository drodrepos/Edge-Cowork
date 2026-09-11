import { describe, expect, it } from "vitest";
import {
  THINKING_NAMES,
  THINKING_OPTIONS,
  THINKING_ORDER,
  thinkingName,
} from "./thinkingLevels";

describe("thinking levels", () => {
  it("orders every named rung exactly once, Model default first", () => {
    const named = Object.keys(THINKING_NAMES).sort();
    expect([...THINKING_ORDER].sort()).toEqual(named);
    expect(new Set(THINKING_ORDER).size).toBe(THINKING_ORDER.length);
    expect(THINKING_ORDER[0]).toBe("default");
    expect(THINKING_OPTIONS.map(([value]) => value)).toEqual(THINKING_ORDER);
  });

  it("names a rung in the app's words", () => {
    expect(thinkingName("xhigh")).toBe("Extra high");
    expect(thinkingName("default")).toBe("Model default");
  });
});
