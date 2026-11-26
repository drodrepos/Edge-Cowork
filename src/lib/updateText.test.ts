import { describe, expect, it } from "vitest";
import { lastCheckedText, progressShare, progressText } from "./updateText";

describe("lastCheckedText", () => {
  const now = new Date(2026, 10, 25, 15, 0);

  it("says Never before any check", () => {
    expect(lastCheckedText(null, now)).toBe("Never");
  });

  it("names today and yesterday by word", () => {
    expect(lastCheckedText(new Date(2026, 10, 25, 9, 41).getTime(), now)).toMatch(/^Today at /);
    expect(lastCheckedText(new Date(2026, 10, 24, 23, 59).getTime(), now)).toMatch(/^Yesterday at /);
  });

  it("gives older checks a date, with the year only when it differs", () => {
    const earlier = lastCheckedText(new Date(2026, 10, 3, 9, 41).getTime(), now);
    expect(earlier).toMatch(/ at /);
    expect(earlier).not.toMatch(/2026/);
    expect(lastCheckedText(new Date(2025, 10, 3, 9, 41).getTime(), now)).toMatch(/2025/);
  });
});

describe("progress", () => {
  it("reads the bytes with and without a known size", () => {
    expect(progressText(4.2 * 1024 * 1024, 11.8 * 1024 * 1024)).toBe("4.2 MB of 12 MB");
    expect(progressText(512, null)).toBe("512 B");
  });

  it("stays between 0 and 1", () => {
    expect(progressShare(5, 10)).toBe(0.5);
    expect(progressShare(15, 10)).toBe(1);
    expect(progressShare(5, null)).toBe(0);
  });
});
