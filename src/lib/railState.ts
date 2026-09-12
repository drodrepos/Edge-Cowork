/**
 * What the details rail shows of a task: the plan as the last accepted
 * plan call left it, read from the log the way the engine wrote it, and
 * the list of files the task changed, kept by one rule whether it is read
 * back from the log or grown by the engine's events. Nothing here guesses.
 */

import type {
  FileChangeKind,
  PlanStep,
  SessionEntry,
  StepStatus,
} from "@/ipc/types";

/** The plan tool the engine intercepts; mirrors UPDATE_PLAN in Rust. */
export const UPDATE_PLAN = "update_plan";

export interface Plan {
  steps: PlanStep[];
  note: string | null;
}

const STATUSES: readonly StepStatus[] = ["pending", "active", "done"];

/**
 * Accept a plan payload only if `PlanArgs::parse` in the engine would:
 * 2 to 10 steps, titles of 1 to 80 characters, at most one active. The
 * log holds the engine's verdict beside each call, so this is the shape
 * check that lets the arguments be typed — and no stricter, or a plan the
 * engine showed live would vanish on reopen.
 */
export function validPlan(args: unknown): Plan | null {
  const raw = args as { steps?: unknown; note?: unknown } | null;
  const steps = raw?.steps;
  if (!Array.isArray(steps) || steps.length < 2 || steps.length > 10) {
    return null;
  }
  const ok = steps.every(
    (s) =>
      typeof s?.title === "string" &&
      s.title.trim() !== "" &&
      [...s.title].length <= 80 &&
      STATUSES.includes(s.status),
  );
  if (!ok) return null;
  if (steps.filter((s) => s.status === "active").length > 1) return null;
  return {
    steps: steps.map((s) => ({ title: s.title, status: s.status })),
    note: typeof raw?.note === "string" ? raw.note : null,
  };
}

/**
 * The plan the log holds: the arguments of the last plan call whose
 * result the engine recorded as ok. A rejected call left the plan as it
 * was, so it is skipped. Results are matched to calls within the step
 * that made them, first unmatched call with that id first — the engine's
 * own order.
 */
export function planFromLog(entries: SessionEntry[]): Plan | null {
  let plan: Plan | null = null;
  let calls: { id: string; arguments: unknown }[] = [];
  for (const entry of entries) {
    if (entry.t === "assistant") {
      calls = (entry.tool_calls ?? [])
        .filter((c) => c.name === UPDATE_PLAN)
        .map((c) => ({ id: c.id, arguments: c.arguments }));
    } else if (entry.t === "tool" && entry.name === UPDATE_PLAN) {
      const at = calls.findIndex((c) => c.id === entry.call_id);
      if (at < 0) continue;
      const [call] = calls.splice(at, 1);
      if (entry.status !== "ok") continue;
      plan = validPlan(call.arguments) ?? plan;
    }
  }
  return plan;
}

/**
 * Apply one of the engine's file changes to the list, by the engine's own
 * rule (`agent::changes::apply`): a written path joins once, in the order
 * first touched; a removed path leaves, with anything beneath it. Returns
 * the same array when nothing changed.
 */
export function applyFileChange(
  list: readonly string[],
  path: string,
  change: FileChangeKind,
): string[] {
  if (change === "written") {
    return list.includes(path) ? [...list] : [...list, path];
  }
  const under = `${path}/`;
  return list.filter((p) => p !== path && !p.startsWith(under));
}
