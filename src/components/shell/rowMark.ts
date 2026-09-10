import type { SessionStatus } from "@/ipc/types";
import { isParkedStatus } from "@/stores/taskStore";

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
  if (isParkedStatus(session.status)) return "needs-input";
  switch (session.status) {
    case "running":
      return "working";
    case "idle":
    case "interrupted":
    case "awaiting_approval":
    case "awaiting_answer":
      return null;
    default: {
      const unhandled: never = session.status;
      void unhandled;
      return null;
    }
  }
}
