import { describe, expect, it } from "vitest";
import { moveTasksBody, orphanRowText } from "./moveTasksBody";

describe("moveTasksBody", () => {
  it("agrees in number: one task is 'it' and 'belongs'", () => {
    // Fix-round review: "1 task belong to" — and the user's follow-up:
    // with one task, "their history" should be "its history".
    expect(moveTasksBody(1, "Work")).toBe(
      "1 task belongs to “Work”. It'll move to the profile you choose and keep its history; its next runs use that profile's instructions. Earlier replies stay as they were, so the model may keep a habit for a while.",
    );
  });

  it("uses the plural for several tasks", () => {
    expect(moveTasksBody(3, "Work")).toBe(
      "3 tasks belong to “Work”. They'll move to the profile you choose and keep their history; their next runs use that profile's instructions. Earlier replies stay as they were, so the model may keep a habit for a while.",
    );
  });

  it("says plainly when nothing belongs to the profile", () => {
    expect(moveTasksBody(0, "Empty")).toBe(
      "“Empty” will be removed. No tasks belong to it.",
    );
  });

  it("only null means the profile is gone — an empty name is still a name", () => {
    // Fix-round review (second round): a truthiness check read a profile
    // named "" as one that no longer exists.
    expect(moveTasksBody(3, "")).not.toMatch(/no longer exists/);
    expect(moveTasksBody(0, "")).toBe(
      "“” will be removed. No tasks belong to it.",
    );
  });

  it("describes orphaned tasks without a profile name", () => {
    expect(moveTasksBody(1, null)).toMatch(
      /^1 task belongs to a profile that no longer exists\. It'll move/,
    );
    expect(orphanRowText(1)).toBe(
      "1 task belongs to a profile that no longer exists",
    );
    expect(orphanRowText(2)).toBe(
      "2 tasks belong to a profile that no longer exists",
    );
  });
});
