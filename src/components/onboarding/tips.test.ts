import { describe, expect, it } from "vitest";
import { leftEnd } from "./Tips";

describe("the tips' left button and Escape", () => {
  it("skips on the first run until the last tip", () => {
    expect(leftEnd(true, 0, 5)).toBe("skip");
    expect(leftEnd(true, 3, 5)).toBe("skip");
    expect(leftEnd(true, 4, 5)).toBe("close");
  });

  it("only closes when opened from Help", () => {
    expect(leftEnd(false, 0, 5)).toBe("close");
    expect(leftEnd(false, 4, 5)).toBe("close");
  });
});
