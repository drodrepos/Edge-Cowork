/**
 * The open session: its transcript, the live stream, and run state.
 *
 * Two rules run through this file. Streaming deltas are buffered outside
 * React and flushed once per frame, so a token flood cannot thrash the tree.
 * And every async result is checked against the session that is open *now* —
 * runs outlive the view that started them, and a late reply must never land
 * in someone else's conversation.
 */

import { create } from "zustand";
import * as api from "@/ipc/commands";
import type {
  AgentEvent,
  AskUserArgs,
  PendingApproval,
  SessionEntry,
  SessionStatus,
} from "@/ipc/types";

/** The interaction tool the loop intercepts; mirrors ASK_USER_TOOL in Rust. */
const ASK_USER = "ask_user";

/**
 * Accept an ask_user payload only if it satisfies the same contract the
 * engine's `AskUserArgs::validate` enforces (1-4 questions, non-empty text,
 * 2-4 labelled options). Rebuilding a card from the log skips that gate, so
 * it has to be re-applied here.
 */
function validQuestions(args: unknown): AskUserArgs | null {
  const questions = (args as AskUserArgs | null)?.questions;
  if (!Array.isArray(questions) || questions.length < 1 || questions.length > 4) {
    return null;
  }
  const ok = questions.every(
    (q) =>
      typeof q?.question === "string" &&
      q.question.trim() !== "" &&
      Array.isArray(q.options) &&
      q.options.length >= 2 &&
      q.options.length <= 4 &&
      q.options.every((o) => typeof o?.label === "string" && o.label.trim() !== ""),
  );
  return ok ? { questions } : null;
}

/** What the transcript renders, derived from log entries plus live text. */
export interface TranscriptItem {
  key: string;
  kind: "user" | "assistant";
  text: string;
  /** Tool activity lines grouped under an assistant turn. */
  actions?: {
    callId: string;
    summary: string;
    status?: string;
    /** Failure wording when we can say something better than "failed". */
    note?: string;
  }[];
  interrupted?: boolean;
}

interface TaskStore {
  sessionId: string | null;
  status: SessionStatus;
  items: TranscriptItem[];
  /** Text arriving from the model right now (not yet in the log). */
  streaming: string;
  liveActions: { callId: string; summary: string; status?: string }[];
  lastRun: { durationMs: number; actionCount: number } | null;
  /** Set while the run is parked waiting on the user. */
  pendingApproval: PendingApproval | null;
  pendingQuestions: AskUserArgs | null;
  error: string | null;

  open: (sessionId: string) => Promise<void>;
  /** Clear the view — used when the open session is deleted. */
  clear: () => void;
  send: (content: string) => Promise<void>;
  respondToApproval: (
    approved: boolean,
    options?: { message?: string; remember?: boolean },
  ) => Promise<void>;
  answer: (answers: Record<string, string> | null) => Promise<void>;
  stop: () => Promise<void>;
}

let flushHandle: number | null = null;
let pendingText = "";
/** Bumped on every open() so stale async work can identify itself. */
let openToken = 0;

