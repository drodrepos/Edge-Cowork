/**
 * What the details rail shows of a task's log: the plan as the last
 * accepted plan call left it, and the pages the model read. Both are
 * read from the log the way the engine wrote them; nothing here guesses.
 */

import type { PlanStep, SessionEntry, StepStatus } from "@/ipc/types";

/** The plan tool the engine intercepts; mirrors UPDATE_PLAN in Rust. */
export const UPDATE_PLAN = "update_plan";
/** The page reader; mirrors WEB_FETCH in Rust. */
const WEB_FETCH = "web_fetch";

export interface Plan {
  steps: PlanStep[];
  note: string | null;
}

export interface Source {
  url: string;
  title: string;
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

/** Add a page to the list unless its address is already there. Returns
    the same array when nothing changed. */
export function addSource(sources: Source[], source: Source): Source[] {
  return sources.some((s) => s.url === source.url)
    ? sources
    : [...sources, source];
}

/**
 * The pages the log says the model read: every page read that
 * succeeded, by the address and title the page reported, first read
 * first, each address once.
 */
export function sourcesFromLog(entries: SessionEntry[]): Source[] {
  let sources: Source[] = [];
  for (const entry of entries) {
    if (entry.t !== "tool" || entry.name !== WEB_FETCH || entry.status !== "ok")
      continue;
    const result = entry.result as { url?: unknown; title?: unknown } | null;
    if (typeof result?.url !== "string") continue;
    sources = addSource(sources, {
      url: result.url,
      title: typeof result.title === "string" ? result.title : "",
    });
  }
  return sources;
}

/** The site a source came from, or null when the address has no host. */
export function sourceHost(source: Source): string | null {
  try {
    return new URL(source.url).host || null;
  } catch {
    return null;
  }
}

/** What a source row says: the page's title, or its host when the page
    reported none, or the address as written when it has no host. */
export function sourceLabel(source: Source): string {
  const title = source.title.trim();
  return title || sourceHost(source) || source.url;
}
