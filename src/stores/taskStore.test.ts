/**
 * Tests for the store logic the code review flagged: session scoping,
 * parked-interaction state, and transcript folding. These run without the
 * app, so the behaviours can be checked on every commit rather than only by
 * driving the UI by hand.
 */

import { beforeEach, describe, expect, it, vi } from "vitest";
import type { Mock } from "vitest";
import type {
  AgentEvent,
  AskUserArgs,
  SentMessage,
  SessionEntry,
  SessionStatus,
  Transcript,
} from "@/ipc/types";

vi.mock("@/ipc/commands", () => ({
  getTranscript: vi.fn(),
  sendMessage: vi.fn(),
  runTurn: vi.fn(),
  resolveApproval: vi.fn(),
  answerQuestion: vi.fn(),
  stopTask: vi.fn(),
}));

import * as api from "@/ipc/commands";
import { isBranchPoint } from "@/components/task/branching";
import {
  PLAN_ROW_LABEL,
  UNKNOWN_STATUS,
  isParkedStatus,
  mergeLiveActions,
  needsCardReload,
  toItems,
  useTaskStore,
  forgetRunsForTests,
  answeredThrough,
} from "./taskStore";

// Flush streaming buffers synchronously so assertions do not race a frame.
globalThis.requestAnimationFrame = ((cb: FrameRequestCallback) => {
  cb(0);
  return 0;
}) as typeof globalThis.requestAnimationFrame;

type Entry = SessionEntry | Record<string, unknown>;

/** What the transcript command returns: the log, the engine's own
    account of which step answered each message, and its `waiting`. Tests
    that do not care about queued placement pass the entries alone. */
const transcript = (
  entries: Entry[],
  answered: Record<string, string> = {},
  changed: string[] = [],
  changedVersion = 0,
  files: Transcript["files"] = {},
): Transcript => ({
  entries: entries as SessionEntry[],
  answered,
  labels: {},
  waiting: waitingIn(entries),
  changed,
  changedVersion,
  files,
});

/**
 * The engine's `waiting`, derived from the log by replay()'s own rule —
 * an open interaction in the last turn: a request whose call has no
 * result, decided or not, or an ask_user call with none (parsed or not).
 * Derived, never passed: a free parameter let a fixture describe a
 * transcript the backend cannot produce, and defaulted to it (seventh-
 * round review).
 */
function waitingIn(entries: Entry[]): boolean {
  let last = -1;
  for (let i = entries.length - 1; i >= 0; i -= 1) {
    if (entries[i].t === "assistant") {
      last = i;
      break;
    }
  }
  if (last < 0) return false;
  const calls = ((entries[last] as Record<string, unknown>).tool_calls ??
    []) as { id: string; name: string }[];
  const resolved = new Set<number>();
  const requested = new Set<number>();
  for (let i = last + 1; i < entries.length; i += 1) {
    const entry = entries[i] as Record<string, unknown>;
    if (entry.t === "tool") {
      const hit = calls.findIndex(
        (c, j) => c.id === entry.call_id && !resolved.has(j),
      );
      if (hit >= 0) resolved.add(hit);
    } else if (entry.t === "approval_request") {
      const hit = calls.findIndex(
        (c, j) =>
          c.id === entry.call_id && c.name === entry.tool && !resolved.has(j),
      );
      if (hit >= 0) requested.add(hit);
    }
  }
  return calls.some(
    (c, j) => !resolved.has(j) && (requested.has(j) || c.name === "ask_user"),
  );
}

/** The backend's reply to a message that starts a run. */
let sentSeq = 0;
const fresh = (): SentMessage => ({ id: `sent-${++sentSeq}`, queued: false });
/** …and to one queued behind a live run or a parked card. */
const queued = (id: string): SentMessage => ({ id, queued: true });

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
  interrupted: false,
});

const approvalRequest = (
  id: string,
  callId: string,
  summary: string,
): SessionEntry => ({
  t: "approval_request",
  ts: 0,
  id,
  call_id: callId,
  tool: "write_file",
  summary,
  risk: "write",
});

const toolResult = (
  callId: string,
  name: string,
  status: "ok" | "error" | "denied" = "ok",
  result: unknown = {},
): SessionEntry => ({
  t: "tool",
  ts: 0,
  call_id: callId,
  name,
  status,
  result,
});

/** The crash window: a request approved but with no result — the tool
    is running now, or the app died before its result landed. */
const crashWindow = (): Array<SessionEntry | Record<string, unknown>> => [
  { t: "user", id: "u1", ts: 1, content: "write it", queued: false },
  assistantWithCall("a1", "c1"),
  approvalRequest("r1", "c1", "Write report.md"),
  {
    t: "approval_decision",
    request_id: "r1",
    ts: 2,
    decision: "approved",
    remember: false,
  },
];

/**
 * One valid question-card payload for every test that needs one — four
 * hand copies of this shape had already begun to diverge (twelfth
 * round); `text` keys the answers map.
 */
const ask = (
  text: string,
  overrides: Partial<AskUserArgs["questions"][number]> = {},
): AskUserArgs => ({
  questions: [
    {
      question: text,
      header: "Choice",
      options: [
        { label: "First", description: "one" },
        { label: "Second", description: "two" },
      ],
      multi_select: false,
      ...overrides,
    },
  ],
});

beforeEach(() => {
  vi.clearAllMocks();
  useTaskStore.getState().clear();
  forgetRunsForTests();
  sentSeq = 0;
});