export const useTaskStore = create<TaskStore>((set, get) => {
  /** True when `sessionId` is still the session on screen. */
  const isCurrent = (sessionId: string) => get().sessionId === sessionId;

  const scheduleFlush = (sessionId: string) => {
    if (flushHandle !== null) return;
    flushHandle = requestAnimationFrame(() => {
      flushHandle = null;
      const chunk = pendingText;
      pendingText = "";
      if (!chunk || !isCurrent(sessionId)) return;
      set({ streaming: get().streaming + chunk });
    });
  };

  /** Events are addressed to the session that produced them. */
  const handleEvent = (sessionId: string, event: AgentEvent) => {
    if (!isCurrent(sessionId)) return;

    switch (event.type) {
      case "textDelta":
        pendingText += event.delta;
        scheduleFlush(sessionId);
        break;
      case "toolStarted":
        set({
          liveActions: [
            ...get().liveActions,
            { callId: event.callId, summary: event.summary },
          ],
        });
        break;
      case "toolFinished": {
        // Stamp the most recent *unfinished* row with this id. Matching every
        // row instead made a reused call id flip an already-completed action
        // to the new one's outcome — a finished read visibly turning red
        // because a later write failed.
        const actions = get().liveActions;
        let target = -1;
        for (let i = actions.length - 1; i >= 0; i -= 1) {
          if (actions[i].callId === event.callId && actions[i].status === undefined) {
            target = i;
            break;
          }
        }
        if (target < 0) break;
        set({
          liveActions: actions.map((a, i) =>
            i === target ? { ...a, status: event.status } : a,
          ),
        });
        break;
      }
      case "permissionRequest":
        set({
          pendingApproval: {
            requestId: event.requestId,
            callId: event.callId,
            tool: event.tool,
            tier: event.tier,
            summary: event.summary,
            args: event.args,
            destructive: event.destructive,
            canRemember: event.canRemember,
          },
        });
        break;
      case "askUser":
        set({ pendingQuestions: event.questions });
        break;
      case "taskState":
        set({ status: event.state });
        break;
      case "turnFinished":
        set({
          lastRun: {
            durationMs: event.durationMs,
            actionCount: event.actionCount,
          },
        });
        break;
      case "error":
        set({ error: event.message });
        break;
      default:
        break;
    }
  };

  /**
   * Shared tail for every command that drives a run: re-read the log (it is
   * the truth), and settle the live buffers — but only if this session is
   * still the one being displayed.
   */
  const settle = async (sessionId: string, token: number, status: string) => {
    pendingText = "";
    if (token !== openToken || !isCurrent(sessionId)) return;

    let items: TranscriptItem[] | null = null;
    try {
      items = toItems(await api.getTranscript(sessionId));
    } catch {
      // The session can vanish mid-run (deleted from the sidebar). Keep
      // whatever is on screen rather than leaving the view stuck mid-stream.
    }
    if (token !== openToken || !isCurrent(sessionId)) return;

    // A parked run keeps its card; only a settled one goes idle.
    const parked = status === "awaiting_approval" || status === "awaiting_answer";
    set({
      ...(items ? { items } : {}),
      streaming: "",
      liveActions: [],
      status: parked ? (status as SessionStatus) : "idle",
    });
  };

  /** Run one driving command with consistent guards around it. */
  const drive = async (
    sessionId: string,
    token: number,
    call: (onEvent: (e: AgentEvent) => void) => Promise<string>,
  ) => {
    let status = "idle";
    try {
      set({ status: "running" });
      status = await call((e) => handleEvent(sessionId, e));
    } catch (e) {
      if (token === openToken && isCurrent(sessionId)) set({ error: String(e) });
    } finally {
      await settle(sessionId, token, status);
    }
  };

  return {
    sessionId: null,
    status: "idle",
    items: [],
    streaming: "",
    liveActions: [],
    lastRun: null,
    pendingApproval: null,
    pendingQuestions: null,
    error: null,

    open: async (sessionId) => {
      const token = ++openToken;
      pendingText = "";
      set({
        sessionId,
        items: [],
        streaming: "",
        liveActions: [],
        lastRun: null,
        pendingApproval: null,
        pendingQuestions: null,
        error: null,
        status: "idle",
      });

      let entries: SessionEntry[] = [];
      try {
        entries = await api.getTranscript(sessionId);
      } catch (e) {
        if (token === openToken) set({ error: String(e) });
        return;
      }
      // A newer open() started while this read was in flight: discard.
      if (token !== openToken) return;
      set({ items: toItems(entries), ...pendingFromLog(entries) });
    },

    clear: () => {
      openToken += 1;
      pendingText = "";
      set({
        sessionId: null,
        items: [],
        streaming: "",
        liveActions: [],
        lastRun: null,
        pendingApproval: null,
        pendingQuestions: null,
        error: null,
        status: "idle",
      });
    },

    send: async (content) => {
      const sessionId = get().sessionId;
      if (!sessionId) return;
      const token = openToken;

      // Show the message straight away; the backend owns the log.
      set({
        items: [
          ...get().items,
          { key: `local-${Date.now()}`, kind: "user", text: content },
        ],
        error: null,
        streaming: "",
        liveActions: [],
        lastRun: null,
      });

      try {
        await api.sendMessage(sessionId, content);
      } catch (e) {
        // Nothing was persisted, so drop the optimistic bubble and surface
        // the reason. The composer keeps the text so it is not lost.
        if (token === openToken && isCurrent(sessionId)) {
          set({ items: get().items.slice(0, -1), error: String(e), status: "idle" });
        }
        throw e;
      }

      await drive(sessionId, token, (onEvent) => api.runTurn(sessionId, onEvent));
    },

    respondToApproval: async (approved, options) => {
      const sessionId = get().sessionId;
      const pending = get().pendingApproval;
      if (!sessionId || !pending) return;
      const token = openToken;
      set({ pendingApproval: null });
      await drive(sessionId, token, (onEvent) =>
        api.resolveApproval(
          sessionId,
          { approved, message: options?.message, remember: options?.remember },
          onEvent,
        ),
      );
    },

    answer: async (answers) => {
      const sessionId = get().sessionId;
      if (!sessionId || !get().pendingQuestions) return;
      const token = openToken;
      set({ pendingQuestions: null });
      await drive(sessionId, token, (onEvent) =>
        api.answerQuestion(sessionId, answers, onEvent),
      );
    },

    stop: async () => {
      const sessionId = get().sessionId;
      if (sessionId) await api.stopTask(sessionId);
    },
  };
});

