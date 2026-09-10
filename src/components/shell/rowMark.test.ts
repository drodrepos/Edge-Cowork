import { describe, expect, it } from "vitest";
import type { SessionStatus } from "@/ipc/types";
import { ROW_MARK_LABELS, rowMark } from "./rowMark";

const at = (status: SessionStatus) => ({ id: "t1", status });

describe("rowMark", () => {
  it("marks a task parked on a card or a question as needing input", () => {
    expect(rowMark(at("awaiting_approval"), "other")).toBe("needs-input");
    expect(rowMark(at("awaiting_answer"), "other")).toBe("needs-input");
    expect(rowMark(at("awaiting_answer"), null)).toBe("needs-input");
  });

  it("marks a task left running as working", () => {
    expect(rowMark(at("running"), "other")).toBe("working");
    expect(rowMark(at("running"), null)).toBe("working");
  });

  it("marks nothing on the open task, whatever its state", () => {
    expect(rowMark(at("awaiting_approval"), "t1")).toBeNull();
    expect(rowMark(at("running"), "t1")).toBeNull();
  });

  it("marks nothing on an idle or interrupted task", () => {
    expect(rowMark(at("idle"), "other")).toBeNull();
    expect(rowMark(at("interrupted"), "other")).toBeNull();
  });

  it("names each mark for the hover and the accessible label", () => {
    expect(ROW_MARK_LABELS["needs-input"]).toBe("Needs your input");
    expect(ROW_MARK_LABELS.working).toBe("Still working");
  });
});