describe("toItems", () => {
  it("uses approval summaries even though they are logged after the turn", () => {
    // The ordering is the point: the approval_request for c1 comes *after*
    // the assistant entry that announced it.
    const entries: SessionEntry[] = [
      { t: "user", id: "u1", ts: 1, content: "write it", queued: false },
      assistantWithCall("a1", "c1"),
      approvalRequest("r1", "c1", "Write report.md"),
      toolResult("c1", "write_file"),
    ];

    const items = toItems(entries);
    const turn = items.find((i) => i.kind === "assistant");
    expect(turn?.actions?.[0].summary).toBe("Write report.md");
    expect(turn?.actions?.[0].status).toBe("ok");
  });

  it("names the model each reply's request went to, as logged", () => {
    const reply = (id: string, model: string): SessionEntry => ({
      t: "assistant",
      id,
      ts: 2,
      content: `from ${model}`,
      model,
      interrupted: false,
    });
    const items = toItems([
      { t: "user", id: "u1", ts: 1, content: "hi", queued: false },
      reply("a1", "qwen3.5:9b-mlx"),
      { t: "user", id: "u2", ts: 3, content: "again", queued: false },
      reply("a2", "example/cloud-large-2"),
    ]);
    expect(
      items.filter((i) => i.kind === "assistant").map((i) => i.model),
    ).toEqual(["qwen3.5:9b-mlx", "example/cloud-large-2"]);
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
        interrupted: false,
      },
      toolResult("c1", "write_file", "error", {
        error: { type: "outside_working_folders" },
      }),
      toolResult("c2", "read_file"),
      toolResult("c3", "delete_path", "denied"),
    ]);

    const actions = items[0].actions ?? [];
    expect(actions.map((a) => a.status)).toEqual(["error", "ok", "denied"]);
    // A sandbox refusal names itself instead of reading as a malfunction.
    expect(actions[0].note).toBe("outside allowed folders");
  });

  it("does not let an older call's outcome leak into a later turn", () => {
    // Models reuse tool-call ids. Keyed globally, the second turn showed the
    // first call's red "failed" even though its own call never ran.
    const items = toItems([
      { t: "user", id: "u1", ts: 1, content: "write it", queued: false },
      assistantWithCall("a1", "c1"),
      approvalRequest("r1", "c1", "Write first.md"),
      toolResult("c1", "write_file", "error"),
      { t: "user", id: "u2", ts: 3, content: "again", queued: false },
      assistantWithCall("a2", "c1"),
      approvalRequest("r2", "c1", "Write second.md"),
    ]);

    const turns = items.filter((i) => i.kind === "assistant");
    expect(turns[0].actions?.[0]).toMatchObject({
      summary: "Write first.md",
      status: "error",
    });
    // The second call is still awaiting a decision: no outcome yet.
    expect(turns[1].actions?.[0]).toMatchObject({ summary: "Write second.md" });
    expect(turns[1].actions?.[0].status).toBeUndefined();
  });

  it("pairs duplicate ids in one turn with their own outcomes", () => {
    // A model can announce the same id twice in a single turn. Keyed by id,
    // both rows read the last result — a finished read flipping red seconds
    // later when a write failed.
    const items = toItems(
    [
      {
        t: "assistant",
        id: "a1",
        ts: 2,
        content: null,
        tool_calls: [
          { id: "c1", name: "read_file", arguments: {} },
          { id: "c1", name: "write_file", arguments: {} },
        ],
        model: "m",
        interrupted: false,
      },
      toolResult("c1", "read_file"),
      toolResult("c1", "write_file", "error", { error: { type: "io_error" } }),
    ]);

    const actions = items[0].actions ?? [];
    expect(actions.map((a) => a.status)).toEqual(["ok", "error"]);
    expect(actions[1].note).toBe("couldn't read or write the file");
  });

  it("gives a gated call's summary to that call, not an earlier namesake", () => {
    // Only some calls are gated. Matching a summary by id alone let the
    // completed ungated read wear the label written for the gated write.
    const items = toItems(
    [
      {
        t: "assistant",
        id: "a1",
        ts: 2,
        content: null,
        tool_calls: [
          { id: "c1", name: "read_file", arguments: {} },
          { id: "c1", name: "write_file", arguments: {} },
        ],
        model: "m",
        interrupted: false,
      },
      toolResult("c1", "read_file"),
      approvalRequest("r1", "c1", "Write report.md"),
    ],
    {},
    {},
    { a1: ["Read a.md", "Write something else"] },
    );

    const actions = items[0].actions ?? [];
    expect(actions[0].summary).toBe("Read a.md");
    expect(actions[1].summary).toBe("Write report.md");
  });

  it("never shows a tool's own name on a row", () => {
    const log: SessionEntry[] = [
      {
        t: "assistant",
        id: "a1",
        ts: 2,
        content: null,
        tool_calls: [
          { id: "c1", name: "list_dir", arguments: { path: "/g/reports" } },
        ],
        model: "m",
        interrupted: false,
      },
      toolResult("c1", "list_dir"),
    ];
    const worded = toItems(log, {}, {}, { a1: ["List reports"] });
    expect(worded[0].actions?.[0].summary).toBe("List reports");
    const unworded = toItems(log);
    expect(unworded[0].actions?.[0].summary).not.toContain("list_dir");
  });

  it("says when the length limit stopped a reply", () => {
    const step = (over: Partial<Extract<SessionEntry, { t: "assistant" }>>) =>
      ({
        t: "assistant",
        id: "a1",
        ts: 2,
        content: null,
        model: "m",
        interrupted: false,
        ...over,
      }) as SessionEntry;
    expect(
      toItems([step({ content: "The first half", stop: "length" })])[0].cutShort,
    ).toBe(true);
    expect(
      toItems([step({ thinking: "Hmm", stop: "length" })])[0].cutShort,
    ).toBe(true);
    // Nothing said and nothing thought: the line is all there is to show.
    expect(toItems([step({ stop: "length" })])[0].cutShort).toBe(true);
    expect(toItems([step({ content: "Done", stop: "end_turn" })])[0].cutShort).toBe(
      undefined,
    );
  });

  it("names every tool error, not just the sandbox one", () => {
    const items = toItems([
      {
        t: "assistant",
        id: "a1",
        ts: 2,
        content: null,
        tool_calls: [
          { id: "c1", name: "write_file", arguments: {} },
          { id: "c2", name: "write_file", arguments: {} },
        ],
        model: "m",
        interrupted: false,
      },
      toolResult("c1", "write_file", "error", {
        error: { type: "invalid_arguments" },
      }),
      toolResult("c2", "write_file", "error", {
        error: { type: "something_new" },
      }),
    ]);

    const actions = items[0].actions ?? [];
    expect(actions[0].note).toBe("the model's request was malformed");
    // An unknown type still reads as a failure rather than as undefined.
    expect(actions[1].note).toBe("failed");
  });

  it("names a rejected search key so the user knows what to fix", () => {
    const items = toItems([
      {
        t: "assistant",
        id: "a1",
        ts: 2,
        content: null,
        tool_calls: [{ id: "c1", name: "web_search", arguments: {} }],
        model: "m",
        interrupted: false,
      },
      toolResult("c1", "web_search", "error", {
        error: { type: "key_rejected" },
      }),
    ]);
    expect((items[0].actions ?? [])[0].note).toBe(
      "search key rejected — replace it in Settings",
    );
  });

  it("tells the user a bookkeeping-blocked write changed nothing", () => {
    // Eighth round: the engine blocks a bare write whose forfeit record
    // cannot land, with error type backup_bookkeeping_failed — a bare
    // "failed" hides that nothing was changed and the data disk is sick.
    const items = toItems([
      assistantWithCall("a1", "c1"),
      toolResult("c1", "write_file", "error", {
        error: { type: "backup_bookkeeping_failed" },
      }),
    ]);

    const actions = items[0].actions ?? [];
    expect(actions[0].note).toBe(
      "nothing was changed — the backup record couldn't be written",
    );
  });

  it("tells the user a refused whole-file write changed nothing", () => {
    // Eighteenth round: the engine refuses a whole-file write composed
    // against a version of the file that is no longer there, with type
    // stale_overwrite. The test that pinned this label was deleted along
    // with the mechanism it was written for, and the very next commit
    // renamed the type — leaving the user's refusals reading "failed",
    // which says the app broke rather than that it declined.
    const items = toItems([
      assistantWithCall("a1", "c1"),
      toolResult("c1", "write_file", "error", {
        error: { type: "stale_overwrite" },
      }),
    ]);

    const actions = items[0].actions ?? [];
    expect(actions[0].note).toBe(
      "nothing was changed — the file has to be read again before it's replaced",
    );
  });

  it("carries a step's reasoning with its span, and shows a stopped step that only thought", () => {
    const items = toItems([
      { t: "user", id: "u1", ts: 1, content: "go", queued: false },
      {
        t: "assistant",
        id: "a1",
        ts: 2,
        content: "Here.",
        tool_calls: [],
        model: "m",
        interrupted: false,
        thinking: "Let me see.",
        thinking_ms: 1200,
      },
      {
        t: "assistant",
        id: "a2",
        ts: 3,
        content: null,
        tool_calls: [],
        model: "m",
        interrupted: true,
        thinking: "cut off mid",
        thinking_ms: 300,
      },
    ]);
    expect(items).toHaveLength(3);
    expect(items[1]).toMatchObject({
      kind: "assistant",
      text: "Here.",
      thinking: "Let me see.",
      thinkingMs: 1200,
    });
    expect(items[2]).toMatchObject({
      kind: "assistant",
      text: "",
      thinking: "cut off mid",
      interrupted: true,
    });
  });

  it("omits an interrupted turn that produced nothing", () => {
    const items = toItems([
      { t: "user", id: "u1", ts: 1, content: "go", queued: false },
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
  it("draws a queued message the step never saw after that step, still pending", () => {
    const items = toItems(
      [
        { t: "user", id: "u1", ts: 1, content: "write it", queued: false },
        { t: "user", id: "u2", ts: 2, content: "also a title", queued: true },
        {
          t: "assistant",
          id: "a1",
          ts: 3,
          content: "Written.",
          model: "m",
          interrupted: false,
        },
      ],
      { u1: "a1" },
    );
    expect(items.map((i) => i.key)).toEqual(["u1", "a1", "u2"]);
    expect(items[2]).toMatchObject({ queued: true, pending: true });
    expect(items[0].pending).toBeUndefined();
  });

  it("draws a queued message right before the step the engine says answered it", () => {
    const items = toItems(
      [
        { t: "user", id: "u1", ts: 1, content: "write it", queued: false },
        { t: "user", id: "u2", ts: 2, content: "also a title", queued: true },
        {
          t: "assistant",
          id: "a1",
          ts: 3,
          content: "Written, with a title.",
          model: "m",
          interrupted: false,
        },
      ],
      { u1: "a1", u2: "a1" },
    );
    expect(items.map((i) => i.key)).toEqual(["u1", "u2", "a1"]);
    expect(items[1]).toMatchObject({ queued: true, pending: false });
  });

  it("keeps a fresh message in place, and a queued one after the last step before it", () => {
    // After a Stop, then a fresh message: the queued one stays above it.
    const log: SessionEntry[] = [
      { t: "user", id: "u1", ts: 1, content: "write it", queued: false },
      { t: "user", id: "u2", ts: 2, content: "also a title", queued: true },
      {
        t: "assistant",
        id: "a1",
        ts: 3,
        content: "Writ",
        model: "m",
        interrupted: true,
      },
      { t: "user", id: "u3", ts: 4, content: "never mind", queued: false },
    ];
    const stopped = toItems(log, { u1: "a1" });
    expect(stopped.map((i) => i.key)).toEqual(["u1", "a1", "u2", "u3"]);
    expect(stopped[2].pending).toBe(true);
    expect(stopped[3].pending).toBeUndefined();

    const answered = toItems(
      [
        ...log,
        {
          t: "assistant",
          id: "a2",
          ts: 5,
          content: "Dropped the title.",
          model: "m",
          interrupted: false,
        },
      ],
      { u1: "a1", u2: "a2", u3: "a2" },
    );
    expect(answered.map((i) => i.key)).toEqual(["u1", "a1", "u2", "u3", "a2"]);
    expect(answered[2].pending).toBe(false);
  });

  it("an unanswered queued message follows the last step, actions and all", () => {
    const items = toItems(
      [
        { t: "user", id: "u1", ts: 1, content: "write it", queued: false },
        { t: "user", id: "u2", ts: 2, content: "also a title", queued: true },
        {
          t: "assistant",
          id: "a1",
          ts: 3,
          content: null,
          tool_calls: [{ id: "c1", name: "write_file", arguments: {} }],
          model: "m",
          interrupted: false,
        },
        {
          t: "tool",
          call_id: "c1",
          ts: 4,
          name: "write_file",
          status: "ok",
          result: {},
        },
        {
          t: "assistant",
          id: "a2",
          ts: 5,
          content: "Written.",
          model: "m",
          interrupted: false,
        },
      ],
      { u1: "a1" },
    );
    expect(items.map((i) => i.key)).toEqual(["u1", "a1", "a2", "u2"]);
    expect(items[3].pending).toBe(true);
  });

  it("a queued message logged after the last step stays where it is", () => {
    // Typed while a card was up: nothing to move past.
    const items = toItems(
      [
        { t: "user", id: "u1", ts: 1, content: "write it", queued: false },
        assistantWithCall("a1", "c1"),
        approvalRequest("r1", "c1", "Write a.md"),
        { t: "user", id: "u2", ts: 4, content: "and a footer", queued: true },
      ],
      { u1: "a1" },
    );
    expect(items.map((i) => i.key)).toEqual(["u1", "a1", "u2"]);
    expect(items[2].pending).toBe(true);
  });
});

describe("mergeLiveActions", () => {
  it("lets a pending row claim a live row before a settled row with the same id", () => {
    // Fifth review: two calls in one step sharing an id; the first settled,
    // the second parked and then resumed. Its live outcome belongs to the
    // pending row, not to the settled one above it.
    const { items, live } = mergeLiveActions(
      turn([
        { callId: "c1", summary: "Read a.txt", status: "ok" },
        { callId: "c1", summary: "Write b.txt" },
      ]),
      [
        {
          callId: "c1",
          summary: "Write b.txt",
          status: "error",
          note: "failed",
        },
      ],
    );
    expect(items[0].actions?.map((a) => a.status)).toEqual(["ok", "error"]);
    expect(live).toEqual([]);
  });

  it("folds a live row into the turn behind a queued message", () => {
    // A message queued while the run worked is logged after the assistant
    // step; it is not a new turn, so the live rows still belong to that
    // step (fourth round).
    const items = toItems([
      { t: "user", id: "u1", ts: 1, content: "write it", queued: false },
      assistantWithCall("a1", "c1"),
      approvalRequest("r1", "c1", "Write a.txt"),
      { t: "user", id: "u2", ts: 3, content: "also this", queued: true },
    ]);
    const { items: merged, live } = mergeLiveActions(items, [
      { callId: "c1", summary: "Write a.txt", status: "ok" },
    ]);
    expect(live).toEqual([]);
    expect(merged[1].actions?.[0].status).toBe("ok");
  });

  const turn = (
    actions: { callId: string; summary: string; status?: string }[],
  ) => [{ key: "a1", kind: "assistant" as const, text: "", actions }];

  it("shows one row when a resumed run re-announces a logged call", () => {
    // Approving a parked call re-emits toolStarted/toolFinished for a call
    // the transcript already lists, so the same action was drawn twice —
    // pending from the log, failed from the live feed.
    const { items, live } = mergeLiveActions(
      turn([{ callId: "c1", summary: "Write notes.md" }]),
      [
        {
          callId: "c1",
          summary: "Write notes.md",
          status: "error",
          note: "failed",
        },
      ],
    );

    expect(items[0].actions).toHaveLength(1);
    expect(items[0].actions?.[0]).toMatchObject({
      status: "error",
      note: "failed",
    });
    expect(live).toEqual([]);
  });

  it("keeps a genuinely new action as a live row", () => {
    const { items, live } = mergeLiveActions(
      turn([{ callId: "c1", summary: "Read a.txt", status: "ok" }]),
      [{ callId: "c2", summary: "Write b.txt" }],
    );

    expect(items[0].actions?.[0].status).toBe("ok");
    expect(live.map((a) => a.callId)).toEqual(["c2"]);
  });

  it("never overwrites an outcome the log already recorded", () => {
    const { items, live } = mergeLiveActions(
      turn([{ callId: "c1", summary: "Write notes.md", status: "denied" }]),
      [{ callId: "c1", summary: "Write notes.md", status: "ok" }],
    );

    expect(items[0].actions?.[0].status).toBe("denied");
    // The live row for a call the log already settled is claimed, not
    // drawn again below the transcript (engine-marker round).
    expect(live).toEqual([]);
  });

  it("keeps a reused id as a live row instead of stamping an older turn", () => {
    // A turn stopped mid-tool leaves an unstatused row; the next turn reuses
    // its call id. Matched across the whole transcript, the running tool
    // showed no row anywhere and its outcome stamped the older turn's row.
    const items = [
      {
        key: "a1",
        kind: "assistant" as const,
        text: "",
        actions: [{ callId: "c1", summary: "Write first.md" }],
        interrupted: true,
      },
      { key: "u2", kind: "user" as const, text: "again" },
    ];

    const { items: merged, live } = mergeLiveActions(items, [
      { callId: "c1", summary: "Write second.md", status: "ok" },
    ]);

    expect(merged[0].actions?.[0].status).toBeUndefined();
    expect(live.map((a) => a.summary)).toEqual(["Write second.md"]);
  });

  it("pairs duplicate ids in a resumed turn positionally", () => {
    // Two calls sharing an id, both re-announced on resume. A last-write-wins
    // id map gave both rows the second call's (still missing) outcome and
    // dropped the first call's result entirely.
    const { items, live } = mergeLiveActions(
      turn([
        { callId: "c1", summary: "Read notes.md" },
        { callId: "c1", summary: "Write report.md" },
      ]),
      [
        { callId: "c1", summary: "Read notes.md", status: "ok" },
        { callId: "c1", summary: "Write report.md" },
      ],
    );

    expect(items[0].actions?.map((a) => a.status)).toEqual(["ok", undefined]);
    expect(live).toEqual([]);
  });
});

describe("open", () => {
  it("does not restore a card whose decision is already logged", async () => {
    // The engine logs the decision before executing the call, and the
    // result only after: while an approved slow tool runs, the request
    // has no result yet but is answered — reopening must not offer the
    // card again (fifth review).
    (api.getTranscript as Mock).mockResolvedValue(
      transcript([
        { t: "user", id: "u1", ts: 1, content: "write it", queued: false },
        assistantWithCall("a1", "c1"),
        approvalRequest("r1", "c1", "Write report.md"),
        {
          t: "approval_decision",
          request_id: "r1",
          ts: 2,
          decision: "approved",
          remember: false,
        },
      ]),
    );
    await useTaskStore.getState().open("A");
    expect(useTaskStore.getState().pendingApproval).toBeNull();
    expect(useTaskStore.getState().status).toBe("idle");
    // …and with the engine's word that the log is open, the state is
    // named, so the view can offer to continue.
    expect(useTaskStore.getState().interrupted).toBe(true);
  });

  it("the interruption is the engine's word, whatever the card's kind", async () => {
    // A denial whose result never landed, and a question this view
    // cannot draw: no card either way, and the engine says the log is
    // open — Continue is offered for both, with no claim about which.
    (api.getTranscript as Mock).mockResolvedValue(
      transcript([
        { t: "user", id: "u1", ts: 1, content: "delete it", queued: false },
        assistantWithCall("a1", "c1"),
        approvalRequest("r1", "c1", "Delete report.md"),
        {
          t: "approval_decision",
          request_id: "r1",
          ts: 2,
          decision: "denied",
          remember: false,
        },
      ]),
    );
    await useTaskStore.getState().open("A");
    expect(useTaskStore.getState().interrupted).toBe(true);
    (api.getTranscript as Mock).mockResolvedValue(
      transcript([
        { t: "user", id: "u1", ts: 1, content: "go", queued: false },
        {
          t: "assistant",
          id: "a1",
          ts: 2,
          content: null,
          tool_calls: [
            {
              id: "q1",
              name: "ask_user",
              arguments: { questions: "not a list" },
            },
          ],
          model: "m",
          interrupted: false,
        },
      ]),
    );
    await useTaskStore.getState().open("A");
    expect(useTaskStore.getState().pendingQuestions).toBeNull();
    expect(useTaskStore.getState().interrupted).toBe(true);
    // A card the view CAN draw is not an interruption.
    (api.getTranscript as Mock).mockResolvedValue(
      transcript([
        { t: "user", id: "u1", ts: 1, content: "write it", queued: false },
        assistantWithCall("a1", "c1"),
        approvalRequest("r1", "c1", "Write report.md"),
      ]),
    );
    await useTaskStore.getState().open("A");
    expect(useTaskStore.getState().pendingApproval?.requestId).toBe("r1");
    expect(useTaskStore.getState().interrupted).toBe(false);
  });

  it("a message sent while interrupted is drawn as queued from the start", async () => {
    (api.getTranscript as Mock).mockResolvedValue(
      transcript([
        { t: "user", id: "u1", ts: 1, content: "write it", queued: false },
        assistantWithCall("a1", "c1"),
        approvalRequest("r1", "c1", "Write report.md"),
        {
          t: "approval_decision",
          request_id: "r1",
          ts: 2,
          decision: "approved",
          remember: false,
        },
      ]),
    );
    await useTaskStore.getState().open("A");
    const reply = deferred<SentMessage>();
    (api.sendMessage as Mock).mockImplementation(() => reply.promise);
    const sending = useTaskStore.getState().send("any update?");
    expect(useTaskStore.getState().items.at(-1)).toMatchObject({
      text: "any update?",
      queued: true,
      pending: true,
    });
    reply.resolve(queued("u2"));
    await sending;
    expect(api.runTurn).not.toHaveBeenCalled();
  });

  it("names no interruption once the approved action's result landed", async () => {
    (api.getTranscript as Mock).mockResolvedValue(
      transcript([
        { t: "user", id: "u1", ts: 1, content: "write it", queued: false },
        assistantWithCall("a1", "c1"),
        approvalRequest("r1", "c1", "Write report.md"),
        {
          t: "approval_decision",
          request_id: "r1",
          ts: 2,
          decision: "approved",
          remember: false,
        },
        toolResult("c1", "ok"),
      ]),
    );
    await useTaskStore.getState().open("A");
    expect(useTaskStore.getState().interrupted).toBe(false);
  });

  it("a read that fails after a run drops the interruption rather than outlive it", async () => {
    (api.getTranscript as Mock).mockResolvedValue(
      transcript([
        { t: "user", id: "u1", ts: 1, content: "write it", queued: false },
        assistantWithCall("a1", "c1"),
        approvalRequest("r1", "c1", "Write report.md"),
        {
          t: "approval_decision",
          request_id: "r1",
          ts: 2,
          decision: "approved",
          remember: false,
        },
      ]),
    );
    await useTaskStore.getState().open("A");
    expect(useTaskStore.getState().interrupted).toBe(true);
    (api.runTurn as Mock).mockResolvedValue("idle");
    (api.getTranscript as Mock).mockRejectedValue(new Error("gone"));
    await useTaskStore.getState().continueRun();
    expect(useTaskStore.getState().interrupted).toBe(false);
  });

  it("a decided request outranks a question the same turn announced", async () => {
    // Seventh-round review. The engine dispatches a turn's calls in
    // order, and replay gives an approval strict precedence over a
    // question: the latest request whose call has no result decides,
    // decided or not. A turn of [write_file, ask_user] whose write was
    // approved and never resolved is the crash window — no card, and
    // the engine's word names the interruption — not a question the
    // model has not asked yet, which the engine refuses every answer to.
    const twoCalls: SessionEntry = {
      t: "assistant",
      id: "a1",
      ts: 2,
      content: null,
      tool_calls: [
        { id: "c1", name: "write_file", arguments: {} },
        { id: "c2", name: "ask_user", arguments: ask("Which format?") },
      ],
      model: "m",
      interrupted: false,
    };
    const log = [
      { t: "user", id: "u1", ts: 1, content: "write it", queued: false },
      twoCalls,
      approvalRequest("r1", "c1", "Write report.md"),
      {
        t: "approval_decision",
        request_id: "r1",
        ts: 3,
        decision: "approved",
        remember: false,
      },
    ];
    (api.getTranscript as Mock).mockResolvedValue(transcript(log));
    await useTaskStore.getState().open("A");
    let s = useTaskStore.getState();
    expect(s.pendingQuestions).toBeNull();
    expect(s.pendingApproval).toBeNull();
    expect(s.status).toBe("idle");
    expect(s.interrupted).toBe(true);

    // The same log read while the run is live — the approved write still
    // running — is a working task, not one parked on a question.
    const run = deferred<SessionStatus>();
    (api.runTurn as Mock).mockReturnValue(run.promise);
    const driving = useTaskStore.getState().continueRun();
    await useTaskStore.getState().open("A");
    s = useTaskStore.getState();
    expect(s.status).toBe("running");
    expect(s.pendingQuestions).toBeNull();
    run.resolve("idle");
    await driving;
  });

  it("a decided replacement leaves the card it withdrew withdrawn", async () => {
    // Seventh-round review. The re-presented card's request supersedes
    // the first, which keeps no decision; approved and unresolved, the
    // replacement is the crash window. Walking on to the withdrawn
    // request drew its stale card — one the engine refuses every answer
    // to as replaced, with no Continue beside it.
    (api.getTranscript as Mock).mockResolvedValue(
      transcript([
        { t: "user", id: "u1", ts: 1, content: "write it", queued: false },
        assistantWithCall("a1", "c1"),
        approvalRequest("r1", "c1", "Write report.md"),
        {
          ...approvalRequest("r2", "c1", "Write report.md"),
          backup_error: "its earlier backup was cleared or expired",
          backup_rearm: true,
        },
        {
          t: "approval_decision",
          request_id: "r2",
          ts: 3,
          decision: "approved",
          remember: false,
        },
      ]),
    );
    await useTaskStore.getState().open("A");
    const s = useTaskStore.getState();
    expect(s.pendingApproval).toBeNull();
    expect(s.status).toBe("idle");
    expect(s.interrupted).toBe(true);
  });

  it("a refused continue keeps the interruption, read or no read", async () => {
    // Seventh-round review. A rejected command consumed nothing, so the
    // last read's word on the log stands. Clearing it here left an idle
    // composer over an open log — every message queued, nothing to drain
    // it — until the task was reopened.
    (api.getTranscript as Mock).mockResolvedValue(transcript(crashWindow()));
    await useTaskStore.getState().open("A");
    expect(useTaskStore.getState().interrupted).toBe(true);
    (api.runTurn as Mock).mockRejectedValue(new Error("busy"));
    (api.getTranscript as Mock).mockRejectedValue(new Error("gone"));
    await useTaskStore.getState().continueRun();
    const s = useTaskStore.getState();
    expect(s.interrupted).toBe(true);
    expect(s.status).toBe("idle");
    expect(s.error).toBe("Error: busy");
  });

  it("a stale drive's failed read does not take back a newer read's word", async () => {
    // Seventh-round review. Continue's drive is in flight when the user
    // leaves and comes back: the reopen reads the log and finds it still
    // open. The older drive then fails, read and all — its settle must
    // not overrule what the newer read saw.
    (api.getTranscript as Mock).mockResolvedValue(transcript(crashWindow()));
    await useTaskStore.getState().open("A");
    let reject!: (e: Error) => void;
    (api.runTurn as Mock).mockReturnValue(
      new Promise<SessionStatus>((_, r) => {
        reject = r;
      }),
    );
    const driving = useTaskStore.getState().continueRun();
    (api.getTranscript as Mock).mockResolvedValue(
      transcript([
        { t: "user", id: "u1", ts: 1, content: "hello", queued: false },
      ]),
    );
    await useTaskStore.getState().open("B");
    (api.getTranscript as Mock).mockResolvedValue(transcript(crashWindow()));
    await useTaskStore.getState().open("A");
    expect(useTaskStore.getState().interrupted).toBe(true);
    (api.getTranscript as Mock).mockRejectedValue(new Error("gone"));
    reject(new Error("busy"));
    await driving;
    const s = useTaskStore.getState();
    expect(s.sessionId).toBe("A");
    expect(s.interrupted).toBe(true);
    expect(s.status).toBe("idle");
  });

  it("continue drives, and the re-presented card replaces the interruption", async () => {
    (api.getTranscript as Mock).mockResolvedValue(
      transcript([
        { t: "user", id: "u1", ts: 1, content: "write it", queued: false },
        assistantWithCall("a1", "c1"),
        approvalRequest("r1", "c1", "Write report.md"),
        {
          t: "approval_decision",
          request_id: "r1",
          ts: 2,
          decision: "approved",
          remember: false,
        },
      ]),
    );
    await useTaskStore.getState().open("A");
    expect(useTaskStore.getState().interrupted).toBe(true);
    (api.runTurn as Mock).mockImplementation((_id: string, onEvent) => {
      onEvent({
        type: "permissionRequest",
        requestId: "r1",
        callId: "c1",
        tool: "write_file",
        tier: "write",
        summary: "Write report.md",
        args: {},
        destructive: false,
        canRemember: true,
        backupRearm: false,
      });
      onEvent({ type: "taskState", state: "awaiting_approval" });
      return Promise.resolve("awaiting_approval");
    });
    await useTaskStore.getState().continueRun();
    expect(api.runTurn).toHaveBeenCalledTimes(1);
    const s = useTaskStore.getState();
    expect(s.pendingApproval?.requestId).toBe("r1");
    expect(s.interrupted).toBe(false);
    expect(s.status).toBe("awaiting_approval");
  });

  it("a restored page-read card never offers Always allow", async () => {
    (api.getTranscript as Mock).mockResolvedValue(
      transcript([
        {
          t: "assistant",
          id: "a1",
          ts: 2,
          content: null,
          tool_calls: [
            {
              id: "c1",
              name: "web_fetch",
              arguments: { url: "https://example.com/a" },
            },
          ],
          model: "m",
          interrupted: false,
        },
        {
          t: "approval_request",
          ts: 3,
          id: "r1",
          call_id: "c1",
          tool: "web_fetch",
          summary: "Read https://example.com/a",
          risk: "network",
        },
      ]),
    );
    await useTaskStore.getState().open("A");
    const card = useTaskStore.getState().pendingApproval;
    expect(card?.tool).toBe("web_fetch");
    expect(card?.canRemember).toBe(false);
  });

  it("a run parked on a question does not resurrect a stale live approval card", async () => {
    (api.getTranscript as Mock).mockResolvedValue(transcript([]));
    await useTaskStore.getState().open("A");
    // A live approval card a restore left behind, now consumed.
    useTaskStore.setState({
      pendingApproval: {
        requestId: "r1",
        callId: "c1",
        tool: "write_file",
        tier: "write",
        summary: "Write a.txt",
        args: {},
        destructive: false,
        canRemember: false,
        paths: [],
      },
    });
    const questions: AskUserArgs = {
      questions: [
        {
          question: "Which?",
          header: "Pick",
          options: [
            { label: "A", description: "" },
            { label: "B", description: "" },
          ],
          multi_select: false,
        },
      ],
    };
    (api.sendMessage as Mock).mockResolvedValue(fresh());
    (api.runTurn as Mock).mockImplementation((_id: string, onEvent) => {
      onEvent({ type: "askUser", callId: "q1", questions });
      onEvent({ type: "taskState", state: "awaiting_answer" });
      return Promise.resolve("awaiting_answer");
    });
    (api.getTranscript as Mock).mockResolvedValue(
      transcript([
        { t: "user", id: "sent-1", ts: 1, content: "go", queued: false },
        {
          t: "assistant",
          id: "a1",
          ts: 2,
          content: null,
          tool_calls: [{ id: "q1", name: "ask_user", arguments: questions }],
          model: "m",
          interrupted: false,
        },
      ]),
    );
    await useTaskStore.getState().send("go");
    const s = useTaskStore.getState();
    expect(s.pendingApproval).toBeNull();
    expect(s.pendingQuestions?.callId).toBe("q1");
    expect(s.status).toBe("awaiting_answer");
  });

  it("discards a slow read when a newer session has been opened", async () => {
    const slow = deferred<Transcript>();
    (api.getTranscript as Mock)
      .mockImplementationOnce(() => slow.promise)
      .mockResolvedValueOnce(
        transcript([
          { t: "user", id: "b1", ts: 1, content: "from B", queued: false },
        ]),
      );

    const first = useTaskStore.getState().open("A");
    await useTaskStore.getState().open("B");

    // A's read now lands, late.
    slow.resolve(
      transcript([
        { t: "user", id: "a1", ts: 1, content: "from A", queued: false },
      ]),
    );
    await first;

    expect(useTaskStore.getState().sessionId).toBe("B");
    expect(useTaskStore.getState().items.map((i) => i.text)).toEqual([
      "from B",
    ]);
  });

  it("clear() closes the view and discards the closed task's late read", async () => {
    // Home (the brand mark) closes whatever is open; a transcript read
    // still in flight for it must not land on the empty screen.
    const slow = deferred<Transcript>();
    (api.getTranscript as Mock).mockImplementationOnce(() => slow.promise);
    const opening = useTaskStore.getState().open("A");
    useTaskStore.getState().clear();
    slow.resolve(
      transcript([
        { t: "user", id: "a1", ts: 1, content: "from A", queued: false },
      ]),
    );
    await opening;
    expect(useTaskStore.getState().sessionId).toBeNull();
    expect(useTaskStore.getState().items).toEqual([]);
  });

  it("restores a parked approval card from the log", async () => {
    (api.getTranscript as Mock).mockResolvedValue(
      transcript([
        { t: "user", id: "u1", ts: 1, content: "write it", queued: false },
        assistantWithCall("a1", "c1"),
        { ...approvalRequest("r1", "c1", "Write report.md"), can_remember: true },
      ]),
    );

    await useTaskStore.getState().open("A");
    const state = useTaskStore.getState();
    expect(state.status).toBe("awaiting_approval");
    expect(state.pendingApproval?.requestId).toBe("r1");
    expect(state.pendingApproval?.canRemember).toBe(true);
  });

  it("restores a skill save card with the exact text the engine will write", async () => {
    // The card shows the engine's composed file, header included, and a
    // card restored after a restart shows the same.
    const text = "---\nname: notes\ndescription: \"d\"\n---\n\nBody\n";
    (api.getTranscript as Mock).mockResolvedValue(
      transcript([
        { t: "user", id: "u1", ts: 1, content: "save it", queued: false },
        {
          ...assistantWithCall("a1", "c1"),
          tool_calls: [{ id: "c1", name: "save_skill", arguments: {} }],
        },
        {
          ...approvalRequest("r1", "c1", "Save a new skill: notes"),
          tool: "save_skill",
          preview: text,
        },
      ]),
    );
    await useTaskStore.getState().open("A");
    expect(useTaskStore.getState().pendingApproval?.preview).toBe(text);
  });

  it("restores a card's list of the paths the call names, and none from an older log", async () => {
    // A new PDF placing a picture: the card lists the picture it reads
    // beside the file it writes (first live run of the PDF tools,
    // 2026-09-30), and a card restored after a restart lists the same.
    const paths = ["/w/brief.pdf", "/w/logo.png"];
    for (const [written, shown] of [
      [paths, paths],
      [undefined, []],
    ] as const) {
      (api.getTranscript as Mock).mockResolvedValue(
        transcript([
          { t: "user", id: "u1", ts: 1, content: "make it", queued: false },
          {
            ...assistantWithCall("a1", "c1"),
            tool_calls: [{ id: "c1", name: "create_pdf", arguments: {} }],
          },
          {
            ...approvalRequest("r1", "c1", "Create brief.pdf"),
            tool: "create_pdf",
            ...(written === undefined ? {} : { paths: [...written] }),
          },
        ]),
      );
      await useTaskStore.getState().open("A");
      expect(useTaskStore.getState().pendingApproval?.paths).toEqual(shown);
    }
  });

  it("offers Always allow on a restored card only when the engine wrote that it does", async () => {
    // The engine decides, when it makes the card, whether "Always allow"
    // is offered, and writes the answer on the card's log entry. A
    // restored card reads it there: a skill save is an ordinary write
    // tier yet never offers it, and a line from before the field existed
    // offers nothing.
    for (const [tool, written, offers] of [
      ["save_skill", false, false],
      ["write_file", undefined, false],
      ["write_file", true, true],
    ] as const) {
      (api.getTranscript as Mock).mockResolvedValue(
        transcript([
          { t: "user", id: "u1", ts: 1, content: "go", queued: false },
          {
            ...assistantWithCall("a1", "c1"),
            tool_calls: [{ id: "c1", name: tool, arguments: {} }],
          },
          {
            ...approvalRequest("r1", "c1", "Save or write"),
            tool,
            ...(written === undefined ? {} : { can_remember: written }),
          },
        ]),
      );
      await useTaskStore.getState().open("A");
      expect(useTaskStore.getState().pendingApproval?.canRemember).toBe(offers);
    }
  });

  it("restores a parked escalation card with its boundary", async () => {
    // Quitting on an escalation card must bring back the same visibly
    // special card — the lifted boundary and its reason included.
    (api.getTranscript as Mock).mockResolvedValue(
      transcript([
        { t: "user", id: "u1", ts: 1, content: "run it", queued: false },
        {
          t: "assistant",
          id: "a1",
          ts: 2,
          content: null,
          tool_calls: [{ id: "c1", name: "run_command", arguments: {} }],
          model: "m",
          interrupted: false,
        },
        {
          t: "approval_request",
          ts: 3,
          id: "r1",
          call_id: "c1",
          tool: "run_command",
          summary: "Run: echo hi",
          risk: "shell",
          escalation: 'a sandbox path cannot be safely quoted: /g/he"llo',
        },
      ]),
    );

    await useTaskStore.getState().open("A");
    const state = useTaskStore.getState();
    expect(state.status).toBe("awaiting_approval");
    expect(state.pendingApproval?.escalation).toContain("safely quoted");
    expect(state.pendingApproval?.canRemember).toBe(false);
  });

  it("restores a parked blast-radius pause card with its count", async () => {
    // Quitting on the pause card must bring the same card back — including
    // the batch size, and without the "Always allow" the rule already has.
    (api.getTranscript as Mock).mockResolvedValue(
      transcript([
        {
          t: "user",
          id: "u1",
          ts: 1,
          content: "write them all",
          queued: false,
        },
        assistantWithCall("a1", "c1"),
        { ...approvalRequest("r1", "c1", "Write file21.md"), paused_after: 20 },
      ]),
    );

    await useTaskStore.getState().open("A");
    const state = useTaskStore.getState();
    expect(state.status).toBe("awaiting_approval");
    expect(state.pendingApproval?.pausedAfter).toBe(20);
    expect(state.pendingApproval?.canRemember).toBe(false);
  });

  it("restores the newer card when a call id repeats", async () => {
    // The engine parks on the second request; the UI must show its card
    // rather than treating the first call's result as an answer.
    (api.getTranscript as Mock).mockResolvedValue(
      transcript([
        assistantWithCall("a1", "c1"),
        approvalRequest("r1", "c1", "Write first.md"),
        toolResult("c1", "write_file"),
        assistantWithCall("a2", "c1"),
        approvalRequest("r2", "c1", "Write second.md"),
      ]),
    );

    await useTaskStore.getState().open("A");
    const state = useTaskStore.getState();
    expect(state.status).toBe("awaiting_approval");
    expect(state.pendingApproval?.requestId).toBe("r2");
  });

  it("restores the re-presented card, not the stale one it superseded", async () => {
    // Fifth round: the engine re-presents a card when its protection
    // degrades at approve time (a swept baseline, a failed re-take). The
    // later request for the same still-open call carries the warning; a
    // relaunch must restore THAT card, not the clean-looking original.
    (api.getTranscript as Mock).mockResolvedValue(
      transcript([
        { t: "user", id: "u1", ts: 1, content: "write it", queued: false },
        assistantWithCall("a1", "c1"),
        approvalRequest("r1", "c1", "Write report.md"),
        {
          ...approvalRequest("r2", "c1", "Write report.md"),
          backup_error: "its earlier backup was cleared or expired",
          backup_rearm: true,
        },
      ]),
    );

    await useTaskStore.getState().open("A");
    const state = useTaskStore.getState();
    expect(state.status).toBe("awaiting_approval");
    expect(state.pendingApproval?.requestId).toBe("r2");
    expect(state.pendingApproval?.backupError).toContain("cleared or expired");
    expect(state.pendingApproval?.backupRearm).toBe(true);
    expect(state.pendingApproval?.canRemember).toBe(false);
  });

  it("reads an absent rearm flag as the conservative false", async () => {
    // Pre-release log policy (2026-08-11): no meaning is inferred from an
    // absent field; approving such a card runs bare, and protection
    // re-arms behind the NEXT card — the safe direction.
    (api.getTranscript as Mock).mockResolvedValue(
      transcript([
        { t: "user", id: "u1", ts: 1, content: "write it", queued: false },
        assistantWithCall("a1", "c1"),
        {
          ...approvalRequest("r1", "c1", "Write report.md"),
          backup_error: "could not back up",
        },
      ]),
    );

    await useTaskStore.getState().open("A");
    expect(useTaskStore.getState().pendingApproval?.backupRearm).toBe(false);
  });

  it("restores a parked question card from the log", async () => {
    // The engine parks on ask_user and the frontend rebuilt only approvals,
    // so the session reopened looking idle with no way to answer.
    (api.getTranscript as Mock).mockResolvedValue(
      transcript([
        { t: "user", id: "u1", ts: 1, content: "help me", queued: false },
        {
          t: "assistant",
          id: "a1",
          ts: 2,
          content: null,
          tool_calls: [
            {
              id: "q1",
              name: "ask_user",
              arguments: {
                questions: [
                  {
                    question: "Which format?",
                    header: "Format",
                    options: [
                      { label: "PDF", description: "Portable" },
                      { label: "DOCX", description: "Editable" },
                    ],
                  },
                ],
              },
            },
          ],
          model: "m",
          interrupted: false,
        },
      ]),
    );

    await useTaskStore.getState().open("A");
    const state = useTaskStore.getState();
    expect(state.status).toBe("awaiting_answer");
    expect(state.pendingQuestions?.callId).toBe("q1");
    expect(state.pendingQuestions?.questions.questions[0].question).toBe(
      "Which format?",
    );
    expect(state.pendingApproval).toBeNull();
  });

  it("keeps a question parked when a sibling call shares its id", async () => {
    // One turn announces [read_file c1, ask_user c1] and the read completes.
    // A flat id set treated the question as answered: the task reopened idle
    // with no card while the backend was still awaiting_answer, so the
    // question could never be answered at all.
    (api.getTranscript as Mock).mockResolvedValue(
      transcript([
        {
          t: "assistant",
          id: "a1",
          ts: 2,
          content: null,
          tool_calls: [
            { id: "c1", name: "read_file", arguments: {} },
            {
              id: "c1",
              name: "ask_user",
              arguments: {
                questions: [
                  {
                    question: "Which format?",
                    header: "Format",
                    options: [
                      { label: "PDF", description: "Portable" },
                      { label: "DOCX", description: "Editable" },
                    ],
                  },
                ],
              },
            },
          ],
          model: "m",
          interrupted: false,
        },
        toolResult("c1", "read_file"),
      ]),
    );

    await useTaskStore.getState().open("A");
    const state = useTaskStore.getState();
    expect(state.status).toBe("awaiting_answer");
    expect(state.pendingQuestions?.questions.questions[0].question).toBe(
      "Which format?",
    );
  });

  it("keeps an approval parked when a sibling call shares its id", async () => {
    // Same class, approval side: the ungated read's result answers the read,
    // not the gated write the request was about.
    (api.getTranscript as Mock).mockResolvedValue(
      transcript([
        {
          t: "assistant",
          id: "a1",
          ts: 2,
          content: null,
          tool_calls: [
            { id: "c1", name: "read_file", arguments: {} },
            { id: "c1", name: "write_file", arguments: {} },
          ],
          model: "m",
          interrupted: false,
        },
        toolResult("c1", "read_file"),
        approvalRequest("r1", "c1", "Write report.md"),
      ]),
    );

    await useTaskStore.getState().open("A");
    const state = useTaskStore.getState();
    expect(state.status).toBe("awaiting_approval");
    expect(state.pendingApproval?.requestId).toBe("r1");
  });

  it("restores a question the engine accepted despite empty option labels", async () => {
    // The engine's validator (AskUserArgs::validate) does not require option
    // labels to be non-empty. Being stricter here discarded a payload the
    // engine had parked on: card gone, backend still waiting.
    (api.getTranscript as Mock).mockResolvedValue(
      transcript([
        {
          t: "assistant",
          id: "a1",
          ts: 2,
          content: null,
          tool_calls: [
            {
              id: "q1",
              name: "ask_user",
              arguments: {
                questions: [
                  {
                    question: "Which format?",
                    header: "Format",
                    options: [
                      { label: "", description: "Portable" },
                      { label: "DOCX", description: "Editable" },
                    ],
                  },
                ],
              },
            },
          ],
          model: "m",
          interrupted: false,
        },
      ]),
    );

    await useTaskStore.getState().open("A");
    expect(useTaskStore.getState().status).toBe("awaiting_answer");
    expect(useTaskStore.getState().pendingQuestions).not.toBeNull();
  });

  it("ignores a malformed question payload rather than rendering it", async () => {
    // Rebuilding from the log skips the engine's validator, so a payload it
    // would have rejected — here a question with one option and no text —
    // must not become a card the user cannot meaningfully answer.
    (api.getTranscript as Mock).mockResolvedValue(
      transcript([
        {
          t: "assistant",
          id: "a1",
          ts: 2,
          content: null,
          tool_calls: [
            {
              id: "q1",
              name: "ask_user",
              arguments: {
                questions: [
                  {
                    question: "",
                    header: "",
                    options: [{ label: "", description: "" }],
                  },
                ],
              },
            },
          ],
          model: "m",
          interrupted: false,
        },
      ]),
    );

    await useTaskStore.getState().open("A");
    expect(useTaskStore.getState().pendingQuestions).toBeNull();
    expect(useTaskStore.getState().status).toBe("idle");
  });

  it("treats an answered question as settled", async () => {
    (api.getTranscript as Mock).mockResolvedValue(
      transcript([
        {
          t: "assistant",
          id: "a1",
          ts: 2,
          content: null,
          tool_calls: [
            { id: "q1", name: "ask_user", arguments: { questions: [] } },
          ],
          model: "m",
          interrupted: false,
        },
        toolResult("q1", "ask_user"),
      ]),
    );

    await useTaskStore.getState().open("A");
    expect(useTaskStore.getState().status).toBe("idle");
    expect(useTaskStore.getState().pendingQuestions).toBeNull();
  });

  it("marks a pending deletion as destructive and not rememberable", async () => {
    (api.getTranscript as Mock).mockResolvedValue(
      transcript([
        {
          t: "assistant",
          id: "a1",
          ts: 2,
          content: null,
          tool_calls: [
            {
              id: "c1",
              name: "delete_path",
              arguments: { paths: ["/g/old.md", "/g/drafts"], reason: "stale" },
            },
          ],
          model: "m",
          interrupted: false,
        },
        {
          t: "approval_request",
          ts: 0,
          id: "r1",
          call_id: "c1",
          tool: "delete_path",
          summary: "Move 2 items to Trash",
          risk: "delete",
          trash_detail: {
            items: [
              { path: "/g/old.md", kind: "file", bytes: 10 },
              { path: "/g/drafts", kind: "folder", bytes: 5, items: 2 },
            ],
          },
        },
      ]),
    );

    await useTaskStore.getState().open("A");
    const pending = useTaskStore.getState().pendingApproval;
    expect(pending?.destructive).toBe(true);
    expect(pending?.canRemember).toBe(false);
    // The restored card shows what the live one did: the itemised Trash
    // list the engine logged when it made the card, and the call's own
    // arguments as the turn announced them.
    expect(pending?.trashDetail?.items.map((i) => i.kind)).toEqual([
      "file",
      "folder",
    ]);
    expect(pending?.args).toEqual({
      paths: ["/g/old.md", "/g/drafts"],
      reason: "stale",
    });
  });
});

describe("running a turn", () => {
  // Fix-round reproductions (review of 773812f, 2026-08-27).

  // Fifth review (engine-marker round).

  it("a marker for a step the view already shows takes effect at once", async () => {
    (api.getTranscript as Mock).mockResolvedValue(transcript([]));
    await useTaskStore.getState().open("A");
    let emit: (event: AgentEvent) => void = () => {};
    const run = deferred<string>();
    (api.sendMessage as Mock).mockResolvedValue(fresh());
    (api.runTurn as Mock).mockImplementation((_id: string, onEvent) => {
      emit = onEvent;
      return run.promise;
    });
    const sending = useTaskStore.getState().send("hello");
    await vi.waitFor(() => expect(api.runTurn).toHaveBeenCalled());
    emit({ type: "textDelta", delta: "step one" });
    emit({ type: "stepPersisted", entryId: "a1" });
    emit({
      type: "toolStarted",
      callId: "c1",
      tool: "read_file",
      summary: "Read a.txt",
    });
    emit({
      type: "toolFinished",
      callId: "c1",
      status: "ok",
      summary: "Read a.txt",
    });
    emit({ type: "textDelta", delta: " step two" });
    useTaskStore.getState().clear();

    // The read lands between the engine's append of a2 and its marker.
    (api.getTranscript as Mock).mockResolvedValue(
      transcript([
        { t: "user", id: "u1", ts: 1, content: "hello", queued: false },
        {
          t: "assistant",
          id: "a1",
          ts: 2,
          content: "step one",
          tool_calls: [{ id: "c1", name: "read_file", arguments: {} }],
          model: "m",
          interrupted: false,
        },
        toolResult("c1", "read_file"),
        {
          t: "assistant",
          id: "a2",
          ts: 3,
          content: " step two",
          tool_calls: [],
          model: "m",
          interrupted: false,
        },
      ]),
    );
    await useTaskStore.getState().open("A");
    emit({ type: "stepPersisted", entryId: "a2" });
    expect(useTaskStore.getState().streaming).toBe("");
    expect(useTaskStore.getState().liveActions).toEqual([]);
    run.resolve("idle");
    await sending;
  });

  it("a step's first thought marks the view thinking until its prose arrives, across a reopen", async () => {
    (api.getTranscript as Mock).mockResolvedValue(transcript([]));
    await useTaskStore.getState().open("A");
    let emit: (event: AgentEvent) => void = () => {};
    const run = deferred<string>();
    (api.sendMessage as Mock).mockResolvedValue(fresh());
    (api.runTurn as Mock).mockImplementation((_id: string, onEvent) => {
      emit = onEvent;
      return run.promise;
    });
    const sending = useTaskStore.getState().send("hello");
    await vi.waitFor(() => expect(api.runTurn).toHaveBeenCalled());
    emit({ type: "thinkingStarted" });
    expect(useTaskStore.getState().thinking).toBe(true);

    useTaskStore.getState().clear();
    expect(useTaskStore.getState().thinking).toBe(false);
    await useTaskStore.getState().open("A");
    expect(useTaskStore.getState().thinking).toBe(true);

    emit({ type: "thinkingEnded" });
    emit({ type: "textDelta", delta: "Here." });
    expect(useTaskStore.getState().thinking).toBe(false);
    expect(useTaskStore.getState().streaming).toBe("Here.");
    run.resolve("idle");
    await sending;
    expect(useTaskStore.getState().thinking).toBe(false);
  });

  it("a later step's first thought shows under the run's action rows", async () => {
    (api.getTranscript as Mock).mockResolvedValue(transcript([]));
    await useTaskStore.getState().open("A");
    let emit: (event: AgentEvent) => void = () => {};
    const run = deferred<string>();
    (api.sendMessage as Mock).mockResolvedValue(fresh());
    (api.runTurn as Mock).mockImplementation((_id: string, onEvent) => {
      emit = onEvent;
      return run.promise;
    });
    const sending = useTaskStore.getState().send("hello");
    await vi.waitFor(() => expect(api.runTurn).toHaveBeenCalled());
    emit({ type: "turnStarted", turnId: "t1" });
    emit({ type: "thinkingStarted" });
    emit({ type: "stepPersisted", entryId: "a1" });
    expect(useTaskStore.getState().thinking).toBe(false);
    emit({
      type: "toolStarted",
      callId: "c1",
      tool: "list_dir",
      summary: "List the folder",
    });
    emit({
      type: "toolFinished",
      callId: "c1",
      status: "ok",
      summary: "List the folder",
    });
    emit({ type: "turnStarted", turnId: "t2" });
    emit({ type: "thinkingStarted" });
    const s = useTaskStore.getState();
    expect(s.thinking).toBe(true);
    expect(s.liveActions).toHaveLength(1);
    expect(s.status).toBe("running");
    run.resolve("idle");
    await sending;
  });

  it("the end of a run of thought clears the label before the arguments stream, and a later run raises it again", async () => {
    (api.getTranscript as Mock).mockResolvedValue(transcript([]));
    await useTaskStore.getState().open("A");
    let emit: (event: AgentEvent) => void = () => {};
    const run = deferred<string>();
    (api.sendMessage as Mock).mockResolvedValue(fresh());
    (api.runTurn as Mock).mockImplementation((_id: string, onEvent) => {
      emit = onEvent;
      return run.promise;
    });
    const sending = useTaskStore.getState().send("hello");
    await vi.waitFor(() => expect(api.runTurn).toHaveBeenCalled());
    emit({ type: "thinkingStarted" });
    emit({ type: "thinkingEnded" });
    expect(useTaskStore.getState().thinking).toBe(false);
    emit({ type: "thinkingStarted" });
    emit({ type: "thinkingEnded" });
    emit({ type: "textDelta", delta: "Some prose. " });
    expect(useTaskStore.getState().thinking).toBe(false);
    emit({ type: "thinkingStarted" });
    expect(useTaskStore.getState().thinking).toBe(true);
    run.resolve("idle");
    await sending;
  });

  it("an answer during a run waits for the run, and a card the log does not hold is dropped", async () => {
    (api.getTranscript as Mock).mockResolvedValue(transcript([]));
    await useTaskStore.getState().open("A");
    const run = deferred<string>();
    (api.sendMessage as Mock).mockResolvedValue(fresh());
    (api.runTurn as Mock).mockImplementation(() => run.promise);
    const sending = useTaskStore.getState().send("hello");
    await vi.waitFor(() => expect(api.runTurn).toHaveBeenCalled());
    // A stale card answered while the run is in flight: the answer waits
    // for the run to be entirely over rather than race it to the backend.
    useTaskStore.setState({
      status: "awaiting_approval",
      pendingApproval: {
        requestId: "r-stale",
        callId: "c1",
        tool: "write_file",
        tier: "write",
        summary: "Write a.txt",
        args: {},
        destructive: false,
        canRemember: false,
        paths: [],
      },
    });
    const answering = useTaskStore
      .getState()
      .respondToApproval("r-stale", true, {});
    await Promise.resolve();
    expect(api.resolveApproval).not.toHaveBeenCalled();
    run.resolve("idle");
    await sending;
    await answering;
    // The run's own read of the log held no such card, so there was
    // nothing to answer: no call, no error, no ending.
    expect(api.resolveApproval).not.toHaveBeenCalled();
    expect(useTaskStore.getState().pendingApproval).toBeNull();
    useTaskStore.getState().clear();
    await useTaskStore.getState().open("A");
    expect(useTaskStore.getState().error).toBeNull();
  });

  // Fourth round (review of ece80c2): the record begins at a step
  // boundary, not necessarily at the turn's start.

  it("a run resumed from a card reconciles against the steps since the resume", async () => {
    const parked: SessionEntry[] = [
      { t: "user", id: "u1", ts: 1, content: "write it", queued: false },
      {
        t: "assistant",
        id: "a1",
        ts: 2,
        content: "Let me write it.",
        tool_calls: [{ id: "c1", name: "write_file", arguments: {} }],
        model: "m",
        interrupted: false,
      },
      approvalRequest("r1", "c1", "Write report.md"),
    ];
    (api.getTranscript as Mock).mockResolvedValue(transcript(parked));
    await useTaskStore.getState().open("A");
    expect(useTaskStore.getState().pendingApproval?.requestId).toBe("r1");

    let emit: (event: AgentEvent) => void = () => {};
    const run = deferred<string>();
    (api.resolveApproval as Mock).mockImplementation(
      (_s: string, _r: string, _o: unknown, onEvent) => {
        emit = onEvent;
        return run.promise;
      },
    );
    const answering = useTaskStore.getState().respondToApproval("r1", true, {});
    await vi.waitFor(() => expect(api.resolveApproval).toHaveBeenCalled());
    // The resumed run: the approved write runs, then a new step.
    emit({
      type: "toolStarted",
      callId: "c1",
      tool: "write_file",
      summary: "Write report.md",
    });
    emit({
      type: "toolFinished",
      callId: "c1",
      status: "ok",
      summary: "Write report.md",
    });
    emit({ type: "textDelta", delta: "Written. Now the tests." });
    emit({ type: "stepPersisted", entryId: "a2" });
    emit({
      type: "toolStarted",
      callId: "c2",
      tool: "run_command",
      summary: "Run the tests",
    });
    useTaskStore.getState().clear();

    (api.getTranscript as Mock).mockResolvedValue(
      transcript([
        ...parked,
        toolResult("c1", "write_file"),
        {
          t: "assistant",
          id: "a2",
          ts: 3,
          content: "Written. Now the tests.",
          tool_calls: [{ id: "c2", name: "run_command", arguments: {} }],
          model: "m",
          interrupted: false,
        },
      ]),
    );
    await useTaskStore.getState().open("A");
    const state = useTaskStore.getState();
    expect(state.items.map((i) => i.text)).toEqual([
      "write it",
      "Let me write it.",
      "Written. Now the tests.",
    ]);
    expect(state.streaming).toBe("");
    expect(state.liveActions).toEqual([
      { callId: "c2", summary: "Run the tests" },
    ]);
    run.resolve("idle");
    await answering;
  });

  it("a running call that reuses a finished call's id stays on screen", async () => {
    (api.getTranscript as Mock).mockResolvedValue(transcript([]));
    await useTaskStore.getState().open("A");
    let emit: (event: AgentEvent) => void = () => {};
    const run = deferred<string>();
    (api.sendMessage as Mock).mockResolvedValue(fresh());
    (api.runTurn as Mock).mockImplementation((_id: string, onEvent) => {
      emit = onEvent;
      return run.promise;
    });
    const sending = useTaskStore.getState().send("hello");
    await vi.waitFor(() => expect(api.runTurn).toHaveBeenCalled());
    emit({ type: "textDelta", delta: "reading" });
    emit({ type: "stepPersisted", entryId: "a1" });
    emit({
      type: "toolStarted",
      callId: "c1",
      tool: "read_file",
      summary: "Read a.txt",
    });
    emit({
      type: "toolFinished",
      callId: "c1",
      status: "ok",
      summary: "Read a.txt",
    });
    emit({ type: "textDelta", delta: " writing" });
    emit({ type: "stepPersisted", entryId: "a2" });
    // The model reused the id for its next call, which is running.
    emit({
      type: "toolStarted",
      callId: "c1",
      tool: "write_file",
      summary: "Write b.txt",
    });
    useTaskStore.getState().clear();

    // The snapshot predates the second step.
    (api.getTranscript as Mock).mockResolvedValue(
      transcript([
        { t: "user", id: "u1", ts: 1, content: "hello", queued: false },
        {
          t: "assistant",
          id: "a1",
          ts: 2,
          content: "reading",
          tool_calls: [{ id: "c1", name: "read_file", arguments: {} }],
          model: "m",
          interrupted: false,
        },
        toolResult("c1", "read_file"),
      ]),
    );
    await useTaskStore.getState().open("A");
    expect(useTaskStore.getState().streaming).toBe(" writing");
    {
      const { items, liveActions } = useTaskStore.getState();
      expect(mergeLiveActions(items, liveActions).live).toEqual([
        { callId: "c1", summary: "Write b.txt" },
      ]);
    }
    run.resolve("idle");
    await sending;
  });

  it("an ending hidden by a failed read waits for the next open", async () => {
    (api.getTranscript as Mock).mockResolvedValue(transcript([]));
    await useTaskStore.getState().open("A");
    let emit: (event: AgentEvent) => void = () => {};
    const run = deferred<string>();
    (api.sendMessage as Mock).mockResolvedValue(fresh());
    (api.runTurn as Mock).mockImplementation((_id: string, onEvent) => {
      emit = onEvent;
      return run.promise;
    });
    const sending = useTaskStore.getState().send("hello");
    await vi.waitFor(() => expect(api.runTurn).toHaveBeenCalled());
    useTaskStore.getState().clear();
    emit({
      type: "error",
      message: "the model refused the request",
      recoverable: false,
    });
    run.resolve("idle");
    await sending;

    (api.getTranscript as Mock).mockRejectedValueOnce(new Error("locked"));
    await useTaskStore.getState().open("A");
    expect(useTaskStore.getState().error).toContain("locked");
    (api.getTranscript as Mock).mockResolvedValue(
      transcript([
        { t: "user", id: "u1", ts: 1, content: "hello", queued: false },
      ]),
    );
    await useTaskStore.getState().open("A");
    expect(useTaskStore.getState().error).toBe("the model refused the request");
  });

  it("forget() drops the run record too, so a cancelled run leaves no ending", async () => {
    (api.getTranscript as Mock).mockResolvedValue(transcript([]));
    await useTaskStore.getState().open("A");
    (api.sendMessage as Mock).mockResolvedValue(fresh());
    let cancel: (e: Error) => void = () => {};
    (api.runTurn as Mock).mockImplementation(
      () =>
        new Promise<string>((_, reject) => {
          cancel = reject;
        }),
    );
    const sending = useTaskStore.getState().send("hello");
    await vi.waitFor(() => expect(api.runTurn).toHaveBeenCalled());
    // The task is deleted mid-run: the view clears, the store forgets,
    // and only then does the backend's cancellation reject the run.
    useTaskStore.getState().clear();
    useTaskStore.getState().forget("A");
    cancel(new Error("cancelled"));
    await sending;
    await useTaskStore.getState().open("A");
    expect(useTaskStore.getState().error).toBeNull();
  });

  // Third round (review of 746c568): the log, not event boundaries, says
  // what a reopened view already shows.

  it("a step ended by a rejected call is not painted twice on reopen", async () => {
    (api.getTranscript as Mock).mockResolvedValue(transcript([]));
    await useTaskStore.getState().open("A");
    let emit: (event: AgentEvent) => void = () => {};
    const run = deferred<string>();
    (api.sendMessage as Mock).mockResolvedValue(fresh());
    (api.runTurn as Mock).mockImplementation((_id: string, onEvent) => {
      emit = onEvent;
      return run.promise;
    });
    const sending = useTaskStore.getState().send("hello");
    await vi.waitFor(() => expect(api.runTurn).toHaveBeenCalled());
    emit({ type: "textDelta", delta: "I'll check the folder." });
    emit({ type: "stepPersisted", entryId: "a1" });
    // The model named a tool that does not exist: the engine persisted the
    // step, recorded the failure, and emitted nothing at all.
    emit({ type: "textDelta", delta: " Trying again." });
    useTaskStore.getState().clear();

    (api.getTranscript as Mock).mockResolvedValue(
      transcript([
        { t: "user", id: "u1", ts: 1, content: "hello", queued: false },
        {
          t: "assistant",
          id: "a1",
          ts: 2,
          content: "I'll check the folder.",
          tool_calls: [{ id: "x1", name: "nope", arguments: {} }],
          model: "m",
          interrupted: false,
        },
        toolResult("x1", "nope", "error"),
      ]),
    );
    await useTaskStore.getState().open("A");
    expect(useTaskStore.getState().streaming).toBe(" Trying again.");
    run.resolve("idle");
    await sending;
  });

  it("a rejected command's ending shows once, not on every reopen", async () => {
    (api.getTranscript as Mock).mockResolvedValue(transcript([]));
    await useTaskStore.getState().open("A");
    (api.sendMessage as Mock).mockResolvedValue(fresh());
    (api.runTurn as Mock).mockRejectedValue(new Error("channel closed"));
    const sending = useTaskStore.getState().send("hello");
    useTaskStore.getState().clear();
    await sending;
    // The turn did land; the IPC promise is what failed.
    (api.getTranscript as Mock).mockResolvedValue(
      transcript([
        { t: "user", id: "u1", ts: 1, content: "hello", queued: false },
        {
          t: "assistant",
          id: "a1",
          ts: 2,
          content: "done",
          tool_calls: [],
          model: "m",
          interrupted: false,
        },
      ]),
    );
    await useTaskStore.getState().open("A");
    expect(useTaskStore.getState().error).toContain("channel closed");
    await useTaskStore.getState().open("A");
    expect(useTaskStore.getState().error).toBeNull();
  });

  it("a fresher read failure is not masked by an old ending", async () => {
    (api.getTranscript as Mock).mockResolvedValue(transcript([]));
    await useTaskStore.getState().open("A");
    let emit: (event: AgentEvent) => void = () => {};
    const run = deferred<string>();
    (api.sendMessage as Mock).mockResolvedValue(fresh());
    (api.runTurn as Mock).mockImplementation((_id: string, onEvent) => {
      emit = onEvent;
      return run.promise;
    });
    const sending = useTaskStore.getState().send("hello");
    await vi.waitFor(() => expect(api.runTurn).toHaveBeenCalled());
    emit({ type: "error", message: "stream died", recoverable: false });
    run.resolve("idle");
    await sending;
    useTaskStore.getState().clear();

    (api.getTranscript as Mock).mockRejectedValueOnce(new Error("locked"));
    await useTaskStore.getState().open("A");
    expect(useTaskStore.getState().error).toContain("locked");
  });

  it("reloading after a failed read reconciles the run instead of painting it twice", async () => {
    (api.getTranscript as Mock).mockResolvedValue(transcript([]));
    await useTaskStore.getState().open("A");
    let emit: (event: AgentEvent) => void = () => {};
    const run = deferred<string>();
    (api.sendMessage as Mock).mockResolvedValue(fresh());
    (api.runTurn as Mock).mockImplementation((_id: string, onEvent) => {
      emit = onEvent;
      return run.promise;
    });
    const sending = useTaskStore.getState().send("hello");
    await vi.waitFor(() => expect(api.runTurn).toHaveBeenCalled());
    emit({ type: "textDelta", delta: "step one" });
    emit({ type: "stepPersisted", entryId: "a1" });
    emit({
      type: "toolStarted",
      callId: "c1",
      tool: "read_file",
      summary: "Read a.txt",
    });
    emit({
      type: "toolFinished",
      callId: "c1",
      status: "ok",
      summary: "Read a.txt",
    });
    emit({ type: "textDelta", delta: " step two" });
    useTaskStore.getState().clear();

    (api.getTranscript as Mock).mockRejectedValueOnce(new Error("locked"));
    await useTaskStore.getState().open("A");
    expect(useTaskStore.getState().streaming).toBe("step one step two");

    (api.getTranscript as Mock).mockResolvedValue(
      transcript([
        { t: "user", id: "u1", ts: 1, content: "hello", queued: false },
        {
          t: "assistant",
          id: "a1",
          ts: 2,
          content: "step one",
          tool_calls: [{ id: "c1", name: "read_file", arguments: {} }],
          model: "m",
          interrupted: false,
        },
        toolResult("c1", "read_file"),
      ]),
    );
    await useTaskStore.getState().reloadCard();
    expect(useTaskStore.getState().streaming).toBe(" step two");
    {
      const { items, liveActions } = useTaskStore.getState();
      expect(mergeLiveActions(items, liveActions).live).toEqual([]);
    }
    run.resolve("idle");
    await sending;
  });

  it("a step persisted during the transcript read stays on screen", async () => {
    (api.getTranscript as Mock).mockResolvedValue(transcript([]));
    await useTaskStore.getState().open("A");
    let emit: (event: AgentEvent) => void = () => {};
    const run = deferred<string>();
    (api.sendMessage as Mock).mockResolvedValue(fresh());
    (api.runTurn as Mock).mockImplementation((_id: string, onEvent) => {
      emit = onEvent;
      return run.promise;
    });
    const sending = useTaskStore.getState().send("hello");
    await vi.waitFor(() => expect(api.runTurn).toHaveBeenCalled());
    emit({ type: "textDelta", delta: "step one" });
    useTaskStore.getState().clear();

    const slow = deferred<Transcript>();
    (api.getTranscript as Mock).mockImplementationOnce(() => slow.promise);
    const reopening = useTaskStore.getState().open("A");
    // The step ends while the read is in flight: the engine persists it
    // and dispatches its call — but the snapshot below predates that.
    emit({ type: "stepPersisted", entryId: "a1" });
    emit({
      type: "toolStarted",
      callId: "c1",
      tool: "read_file",
      summary: "Read a.txt",
    });
    emit({ type: "textDelta", delta: " step two" });
    slow.resolve(
      transcript([
        { t: "user", id: "u1", ts: 1, content: "hello", queued: false },
      ]),
    );
    await reopening;
    expect(useTaskStore.getState().streaming).toBe("step one step two");
    run.resolve("idle");
    await sending;
  });

  it("forget() drops a task's ending", async () => {
    (api.getTranscript as Mock).mockResolvedValue(transcript([]));
    await useTaskStore.getState().open("A");
    let emit: (event: AgentEvent) => void = () => {};
    const run = deferred<string>();
    (api.sendMessage as Mock).mockResolvedValue(fresh());
    (api.runTurn as Mock).mockImplementation((_id: string, onEvent) => {
      emit = onEvent;
      return run.promise;
    });
    const sending = useTaskStore.getState().send("hello");
    await vi.waitFor(() => expect(api.runTurn).toHaveBeenCalled());
    emit({ type: "error", message: "stream died", recoverable: false });
    run.resolve("idle");
    await sending;
    useTaskStore.getState().clear();
    useTaskStore.getState().forget("A");
    await useTaskStore.getState().open("A");
    expect(useTaskStore.getState().error).toBeNull();
  });

  // Second fix round (review of d6df7bb).

  it("keeps the whole run text when the transcript read fails on reopen", async () => {
    (api.getTranscript as Mock).mockResolvedValue(transcript([]));
    await useTaskStore.getState().open("A");
    let emit: (event: AgentEvent) => void = () => {};
    const run = deferred<string>();
    (api.sendMessage as Mock).mockResolvedValue(fresh());
    (api.runTurn as Mock).mockImplementation((_id: string, onEvent) => {
      emit = onEvent;
      return run.promise;
    });
    const sending = useTaskStore.getState().send("hello");
    await vi.waitFor(() => expect(api.runTurn).toHaveBeenCalled());
    emit({ type: "textDelta", delta: "part one" });
    emit({ type: "stepPersisted", entryId: "a1" });
    emit({
      type: "toolStarted",
      callId: "c1",
      tool: "read_file",
      summary: "Read a.txt",
    });
    emit({ type: "textDelta", delta: " part two" });
    useTaskStore.getState().clear();

    // The log could not be read: the record is the only copy of the
    // run's output, so nothing is rebased away.
    (api.getTranscript as Mock).mockRejectedValueOnce(new Error("locked"));
    await useTaskStore.getState().open("A");
    expect(useTaskStore.getState().error).toContain("locked");
    expect(useTaskStore.getState().streaming).toBe("part one part two");
    expect(useTaskStore.getState().status).toBe("running");
    run.resolve("idle");
    await sending;
  });

  it("a run rejected while the view was elsewhere explains itself on reopen", async () => {
    (api.getTranscript as Mock).mockResolvedValue(transcript([]));
    await useTaskStore.getState().open("A");
    (api.sendMessage as Mock).mockResolvedValue(fresh());
    (api.runTurn as Mock).mockRejectedValue(new Error("storage failed"));
    const sending = useTaskStore.getState().send("hello");
    useTaskStore.getState().clear(); // elsewhere before the rejection lands
    await sending;
    await useTaskStore.getState().open("A");
    expect(useTaskStore.getState().error).toContain("storage failed");
  });

  it("finished actions already in the log are not restored as live rows", async () => {
    (api.getTranscript as Mock).mockResolvedValue(transcript([]));
    await useTaskStore.getState().open("A");
    let emit: (event: AgentEvent) => void = () => {};
    const run = deferred<string>();
    (api.sendMessage as Mock).mockResolvedValue(fresh());
    (api.runTurn as Mock).mockImplementation((_id: string, onEvent) => {
      emit = onEvent;
      return run.promise;
    });
    const sending = useTaskStore.getState().send("hello");
    await vi.waitFor(() => expect(api.runTurn).toHaveBeenCalled());
    emit({ type: "textDelta", delta: "text" });
    emit({ type: "stepPersisted", entryId: "a1" });
    emit({
      type: "toolStarted",
      callId: "c1",
      tool: "read_file",
      summary: "Read a.txt",
    });
    emit({
      type: "toolFinished",
      callId: "c1",
      status: "ok",
      summary: "Read a.txt",
    });
    emit({
      type: "toolStarted",
      callId: "c2",
      tool: "read_file",
      summary: "Read b.txt",
    });
    useTaskStore.getState().clear();

    (api.getTranscript as Mock).mockResolvedValue(
      transcript([
        { t: "user", id: "u1", ts: 1, content: "hello", queued: false },
        {
          t: "assistant",
          id: "a1",
          ts: 2,
          content: "text",
          tool_calls: [
            { id: "c1", name: "read_file", arguments: {} },
            { id: "c2", name: "read_file", arguments: {} },
          ],
          model: "m",
          interrupted: false,
        },
        toolResult("c1", "read_file"),
      ]),
    );
    await useTaskStore.getState().open("A");
    // Only the call still awaiting its result stays live; the finished
    // one is the log's row now.
    const { items, liveActions } = useTaskStore.getState();
    const merged = mergeLiveActions(items, liveActions);
    expect(merged.live).toEqual([]);
    expect(merged.items[1].actions?.map((a) => [a.callId, a.status])).toEqual([
      ["c1", "ok"],
      ["c2", undefined],
    ]);
    run.resolve("idle");
    await sending;
  });

  it("a step ended by a plan update is not painted twice on reopen", async () => {
    (api.getTranscript as Mock).mockResolvedValue(transcript([]));
    await useTaskStore.getState().open("A");
    let emit: (event: AgentEvent) => void = () => {};
    const run = deferred<string>();
    (api.sendMessage as Mock).mockResolvedValue(fresh());
    (api.runTurn as Mock).mockImplementation((_id: string, onEvent) => {
      emit = onEvent;
      return run.promise;
    });
    const sending = useTaskStore.getState().send("hello");
    await vi.waitFor(() => expect(api.runTurn).toHaveBeenCalled());
    emit({ type: "textDelta", delta: "Here's the plan." });
    emit({ type: "stepPersisted", entryId: "a1" });
    // update_plan never announces a toolStarted; the engine persisted the
    // step before handling it and reports progress instead.
    emit({ type: "progress", steps: [] });
    emit({ type: "textDelta", delta: " Next." });
    useTaskStore.getState().clear();

    (api.getTranscript as Mock).mockResolvedValue(
      transcript([
        { t: "user", id: "u1", ts: 1, content: "hello", queued: false },
        {
          t: "assistant",
          id: "a1",
          ts: 2,
          content: "Here's the plan.",
          tool_calls: [{ id: "p1", name: "update_plan", arguments: {} }],
          model: "m",
          interrupted: false,
        },
        toolResult("p1", "update_plan"),
      ]),
    );
    await useTaskStore.getState().open("A");
    expect(useTaskStore.getState().streaming).toBe(" Next.");
    run.resolve("idle");
    await sending;
  });

  it("an error seen live stays with the task after navigating away", async () => {
    (api.getTranscript as Mock).mockResolvedValue(transcript([]));
    await useTaskStore.getState().open("A");
    let emit: (event: AgentEvent) => void = () => {};
    const run = deferred<string>();
    (api.sendMessage as Mock).mockResolvedValue(fresh());
    (api.runTurn as Mock).mockImplementation((_id: string, onEvent) => {
      emit = onEvent;
      return run.promise;
    });
    const sending = useTaskStore.getState().send("hello");
    await vi.waitFor(() => expect(api.runTurn).toHaveBeenCalled());
    emit({ type: "error", message: "stream died", recoverable: false });
    expect(useTaskStore.getState().error).toBe("stream died");
    run.resolve("idle");
    await sending;

    useTaskStore.getState().clear();
    await useTaskStore.getState().open("A");
    expect(useTaskStore.getState().error).toBe("stream died");
  });

  it("queues a send while this task's run is recorded, leaving the run intact", async () => {
    (api.getTranscript as Mock).mockResolvedValue(transcript([]));
    await useTaskStore.getState().open("A");
    let emit: (event: AgentEvent) => void = () => {};
    const run = deferred<string>();
    (api.sendMessage as Mock).mockResolvedValue(fresh());
    (api.runTurn as Mock).mockImplementation((_id: string, onEvent) => {
      emit = onEvent;
      return run.promise;
    });
    const sending = useTaskStore.getState().send("hello");
    await vi.waitFor(() => expect(api.runTurn).toHaveBeenCalled());
    emit({ type: "textDelta", delta: "so far" });
    useTaskStore.getState().clear();

    // Reopen with a slow transcript read: the view is working from the
    // first paint, and a send in that window is queued behind the run —
    // the backend says so — not driven, and not refused.
    const slow = deferred<Transcript>();
    (api.getTranscript as Mock).mockImplementationOnce(() => slow.promise);
    const reopening = useTaskStore.getState().open("A");
    expect(useTaskStore.getState().status).toBe("running");
    (api.sendMessage as Mock).mockClear();
    (api.sendMessage as Mock).mockResolvedValue(queued("u2"));
    (api.runTurn as Mock).mockClear();
    await useTaskStore.getState().send("again");
    expect(api.sendMessage).toHaveBeenCalledWith("A", "again");
    expect(api.runTurn).not.toHaveBeenCalled();
    expect(useTaskStore.getState().error).toBeNull();
    expect(useTaskStore.getState().items).toEqual([
      { key: "u2", kind: "user", text: "again", queued: true, pending: true },
    ]);

    slow.resolve(transcript([]));
    await reopening;
    expect(useTaskStore.getState().status).toBe("running");
    expect(useTaskStore.getState().streaming).toBe("so far");
    emit({ type: "textDelta", delta: " and more" });
    expect(useTaskStore.getState().streaming).toBe("so far and more");
    run.resolve("idle");
    await sending;
  });

  it("a queued message keeps the live reply on screen and loses its mark when a request takes it", async () => {
    (api.getTranscript as Mock).mockResolvedValue(transcript([]));
    await useTaskStore.getState().open("A");
    let emit: (event: AgentEvent) => void = () => {};
    const run = deferred<string>();
    (api.sendMessage as Mock).mockResolvedValue(fresh());
    (api.runTurn as Mock).mockImplementation((_id: string, onEvent) => {
      emit = onEvent;
      return run.promise;
    });
    const sending = useTaskStore.getState().send("hello");
    await vi.waitFor(() => expect(api.runTurn).toHaveBeenCalled());
    emit({ type: "turnStarted", turnId: "t1", answersThrough: "sent-1" });
    emit({ type: "textDelta", delta: "Writing" });
    emit({
      type: "toolStarted",
      callId: "c1",
      tool: "write_file",
      summary: "Write a.md",
    });

    (api.sendMessage as Mock).mockResolvedValue(queued("u2"));
    await useTaskStore.getState().send("also a title");
    const s = useTaskStore.getState();
    expect(s.streaming).toBe("Writing");
    expect(s.liveActions).toHaveLength(1);
    expect(s.status).toBe("running");
    expect(s.items.at(-1)).toEqual({
      key: "u2",
      kind: "user",
      text: "also a title",
      queued: true,
      pending: true,
    });

    // A turn start naming an OLDER message takes nothing.
    emit({ type: "turnStarted", turnId: "t2", answersThrough: "sent-1" });
    expect(useTaskStore.getState().items.at(-1)?.pending).toBe(true);
    // One naming it (or a later message) takes it.
    emit({ type: "turnStarted", turnId: "t3", answersThrough: "u2" });
    expect(useTaskStore.getState().items.at(-1)?.pending).toBe(false);
    expect(api.runTurn).toHaveBeenCalledTimes(1);
    run.resolve("idle");
    await sending;
  });

  it("a marker that arrives before the send's reply still takes the message", async () => {
    (api.getTranscript as Mock).mockResolvedValue(transcript([]));
    await useTaskStore.getState().open("A");
    let emit: (event: AgentEvent) => void = () => {};
    const run = deferred<string>();
    (api.sendMessage as Mock).mockResolvedValue(fresh());
    (api.runTurn as Mock).mockImplementation((_id: string, onEvent) => {
      emit = onEvent;
      return run.promise;
    });
    const sending = useTaskStore.getState().send("hello");
    await vi.waitFor(() => expect(api.runTurn).toHaveBeenCalled());

    // The backend appends, releases its lock, and the run's next request
    // takes the message before the send's reply reaches the store.
    const reply = deferred<SentMessage>();
    (api.sendMessage as Mock).mockImplementation(() => reply.promise);
    const queueing = useTaskStore.getState().send("also a title");
    emit({ type: "turnStarted", turnId: "t2", answersThrough: "u2" });
    reply.resolve(queued("u2"));
    await queueing;
    expect(useTaskStore.getState().items.at(-1)).toMatchObject({
      key: "u2",
      queued: true,
      pending: false,
    });
    run.resolve("idle");
    await sending;
  });

  it("a fresh send waits for the drive still returning before it drives", async () => {
    (api.getTranscript as Mock).mockResolvedValue(transcript([]));
    await useTaskStore.getState().open("A");
    let emit: (event: AgentEvent) => void = () => {};
    const run = deferred<string>();
    (api.sendMessage as Mock).mockResolvedValue(fresh());
    (api.runTurn as Mock).mockImplementation((_id: string, onEvent) => {
      emit = onEvent;
      return run.promise;
    });
    const sending = useTaskStore.getState().send("hello");
    await vi.waitFor(() => expect(api.runTurn).toHaveBeenCalled());
    emit({ type: "textDelta", delta: "so far" });

    // The backend has released its claim (the reply says fresh) while the
    // first drive's command is still in flight.
    (api.runTurn as Mock).mockClear();
    (api.sendMessage as Mock).mockResolvedValue(fresh());
    const second = useTaskStore.getState().send("again");
    await vi.waitFor(() =>
      expect(api.sendMessage).toHaveBeenLastCalledWith("A", "again"),
    );
    await Promise.resolve();
    expect(api.runTurn).not.toHaveBeenCalled();
    expect(useTaskStore.getState().streaming).toBe("so far");

    run.resolve("idle");
    await sending;
    await vi.waitFor(() => expect(api.runTurn).toHaveBeenCalledTimes(1));
    expect(useTaskStore.getState().error).toBeNull();
    run.resolve("idle");
    await second;
  });

  it("a fresh send waits for the previous drive's settle, not just its return", async () => {
    (api.getTranscript as Mock).mockResolvedValue(transcript([]));
    await useTaskStore.getState().open("A");
    const run = deferred<string>();
    (api.sendMessage as Mock).mockResolvedValue(fresh());
    (api.runTurn as Mock).mockImplementation(() => run.promise);
    const sending = useTaskStore.getState().send("hello");
    await vi.waitFor(() => expect(api.runTurn).toHaveBeenCalled());

    // The first run's command returns, but its settle's log read is slow.
    const slow = deferred<Transcript>();
    (api.getTranscript as Mock).mockImplementationOnce(() => slow.promise);
    run.resolve("idle");
    await vi.waitFor(() => expect(api.getTranscript).toHaveBeenCalledTimes(2));

    // A fresh send in that window must not drive until the settle lands:
    // driven earlier, the settle's `streaming: ""` wiped the new run.
    (api.runTurn as Mock).mockClear();
    let emitB: (event: AgentEvent) => void = () => {};
    const runB = deferred<string>();
    (api.runTurn as Mock).mockImplementation((_id: string, onEvent) => {
      emitB = onEvent;
      return runB.promise;
    });
    const second = useTaskStore.getState().send("again");
    await vi.waitFor(() =>
      expect(api.sendMessage).toHaveBeenLastCalledWith("A", "again"),
    );
    await Promise.resolve();
    expect(api.runTurn).not.toHaveBeenCalled();

    slow.resolve(transcript([]));
    await sending;
    await vi.waitFor(() => expect(api.runTurn).toHaveBeenCalledTimes(1));
    emitB({ type: "textDelta", delta: "second run" });
    expect(useTaskStore.getState().streaming).toBe("second run");
    runB.resolve("idle");
    await second;
  });

  it("a message sent while the previous settle's read is in flight survives that read", async () => {
    (api.getTranscript as Mock).mockResolvedValue(transcript([]));
    await useTaskStore.getState().open("A");
    const run = deferred<string>();
    (api.sendMessage as Mock).mockResolvedValue(fresh());
    (api.runTurn as Mock).mockImplementation(() => run.promise);
    const sending = useTaskStore.getState().send("hello");
    await vi.waitFor(() => expect(api.runTurn).toHaveBeenCalled());

    // The run's command returns; its settle's read is slow — and it was
    // taken before the next message was appended.
    const slow = deferred<Transcript>();
    (api.getTranscript as Mock).mockImplementationOnce(() => slow.promise);
    run.resolve("idle");
    await vi.waitFor(() => expect(api.getTranscript).toHaveBeenCalledTimes(2));
    (api.sendMessage as Mock).mockResolvedValue({ id: "u2", queued: false });
    (api.runTurn as Mock).mockResolvedValue("idle");
    const second = useTaskStore.getState().send("again");
    await vi.waitFor(() =>
      expect(api.sendMessage).toHaveBeenLastCalledWith("A", "again"),
    );
    expect(useTaskStore.getState().items.map((i) => i.key)).toContain("u2");

    // The stale snapshot lands: the message sent after it stays.
    slow.resolve(
      transcript([
        { t: "user", id: "sent-1", ts: 1, content: "hello", queued: false },
        {
          t: "assistant",
          id: "a1",
          ts: 2,
          content: "Hi.",
          model: "m",
          interrupted: false,
        },
      ]),
    );
    await sending;
    expect(useTaskStore.getState().items.map((i) => i.key)).toEqual([
      "sent-1",
      "a1",
      "u2",
    ]);
    await second;
  });

  it("an approval waits for the parked drive's settle, and the card is not redrawn over its run", async () => {
    (api.getTranscript as Mock).mockResolvedValue(transcript([]));
    await useTaskStore.getState().open("A");
    let emit: (event: AgentEvent) => void = () => {};
    const run = deferred<string>();
    (api.sendMessage as Mock).mockResolvedValue(fresh());
    (api.runTurn as Mock).mockImplementation((_id: string, onEvent) => {
      emit = onEvent;
      return run.promise;
    });
    const sending = useTaskStore.getState().send("write it");
    await vi.waitFor(() => expect(api.runTurn).toHaveBeenCalled());
    emit({
      type: "permissionRequest",
      requestId: "r1",
      callId: "c1",
      tool: "write_file",
      tier: "write",
      summary: "Write a.md",
      args: {},
      destructive: false,
      canRemember: true,
      paths: [],
      backupRearm: false,
    });
    emit({ type: "taskState", state: "awaiting_approval" });

    // The parked drive's command returns; its settle's read is slow.
    const parkedLog = transcript([
      { t: "user", id: "sent-1", ts: 1, content: "write it", queued: false },
      assistantWithCall("a1", "c1"),
      approvalRequest("r1", "c1", "Write a.md"),
    ]);
    const slow = deferred<Transcript>();
    (api.getTranscript as Mock).mockImplementationOnce(() => slow.promise);
    run.resolve("awaiting_approval");
    await vi.waitFor(() => expect(api.getTranscript).toHaveBeenCalledTimes(2));

    // The user approves while that read is in flight.
    let emitB: (event: AgentEvent) => void = () => {};
    const runB = deferred<string>();
    (api.resolveApproval as Mock).mockImplementation(
      (_id: string, _r: string, _d: unknown, onEvent) => {
        emitB = onEvent;
        return runB.promise;
      },
    );
    const approving = useTaskStore.getState().respondToApproval("r1", true, {});
    await Promise.resolve();
    expect(api.resolveApproval).not.toHaveBeenCalled();

    // The snapshot lands (it still holds the open card); only then does
    // the answer go through, and the card is gone for good.
    slow.resolve(parkedLog);
    await sending;
    await vi.waitFor(() =>
      expect(api.resolveApproval).toHaveBeenCalledTimes(1),
    );
    expect(useTaskStore.getState().pendingApproval).toBeNull();
    emitB({ type: "textDelta", delta: "Writing" });
    expect(useTaskStore.getState().streaming).toBe("Writing");
    expect(useTaskStore.getState().pendingApproval).toBeNull();
    (api.getTranscript as Mock).mockResolvedValue(transcript([]));
    runB.resolve("idle");
    await approving;
  });

  it("two sends judged fresh in one tick drive one after the other, never at once", async () => {
    (api.getTranscript as Mock).mockResolvedValue(transcript([]));
    await useTaskStore.getState().open("A");
    const first = deferred<string>();
    const second = deferred<string>();
    (api.sendMessage as Mock).mockResolvedValue(fresh());
    (api.runTurn as Mock)
      .mockImplementationOnce(() => first.promise)
      .mockImplementationOnce(() => second.promise);
    const one = useTaskStore.getState().send("one");
    const two = useTaskStore.getState().send("two");
    await vi.waitFor(() => expect(api.runTurn).toHaveBeenCalledTimes(1));
    await Promise.resolve();
    await Promise.resolve();
    expect(api.runTurn).toHaveBeenCalledTimes(1);

    first.resolve("idle");
    await one;
    await vi.waitFor(() => expect(api.runTurn).toHaveBeenCalledTimes(2));
    expect(useTaskStore.getState().error).toBeNull();
    second.resolve("idle");
    await two;
  });

  it("a bubble whose entry a log read already shows is not kept twice", async () => {
    (api.getTranscript as Mock).mockResolvedValue(transcript([]));
    await useTaskStore.getState().open("A");
    const run = deferred<string>();
    (api.sendMessage as Mock).mockResolvedValue(fresh());
    (api.runTurn as Mock).mockImplementation(() => run.promise);
    const sending = useTaskStore.getState().send("hello");
    await vi.waitFor(() => expect(api.runTurn).toHaveBeenCalled());

    // The next message is appended (the log holds u2) while its reply is
    // still on the way; the finishing run's settle reads that log.
    const reply = deferred<SentMessage>();
    (api.sendMessage as Mock).mockImplementation(() => reply.promise);
    const second = useTaskStore.getState().send("again");
    (api.getTranscript as Mock).mockResolvedValue(
      transcript([
        { t: "user", id: "sent-1", ts: 1, content: "hello", queued: false },
        {
          t: "assistant",
          id: "a1",
          ts: 2,
          content: "Hi.",
          model: "m",
          interrupted: false,
        },
        { t: "user", id: "u2", ts: 3, content: "again", queued: false },
      ]),
    );
    run.resolve("idle");
    await sending;
    // The read holds u2; the local bubble is still on screen beside it.
    expect(
      useTaskStore.getState().items.filter((i) => i.text === "again"),
    ).toHaveLength(2);
    // The reply lands: checked before the next drive's own read, which
    // would hide a duplicate by replacing the list.
    const runB = deferred<string>();
    (api.runTurn as Mock).mockImplementation(() => runB.promise);
    reply.resolve({ id: "u2", queued: false });
    await vi.waitFor(() => expect(api.runTurn).toHaveBeenCalledTimes(2));
    const again = useTaskStore
      .getState()
      .items.filter((i) => i.text === "again");
    expect(again).toHaveLength(1);
    expect(again[0].key).toBe("u2");
    runB.resolve("idle");
    await second;
  });

  it("keeps a card the engine re-presented from the crash window, though the log holds its decision", async () => {
    (api.getTranscript as Mock).mockResolvedValue(transcript([]));
    await useTaskStore.getState().open("A");
    (api.sendMessage as Mock).mockResolvedValue(fresh());
    (api.runTurn as Mock).mockImplementation((_id: string, onEvent) => {
      // The engine re-presents the decided-but-unexecuted card by event
      // and parks on it.
      onEvent({
        type: "permissionRequest",
        requestId: "r1",
        callId: "c1",
        tool: "write_file",
        tier: "write",
        summary: "Write report.md",
        args: {},
        destructive: false,
        canRemember: true,
        backupRearm: false,
      });
      onEvent({ type: "taskState", state: "awaiting_approval" });
      return Promise.resolve("awaiting_approval");
    });
    (api.getTranscript as Mock).mockResolvedValue(
      transcript([
        { t: "user", id: "sent-1", ts: 1, content: "write it", queued: false },
        assistantWithCall("a1", "c1"),
        approvalRequest("r1", "c1", "Write report.md"),
        {
          t: "approval_decision",
          request_id: "r1",
          ts: 2,
          decision: "approved",
          remember: false,
        },
      ]),
    );
    await useTaskStore.getState().send("write it");
    const s = useTaskStore.getState();
    expect(s.pendingApproval?.requestId).toBe("r1");
    expect(s.status).toBe("awaiting_approval");
  });

  it("a send waiting on a forgotten task's record is released when that drive returns", async () => {
    (api.getTranscript as Mock).mockResolvedValue(transcript([]));
    await useTaskStore.getState().open("A");
    const run = deferred<string>();
    (api.sendMessage as Mock).mockResolvedValue(fresh());
    (api.runTurn as Mock).mockImplementation(() => run.promise);
    const sending = useTaskStore.getState().send("hello");
    await vi.waitFor(() => expect(api.runTurn).toHaveBeenCalled());

    // A fresh send captures the record and waits on it.
    (api.sendMessage as Mock).mockResolvedValue(fresh());
    const second = useTaskStore.getState().send("again");
    await vi.waitFor(() =>
      expect(api.sendMessage).toHaveBeenLastCalledWith("A", "again"),
    );
    // The task is deleted while both are in flight: the record goes.
    useTaskStore.getState().forget("A");
    (api.runTurn as Mock).mockClear();
    (api.runTurn as Mock).mockResolvedValue("idle");
    run.resolve("idle");
    await sending;
    // The waiter is released by the first drive's end, not stranded.
    await second;
    expect(api.runTurn).toHaveBeenCalledTimes(1);
  });

  it("a message sent while the store shows a run is drawn as queued from the start", async () => {
    (api.getTranscript as Mock).mockResolvedValue(transcript([]));
    await useTaskStore.getState().open("A");
    const run = deferred<string>();
    (api.sendMessage as Mock).mockResolvedValue(fresh());
    (api.runTurn as Mock).mockImplementation(() => run.promise);
    const sending = useTaskStore.getState().send("hello");
    await vi.waitFor(() => expect(api.runTurn).toHaveBeenCalled());

    const reply = deferred<SentMessage>();
    (api.sendMessage as Mock).mockImplementation(() => reply.promise);
    const queueing = useTaskStore.getState().send("also");
    expect(useTaskStore.getState().items.at(-1)).toMatchObject({
      text: "also",
      queued: true,
      pending: true,
    });
    reply.resolve(queued("u2"));
    await queueing;
    expect(useTaskStore.getState().items.at(-1)).toMatchObject({
      key: "u2",
      queued: true,
      pending: true,
    });
    run.resolve("idle");
    await sending;
  });

  it("a send while a card is parked queues and leaves the card up", async () => {
    (api.getTranscript as Mock).mockResolvedValue(
      transcript([
        { t: "user", id: "u1", ts: 1, content: "write it", queued: false },
        assistantWithCall("a1", "c1"),
        approvalRequest("r1", "c1", "Write a.md"),
      ]),
    );
    await useTaskStore.getState().open("A");
    expect(useTaskStore.getState().status).toBe("awaiting_approval");
    (api.sendMessage as Mock).mockResolvedValue(queued("u2"));
    await useTaskStore.getState().send("and a footer");
    const s = useTaskStore.getState();
    expect(api.runTurn).not.toHaveBeenCalled();
    expect(s.status).toBe("awaiting_approval");
    expect(s.pendingApproval?.requestId).toBe("r1");
    expect(s.items.at(-1)).toMatchObject({
      key: "u2",
      queued: true,
      pending: true,
    });
  });

  it("a rejected send drops only its own bubble", async () => {
    (api.getTranscript as Mock).mockResolvedValue(
      transcript([
        { t: "user", id: "u1", ts: 1, content: "hello", queued: false },
      ]),
    );
    await useTaskStore.getState().open("A");
    (api.sendMessage as Mock).mockRejectedValue(new Error("disk full"));
    await expect(useTaskStore.getState().send("more")).rejects.toThrow(
      "disk full",
    );
    expect(useTaskStore.getState().items.map((i) => i.key)).toEqual(["u1"]);
    expect(useTaskStore.getState().error).toBe("Error: disk full");
  });

  it("reopening a working task applies the run's turn-start marker to the log's queued message", async () => {
    (api.getTranscript as Mock).mockResolvedValue(transcript([]));
    await useTaskStore.getState().open("A");
    let emit: (event: AgentEvent) => void = () => {};
    const run = deferred<string>();
    (api.sendMessage as Mock).mockResolvedValue(fresh());
    (api.runTurn as Mock).mockImplementation((_id: string, onEvent) => {
      emit = onEvent;
      return run.promise;
    });
    const sending = useTaskStore.getState().send("hello");
    await vi.waitFor(() => expect(api.runTurn).toHaveBeenCalled());
    (api.sendMessage as Mock).mockResolvedValue(queued("u2"));
    await useTaskStore.getState().send("also");
    // The next request holds it; its step has not landed yet.
    emit({ type: "turnStarted", turnId: "t2", answersThrough: "u2" });
    useTaskStore.getState().clear();

    (api.getTranscript as Mock).mockResolvedValue(
      transcript(
        [
          { t: "user", id: "sent-1", ts: 1, content: "hello", queued: false },
          {
            t: "assistant",
            id: "a1",
            ts: 2,
            content: "First.",
            model: "m",
            interrupted: false,
          },
          { t: "user", id: "u2", ts: 3, content: "also", queued: true },
        ],
        { "sent-1": "a1" },
      ),
    );
    await useTaskStore.getState().open("A");
    expect(useTaskStore.getState().items.at(-1)).toMatchObject({
      key: "u2",
      queued: true,
      pending: false,
    });
    run.resolve("idle");
    await sending;
  });

  it("a run starting while another task is open leaves that task idle", async () => {
    (api.getTranscript as Mock).mockResolvedValue(transcript([]));
    await useTaskStore.getState().open("A");
    const sent = deferred<SentMessage>();
    (api.sendMessage as Mock).mockImplementation(() => sent.promise);
    const run = deferred<string>();
    (api.runTurn as Mock).mockImplementation(() => run.promise);
    const sending = useTaskStore.getState().send("hello");
    // The user opens B while A's sendMessage is still in flight.
    await useTaskStore.getState().open("B");
    sent.resolve(fresh());
    await vi.waitFor(() => expect(api.runTurn).toHaveBeenCalled());
    expect(useTaskStore.getState().sessionId).toBe("B");
    expect(useTaskStore.getState().status).toBe("idle");
    run.resolve("idle");
    await sending;
    expect(useTaskStore.getState().status).toBe("idle");
  });

  it("reopening mid-run shows only the text the log does not already hold", async () => {
    (api.getTranscript as Mock).mockResolvedValue(transcript([]));
    await useTaskStore.getState().open("A");
    let emit: (event: AgentEvent) => void = () => {};
    const run = deferred<string>();
    (api.sendMessage as Mock).mockResolvedValue(fresh());
    (api.runTurn as Mock).mockImplementation((_id: string, onEvent) => {
      emit = onEvent;
      return run.promise;
    });
    const sending = useTaskStore.getState().send("hello");
    await vi.waitFor(() => expect(api.runTurn).toHaveBeenCalled());
    emit({ type: "textDelta", delta: "Let me check that file." });
    emit({ type: "stepPersisted", entryId: "a1" });
    // The engine persisted that step before dispatching its call.
    emit({
      type: "toolStarted",
      callId: "c1",
      tool: "read_file",
      summary: "Read a.txt",
    });
    emit({ type: "textDelta", delta: " The file says X." });
    useTaskStore.getState().clear();

    (api.getTranscript as Mock).mockResolvedValue(
      transcript([
        { t: "user", id: "u1", ts: 1, content: "hello", queued: false },
        {
          t: "assistant",
          id: "a1",
          ts: 2,
          content: "Let me check that file.",
          tool_calls: [{ id: "c1", name: "read_file", arguments: {} }],
          model: "m",
          interrupted: false,
        },
        toolResult("c1", "read_file"),
      ]),
    );
    await useTaskStore.getState().open("A");
    expect(useTaskStore.getState().items.map((i) => i.text)).toEqual([
      "hello",
      "Let me check that file.",
    ]);
    expect(useTaskStore.getState().streaming).toBe(" The file says X.");
    emit({ type: "textDelta", delta: " Done." });
    expect(useTaskStore.getState().streaming).toBe(" The file says X. Done.");
    run.resolve("idle");
    await sending;
  });

  it("a frame queued under one task paints the current task's own text", async () => {
    // A real frame is asynchronous; queue them by hand for this test.
    const frames: FrameRequestCallback[] = [];
    const sync = globalThis.requestAnimationFrame;
    globalThis.requestAnimationFrame = ((cb: FrameRequestCallback) => {
      frames.push(cb);
      return 1;
    }) as typeof globalThis.requestAnimationFrame;
    try {
      (api.getTranscript as Mock).mockResolvedValue(transcript([]));
      (api.sendMessage as Mock).mockResolvedValue(fresh());
      await useTaskStore.getState().open("A");
      let emitA: (event: AgentEvent) => void = () => {};
      const runA = deferred<string>();
      (api.runTurn as Mock).mockImplementation((_id: string, onEvent) => {
        emitA = onEvent;
        return runA.promise;
      });
      const sendingA = useTaskStore.getState().send("hello");
      await vi.waitFor(() => expect(api.runTurn).toHaveBeenCalledTimes(1));
      emitA({ type: "textDelta", delta: "A's text" }); // frame queued for A

      await useTaskStore.getState().open("B");
      let emitB: (event: AgentEvent) => void = () => {};
      const runB = deferred<string>();
      (api.runTurn as Mock).mockImplementation((_id: string, onEvent) => {
        emitB = onEvent;
        return runB.promise;
      });
      const sendingB = useTaskStore.getState().send("hi");
      await vi.waitFor(() => expect(api.runTurn).toHaveBeenCalledTimes(2));
      emitB({ type: "textDelta", delta: "B's text" });

      for (const cb of frames.splice(0)) cb(0);
      expect(useTaskStore.getState().streaming).toBe("B's text");

      runA.resolve("idle");
      runB.resolve("idle");
      await sendingA;
      await sendingB;
    } finally {
      globalThis.requestAnimationFrame = sync;
    }
  });

  it("an error and receipt that landed while the view was elsewhere show on reopen", async () => {
    (api.getTranscript as Mock).mockResolvedValue(transcript([]));
    await useTaskStore.getState().open("A");
    let emit: (event: AgentEvent) => void = () => {};
    const run = deferred<string>();
    (api.sendMessage as Mock).mockResolvedValue(fresh());
    (api.runTurn as Mock).mockImplementation((_id: string, onEvent) => {
      emit = onEvent;
      return run.promise;
    });
    const sending = useTaskStore.getState().send("hello");
    await vi.waitFor(() => expect(api.runTurn).toHaveBeenCalled());
    useTaskStore.getState().clear();
    emit({
      type: "error",
      message: "the model dropped the connection",
      recoverable: false,
    });
    emit({ type: "turnFinished", durationMs: 1200, actionCount: 0 });
    (api.getTranscript as Mock).mockResolvedValue(
      transcript([
        { t: "user", id: "u1", ts: 1, content: "hello", queued: false },
      ]),
    );
    run.resolve("idle");
    await sending;

    await useTaskStore.getState().open("A");
    expect(useTaskStore.getState().error).toBe(
      "the model dropped the connection",
    );
    expect(useTaskStore.getState().lastRun).toEqual({
      durationMs: 1200,
      actionCount: 0,
    });
    // Shown once: kept longer, a stale ending was sticky and undismissable
    // (third round).
    await useTaskStore.getState().open("A");
    expect(useTaskStore.getState().error).toBeNull();
  });

  it("re-attaches to a run still in flight when its task is reopened", async () => {
    // Live run, 2026-08-27: going home (or to another task) mid-run and
    // coming back showed an idle composer over a run the backend then
    // refused to double — the run's events were dropped for good once
    // the view token changed, so nothing could show the task working.
    (api.getTranscript as Mock).mockResolvedValue(transcript([]));
    await useTaskStore.getState().open("A");

    let emit: (event: AgentEvent) => void = () => {};
    const run = deferred<string>();
    (api.sendMessage as Mock).mockResolvedValue(fresh());
    (api.runTurn as Mock).mockImplementation((_id: string, onEvent) => {
      emit = onEvent;
      return run.promise;
    });
    const sending = useTaskStore.getState().send("hello");
    await vi.waitFor(() => expect(api.runTurn).toHaveBeenCalled());
    emit({ type: "textDelta", delta: "part one" });
    emit({ type: "stepPersisted", entryId: "a1" });
    emit({
      type: "toolStarted",
      callId: "c1",
      tool: "read_file",
      summary: "Read a.txt",
    });
    emit({
      type: "toolFinished",
      callId: "c1",
      status: "ok",
      summary: "Read a.txt",
    });

    // Home, then more of the run arrives with no view watching (the model
    // only resumes after its tools return).
    useTaskStore.getState().clear();
    emit({ type: "textDelta", delta: ", part two" });
    expect(useTaskStore.getState().streaming).toBe("");

    // Reopening shows the run as it stands, still working. The step that
    // made the call is in the log by now (the engine persists it before
    // dispatching), so the reopened view shows it as a settled bubble and
    // streams only what came after.
    (api.getTranscript as Mock).mockResolvedValue(
      transcript([
        { t: "user", id: "u1", ts: 1, content: "hello", queued: false },
        {
          t: "assistant",
          id: "a1",
          ts: 2,
          content: "part one",
          tool_calls: [{ id: "c1", name: "read_file", arguments: {} }],
          model: "m",
          interrupted: false,
        },
        toolResult("c1", "read_file"),
      ]),
    );
    await useTaskStore.getState().open("A");
    expect(useTaskStore.getState().status).toBe("running");
    expect(useTaskStore.getState().items.map((i) => i.text)).toEqual([
      "hello",
      "part one",
    ]);
    expect(useTaskStore.getState().streaming).toBe(", part two");
    // The finished read is the log's row now; the view draws it once.
    {
      const { items, liveActions } = useTaskStore.getState();
      expect(mergeLiveActions(items, liveActions).live).toEqual([]);
    }

    // From here events land live, and the run's end settles THIS view —
    // not the one the run began under.
    emit({ type: "textDelta", delta: ", part three" });
    expect(useTaskStore.getState().streaming).toBe(", part two, part three");
    (api.getTranscript as Mock).mockResolvedValue(
      transcript([
        { t: "user", id: "u1", ts: 1, content: "hello", queued: false },
        {
          t: "assistant",
          id: "a1",
          ts: 2,
          content: "part one",
          tool_calls: [{ id: "c1", name: "read_file", arguments: {} }],
          model: "m",
          interrupted: false,
        },
        toolResult("c1", "read_file"),
        {
          t: "assistant",
          id: "a2",
          ts: 3,
          content: ", part two, part three",
          tool_calls: [],
          model: "m",
          interrupted: false,
        },
      ]),
    );
    run.resolve("idle");
    await sending;
    expect(useTaskStore.getState().status).toBe("idle");
    expect(useTaskStore.getState().streaming).toBe("");
    expect(useTaskStore.getState().items.map((i) => i.text)).toEqual([
      "hello",
      "part one",
      ", part two, part three",
    ]);
  });

  it("ignores events from a session the user has navigated away from", async () => {
    (api.getTranscript as Mock).mockResolvedValue(transcript([]));
    await useTaskStore.getState().open("A");

    let emit: (event: AgentEvent) => void = () => {};
    const run = deferred<string>();
    (api.sendMessage as Mock).mockResolvedValue(fresh());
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
      paths: [],
      backupRearm: false,
    });
    expect(useTaskStore.getState().liveActions).toEqual([]);
    expect(useTaskStore.getState().pendingApproval).toBeNull();

    run.resolve("idle");
    await sending;
    // A's transcript must not overwrite what B is showing.
    expect(useTaskStore.getState().sessionId).toBe("B");
    expect(useTaskStore.getState().items).toEqual([]);
  });

  it("stamps only the newest row when a call id repeats mid-run", async () => {
    // Models reuse ids. Matching every row made a finished action flip to a
    // later action's outcome — a completed read turning red because a write
    // failed afterwards.
    (api.getTranscript as Mock).mockResolvedValue(transcript([]));
    await useTaskStore.getState().open("A");

    let emit: (event: AgentEvent) => void = () => {};
    (api.sendMessage as Mock).mockResolvedValue(fresh());
    (api.runTurn as Mock).mockImplementation((_id: string, onEvent) => {
      emit = onEvent;
      return new Promise(() => {}); // stays running
    });

    void useTaskStore.getState().send("go");
    await vi.waitFor(() => expect(api.runTurn).toHaveBeenCalled());

    emit({
      type: "toolStarted",
      callId: "c1",
      tool: "read_file",
      summary: "Read notes.md",
    });
    emit({
      type: "toolFinished",
      callId: "c1",
      status: "ok",
      summary: "Read notes.md",
    });
    emit({
      type: "toolStarted",
      callId: "c1",
      tool: "write_file",
      summary: "Write report.md",
    });
    emit({
      type: "toolFinished",
      callId: "c1",
      status: "error",
      summary: "Write report.md",
    });

    const rows = useTaskStore.getState().liveActions;
    expect(rows.map((r) => r.summary)).toEqual([
      "Read notes.md",
      "Write report.md",
    ]);
    expect(rows.map((r) => r.status)).toEqual(["ok", "error"]);
  });

  it("keeps the session parked when a run stops on an approval", async () => {
    // The post-run settle re-reads the log, and the log always holds the
    // request the engine parked on (it is appended before the event).
    (api.getTranscript as Mock)
      .mockResolvedValueOnce(transcript([]))
      .mockResolvedValue(
        transcript([
          { t: "user", id: "u1", ts: 1, content: "write it", queued: false },
          assistantWithCall("a1", "c1"),
          approvalRequest("r1", "c1", "Write report.md"),
        ]),
      );
    await useTaskStore.getState().open("A");

    let emit: (event: AgentEvent) => void = () => {};
    (api.sendMessage as Mock).mockResolvedValue(fresh());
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
        paths: [],
        backupRearm: false,
      });
      return Promise.resolve("awaiting_approval");
    });

    await useTaskStore.getState().send("write it");

    const state = useTaskStore.getState();
    expect(state.pendingApproval?.summary).toBe("Write report.md");
    // The live event's card is kept (it carries args a restored card
    // cannot), not replaced by the log-derived one.
    expect(state.pendingApproval?.args).toEqual({ path: "/g/report.md" });
    // Forcing this back to "idle" was what stranded parked sessions.
    expect(state.status).toBe("awaiting_approval");
  });

  it("clears the card and resumes when an approval is answered", async () => {
    (api.getTranscript as Mock).mockResolvedValue(transcript([]));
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
        paths: [],
      },
      status: "awaiting_approval",
    });

    (api.resolveApproval as Mock).mockResolvedValue("idle");
    await useTaskStore
      .getState()
      .respondToApproval("r1", true, { remember: true });

    expect(api.resolveApproval).toHaveBeenCalledWith(
      "A",
      "r1",
      { approved: true, message: undefined, remember: true },
      expect.any(Function),
    );
    expect(useTaskStore.getState().pendingApproval).toBeNull();
    expect(useTaskStore.getState().status).toBe("idle");
  });

  it("restores the stashed card when the respond and the log both fail", async () => {
    // Seventh round: a rejected respond whose follow-up log read also
    // fails must not strand a parked session cardless and idle — the
    // engine may still be holding the card.
    (api.getTranscript as Mock).mockResolvedValueOnce(transcript([]));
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
        paths: [],
      },
      status: "awaiting_approval",
    });
    (api.resolveApproval as Mock).mockRejectedValue("ipc failed");
    (api.getTranscript as Mock).mockRejectedValue("log unreadable");

    await useTaskStore.getState().respondToApproval("r1", true, {});

    expect(useTaskStore.getState().pendingApproval?.requestId).toBe("r1");
    expect(useTaskStore.getState().status).toBe("awaiting_approval");
  });

  it("does not resurrect an answered card when only the log read fails", async () => {
    // Eighth round: the respond SUCCEEDED and the run parked on a
    // question; a transient transcript failure afterwards must not
    // restore the consumed approval card as a ghost over the live
    // question, nor force the status back to awaiting_approval.
    (api.getTranscript as Mock).mockResolvedValueOnce(transcript([]));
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
        paths: [],
      },
      status: "awaiting_approval",
    });
    const questions = ask("Which tone?");
    (api.resolveApproval as Mock).mockImplementation(
      async (
        _s: string,
        _r: string,
        _d: unknown,
        onEvent: (e: AgentEvent) => void,
      ) => {
        onEvent({ type: "askUser", callId: "c1", questions });
        return "awaiting_answer";
      },
    );
    (api.getTranscript as Mock).mockRejectedValue("log unreadable");

    await useTaskStore.getState().respondToApproval("r1", true, {});

    expect(useTaskStore.getState().pendingApproval).toBeNull();
    expect(useTaskStore.getState().pendingQuestions).toEqual({
      callId: "c1",
      questions,
    });
    expect(useTaskStore.getState().status).toBe("awaiting_answer");
  });

  it("restores the questions when the answer and the log both fail", async () => {
    // Eighth round: the double-failure protection the approval card got
    // must cover the question card too — an IPC hiccup plus a failed log
    // read otherwise leaves the session idle and cardless while the
    // engine still holds the unanswered question.
    (api.getTranscript as Mock).mockResolvedValueOnce(transcript([]));
    await useTaskStore.getState().open("A");
    const questions = ask("Which tone?");
    const card = { callId: "q1", questions };
    useTaskStore.setState({
      pendingQuestions: card,
      status: "awaiting_answer",
    });
    (api.answerQuestion as Mock).mockRejectedValue("ipc failed");
    (api.getTranscript as Mock).mockRejectedValue("log unreadable");

    await useTaskStore.getState().answer(card, { "Which tone?": "Formal" });

    expect(useTaskStore.getState().pendingQuestions).toEqual({
      callId: "q1",
      questions,
    });
    expect(useTaskStore.getState().status).toBe("awaiting_answer");
  });

  it("offers the reload affordance when parked with no loadable card", async () => {
    // Ninth round (decision 2026-08-12): the answer SUCCEEDED and the run
    // re-parked, but the live event was lost AND the log read failed. The
    // consumed card must not come back (the ghost bug), so the view knows
    // only "parked, card unknown" — needsCardReload must say so, and the
    // reload path (open) restores the real card once the log is readable.
    (api.getTranscript as Mock).mockResolvedValueOnce(transcript([]));
    await useTaskStore.getState().open("A");
    const questions = ask("Which tone?");
    const card = { callId: "q1", questions };
    useTaskStore.setState({
      pendingQuestions: card,
      status: "awaiting_answer",
    });
    // The answer resolves with a parked status but its events were lost,
    // and the follow-up transcript read fails.
    (api.answerQuestion as Mock).mockResolvedValue("awaiting_approval");
    (api.getTranscript as Mock).mockRejectedValue("log unreadable");

    await useTaskStore.getState().answer(card, { "Which tone?": "Formal" });

    const s = useTaskStore.getState();
    expect(s.status).toBe("awaiting_approval");
    expect(s.pendingApproval).toBeNull();
    expect(s.pendingQuestions).toBeNull();
    expect(
      needsCardReload(s.status, s.pendingApproval, s.pendingQuestions),
    ).toBe(true);

    // A loaded card, or a session that is not parked, needs no affordance.
    expect(needsCardReload("idle", null, null)).toBe(false);
    expect(needsCardReload("running", null, null)).toBe(false);
    expect(
      needsCardReload("awaiting_answer", null, { callId: "q1", questions }),
    ).toBe(false);
  });

  it("reload restores the real card once the log is readable", async () => {
    // Tenth round: the affordance's handler itself, success direction —
    // the log has healed and holds the parked request; reloading brings
    // the true card back without resetting the view.
    (api.getTranscript as Mock).mockResolvedValueOnce(transcript([]));
    await useTaskStore.getState().open("A");
    useTaskStore.setState({ status: "awaiting_approval" });
    (api.getTranscript as Mock).mockResolvedValue(
      transcript([
        assistantWithCall("a1", "c1"),
        approvalRequest("r1", "c1", "Write report.md"),
      ]),
    );

    await useTaskStore.getState().reloadCard();

    const s = useTaskStore.getState();
    expect(s.pendingApproval?.requestId).toBe("r1");
    expect(s.status).toBe("awaiting_approval");
    expect(
      needsCardReload(s.status, s.pendingApproval, s.pendingQuestions),
    ).toBe(false);
  });

  it("reload keeps the honest parked notice when the log still fails", async () => {
    // Tenth round: the failure direction — a repeat read failure must NOT
    // erase the parked status; the notice and the affordance stay, so the
    // click can never make the view lie harder than before it.
    (api.getTranscript as Mock).mockResolvedValueOnce(transcript([]));
    await useTaskStore.getState().open("A");
    useTaskStore.setState({ status: "awaiting_answer" });
    (api.getTranscript as Mock).mockRejectedValue("log unreadable");

    await useTaskStore.getState().reloadCard();

    const s = useTaskStore.getState();
    expect(s.status).toBe("awaiting_answer");
    expect(s.error).toContain("log unreadable");
    expect(
      needsCardReload(s.status, s.pendingApproval, s.pendingQuestions),
    ).toBe(true);
  });

  it("drops a submit aimed at questions that are no longer open", async () => {
    // Ninth round: an answer names the questions it addresses — the same
    // rule approvals have carried since the sixth round. A submit bound
    // to a superseded question card must not reach the engine as the
    // answer to the replacement.
    (api.getTranscript as Mock).mockResolvedValue(transcript([]));
    await useTaskStore.getState().open("A");
    const staleCard = { callId: "q1", questions: ask("Which tone?") };
    const questions = ask("Delete which folder?");
    useTaskStore.setState({
      pendingQuestions: { callId: "q2", questions },
      status: "awaiting_answer",
    });

    await useTaskStore
      .getState()
      .answer(staleCard, { "Which tone?": "Formal" });

    expect(api.answerQuestion).not.toHaveBeenCalled();
    expect(useTaskStore.getState().pendingQuestions?.callId).toBe("q2");
  });

  it("accepts a submit for a rebuilt but identical question card", async () => {
    // Twelfth round: settle() rebuilds the pendingQuestions object after
    // every driving command, so the render-bound card and the store's
    // card are routinely different OBJECTS with identical content. The
    // engine's identity rule accepts byte-identical sets; a reference
    // comparison made the frontend stricter than the rule it enforces,
    // silently swallowing the submit — a dead Submit click.
    (api.getTranscript as Mock).mockResolvedValue(transcript([]));
    await useTaskStore.getState().open("A");
    // The card the user rendered…
    const sawCard = { callId: "q1", questions: ask("Which tone?") };
    // …and the store's REBUILT copy: identical content, new object.
    useTaskStore.setState({
      pendingQuestions: { callId: "q1", questions: ask("Which tone?") },
      status: "awaiting_answer",
    });
    (api.answerQuestion as Mock).mockResolvedValue("idle");

    await useTaskStore.getState().answer(sawCard, { "Which tone?": "First" });

    expect(api.answerQuestion).toHaveBeenCalledWith(
      "A",
      "q1",
      sawCard.questions,
      { "Which tone?": "First" },
      expect.any(Function),
    );
  });

  it("drops a raced submit even when the swapped-in card reuses the id", async () => {
    // Eleventh round: models reuse call ids, so an id-only comparison let
    // a submit racing a card swap attest the REPLACEMENT's questions to
    // the engine as "what the user saw". The identity is the render-bound
    // card object itself; anything else is stale.
    (api.getTranscript as Mock).mockResolvedValue(transcript([]));
    await useTaskStore.getState().open("A");
    // The card the user rendered and answered…
    const sawCard = { callId: "q1", questions: ask("Which tone?") };
    // …and the replacement that swapped in under the SAME call id.
    useTaskStore.setState({
      pendingQuestions: {
        callId: "q1",
        questions: ask("Delete which folder?"),
      },
      status: "awaiting_answer",
    });

    await useTaskStore.getState().answer(sawCard, { "Which tone?": "Formal" });

    expect(api.answerQuestion).not.toHaveBeenCalled();
    expect(
      useTaskStore.getState().pendingQuestions?.questions.questions[0].question,
    ).toBe("Delete which folder?");
  });

  it.each([
    ["header", { header: "Target" }],
    [
      "options",
      {
        options: [
          { label: "Third", description: "three" },
          { label: "Fourth", description: "four" },
        ],
      },
    ],
    ["multi_select", { multi_select: true }],
  ])(
    "drops a raced submit when the swapped-in card differs only in %s",
    async (_field, overrides) => {
      // Twelfth round consolidated four fixtures into one, which left
      // every card in this file agreeing on header, options and
      // multi_select — so three of the four fields sameQuestionCard reads
      // had no coverage at all and could be deleted with the suite green.
      // That gap is how the multi_select defect below survived a round
      // (thirteenth).
      (api.getTranscript as Mock).mockResolvedValue(transcript([]));
      await useTaskStore.getState().open("A");
      const sawCard = { callId: "q1", questions: ask("Which tone?") };
      useTaskStore.setState({
        pendingQuestions: {
          callId: "q1",
          questions: ask("Which tone?", overrides),
        },
        status: "awaiting_answer",
      });

      await useTaskStore.getState().answer(sawCard, { "Which tone?": "First" });

      expect(api.answerQuestion).not.toHaveBeenCalled();
    },
  );

  it("accepts a submit for a card the log rebuilt without the optional flag", async () => {
    // Reviewer reproduction (2026-08-12, thirteenth round): `multi_select`
    // is optional in the ask_user schema, so a model that omits it leaves
    // the LOG-derived card holding undefined where the live event holds
    // false. Comparing them strictly made the frontend stricter than the
    // engine's own rule (serde defaults the field), so the submit was
    // dropped in silence — the card stayed on screen, nothing was sent,
    // and the run stayed parked with a dead Submit button.
    const asked = {
      t: "assistant" as const,
      id: "a1",
      ts: 1,
      content: null,
      tool_calls: [
        {
          id: "q1",
          name: "ask_user",
          // Exactly what a model writes when it omits the optional flag.
          arguments: {
            questions: [
              {
                question: "Which tone?",
                header: "Choice",
                options: [
                  { label: "First", description: "one" },
                  { label: "Second", description: "two" },
                ],
              },
            ],
          },
        },
      ],
    };
    (api.getTranscript as Mock).mockResolvedValue(transcript([asked]));
    await useTaskStore.getState().open("A");
    expect(useTaskStore.getState().status).toBe("awaiting_answer");
    (api.answerQuestion as Mock).mockResolvedValue("idle");

    // The user submits the card as rendered from the store.
    const rendered = useTaskStore.getState().pendingQuestions!;
    await useTaskStore.getState().answer(rendered, { "Which tone?": "First" });

    expect(api.answerQuestion).toHaveBeenCalled();
    // And what is attested to the engine carries the resolved default, so
    // the engine's own equality check accepts it too.
    expect(
      (api.answerQuestion as Mock).mock.calls[0][2].questions[0].multi_select,
    ).toBe(false);
  });

  it("says so when the engine reports a state it does not recognize", async () => {
    // Fifteenth round: rendering an unknown status as parked strands the
    // session with a card that can never load; rendering it as idle makes
    // a run that is still waiting look finished. Consecutive rounds
    // shipped both. Neither guess is right — surface it.
    (api.getTranscript as Mock).mockResolvedValue(transcript([]));
    await useTaskStore.getState().open("A");
    (api.getTranscript as Mock).mockRejectedValue(new Error("no log"));
    (api.runTurn as Mock).mockResolvedValue("awaiting_grant");

    await useTaskStore.getState().send("go");

    expect(useTaskStore.getState().error).toBe(UNKNOWN_STATUS);
    expect(useTaskStore.getState().status).toBe("idle");
  });

  it("says so when an unrecognized status arrives as a live event", async () => {
    // The common path: the engine streams its state during a run. This is
    // one of only two places an engine-supplied status is written to the
    // store straight through, and it was the one the first version of
    // this fix missed.
    (api.getTranscript as Mock).mockResolvedValue(transcript([]));
    await useTaskStore.getState().open("A");

    let emit: (event: AgentEvent) => void = () => {};
    const run = deferred<string>();
    (api.sendMessage as Mock).mockResolvedValue(fresh());
    (api.runTurn as Mock).mockImplementation((_id: string, onEvent) => {
      emit = onEvent;
      return run.promise;
    });
    const sending = useTaskStore.getState().send("go");
    await vi.waitFor(() => expect(api.runTurn).toHaveBeenCalled());

    emit({
      type: "taskState",
      state: "awaiting_grant" as unknown as SessionStatus,
    } as unknown as AgentEvent);

    expect(useTaskStore.getState().error).toBe(UNKNOWN_STATUS);
    expect(useTaskStore.getState().status).toBe("idle");
    run.resolve("idle");
    await sending;
  });

  it("clears the unrecognized-state notice once a known state arrives", async () => {
    // Sixteenth round: the notice was set but never cleared, so one
    // unknown status left a healthy session looking broken for the rest
    // of the view — through successful turns, approvals and refreshes.
    (api.getTranscript as Mock).mockResolvedValue(transcript([]));
    await useTaskStore.getState().open("A");

    let emit: (event: AgentEvent) => void = () => {};
    const run = deferred<string>();
    (api.sendMessage as Mock).mockResolvedValue(fresh());
    (api.runTurn as Mock).mockImplementation((_id: string, onEvent) => {
      emit = onEvent;
      return run.promise;
    });
    const sending = useTaskStore.getState().send("go");
    await vi.waitFor(() => expect(api.runTurn).toHaveBeenCalled());

    emit({
      type: "taskState",
      state: "awaiting_grant" as unknown as SessionStatus,
    } as unknown as AgentEvent);
    expect(useTaskStore.getState().error).toBe(UNKNOWN_STATUS);

    emit({ type: "taskState", state: "running" });
    expect(useTaskStore.getState().error).toBeNull();
    run.resolve("idle");
    await sending;
  });

  it("keeps a real error when a known state arrives", async () => {
    // The clearing is scoped to the notice: an error the user still needs
    // must survive the next status event.
    (api.getTranscript as Mock).mockResolvedValue(transcript([]));
    await useTaskStore.getState().open("A");

    let emit: (event: AgentEvent) => void = () => {};
    const run = deferred<string>();
    (api.sendMessage as Mock).mockResolvedValue(fresh());
    (api.runTurn as Mock).mockImplementation((_id: string, onEvent) => {
      emit = onEvent;
      return run.promise;
    });
    const sending = useTaskStore.getState().send("go");
    await vi.waitFor(() => expect(api.runTurn).toHaveBeenCalled());

    emit({ type: "error", message: "the disk is full", recoverable: true });
    emit({ type: "taskState", state: "running" });
    expect(useTaskStore.getState().error).toBe("the disk is full");
    run.resolve("idle");
    await sending;
  });

  it("treats a status it does not recognize as not parked", () => {
    // Fourteenth round: the exhaustive switch added for the compile-time
    // check returned `unhandled` at runtime — the status STRING, which is
    // truthy. An engine newer than the bundle (a dev run against a rebuilt
    // core) then rendered as permanently parked, with a reload affordance
    // that could never produce a card. The compile check is the point; the
    // runtime answer for an unknown status is "not parked".
    const unknown = "awaiting_grant" as unknown as SessionStatus;
    expect(isParkedStatus(unknown)).toBe(false);
    expect(needsCardReload(unknown, null, null)).toBe(false);
  });

  it("drops a click aimed at a card that is no longer open", async () => {
    // Sixth round: a decision names the card it answers. A respond bound
    // to a superseded card must not reach the engine as an answer to the
    // replacement.
    (api.getTranscript as Mock).mockResolvedValue(transcript([]));
    await useTaskStore.getState().open("A");
    useTaskStore.setState({
      pendingApproval: {
        requestId: "r2",
        callId: "c1",
        tool: "write_file",
        tier: "write",
        summary: "Write report.md",
        args: null,
        destructive: false,
        canRemember: false,
        paths: [],
      },
      status: "awaiting_approval",
    });

    await useTaskStore.getState().respondToApproval("r1", true, {});

    expect(api.resolveApproval).not.toHaveBeenCalled();
    expect(useTaskStore.getState().pendingApproval?.requestId).toBe("r2");
  });

  it("drops the optimistic bubble and rethrows when the send is rejected", async () => {
    (api.getTranscript as Mock).mockResolvedValue(transcript([]));
    await useTaskStore.getState().open("A");
    (api.sendMessage as Mock).mockRejectedValue("No model is configured yet.");

    await expect(useTaskStore.getState().send("hello")).rejects.toBeTruthy();

    const state = useTaskStore.getState();
    expect(state.items).toEqual([]);
    expect(state.error).toContain("No model is configured");
    expect(api.runTurn).not.toHaveBeenCalled();
  });

  it("recovers when the transcript re-read fails mid-run", async () => {
    (api.getTranscript as Mock).mockResolvedValueOnce(transcript([]));
    await useTaskStore.getState().open("A");

    (api.sendMessage as Mock).mockResolvedValue(fresh());
    (api.runTurn as Mock).mockResolvedValue("idle");
    // The session is deleted while the run finishes.
    (api.getTranscript as Mock).mockRejectedValue("session not found");

    await useTaskStore.getState().send("hello");

    // The view must settle rather than freezing on "Working…".
    expect(useTaskStore.getState().status).toBe("idle");
    expect(useTaskStore.getState().streaming).toBe("");
  });
});

