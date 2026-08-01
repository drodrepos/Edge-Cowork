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
  AskUserRequest,
  PendingApproval,
  SessionEntry,
  SessionStatus,
} from "@/ipc/types";

/** What the transcript renders, derived from log entries plus live text. */
export interface TranscriptItem {
  key: string;
  kind: "user" | "assistant";
  text: string;
  /** Tool activity lines grouped under an assistant turn. */
  actions?: { callId: string; summary: string; status?: string }[];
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
  pendingQuestions: AskUserRequest | null;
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
      case "toolFinished":
        set({
          liveActions: get().liveActions.map((a) =>
            a.callId === event.callId ? { ...a, status: event.status } : a,
          ),
        });
        break;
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
  status: SessionStatus;
} {
  const resulted = new Set(
    entries.filter((e) => e.t === "tool").map((e) => e.call_id),
  );
  for (let i = entries.length - 1; i >= 0; i -= 1) {
    const entry = entries[i];
    if (entry.t === "approval_request" && !resulted.has(entry.call_id)) {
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
        status: "awaiting_approval",
      };
    }
  }
  return { pendingApproval: null, status: "idle" };
}

/** Fold log entries into renderable items, attaching tool runs to turns. */
export function toItems(entries: SessionEntry[]): TranscriptItem[] {
  // Approval requests are logged *after* the assistant turn that produced
  // the call, so collect their summaries up front — otherwise every action
  // row falls back to the bare tool name.
  const summaries = new Map<string, string>();
  const statuses = new Map<string, string>();
  for (const entry of entries) {
    if (entry.t === "approval_request") summaries.set(entry.call_id, entry.summary);
    if (entry.t === "tool") statuses.set(entry.call_id, entry.status);
  }

  const items: TranscriptItem[] = [];
  for (const entry of entries) {
    switch (entry.t) {
      case "user":
        items.push({ key: entry.id, kind: "user", text: entry.content });
        break;
      case "assistant": {
        const actions = (entry.tool_calls ?? []).map((c) => ({
          callId: c.id,
          summary: summaries.get(c.id) ?? c.name,
          status: statuses.get(c.id),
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
