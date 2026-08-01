/**
 * Tests for the store logic the code review flagged: session scoping,
 * parked-interaction state, and transcript folding. These run without the
 * app, so the behaviours can be checked on every commit rather than only by
 * driving the UI by hand.
 */

import { beforeEach, describe, expect, it, vi } from "vitest";
import type { Mock } from "vitest";
import type { AgentEvent, SessionEntry } from "@/ipc/types";

vi.mock("@/ipc/commands", () => ({
  getTranscript: vi.fn(),
  sendMessage: vi.fn(),
  runTurn: vi.fn(),
  resolveApproval: vi.fn(),
  answerQuestion: vi.fn(),
  stopTask: vi.fn(),
}));

import * as api from "@/ipc/commands";
import { toItems, useTaskStore } from "./taskStore";

// Flush streaming buffers synchronously so assertions do not race a frame.
globalThis.requestAnimationFrame = ((cb: FrameRequestCallback) => {
  cb(0);
  return 0;
}) as typeof globalThis.requestAnimationFrame;

/** A promise whose resolution the test controls. */
function deferred<T>() {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>((r) => {
    resolve = r;
  });
  return { promise, resolve };
}

const assistantWithCall = (id: string, callId: string): SessionEntry => ({
  t: "assistant",
  id,
  ts: 2,
  content: null,
  tool_calls: [{ id: callId, name: "write_file", arguments: {} }],
  model: "m",
});

beforeEach(() => {
  vi.clearAllMocks();
  useTaskStore.getState().clear();
});

describe("toItems", () => {
  it("uses approval summaries even though they are logged after the turn", () => {
    // The ordering is the point: the approval_request for c1 comes *after*
    // the assistant entry that announced it.
    const entries: SessionEntry[] = [
      { t: "user", id: "u1", ts: 1, content: "write it" },
      assistantWithCall("a1", "c1"),
      {
        t: "approval_request",
        id: "r1",
        call_id: "c1",
        tool: "write_file",
        summary: "Write report.md",
        risk: "write",
      },
      { t: "tool", call_id: "c1", name: "write_file", status: "ok", result: {} },
    ];

    const items = toItems(entries);
    const turn = items.find((i) => i.kind === "assistant");
    expect(turn?.actions?.[0].summary).toBe("Write report.md");
    expect(turn?.actions?.[0].status).toBe("ok");
  });

  it("carries each action's real outcome, not just that it finished", () => {
    // A failed write once rendered with a completed checkmark, which made
    // the app claim it had changed a file it never touched.
    const items = toItems([
      {
        t: "assistant",
        id: "a1",
        ts: 2,
        content: null,
        tool_calls: [
          { id: "c1", name: "write_file", arguments: {} },
          { id: "c2", name: "read_file", arguments: {} },
          { id: "c3", name: "delete_path", arguments: {} },
        ],
        model: "m",
      },
      {
        t: "tool",
        call_id: "c1",
        name: "write_file",
        status: "error",
        result: { error: { type: "outside_working_folders" } },
      },
      { t: "tool", call_id: "c2", name: "read_file", status: "ok", result: {} },
      {
        t: "tool",
        call_id: "c3",
        name: "delete_path",
        status: "denied",
        result: {},
      },
    ]);

    const actions = items[0].actions ?? [];
    expect(actions.map((a) => a.status)).toEqual(["error", "ok", "denied"]);
  });

  it("omits an interrupted turn that produced nothing", () => {
    const items = toItems([
      { t: "user", id: "u1", ts: 1, content: "go" },
      {
        t: "assistant",
        id: "a1",
        ts: 2,
        content: null,
        tool_calls: [],
        model: "m",
        interrupted: true,
      },
    ]);
    expect(items).toHaveLength(1);
    expect(items[0].kind).toBe("user");
  });
});

describe("open", () => {
  it("discards a slow read when a newer session has been opened", async () => {
    const slow = deferred<SessionEntry[]>();
    (api.getTranscript as Mock)
      .mockImplementationOnce(() => slow.promise)
      .mockResolvedValueOnce([{ t: "user", id: "b1", ts: 1, content: "from B" }]);

    const first = useTaskStore.getState().open("A");
    await useTaskStore.getState().open("B");

    // A's read now lands, late.
    slow.resolve([{ t: "user", id: "a1", ts: 1, content: "from A" }]);
    await first;

    expect(useTaskStore.getState().sessionId).toBe("B");
    expect(useTaskStore.getState().items.map((i) => i.text)).toEqual(["from B"]);
  });

  it("restores a parked approval card from the log", async () => {
    (api.getTranscript as Mock).mockResolvedValue([
      { t: "user", id: "u1", ts: 1, content: "write it" },
      assistantWithCall("a1", "c1"),
      {
        t: "approval_request",
        id: "r1",
        call_id: "c1",
        tool: "write_file",
        summary: "Write report.md",
        risk: "write",
      },
    ]);

    await useTaskStore.getState().open("A");
    const state = useTaskStore.getState();
    expect(state.status).toBe("awaiting_approval");
    expect(state.pendingApproval?.requestId).toBe("r1");
    expect(state.pendingApproval?.canRemember).toBe(true);
  });

  it("marks a pending deletion as destructive and not rememberable", async () => {
    (api.getTranscript as Mock).mockResolvedValue([
      assistantWithCall("a1", "c1"),
      {
        t: "approval_request",
        id: "r1",
        call_id: "c1",
        tool: "delete_path",
        summary: "Move 2 items to Trash",
        risk: "delete",
      },
    ]);

    await useTaskStore.getState().open("A");
    const pending = useTaskStore.getState().pendingApproval;
    expect(pending?.destructive).toBe(true);
    expect(pending?.canRemember).toBe(false);
  });
});