describe("answeredThrough", () => {
  const items = [
    { key: "u1", kind: "user" as const, text: "a" },
    {
      key: "u2",
      kind: "user" as const,
      text: "b",
      queued: true,
      pending: true,
    },
    {
      key: "u3",
      kind: "user" as const,
      text: "c",
      queued: true,
      pending: true,
    },
  ];
  it("takes every pending item up to the one named", () => {
    const next = answeredThrough(items, "u2");
    expect(next.map((i) => i.pending)).toEqual([undefined, false, true]);
  });
  it("takes nothing for a marker it cannot find, and returns the same list", () => {
    expect(answeredThrough(items, "u9")).toBe(items);
    expect(answeredThrough(items, null)).toBe(items);
  });
});

describe("the details rail", () => {
  const plan = {
    steps: [
      { title: "Read the folder", status: "active" },
      { title: "Write the summary", status: "pending" },
    ],
    note: "starting",
  };
  const planStep = (
    id: string,
    callId: string,
    text: string | null = null,
  ): SessionEntry => ({
    t: "assistant",
    id,
    ts: 2,
    content: text,
    tool_calls: [{ id: callId, name: "update_plan", arguments: plan }],
    model: "m",
    interrupted: false,
  });

  it("keeps plan calls out of the action rows, and a step made of one alone off the transcript", () => {
    const items = toItems(
      [
        { t: "user", id: "u1", ts: 1, content: "go", queued: false },
        planStep("a1", "p1"),
        toolResult("p1", "update_plan"),
        {
          t: "assistant",
          id: "a2",
          ts: 3,
          content: "Reading.",
          tool_calls: [
            { id: "c1", name: "read_file", arguments: { path: "/g/a.txt" } },
            { id: "p2", name: "update_plan", arguments: plan },
          ],
          model: "m",
          interrupted: false,
        },
        toolResult("c1", "read_file"),
        toolResult("p2", "update_plan"),
      ],
      {},
    );
    expect(items.map((i) => i.key)).toEqual(["u1", "a2"]);
    expect(items[1].actions?.map((a) => a.callId)).toEqual(["c1"]);
  });

  it("keeps the row of a plan call the engine refused, with its note", () => {
    const items = toItems(
      [
        { t: "user", id: "u1", ts: 1, content: "go", queued: false },
        planStep("a1", "p1", "Planning."),
        toolResult("p1", "update_plan", "error", {
          error: {
            type: "invalid_arguments",
            message: "update_plan requires 2-10 steps",
          },
        }),
      ],
      {},
    );
    expect(
      items[1].actions?.map((a) => [a.callId, a.summary, a.status, a.note]),
    ).toEqual([
      ["p1", PLAN_ROW_LABEL, "error", "the model's request was malformed"],
    ]);
  });

  it("a reply whose only call was an accepted plan update is a completed reply, and a refused one is an action turn", () => {
    const items = toItems(
      [
        { t: "user", id: "u1", ts: 1, content: "go", queued: false },
        planStep("a1", "p1", "Here is my plan."),
        toolResult("p1", "update_plan"),
        { t: "user", id: "u2", ts: 3, content: "thanks", queued: false },
        {
          t: "assistant",
          id: "a2",
          ts: 4,
          content: "Done.",
          tool_calls: [],
          model: "m",
          interrupted: false,
        },
      ],
      {},
    );
    expect(items[1]).toMatchObject({ key: "a1", text: "Here is my plan." });
    expect(items[1].actions).toBeUndefined();
    expect(isBranchPoint(items[1])).toBe(true);
    expect(isBranchPoint(items[3])).toBe(true);

    const refused = toItems(
      [
        { t: "user", id: "u1", ts: 1, content: "go", queued: false },
        planStep("a1", "p1", "Planning."),
        toolResult("p1", "update_plan", "error", {
          error: {
            type: "invalid_arguments",
            message: "update_plan requires 2-10 steps",
          },
        }),
      ],
      {},
    );
    expect(refused[1].actions).toHaveLength(1);
    expect(isBranchPoint(refused[1])).toBe(false);

    const unresolved = toItems(
      [
        { t: "user", id: "u1", ts: 1, content: "go", queued: false },
        planStep("a1", "p1", "Here is my plan."),
      ],
      {},
    );
    expect(unresolved[1].actions?.map((a) => [a.summary, a.status])).toEqual([
      [PLAN_ROW_LABEL, undefined],
    ]);
    expect(unresolved[1].unsettled).toBe(true);
    expect(isBranchPoint(unresolved[1])).toBe(false);
  });

  it("shows the plan live, keeps it over a read that predates its result, and reads it back on reopen", async () => {
    (api.getTranscript as Mock).mockResolvedValue(transcript([]));
    await useTaskStore.getState().open("A");
    let emit: (event: AgentEvent) => void = () => {};
    const run = deferred<string>();
    (api.sendMessage as Mock).mockResolvedValue(fresh());
    (api.runTurn as Mock).mockImplementation((_id: string, onEvent) => {
      emit = onEvent;
      return run.promise;
    });
    const sending = useTaskStore.getState().send("plan it");
    await vi.waitFor(() => expect(api.runTurn).toHaveBeenCalled());
    expect(useTaskStore.getState().plan).toBeNull();

    emit({ type: "progress", steps: plan.steps as never, note: "starting" });
    expect(useTaskStore.getState().plan).toEqual(plan);

    const user: SessionEntry = {
      t: "user",
      id: "u1",
      ts: 1,
      content: "plan it",
      queued: false,
    };
    (api.getTranscript as Mock).mockResolvedValue(
      transcript([user, planStep("a1", "p1")]),
    );
    await useTaskStore.getState().reloadCard();
    expect(useTaskStore.getState().plan).toEqual(plan);

    (api.getTranscript as Mock).mockResolvedValue(
      transcript([user, planStep("a1", "p1"), toolResult("p1", "update_plan")]),
    );
    run.resolve("idle");
    await sending;
    expect(useTaskStore.getState().plan).toEqual(plan);

    useTaskStore.getState().clear();
    expect(useTaskStore.getState().plan).toBeNull();
    await useTaskStore.getState().open("A");
    expect(useTaskStore.getState().plan).toEqual(plan);
  });

  it("shows the engine's changed list as announced, and the read's list when the read is at least as new", async () => {
    (api.getTranscript as Mock).mockResolvedValue(transcript([]));
    await useTaskStore.getState().open("A");
    let emit: (event: AgentEvent) => void = () => {};
    const run = deferred<string>();
    (api.sendMessage as Mock).mockResolvedValue(fresh());
    (api.runTurn as Mock).mockImplementation((_id: string, onEvent) => {
      emit = onEvent;
      return run.promise;
    });
    const sending = useTaskStore.getState().send("write");
    await vi.waitFor(() => expect(api.runTurn).toHaveBeenCalled());

    emit({ type: "fileChanged", changed: ["/g/notes.md"], version: 1 });
    emit({
      type: "fileChanged",
      changed: ["/g/notes.md", "/g/draft.md"],
      version: 2,
    });
    emit({
      type: "fileChanged",
      changed: ["/g/renamed.md", "/g/draft.md"],
      version: 3,
    });
    expect(useTaskStore.getState().changed).toEqual([
      "/g/renamed.md",
      "/g/draft.md",
    ]);

    (api.getTranscript as Mock).mockResolvedValue(
      transcript(
        [{ t: "user", id: "u1", ts: 1, content: "write", queued: false }],
        {},
        ["/g/renamed.md", "/g/draft.md"],
        3,
      ),
    );
    run.resolve("idle");
    await sending;
    expect(useTaskStore.getState().changed).toEqual([
      "/g/renamed.md",
      "/g/draft.md",
    ]);

    useTaskStore.getState().clear();
    expect(useTaskStore.getState().changed).toEqual([]);
    await useTaskStore.getState().open("A");
    expect(useTaskStore.getState().changed).toEqual([
      "/g/renamed.md",
      "/g/draft.md",
    ]);
  });

  it("never lets a read that snapshotted the log before an announcement undo it", async () => {
    (api.getTranscript as Mock).mockResolvedValue(transcript([]));
    await useTaskStore.getState().open("A");
    let emit: (event: AgentEvent) => void = () => {};
    const run = deferred<string>();
    (api.sendMessage as Mock).mockResolvedValue(fresh());
    (api.runTurn as Mock).mockImplementation((_id: string, onEvent) => {
      emit = onEvent;
      return run.promise;
    });
    const sending = useTaskStore.getState().send("go");
    await vi.waitFor(() => expect(api.runTurn).toHaveBeenCalled());
    emit({ type: "fileChanged", changed: ["/g/early.md"], version: 1 });

    const read = deferred<Transcript>();
    (api.getTranscript as Mock).mockReturnValueOnce(read.promise);
    const reloading = useTaskStore.getState().reloadCard();
    emit({
      type: "fileChanged",
      changed: ["/g/early.md", "/g/final.md"],
      version: 3,
    });
    read.resolve(
      transcript(
        [{ t: "user", id: "u1", ts: 1, content: "go", queued: false }],
        {},
        ["/g/early.md"],
        1,
      ),
    );
    await reloading;
    expect(
      useTaskStore.getState().changed,
      "the read's list is older than the announcement it raced",
    ).toEqual(["/g/early.md", "/g/final.md"]);

    (api.getTranscript as Mock).mockResolvedValue(
      transcript(
        [{ t: "user", id: "u1", ts: 1, content: "go", queued: false }],
        {},
        ["/g/early.md", "/g/final.md"],
        3,
      ),
    );
    run.resolve("idle");
    await sending;
    expect(useTaskStore.getState().changed).toEqual([
      "/g/early.md",
      "/g/final.md",
    ]);
  });

  it("shows a working task's plan from its record when reopened mid-run, and the changed files from the read", async () => {
    (api.getTranscript as Mock).mockResolvedValue(transcript([]));
    await useTaskStore.getState().open("A");
    let emit: (event: AgentEvent) => void = () => {};
    const run = deferred<string>();
    (api.sendMessage as Mock).mockResolvedValue(fresh());
    (api.runTurn as Mock).mockImplementation((_id: string, onEvent) => {
      emit = onEvent;
      return run.promise;
    });
    const sending = useTaskStore.getState().send("go");
    await vi.waitFor(() => expect(api.runTurn).toHaveBeenCalled());
    emit({ type: "progress", steps: plan.steps as never, note: "starting" });
    emit({ type: "fileChanged", changed: ["/g/notes.md"], version: 1 });

    await useTaskStore.getState().open("B");
    expect(useTaskStore.getState().plan).toBeNull();
    expect(useTaskStore.getState().changed).toEqual([]);

    (api.getTranscript as Mock).mockResolvedValue(
      transcript(
        [{ t: "user", id: "u1", ts: 1, content: "go", queued: false }],
        {},
        ["/g/notes.md"],
        1,
      ),
    );
    await useTaskStore.getState().open("A");
    expect(useTaskStore.getState().plan).toEqual(plan);
    expect(useTaskStore.getState().changed).toEqual(["/g/notes.md"]);
    emit({ type: "fileChanged", changed: ["/g/renamed.md"], version: 2 });
    expect(useTaskStore.getState().changed).toEqual(["/g/renamed.md"]);
    run.resolve("idle");
    await sending;
  });
});

