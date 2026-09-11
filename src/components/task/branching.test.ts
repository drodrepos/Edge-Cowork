import { describe, expect, it } from "vitest";
import { defaultBranchTitle, isBranchPoint } from "./branching";

describe("isBranchPoint", () => {
  it("allows a completed text reply", () => {
    expect(isBranchPoint({ text: "Done — one file found." })).toBe(true);
    expect(isBranchPoint({ text: "Done.", actions: [] })).toBe(true);
  });

  it("refuses an action turn, settled or not — the exchange is mid-step", () => {
    expect(isBranchPoint({ text: "", actions: [{ status: "ok" }] })).toBe(
      false,
    );
    expect(isBranchPoint({ text: "Looking…", actions: [{}] })).toBe(false);
  });

  it("refuses a reply whose only call drew no row — a plan update", () => {
    expect(isBranchPoint({ text: "Here is my plan.", calls: 1 })).toBe(false);
    expect(isBranchPoint({ text: "Done.", calls: 0 })).toBe(true);
  });

  it("refuses a reply cut off mid-stream", () => {
    expect(isBranchPoint({ text: "Half a thou", interrupted: true })).toBe(
      false,
    );
  });

  it("refuses an empty turn", () => {
    expect(isBranchPoint({ text: "" })).toBe(false);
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

  it("numbers the suggestion past a sibling that kept it", () => {
    expect(
      defaultBranchTitle("Quarterly report", ["Quarterly report — branch"]),
    ).toBe("Quarterly report — branch 2");
    expect(
      defaultBranchTitle("Quarterly report", [
        "Quarterly report — branch",
        "Quarterly report — branch 2 ",
      ]),
    ).toBe("Quarterly report — branch 3");
    expect(defaultBranchTitle("  ", ["Branch"])).toBe("Branch 2");
  });

  it("leaves the plain suggestion when no sibling wears it", () => {
    expect(
      defaultBranchTitle("Quarterly report", [
        "Q3 numbers",
        "Quarterly report — branch 2",
      ]),
    ).toBe("Quarterly report — branch");
  });
});
