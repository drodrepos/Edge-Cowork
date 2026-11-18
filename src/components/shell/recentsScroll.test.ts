import { describe, expect, it } from "vitest";
import { shouldReveal } from "./recentsScroll";

describe("shouldReveal", () => {
  it("reveals the row when the open task moves up, as a sent message moves it", () => {
    expect(shouldReveal({ id: "t", index: 9 }, { id: "t", index: 0 })).toBe(true);
  });

  it("reveals a new task's row once the list first shows it", () => {
    expect(shouldReveal({ id: "new", index: -1 }, { id: "new", index: 0 })).toBe(true);
  });

  it("reveals the row when another task opens, as a notification click does", () => {
    expect(shouldReveal({ id: "a", index: 0 }, { id: "b", index: 14 })).toBe(true);
  });

  it("leaves the list alone when the row stays put, as a queued message leaves it", () => {
    expect(shouldReveal({ id: "t", index: 6 }, { id: "t", index: 6 })).toBe(false);
  });

  it("leaves the list alone when other tasks' activity pushes the row down", () => {
    expect(shouldReveal({ id: "t", index: 0 }, { id: "t", index: 1 })).toBe(false);
  });

  it("does nothing with no task open or the row filtered out", () => {
    expect(shouldReveal({ id: "t", index: 3 }, { id: null, index: -1 })).toBe(false);
    expect(shouldReveal({ id: "t", index: 3 }, { id: "t", index: -1 })).toBe(false);
  });
});