describe("a reply's file cards", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    forgetRunsForTests();
    useTaskStore.getState().clear();
  });

  it("come from the log read, stay through later reads, and leave with the task", async () => {
    const reply = {
      t: "assistant",
      id: "r1",
      ts: 2,
      content: "Both files are ready.",
      tool_calls: [],
      model: "m",
    };
    const plan = {
      path: "/g/plan.md",
      opens: true,
      kind: "Markdown text",
      earlier: false,
    };
    const script = {
      path: "/g/run.sh",
      opens: false,
      kind: "SH file",
      earlier: true,
    };
    (api.getTranscript as Mock).mockResolvedValue(
      transcript([reply], {}, ["/g/plan.md"], 1, { r1: [plan] }),
    );
    await useTaskStore.getState().open("A");
    expect(useTaskStore.getState().files).toEqual({ r1: [plan] });

    (api.getTranscript as Mock).mockResolvedValue(
      transcript([reply], {}, ["/g/plan.md"], 2, { r1: [plan], r2: [script] }),
    );
    await useTaskStore.getState().reloadCard();
    expect(useTaskStore.getState().files).toEqual({ r1: [plan], r2: [script] });

    (api.getTranscript as Mock).mockResolvedValue(transcript([]));
    await useTaskStore.getState().open("B");
    expect(useTaskStore.getState().files).toEqual({});
  });

  it("show under a reply that closed its turn without words", () => {
    const silent = {
      t: "assistant",
      id: "r1",
      ts: 2,
      tool_calls: [],
      model: "m",
    } as unknown as SessionEntry;
    expect(toItems([silent])).toEqual([]);
    const card = {
      path: "/g/plan.docx",
      opens: true,
      kind: "Word document",
      earlier: false,
    };
    const items = toItems([silent], {}, { r1: [card] });
    expect(items.map((i) => [i.key, i.kind, i.text])).toEqual([
      ["r1", "assistant", ""],
    ]);
  });
});

describe("a refused send", () => {
  it("keeps the last run's receipt and drops the bubble", async () => {
    (api.getTranscript as Mock).mockResolvedValue(transcript([]));
    await useTaskStore.getState().open("A");
    useTaskStore.setState({ lastRun: { durationMs: 120000, actionCount: 5 } });
    let refuse!: (reason: string) => void;
    (api.sendMessage as Mock).mockImplementation(
      () => new Promise((_, reject) => (refuse = reject)),
    );

    const sending = useTaskStore.getState().send("follow-up");
    // No old receipt under the new bubble while the send is in flight.
    expect(useTaskStore.getState().lastRun).toBeNull();
    refuse(
      "This task has no model. Choose one from the model menu below the message box.",
    );
    await expect(sending).rejects.toBeDefined();

    const s = useTaskStore.getState();
    expect(s.lastRun).toEqual({ durationMs: 120000, actionCount: 5 });
    expect(s.items.some((i) => i.kind === "user")).toBe(false);
    expect(s.error).toContain("This task has no model");
    expect(api.runTurn).not.toHaveBeenCalled();
  });
});
