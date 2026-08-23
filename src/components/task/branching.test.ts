import { describe, expect, it } from "vitest";
import { canBranchFrom, defaultBranchTitle } from "./branching";

describe("canBranchFrom", () => {
  it("allows a turn with no actions", () => {
    expect(canBranchFrom(undefined)).toBe(true);
    expect(canBranchFrom([])).toBe(true);
  });

  it("allows a turn whose actions all have outcomes, whatever they are", () => {
    expect(
      canBranchFrom([
        { status: "ok" },
        { status: "denied" },
        { status: "error" },
      ]),
    ).toBe(true);
  });

  it("refuses a turn with an open card or a still-running action", () => {
    expect(canBranchFrom([{ status: "ok" }, {}])).toBe(false);
  });
});

describe("defaultBranchTitle", () => {
  it("names the branch after its parent", () => {
    expect(defaultBranchTitle("Quarterly report")).toBe(
      "Quarterly report — branch",
    );
  });

  it("stands alone when the parent title is blank", () => {
    expect(defaultBranchTitle("  ")).toBe("Branch");
  });
});
