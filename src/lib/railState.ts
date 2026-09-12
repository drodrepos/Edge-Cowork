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
 * first touched; a removed path leaves, with anything beneath it; a
 * rename or move re-addresses what the list held at or under the old
 * path, and lists the new path when nothing was; paths meet without
 * their trailing slashes. Returns the same array when nothing changed.
 */
export function applyFileChange(
  list: string[],
  rawPath: string,
  change: FileChangeKind,
  rawFrom?: string,
): string[] {
  const path = trimmed(rawPath);
  if (change === "written") {
    return list.includes(path) ? list : [...list, path];
  }
  if (change === "moved") {
    const from = trimmed(rawFrom ?? "");
    const under = `${from}/`;
    let moved = false;
    const next = list.map((p) => {
      if (p === from) {
        moved = true;
        return path;
      }
      if (p.startsWith(under)) {
        moved = true;
        return `${path}/${p.slice(under.length)}`;
      }
      return p;
    });
    if (moved) return next;
    return list.includes(path) ? list : [...list, path];
  }
  const under = `${path}/`;
  const kept = list.filter((p) => p !== path && !p.startsWith(under));
  return kept.length === list.length ? list : kept;
}

/** A path without its trailing slashes; the root alone keeps its one. */
function trimmed(path: string): string {
  const t = path.replace(/\/+$/, "");
  return t === "" ? "/" : t;
}

/**
 * What a changed file's row says: its path inside the working folder it
 * sits in — the longest stored folder that is or contains it — or its
 * last segment when no stored folder holds it, so two files of one name
 * in different folders read as their folders.
 */
export function changedLabel(folders: readonly string[], path: string): string {
  let best: string | null = null;
  for (const folder of folders) {
    if (
      (path === folder || path.startsWith(`${folder}/`)) &&
      (best === null || folder.length > best.length)
    ) {
      best = folder;
    }
  }
  if (best !== null && path !== best) return path.slice(best.length + 1);
  const parts = path.split("/").filter(Boolean);
  return parts[parts.length - 1] ?? path;
}