/**
 * Reconstruct a parked interaction from the log, so reopening a session that
 * is waiting on the user shows its card again instead of looking idle.
 */
function pendingFromLog(entries: SessionEntry[]): {
  pendingApproval: PendingApproval | null;
  pendingQuestions: AskUserArgs | null;
  status: SessionStatus;
} {
  const idle = {
    pendingApproval: null,
    pendingQuestions: null,
    status: "idle" as SessionStatus,
  };

  // One backwards pass. A request or call is answered only by a result that
  // follows it, so results seen so far while walking backwards are exactly
  // the ones that came after — no rescanning, no per-probe copies.
  const resultedAfter = new Set<string>();
  for (let i = entries.length - 1; i >= 0; i -= 1) {
    const entry = entries[i];

    if (entry.t === "tool") {
      resultedAfter.add(entry.call_id);
      continue;
    }

    if (entry.t === "approval_request" && !resultedAfter.has(entry.call_id)) {
      return {
        pendingApproval: {
          requestId: entry.id,
          callId: entry.call_id,
          tool: entry.tool,
          tier: entry.risk,
          summary: entry.summary,
          args: null,
          destructive: entry.risk === "delete",
          canRemember: entry.risk !== "delete" && entry.risk !== "shell",
        },
        pendingQuestions: null,
        status: "awaiting_approval",
      };
    }

    // Only the last assistant turn can still be waiting on something: an
    // unanswered call in an earlier turn would have made every later model
    // request invalid.
    if (entry.t === "assistant") {
      const asked = (entry.tool_calls ?? []).find(
        (c) => c.name === ASK_USER && !resultedAfter.has(c.id),
      );
      if (!asked) return idle;
      // These are raw model arguments straight from the log. The live path
      // reaches this state only through the engine's validator, so apply the
      // same shape rules here — an unvalidated payload renders a card with
      // blank options, or one keyed by empty question text that the engine
      // cannot match an answer back to.
      const questions = validQuestions(asked.arguments);
      if (!questions) return idle;
      return {
        pendingApproval: null,
        pendingQuestions: questions,
        status: "awaiting_answer",
      };
    }
  }
  return idle;
}

/**
 * How each tool error reads in the transcript. The engine's error types are
 * a closed set; naming them all beats printing "failed" for three of the
 * four and calling a policy refusal a malfunction.
 */
const ERROR_LABELS: Record<string, string> = {
  outside_working_folders: "outside allowed folders",
  invalid_arguments: "the request was malformed",
  io_error: "couldn't read or write the file",
  failed: "failed",
};

/**
 * Reconcile the live action feed with what the transcript already shows.
 *
 * A run that resumes from an approval re-emits `toolStarted`/`toolFinished`
 * for a call the log announced before it parked — so the same action was
 * drawn twice mid-run: once pending from the transcript, once live with its
 * outcome. Overlay the outcome onto the existing row, and keep only the
 * genuinely new rows as live ones.
 */
export function mergeLiveActions(
  items: TranscriptItem[],
  live: TranscriptItem["actions"] = [],
): { items: TranscriptItem[]; live: NonNullable<TranscriptItem["actions"]> } {
  if (!live?.length) return { items, live: [] };

  const byId = new Map(live.map((a) => [a.callId, a]));
  const claimed = new Set<string>();
  const merged = items.map((item) => {
    if (!item.actions?.length) return item;
    let changed = false;
    const actions = item.actions.map((a) => {
      const hit = byId.get(a.callId);
      // Only fill in a row the log has not resolved yet; a recorded outcome
      // always wins over a live one.
      if (!hit || a.status) return a;
      claimed.add(a.callId);
      changed = true;
      return { ...a, status: hit.status, note: hit.note };
    });
    return changed ? { ...item, actions } : item;
  });

  return { items: merged, live: live.filter((a) => !claimed.has(a.callId)) };
}

