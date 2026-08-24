import type { SessionMeta } from "@/ipc/types";

/**
 * The task-delete dialog's one body — the sidebar row and the chat
 * header say the same thing. The absolute promise is only made when it
 * is true: a task's branches keep their own copies of its history and
 * backups, and those survive this deletion by design (the branch ruling
 * of 2026-08-23), so when branches exist the dialog says so.
 */
export function deleteTaskBody(
  target: SessionMeta,
  sessions: SessionMeta[],
): string {
  const hasBranches = sessions.some((s) => s.parent_session_id === target.id);
  return `“${target.title}” and everything it saved will be removed from this Mac. This can’t be undone.${
    hasBranches
      ? " Tasks branched from it keep their own copies of its history and backups."
      : ""
  }`;
}
