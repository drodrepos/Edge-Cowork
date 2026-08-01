/**
 * The open session: its transcript, the live stream, and run state.
 *
 * Streaming deltas are buffered outside React and flushed once per frame —
 * a token flood must not re-render the tree on every chunk.
 */

import { create } from "zustand";
import * as api from "@/ipc/commands";
import type { AgentEvent, SessionEntry, SessionStatus } from "@/ipc/types";

/** What the transcript renders, derived from log entries plus live text. */
export interface TranscriptItem {
  key: string;
  kind: "user" | "assistant" | "tool" | "notice";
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
  error: string | null;

  open: (sessionId: string) => Promise<void>;
  close: () => void;
  send: (content: string) => Promise<void>;
  stop: () => Promise<void>;
}

let flushHandle: number | null = null;
let pendingText = "";

export const useTaskStore = create<TaskStore>((set, get) => {
  /** Coalesce deltas to one store write per animation frame. */
  const scheduleFlush = () => {
    if (flushHandle !== null) return;
    flushHandle = requestAnimationFrame(() => {
      flushHandle = null;
      if (!pendingText) return;
      const chunk = pendingText;
      pendingText = "";
      set({ streaming: get().streaming + chunk });
    });
  };

  const handleEvent = (event: AgentEvent) => {
    switch (event.type) {
      case "textDelta":
        pendingText += event.delta;
        scheduleFlush();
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

  return {
    sessionId: null,
    status: "idle",
    items: [],
    streaming: "",
    liveActions: [],
    lastRun: null,
    error: null,

    open: async (sessionId) => {
      set({
        sessionId,
        items: [],
        streaming: "",
        liveActions: [],
        error: null,
        status: "idle",
      });
      const entries = await api.getTranscript(sessionId);
      set({ items: toItems(entries) });
    },

    close: () => set({ sessionId: null, items: [], streaming: "" }),

    send: async (content) => {
      const sessionId = get().sessionId;
      if (!sessionId) return;

      // Show the message immediately; the log is written by the backend.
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
        set({ status: "running" });
        await api.runTurn(sessionId, handleEvent);
      } catch (e) {
        set({ error: String(e) });
      } finally {
        // Re-read the log: it is the truth, and it now contains whatever
        // the stream produced.
        pendingText = "";
        const entries = await api.getTranscript(sessionId);
        set({
          items: toItems(entries),
          streaming: "",
          liveActions: [],
          status: "idle",
        });
      }
    },

    stop: async () => {
      const sessionId = get().sessionId;
      if (sessionId) await api.stopTask(sessionId);
    },
  };
});

/** Fold log entries into renderable items, attaching tool runs to turns. */
export function toItems(entries: SessionEntry[]): TranscriptItem[] {
  const items: TranscriptItem[] = [];
  const summaries = new Map<string, string>();

  for (const entry of entries) {
    switch (entry.t) {
      case "user":
        items.push({ key: entry.id, kind: "user", text: entry.content });
        break;
      case "assistant": {
        const actions = (entry.tool_calls ?? []).map((c) => ({
          callId: c.id,
          summary: summaries.get(c.id) ?? c.name,
        }));
        const text = entry.content ?? "";
        // A turn that produced neither text nor tool calls is an artifact of
        // an interruption; showing an empty bubble would just confuse.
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
      case "approval_request":
        summaries.set(entry.call_id, entry.summary);
        break;
      case "tool": {
        const turn = [...items].reverse().find((i) => i.kind === "assistant");
        const action = turn?.actions?.find((a) => a.callId === entry.call_id);
        if (action) action.status = entry.status;
        break;
      }
      default:
        break;
    }
  }
  return items;
}