/** Fold log entries into renderable items, attaching tool runs to turns. */
export function toItems(entries: SessionEntry[]): TranscriptItem[] {
  // Approval requests and results are logged *after* the assistant turn that
  // announced the call, so each turn claims the entries between it and the
  // next one. Within that window, calls are matched to their request and
  // result *in order* rather than by id: models reuse ids, and a plain
  // id→outcome map made one call inherit another's result.
  let turn = -1;
  const turnOf: number[] = [];
  for (const entry of entries) {
    if (entry.t === "assistant") turn += 1;
    turnOf.push(turn);
  }

  /** Requests and results belonging to the turn at `index`, in log order. */
  const collectTurn = (index: number) => {
    const requests: { callId: string; tool: string; summary: string }[] = [];
    const results: {
      callId: string;
      name: string;
      status: string;
      note?: string;
    }[] = [];
    for (let i = index + 1; i < entries.length; i += 1) {
      if (turnOf[i] !== turnOf[index]) break;
      const entry = entries[i];
      if (entry.t === "approval_request") {
        requests.push({
          callId: entry.call_id,
          tool: entry.tool,
          summary: entry.summary,
        });
      }
      if (entry.t === "tool") {
        const errType = (entry.result as { error?: { type?: string } } | null)
          ?.error?.type;
        results.push({
          callId: entry.call_id,
          name: entry.name,
          status: entry.status,
          note:
            entry.status === "error"
              ? (ERROR_LABELS[errType ?? ""] ?? ERROR_LABELS.failed)
              : undefined,
        });
      }
    }
    // Pair each announced call with its own request and result. Two passes:
    // an exact (id, tool) match first, then id alone for anything still
    // unpaired. Doing it in one greedy pass let the first call with a given
    // id claim a label written for a different, later one — only some calls
    // are gated, so an ungated read wore the gated write's summary.
    return (calls: { id: string; name: string }[]) => {
      const reqFor: number[] = calls.map(() => -1);
      const resFor: number[] = calls.map(() => -1);
      const takenReq = new Set<number>();
      const takenRes = new Set<number>();

      for (const exact of [true, false]) {
        calls.forEach((c, i) => {
          if (reqFor[i] < 0) {
            const r = requests.findIndex(
              (x, j) =>
                x.callId === c.id && !takenReq.has(j) && (!exact || x.tool === c.name),
            );
            if (r >= 0) {
              reqFor[i] = r;
              takenReq.add(r);
            }
          }
          if (resFor[i] < 0) {
            const s = results.findIndex(
              (x, j) =>
                x.callId === c.id && !takenRes.has(j) && (!exact || x.name === c.name),
            );
            if (s >= 0) {
              resFor[i] = s;
              takenRes.add(s);
            }
          }
        });
      }

      return calls.map((c, i) => ({
        summary: reqFor[i] >= 0 ? requests[reqFor[i]].summary : c.name,
        outcome: resFor[i] >= 0 ? results[resFor[i]] : undefined,
      }));
    };
  };

  const items: TranscriptItem[] = [];
  for (const [index, entry] of entries.entries()) {
    switch (entry.t) {
      case "user":
        items.push({ key: entry.id, kind: "user", text: entry.content });
        break;
      case "assistant": {
        const calls = entry.tool_calls ?? [];
        const paired = collectTurn(index)(calls);
        const actions = calls.map((c, i) => ({
          callId: c.id,
          summary: paired[i].summary,
          status: paired[i].outcome?.status,
          note: paired[i].outcome?.note,
        }));
        const text = entry.content ?? "";
        // A turn with neither text nor calls is an interruption artefact;
        // an empty bubble would only confuse.
        if (text || actions.length) {
          items.push({
            key: entry.id,
            kind: "assistant",
            text,
            actions: actions.length ? actions : undefined,
            interrupted: entry.interrupted,
          });
        }
        break;
      }
      default:
        break;
    }
  }
  return items;
}