describe("running a turn", () => {
  it("ignores events from a session the user has navigated away from", async () => {
    (api.getTranscript as Mock).mockResolvedValue([]);
    await useTaskStore.getState().open("A");

    let emit: (event: AgentEvent) => void = () => {};
    const run = deferred<string>();
    (api.sendMessage as Mock).mockResolvedValue(undefined);
    (api.runTurn as Mock).mockImplementation((_id: string, onEvent) => {
      emit = onEvent;
      return run.promise;
    });

    const sending = useTaskStore.getState().send("hello");
    await vi.waitFor(() => expect(api.runTurn).toHaveBeenCalled());

    emit({ type: "textDelta", delta: "for A" });
    expect(useTaskStore.getState().streaming).toBe("for A");

    // User switches to another session mid-stream.
    await useTaskStore.getState().open("B");
    emit({ type: "textDelta", delta: " leaked" });
    expect(useTaskStore.getState().streaming).toBe("");

    // Every event kind must be scoped, not just the streaming buffer —
    // a stale tool or approval event landing in B is just as wrong.
    emit({
      type: "toolStarted",
      callId: "c9",
      tool: "read_file",
      summary: "Read a.txt",
    });
    emit({
      type: "permissionRequest",
      requestId: "r9",
      callId: "c9",
      tool: "write_file",
      tier: "write",
      summary: "Write into A",
      args: null,
      destructive: false,
      canRemember: true,
    });
    expect(useTaskStore.getState().liveActions).toEqual([]);
    expect(useTaskStore.getState().pendingApproval).toBeNull();

    run.resolve("idle");
    await sending;
    // A's transcript must not overwrite what B is showing.
    expect(useTaskStore.getState().sessionId).toBe("B");
    expect(useTaskStore.getState().items).toEqual([]);
  });

  it("keeps the session parked when a run stops on an approval", async () => {
    (api.getTranscript as Mock).mockResolvedValue([]);
    await useTaskStore.getState().open("A");

    let emit: (event: AgentEvent) => void = () => {};
    (api.sendMessage as Mock).mockResolvedValue(undefined);
    (api.runTurn as Mock).mockImplementation((_id: string, onEvent) => {
      emit = onEvent;
      emit({
        type: "permissionRequest",
        requestId: "r1",
        callId: "c1",
        tool: "write_file",
        tier: "write",
        summary: "Write report.md",
        args: { path: "/g/report.md" },
        destructive: false,
        canRemember: true,
      });
      return Promise.resolve("awaiting_approval");
    });

    await useTaskStore.getState().send("write it");

    const state = useTaskStore.getState();
    expect(state.pendingApproval?.summary).toBe("Write report.md");
    // Forcing this back to "idle" was what stranded parked sessions.
    expect(state.status).toBe("awaiting_approval");
  });

  it("clears the card and resumes when an approval is answered", async () => {
    (api.getTranscript as Mock).mockResolvedValue([]);
    await useTaskStore.getState().open("A");
    useTaskStore.setState({
      pendingApproval: {
        requestId: "r1",
        callId: "c1",
        tool: "write_file",
        tier: "write",
        summary: "Write report.md",
        args: null,
        destructive: false,
        canRemember: true,
      },
      status: "awaiting_approval",
    });

    (api.resolveApproval as Mock).mockResolvedValue("idle");
    await useTaskStore.getState().respondToApproval(true, { remember: true });

    expect(api.resolveApproval).toHaveBeenCalledWith(
      "A",
      { approved: true, message: undefined, remember: true },
      expect.any(Function),
    );
    expect(useTaskStore.getState().pendingApproval).toBeNull();
    expect(useTaskStore.getState().status).toBe("idle");
  });

  it("drops the optimistic bubble and rethrows when the send is rejected", async () => {
    (api.getTranscript as Mock).mockResolvedValue([]);
    await useTaskStore.getState().open("A");
    (api.sendMessage as Mock).mockRejectedValue("No model is configured yet.");

    await expect(useTaskStore.getState().send("hello")).rejects.toBeTruthy();

    const state = useTaskStore.getState();
    expect(state.items).toEqual([]);
    expect(state.error).toContain("No model is configured");
    expect(api.runTurn).not.toHaveBeenCalled();
  });

  it("recovers when the transcript re-read fails mid-run", async () => {
    (api.getTranscript as Mock).mockResolvedValueOnce([]);
    await useTaskStore.getState().open("A");

    (api.sendMessage as Mock).mockResolvedValue(undefined);
    (api.runTurn as Mock).mockResolvedValue("idle");
    // The session is deleted while the run finishes.
    (api.getTranscript as Mock).mockRejectedValue("session not found");

    await useTaskStore.getState().send("hello");

    // The view must settle rather than freezing on "Working…".
    expect(useTaskStore.getState().status).toBe("idle");
    expect(useTaskStore.getState().streaming).toBe("");
  });
});
