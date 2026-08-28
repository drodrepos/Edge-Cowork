import { describe, expect, it } from "vitest";
import { PROFILE_INSTRUCTION_BYTES, utf8Length } from "./instructionsCap";

describe("utf8Length", () => {
  it("measures what the backend measures: bytes, not UTF-16 units", () => {
    // 700 CJK characters are 700 UTF-16 units — under a maxLength of
    // 2000 — but 2100 bytes, over the backend's cap.
    const cjk = "漢".repeat(700);
    expect(cjk.length).toBe(700);
    expect(utf8Length(cjk)).toBe(2100);
    expect(utf8Length(cjk) > PROFILE_INSTRUCTION_BYTES).toBe(true);
    expect(utf8Length("plain")).toBe(5);
  });
});
