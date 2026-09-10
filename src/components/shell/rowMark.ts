import type { SessionStatus } from "@/ipc/types";

export type RowMark = "needs-input" | "working";

export const ROW_MARK_LABELS: Record<RowMark, string> = {
  "needs-input": "Needs your input",
  working: "Still working",
};

/** The mark a row wears for a task the user is not looking at. */
export function rowMark(
  session: { id: string; status: SessionStatus },
  activeSessionId: string | null,
): RowMark | null {
  if (session.id === activeSessionId) return null;
  switch (session.status) {
    case "awaiting_approval":
    case "awaiting_answer":
      return "needs-input";
    case "running":
      return "working";
    default:
      return null;
  }
}
