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
import { UPDATE_PLAN, planFromLog, type Plan } from "@/lib/railState";
import type {
  CardFile,
  AgentEvent,
  AskUserArgs,
  PendingApproval,
  SentMessage,
  SessionEntry,
  SessionStatus,
  Transcript,
} from "@/ipc/types";

/** The interaction tool the loop intercepts; mirrors ASK_USER_TOOL in Rust. */
const ASK_USER = "ask_user";

/** What a plan call's row says while the engine has not yet answered it,
    or refused it: the rail's checklist takes over once it is accepted. */
export const PLAN_ROW_LABEL = "Updating the plan";

/** A row with no wording from the engine, which words every call it logged:
    a tool's own name never reaches the screen. */
const UNLABELLED_ROW = "An action";

/**
 * Accept an ask_user payload only if `AskUserArgs::parse` in the engine
 * would: 1-4 questions with text, a header of at most 12 characters, and
 * 2-4 options whose labels and descriptions are strings. Rebuilding a card
 * from the log skips that gate, so the same rules apply here — and no
 * stricter ones, or a payload the engine parked on is discarded on reload
 * while the backend still waits for its answer.
 */
function validQuestions(args: unknown): AskUserArgs | null {
  const questions = (args as AskUserArgs | null)?.questions;
  if (
    !Array.isArray(questions) ||
    questions.length < 1 ||
    questions.length > 4
  ) {
    return null;
  }
  const ok = questions.every(
    (q) =>
      typeof q?.question === "string" &&
      q.question.trim() !== "" &&
      typeof q.header === "string" &&
      [...q.header].length <= 12 &&
      Array.isArray(q.options) &&
      q.options.length >= 2 &&
      q.options.length <= 4 &&
      q.options.every(
        (o) =>
          typeof o?.label === "string" && typeof o?.description === "string",
      ),
  );
  if (!ok) return null;
  // `multi_select` is optional in the ask_user schema and defaults to false
  // in the engine, so a model that omits it produces a LOG-derived card
  // holding `undefined` where the live event (serialized from the parsed
  // Rust struct) holds `false`. Left un-normalized, the two renderings of
  // one question set compare unequal and answer() silently drops the
  // user's submit — a dead Submit click (thirteenth round). Normalizing
  // here, in the one funnel every log-derived card passes through, keeps
  // the comparison honest without making it looser.
  return {
    questions: questions.map((q) => ({
      ...q,
      multi_select: Boolean(q.multi_select),
    })),
  };
}

/**
 * A parked question set. The whole CONTENT is the identity an answer
 * must name — TaskView binds the card at render time, and answer()
 * compares call id plus the full displayed content, because models
 * reuse call ids and a swapped-in card can wear the same id (eleventh
 * round). The engine independently checks the attested questions
 * against its parked call.
 */
export interface PendingQuestions {
  callId: string;
  questions: AskUserArgs;
}

/**
 * The engine's question identity, mirrored exactly: same call id AND
 * byte-identical displayed content. NOT object reference — settle()
 * rebuilds the pendingQuestions object after every driving command, so
 * a reference comparison made the frontend stricter than the rule it
 * enforces and silently swallowed a submit that raced the rebuild of an
 * identical card (twelfth round: a dead Submit click).
 */
function sameQuestionCard(a: PendingQuestions, b: PendingQuestions): boolean {
  if (a.callId !== b.callId) return false;
  const qa = a.questions.questions;
  const qb = b.questions.questions;
  if (qa.length !== qb.length) return false;
  return qa.every((q, i) => {
    const p = qb[i];
    return (
      q.question === p.question &&
      q.header === p.header &&
      q.multi_select === p.multi_select &&
      q.options.length === p.options.length &&
      q.options.every(
        (o, j) =>
          o.label === p.options[j].label &&
          o.description === p.options[j].description,
      )
    );
  });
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
    /** A question card's questions, each with the answer the user gave. */
    answers?: { question: string; answer: string }[];
    /** The user skipped a question card. */
    skipped?: boolean;
  }[];
  interrupted?: boolean;
  /** The provider stopped this step at the model's length limit. */
  cutShort?: boolean;
  /** A call of this step has no result in the log — the engine's own
      reason to refuse a branch here (a card still waiting ahead of it, a
      crash before the result landed). */
  unsettled?: boolean;
  /** The model this step's request went to, as the log records it. */
  model?: string;
  /** The model's reasoning behind this step, kept behind a disclosure. */
  thinking?: string;
  thinkingMs?: number;
  /** A user message logged while the run worked: not a new turn. */
  queued?: boolean;
  /** Queued and not yet with the model: no request has held it — by the
      log's `answers_through` markers, or the live turn-start marker. */
  pending?: boolean;
}

interface TaskStore {
  sessionId: string | null;
  status: SessionStatus;
  items: TranscriptItem[];
  /** Text arriving from the model right now (not yet in the log). */
  streaming: string;
  /** The live step is reasoning and has shown nothing yet. */
  thinking: boolean;
  liveActions: { callId: string; summary: string; status?: string }[];
  lastRun: { durationMs: number; actionCount: number } | null;
  /** Set while the run is parked waiting on the user. */
  pendingApproval: PendingApproval | null;
  pendingQuestions: PendingQuestions | null;
  /** The log holds an open interaction the view cannot draw a card for
      — the engine's `waiting` with no card rebuilt: an approved action
      the app was closed during (the log cannot say whether it ran, and
      the engine decides on resume whether to re-run or ask again), a
      denial whose result never landed, a question the view cannot
      parse. A message sent now queues behind it, so the view offers
      Continue, which drives, and the composer queues. Set by every log
      read and cleared by a read that finds otherwise, or by a completed
      drive whose read failed (its status word stands); a refused drive
      leaves it, having consumed nothing. */
  interrupted: boolean;
  error: string | null;
  /** The model's plan for this task, as the last accepted plan call
      left it — live from the engine, or read back from the log. */
  plan: Plan | null;
  /** The files this task has changed, first touched first, as the
      engine keeps the list: the newer of the log's read and the engine's
      announcement, by the count of tool results that produced it. */
  changed: string[];
  changedVersion: number;
  /** Finished reply's entry id → the files its turn left changed, as the
      engine reads them from the log: the reply's file cards. A reply's
      list never changes, so reads only add to this. */
  files: Record<string, CardFile[]>;

  open: (sessionId: string) => Promise<void>;
  /** Clear the view — used when the open session is deleted. */
  clear: () => void;
  /** Drop what a deleted task's run left behind (its ending). */
  forget: (sessionId: string) => void;
  send: (content: string) => Promise<void>;
  /** `requestId` is the card the user saw — bound at render time, so a
      click racing a card swap is rejected instead of answering the new
      card blind. */
  respondToApproval: (
    requestId: string,
    approved: boolean,
    options?: { message?: string; remember?: boolean },
  ) => Promise<void>;
  /** `saw` is the question card the user saw — the WHOLE card, bound at
      render time: the callId alone cannot name a card because models
      reuse call ids, and reading the questions back out of the store at
      submit time would attest whatever card had swapped in meanwhile
      (eleventh round). Same rule as `respondToApproval`'s requestId,
      one level deeper. */
  answer: (
    saw: PendingQuestions,
    answers: Record<string, string> | null,
  ) => Promise<void>;
  /** The reload affordance's handler: re-read the log WITHOUT resetting
      the view, so a repeat failure keeps the honest parked notice on
      screen instead of leaving the session looking idle. */
  reloadCard: () => Promise<void>;
  /** The interrupted affordance's handler: drive, so the engine picks up
      the approved action it was carrying out. */
  continueRun: () => Promise<void>;
  stop: () => Promise<void>;
}

/** Whether a frame flush is already queued. A flag, not the frame id:
    with a synchronous requestAnimationFrame (the tests' stub) the
    callback nulled the handle BEFORE the id was assigned over it, and
    the stale id then swallowed every later flush. */
let flushScheduled = false;
/** Bumped on every open() so stale async work can identify itself. */
let openToken = 0;

/**
 * What a run in flight has built up so far, by session. A run outlives
 * the view that started it — going home or to another task must not stop
 * it — so its events keep this record whether or not a view is watching,
 * and open() restores it: a reopened working task shows its streaming
 * text, its live action rows, and the stop button, instead of an idle
 * composer over a run the backend then refuses to double ("This task is
 * already working" — live run, 2026-08-27). The record is the ONLY text
 * buffer: the frame flush paints the current session's record, so a
 * frame queued under one task never carries another's bytes (fix-round
 * review). Removed by the drive that made it when its command returns.
 */
interface LiveRun {
  /** Every delta since the run began. Never cut: what the log already
      shows is a lookup against `steps`, made afresh on every read. */
  text: string;
  /** How much of `text` the last log read already showed. */
  persisted: number;
  /** The current step announced reasoning and no prose has followed. */
  thinking: boolean;
  actions: TaskStore["liveActions"];
  /** The engine's own account of what it has persisted: at each
      `stepPersisted`, the entry id and where the record stood — the text
      length, and how many actions had started (a step's calls dispatch
      after it is persisted, so they follow its marker). */
  steps: { entryId: string; textEnd: number; actionsStart: number }[];
  /** Running, or the parked status the engine last announced. */
  status: SessionStatus;
  /** The newest user message the run's current request holds, from its
      turn-start event: a queued message at or before it is with the
      model, whatever the log's markers say until the step lands. */
  answersThrough: string | null;
  /** The plan the engine announced during this run, if any. */
  plan: Plan | null;
  /** The drive that made this record; only it removes it. */
  owner: object;
}
const liveRuns = new Map<string, LiveRun>();

/**
 * The drive in flight for each session: settles when it is entirely over
 * — the command returned AND its own transcript read applied. Every
 * drive waits on the one before it, and a card is cleared only after
 * that wait, so drives never overlap: no late settle can land on a newer
 * run's rows or redraw a card the user just answered, and no second
 * drive can share or overwrite the first's record (queueing unit
 * reviews: the backend releases its claim before its reply lands, so a
 * send in that window is fresh while the previous drive is still
 * returning). Settled by the drive whatever happened, so a task deleted
 * mid-run never leaves a waiter hanging.
 */
const driving = new Map<string, Promise<void>>();

/** Wait until no drive is in flight for the session. */
async function afterDrives(sessionId: string): Promise<void> {
  let prior = driving.get(sessionId);
  while (prior) {
    await prior;
    prior = driving.get(sessionId);
  }
}

/**
 * The engine says the log holds an open interaction, and this read drew
 * no card for it: the state the view offers Continue for. One rule for
 * every card the log cannot rebuild — an approved action the app was
 * closed during, a denial whose result never landed, a question the
 * view cannot parse — sourced from the engine's own reading rather than
 * re-derived here (seventh-round review: the view's own derivation
 * named only one of the three and called a denial an approval).
 */
export function interruptedFrom(
  waiting: boolean,
  fromLog: {
    pendingApproval: PendingApproval | null;
    pendingQuestions: PendingQuestions | null;
  },
): boolean {
  return waiting && !fromLog.pendingApproval && !fromLog.pendingQuestions;
}

/**
 * A log read's items, plus the user messages on screen that the read
 * does not hold. The log only grows, so a message whose entry id the
 * snapshot lacks was appended after the read — sent while it was in
 * flight — and an optimistic bubble still under its local key is
 * awaiting its reply; both stay, in their order, rather than vanish
 * until the next read (third-round review).
 */
export function withNewerThan(
  fromLog: TranscriptItem[],
  onScreen: readonly TranscriptItem[],
): TranscriptItem[] {
  const known = new Set(fromLog.map((i) => i.key));
  const newer = onScreen.filter((i) => i.kind === "user" && !known.has(i.key));
  return newer.length ? [...fromLog, ...newer] : fromLog;
}

/**
 * Mark the queued items a request has taken as no longer pending: every
 * item up to and including the one the marker names. A marker naming an
 * item the list does not hold marks nothing — never a guess by position.
 */
export function answeredThrough(
  items: TranscriptItem[],
  through: string | null,
): TranscriptItem[] {
  if (!through) return items;
  const at = items.findIndex((i) => i.key === through);
  if (at < 0) return items;
  let changed = false;
  const next = items.map((i, index) => {
    if (index <= at && i.pending) {
      changed = true;
      return { ...i, pending: false };
    }
    return i;
  });
  return changed ? next : items;
}

/**
 * How a task's last run ended — the error that stopped it (an error event
 * or a rejected command) and its effort receipt — kept for the view that
 * was elsewhere and shown ONCE, on that task's next open: kept longer, a
 * stale ending was sticky and undismissable over a transcript that had
 * plainly completed (third round). Dropped with the task (`forget`).
 */
interface Ending {
  error?: string;
  lastRun?: TaskStore["lastRun"];
}
const afterglow = new Map<string, Ending>();
/** Tasks deleted while a run was in flight: their late endings are
    dropped rather than kept under an id nothing will ever open. */
const forgotten = new Set<string>();

/** One definition of the read-merge-write: an ending is a pair, and a
    hand copy that forgot the spread discarded the other half. */
function noteEnding(sessionId: string, patch: Ending): void {
  if (forgotten.has(sessionId)) return;
  afterglow.set(sessionId, { ...afterglow.get(sessionId), ...patch });
}

/** Test hook: runs and their leftovers outlive the view on purpose, so
    tests that never resolve their runs would otherwise bleed into the
    next test's "already working" refusal. Not for the app. */
export function forgetRunsForTests(): void {
  liveRuns.clear();
  driving.clear();
  afterglow.clear();
  forgotten.clear();
  flushScheduled = false;
}

/**
 * Stamp the most recent *unfinished* row with this id. Matching every
 * row instead made a reused call id flip an already-completed action to
 * the new one's outcome — a finished read visibly turning red because a
 * later write failed. Returns the same array when nothing matched.
 */
function stampFinished(
  actions: TaskStore["liveActions"],
  callId: string,
  status: string,
): TaskStore["liveActions"] {
  for (let i = actions.length - 1; i >= 0; i -= 1) {
    if (actions[i].callId === callId && actions[i].status === undefined) {
      return actions.map((a, j) => (j === i ? { ...a, status } : a));
    }
  }
  return actions;
}

/**
 * What of a run in flight the log already shows, judged against the very
 * snapshot that produced the view's items — as a lookup, never a guess.
 * The engine announces every step it persists (`stepPersisted`, from its
 * one persist funnel, ordered with the deltas), and the record keeps
 * where it stood at each: the last announced step the snapshot contains
 * says how much text is the log's and which actions started before the
 * log's rows for them exist. Everything after it is live; a run whose
 * announced steps are all absent from the snapshot (the read predates
 * them) shows all of itself. Actions of that last step and of a step the
 * record began inside (a resume) belong to the snapshot's last assistant
 * item, where mergeLiveActions folds or claims them by id. Four rounds
 * of inferring this from text and event order each failed on a case the
 * next review found; the engine knows.
 */
function reconcile(
  run: LiveRun,
  entries: SessionEntry[],
): { persisted: number; actions: TaskStore["liveActions"] } {
  const inLog = new Set<string>();
  for (const e of entries) if (e.t === "assistant") inLog.add(e.id);
  for (let i = run.steps.length - 1; i >= 0; i -= 1) {
    const step = run.steps[i];
    if (inLog.has(step.entryId)) {
      return {
        persisted: step.textEnd,
        actions: run.actions.slice(step.actionsStart),
      };
    }
  }
  return { persisted: 0, actions: run.actions };
}

export const useTaskStore = create<TaskStore>((set, get) => {
  /** True when `sessionId` is still the session on screen. */
  const isCurrent = (sessionId: string) => get().sessionId === sessionId;

  /** Paint the current session's streamed text once per frame, read from
      its own run record. */
  const scheduleFlush = () => {
    if (flushScheduled) return;
    flushScheduled = true;
    requestAnimationFrame(() => {
      flushScheduled = false;
      const id = get().sessionId;
      const run = id ? liveRuns.get(id) : undefined;
      if (run) set({ streaming: run.text.slice(run.persisted) });
    });
  };

  /** A changed list and its version, when at least as new as what the
      view holds; otherwise nothing. The engine stamps its announcements
      and the transcript reply with the count of tool results behind the
      list; the view keeps the higher and never merges, so a read that
      snapshotted the log before an announcement cannot undo it. */
  const newerChanged = (changed: string[], changedVersion: number) =>
    changedVersion >= get().changedVersion ? { changed, changedVersion } : null;

  /** The live step's run of thought is over: at the engine's word, or
      when the step lands. */
  const endThinking = (run: LiveRun, current: boolean) => {
    run.thinking = false;
    if (current && get().thinking) set({ thinking: false });
  };

  /** Events are addressed to the session that produced them: the run's
      record first, watched or not, then the view if it is showing that
      session. */
  const handleEvent = (sessionId: string, event: AgentEvent) => {
    const run = liveRuns.get(sessionId);
    const current = isCurrent(sessionId);
    if (run) {
      switch (event.type) {
        case "turnStarted":
          // What this request holds. A queued message it names (or one
          // before it) is with the model now: its Queued mark comes off.
          if (event.answersThrough) {
            run.answersThrough = event.answersThrough;
            if (current) {
              set((s) => ({
                items: answeredThrough(s.items, event.answersThrough ?? null),
              }));
            }
          }
          break;
        case "textDelta":
          run.text += event.delta;
          if (current) scheduleFlush();
          break;
        case "thinkingStarted":
          run.thinking = true;
          if (current) set({ thinking: true });
          break;
        case "thinkingEnded":
          endThinking(run, current);
          break;
        case "toolStarted":
          run.actions = [
            ...run.actions,
            { callId: event.callId, summary: event.summary },
          ];
          break;
        case "stepPersisted":
          endThinking(run, current);
          run.steps.push({
            entryId: event.entryId,
            textEnd: run.text.length,
            actionsStart: run.actions.length,
          });
          // A read that landed between the engine's append and this
          // marker already shows the step: the marker takes effect now
          // rather than at the next read (fifth review). Items carry
          // entry ids, so this is the same lookup reconcile makes.
          if (current && get().items.some((i) => i.key === event.entryId)) {
            run.persisted = run.text.length;
            set({ streaming: "", thinking: false, liveActions: [] });
          }
          break;
        case "toolFinished":
          run.actions = stampFinished(run.actions, event.callId, event.status);
          break;
        case "progress":
          run.plan = { steps: event.steps, note: event.note ?? null };
          if (current) set({ plan: run.plan });
          break;
        case "taskState":
          run.status = isParkedStatus(event.state) ? event.state : "running";
          break;
        default:
          break;
      }
    }
    // How the run ended is kept for a view that is elsewhere — and for
    // one that leaves and comes back — shown once on the task's next open.
    // Even after the record is gone — an ending can trail the command's
    // return — but never for a forgotten (deleted) task (noteEnding).
    if (event.type === "error") {
      noteEnding(sessionId, { error: event.message });
    } else if (event.type === "turnFinished") {
      noteEnding(sessionId, {
        lastRun: {
          durationMs: event.durationMs,
          actionCount: event.actionCount,
        },
      });
    }
    if (!current) return;

    switch (event.type) {
      case "textDelta":
        // Painted by the flush queued above.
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
        const stamped = stampFinished(
          get().liveActions,
          event.callId,
          event.status,
        );
        if (stamped !== get().liveActions) set({ liveActions: stamped });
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
            pausedAfter: event.pausedAfter,
            backupError: event.backupError,
            backupRearm: event.backupRearm,
            escalation: event.escalation,
            trashDetail: event.trashDetail,
            preview: event.preview,
            paths: event.paths,
          },
        });
        break;
      case "fileChanged": {
        const newer = newerChanged(event.changed, event.version);
        if (newer) set(newer);
        break;
      }
      case "askUser":
        set({
          pendingQuestions: {
            callId: event.callId,
            questions: event.questions,
          },
        });
        break;
      case "taskState":
        set((s) => engineStatus(event.state, s.error));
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
   * the one being displayed. By SESSION, not by the view token the run
   * began under: a run's end belongs to whichever view shows its task
   * now, a reopened one included (live run, 2026-08-27 — settled by
   * token, a task left and reopened mid-run kept its stop button and
   * streaming text after the reply had landed in the log).
   *
   * Returns false ONLY when this session is still current and the log
   * could not be read — the one case where an optimistically-cleared card
   * may need restoring. The not-current exits also return true: not "the
   * log was read" but "the result no longer matters to this session", so
   * a caller must still re-check its own token before acting on false.
   *
   * `ok` is whether the command itself completed: without a read, it is
   * the only word on what the drive left behind.
   */
  const settle = async (
    sessionId: string,
    status: SessionStatus,
    ok: boolean,
  ): Promise<boolean> => {
    if (!isCurrent(sessionId)) return true;

    let transcript: Transcript | null = null;
    try {
      transcript = await api.getTranscript(sessionId);
    } catch {
      // The session can vanish mid-run (deleted from the sidebar). Keep
      // whatever is on screen rather than leaving the view stuck mid-stream.
    }
    if (!isCurrent(sessionId)) return true;

    if (!transcript) {
      // Without the log, fall back to the call's own status word and leave
      // the pending cards alone — the caller (respondToApproval) restores
      // its own card when both the call and this read failed.
      set((s) => ({
        streaming: "",
        thinking: false,
        liveActions: [],
        // Without a read, the command's own ending says what it can. A
        // command that completed left the engine's status word — an
        // ended run closed the log, and a parked one drew its card by
        // event — so the Continue affordance goes rather than outlive
        // the action it was offered for. A refused command consumed
        // nothing, so the last read's word stands (seventh-round review:
        // clearing it here left an idle composer over an open log, every
        // message queued and nothing to drain it).
        interrupted: ok ? false : s.interrupted,
        // A parked status is kept so the card stays on screen; anything
        // else collapses to idle, and an unrecognized one says so.
        ...engineStatus(isParkedStatus(status) ? status : "idle", s.error),
        ...(knownStatus(status) ? {} : { error: UNKNOWN_STATUS }),
      }));
      return false;
    }

    // The log is the truth — including for the pending card, so a card
    // cleared optimistically by a respond that then FAILED (a stale-card
    // click the engine rejected) comes back instead of stranding the
    // session cardless. A live APPROVAL card is preferred when it matches
    // what the log names, because it carries args a restored card cannot;
    // questions get no such preference — the live and log-rebuilt payloads
    // are render-equivalent (validQuestions mirrors the engine validator),
    // so the log's card simply wins (tenth round).
    const { entries, answered, waiting } = transcript;
    const fromLog = pendingFromLog(entries);
    const live = get().pendingApproval;
    // A card the engine re-presented from the crash window — its request
    // is in the log WITH a decision, so the log rebuilds no card for it —
    // arrives by event only, and the engine's returned status says it is
    // parked on THAT card. The engine's word stands over the log's
    // silence: the live card stays, with the engine's status, and no
    // question the log rebuilt from the same turn is shown beside it.
    // Scoped to an approval status: parked on a question, the engine has
    // consumed any live approval card, and the log's reading wins.
    const rePresented =
      live !== null &&
      !fromLog.pendingApproval &&
      status === "awaiting_approval";
    set({
      items: withNewerThan(toItems(entries, answered, transcript.files, transcript.labels), get().items),
      ...fromLog,
      plan: planFromLog(entries),
      ...newerChanged(transcript.changed, transcript.changedVersion),
      files: { ...get().files, ...transcript.files },
      // The engine says the log is open; this read drew no card for it.
      interrupted: interruptedFrom(waiting, fromLog),
      ...(live &&
      fromLog.pendingApproval &&
      live.requestId === fromLog.pendingApproval.requestId
        ? { pendingApproval: live }
        : {}),
      ...(rePresented
        ? {
            pendingApproval: live,
            pendingQuestions: null,
            interrupted: false,
            status,
          }
        : {}),
      streaming: "",
      thinking: false,
      liveActions: [],
    });
    return true;
  };

  /**
   * Run one driving command with consistent guards around it. `ok` is
   * whether the command itself completed (a rejected call consumed
   * nothing, so its card may need restoring); `sawLog` is whether the
   * post-run settle could read the log — when it could not, nothing was
   * able to restore an optimistically-cleared card. Only the combination
   * (!ok && !sawLog) leaves a card genuinely stranded: a successful call
   * consumed its card, whatever the log read did afterwards.
   */
  const drive = (
    sessionId: string,
    call: (onEvent: (e: AgentEvent) => void) => Promise<SessionStatus>,
  ): Promise<{ ok: boolean; sawLog: boolean }> => {
    // Registered here, synchronously, before anything is awaited: the
    // next caller in the same tick then finds this drive and chains
    // behind it. Awaiting the previous drive first and registering after
    // let two same-tick calls both pass the check and run at once
    // (third-round review).
    const prior = driving.get(sessionId) ?? Promise.resolve();
    const run = prior.then(() => driveNow(sessionId, call));
    // The drive, settled whatever happened: what the next caller waits on.
    const inFlight = run.then(
      () => {},
      () => {},
    );
    driving.set(sessionId, inFlight);
    void inFlight.then(() => {
      if (driving.get(sessionId) === inFlight) driving.delete(sessionId);
    });
    return run;
  };

  const driveNow = async (
    sessionId: string,
    call: (onEvent: (e: AgentEvent) => void) => Promise<SessionStatus>,
  ): Promise<{ ok: boolean; sawLog: boolean }> => {
    // Typed end to end (twelfth round): the wrapped IPC calls already
    // return SessionStatus, so a RENAMED status is a compile error here
    // rather than a silent "idle". Catching an ADDED parked status is
    // isParkedStatus's job, not this type's — the distinction cost a
    // round to notice (thirteenth).
    let status: SessionStatus = "idle";
    let ok = true;
    // This drive's record — never over another's: a record already here
    // belongs to a run in flight, and only the drive that made a record
    // removes it (fix-round review).
    const owner = {};
    if (!liveRuns.has(sessionId)) {
      liveRuns.set(sessionId, {
        text: "",
        persisted: 0,
        thinking: false,
        actions: [],
        steps: [],
        status: "running",
        answersThrough: null,
        plan: null,
        owner,
      });
    }
    afterglow.delete(sessionId);
    try {
      // Only the view showing this task is working; a task opened during
      // send()'s await must not inherit the stop button (fix-round review).
      if (isCurrent(sessionId)) set({ status: "running" });
      status = await call((e) => handleEvent(sessionId, e));
    } catch (e) {
      ok = false;
      // The run's other ending — a rejected command, not an error event —
      // stays with the task the same way (second fix round). Only the
      // drive that owns the record: a duplicate drive the backend refused
      // ("already working") is not how the run ended (fifth review).
      if (liveRuns.get(sessionId)?.owner === owner) {
        noteEnding(sessionId, { error: String(e) });
      }
      if (isCurrent(sessionId)) set({ error: String(e) });
    } finally {
      if (liveRuns.get(sessionId)?.owner === owner) liveRuns.delete(sessionId);
    }
    // The drive is over only once its own read of the log has applied:
    // a send released any earlier would start a run this settle then
    // wiped (drive() releases the next caller when this returns, whatever
    // happened, so no waiter is left hanging).
    return { ok, sawLog: await settle(sessionId, status, ok) };
  };

  /**
   * Guarded transcript refresh WITHOUT resetting the view: read the log,
   * and only if this session is still the one on screen, apply it as
   * truth. On failure only the error is surfaced — parked status and any
   * cards stay exactly as they were, so a repeat failure never makes the
   * view claim less than it knows (tenth round). One definition for
   * open()'s tail and reloadCard: the eleventh round found the two
   * hand copies already differing on error clearing.
   */
  const refreshFromLog = async (
    sessionId: string,
    token: number,
  ): Promise<boolean> => {
    let transcript: Transcript;
    try {
      transcript = await api.getTranscript(sessionId);
    } catch (e) {
      if (token === openToken && isCurrent(sessionId))
        set({ error: String(e) });
      return false;
    }
    if (token !== openToken || !isCurrent(sessionId)) return false;
    const { entries, answered, waiting } = transcript;
    const pending = pendingFromLog(entries);
    const patch: Partial<TaskStore> = {
      items: withNewerThan(toItems(entries, answered, transcript.files, transcript.labels), get().items),
      ...pending,
      interrupted: interruptedFrom(waiting, pending),
      error: null,
      plan: planFromLog(entries),
      ...newerChanged(transcript.changed, transcript.changedVersion),
      files: { ...get().files, ...transcript.files },
    };
    // A run in flight is reconciled against this very snapshot — on
    // every read, so the card-reload path gets it too, and never by
    // cutting the record (third round). A parked card and status come
    // from the log; the record only fills in "running".
    const run = liveRuns.get(sessionId);
    if (run) {
      const seen = reconcile(run, entries);
      run.persisted = seen.persisted;
      patch.streaming = run.text.slice(run.persisted);
      patch.thinking = run.thinking;
      patch.liveActions = seen.actions;
      patch.status = isParkedStatus(pending.status)
        ? pending.status
        : run.status;
      // A request in flight may already hold a queued message the log
      // still shows as waiting (its step has not landed): the run's own
      // turn-start marker says so.
      patch.items = answeredThrough(patch.items ?? [], run.answersThrough);
      patch.plan = run.plan ?? patch.plan;
    }
    set(patch);
    return true;
  };

  /**
   * Put a stashed card back after a doubly-failed interaction: the command
   * itself failed (so the engine still holds the card) AND the log could
   * not be re-read (so nothing else could restore it). Stands down when
   * the session changed or any live card arrived meanwhile — a consumed
   * card must never be redrawn over whatever the run parked on next. One
   * definition on purpose: the eighth round's two hand copies had already
   * drifted cosmetically (ninth round).
   */
  const restoreIfStranded = (
    token: number,
    sessionId: string,
    ok: boolean,
    sawLog: boolean,
    patch: Partial<TaskStore>,
  ) => {
    if (
      !ok &&
      !sawLog &&
      token === openToken &&
      isCurrent(sessionId) &&
      !get().pendingApproval &&
      !get().pendingQuestions
    ) {
      set(patch);
    }
  };

  return {
    sessionId: null,
    status: "idle",
    items: [],
    streaming: "",
    thinking: false,
    liveActions: [],
    lastRun: null,
    pendingApproval: null,
    pendingQuestions: null,
    interrupted: false,
    error: null,
    plan: null,
    changed: [],
    changedVersion: 0,
    files: {},

    open: async (sessionId) => {
      const token = ++openToken;
      const run = liveRuns.get(sessionId);
      set({
        sessionId,
        items: [],
        streaming: "",
        thinking: false,
        liveActions: [],
        lastRun: null,
        pendingApproval: null,
        pendingQuestions: null,
        interrupted: false,
        error: null,
        plan: null,
        changed: [],
        changedVersion: 0,
        files: {},
        // A task with a run in flight is working from the first paint: an
        // idle composer here let a send race the transcript read
        // (fix-round review).
        status: run ? run.status : "idle",
      });

      // Same guarded read reloadCard uses; a newer open() started while
      // this read was in flight is discarded by the token check inside.
      const read = await refreshFromLog(sessionId, token);
      if (token !== openToken || !isCurrent(sessionId)) return;

      // No log to judge against: show the record as it stands. A prior
      // read's offset still holds — the log only grows — and with no
      // items on screen nothing can paint twice.
      const live = liveRuns.get(sessionId);
      if (live && !read) {
        set((s) => ({
          streaming: live.text.slice(live.persisted),
          thinking: live.thinking,
          liveActions: live.actions,
          status: isParkedStatus(s.status) ? s.status : live.status,
          plan: live.plan,
        }));
      }
      // How this task's last run ended, shown once — on an open that
      // could show it: under a failed read the read's own error wins and
      // the ending waits for the next open (third and fourth rounds).
      const ended = afterglow.get(sessionId);
      if (ended && read) {
        afterglow.delete(sessionId);
        set((s) => ({
          error: s.error ?? ended.error ?? null,
          lastRun: s.lastRun ?? ended.lastRun ?? null,
        }));
      }
    },

    clear: () => {
      openToken += 1;
      set({
        sessionId: null,
        items: [],
        streaming: "",
        thinking: false,
        liveActions: [],
        lastRun: null,
        pendingApproval: null,
        pendingQuestions: null,
        interrupted: false,
        error: null,
        plan: null,
        changed: [],
        changedVersion: 0,
        files: {},
        status: "idle",
      });
    },

    forget: (sessionId) => {
      // The record and any ending, and no ending later: a deleted task's
      // cancelled run must not leave one under an id nothing will open.
      forgotten.add(sessionId);
      liveRuns.delete(sessionId);
      afterglow.delete(sessionId);
    },

    send: async (content) => {
      const sessionId = get().sessionId;
      if (!sessionId) return;
      const token = openToken;

      // Show the message straight away; the backend owns the log. Nothing
      // live is cleared here: a run in flight keeps streaming under a
      // message queued behind it, and a fresh message starts with the
      // buffers the last run's settle already emptied. While the store
      // itself shows a run or a card, the bubble is drawn where a queued
      // message goes, so it does not paint above the stream and jump;
      // the reply below still decides what the message is.
      const localKey = `local-${Date.now()}-${Math.random()}`;
      const lastRun = get().lastRun;
      const likelyQueued =
        liveRuns.has(sessionId) ||
        isParkedStatus(get().status) ||
        get().interrupted ||
        Boolean(get().pendingApproval || get().pendingQuestions);
      set({
        items: [
          ...get().items,
          {
            key: localKey,
            kind: "user",
            text: content,
            ...(likelyQueued ? { queued: true, pending: true } : {}),
          },
        ],
        error: null,
        lastRun: null,
      });

      let sent: SentMessage;
      try {
        sent = await api.sendMessage(sessionId, content);
      } catch (e) {
        // Nothing was persisted, so drop the optimistic bubble and surface
        // the reason. The composer keeps the text so it is not lost.
        // Thrown, not returned: the composer clears its draft before
        // awaiting and gives it back only on rejection (second fix round).
        if (token === openToken && isCurrent(sessionId)) {
          set({
            items: get().items.filter((i) => i.key !== localKey),
            error: String(e),
            // A refused send leaves the task as it was, unless a run
            // ended meanwhile and wrote its own receipt.
            lastRun: get().lastRun ?? lastRun,
          });
        }
        throw e;
      }

      // The reply says what the message is. Queued — behind a run live in
      // the backend, or a parked card — it waits in the log for that run
      // (or the one the card's answer continues) and nothing is driven
      // here; the bubble wears its entry id so the turn-start marker can
      // find it. Fresh: the run starts now.
      if (token === openToken && isCurrent(sessionId)) {
        // A log read that landed meanwhile may already show the entry:
        // then the bubble under its local key is the same message twice,
        // and goes (third-round review); otherwise it takes the entry's
        // id.
        const items = get().items;
        const keyed = items.some((i) => i.key === sent.id)
          ? items.filter((i) => i.key !== localKey)
          : items.map((i) =>
              i.key === localKey
                ? {
                    key: sent.id,
                    kind: i.kind,
                    text: i.text,
                    ...(sent.queued ? { queued: true, pending: true } : {}),
                  }
                : i,
            );
        // A request may already hold the message: its turn-start marker
        // arrived while the bubble still wore the local key and found
        // nothing. The record kept it; apply it to the real key now.
        const marker = liveRuns.get(sessionId)?.answersThrough ?? null;
        set({ items: answeredThrough(keyed, marker) });
      }
      if (sent.queued) return;

      // A fresh message. A drive may still be in flight here — the
      // backend released that run's claim before its reply reached it —
      // and drive() waits for it to be entirely over first.
      await drive(sessionId, (onEvent) => api.runTurn(sessionId, onEvent));
    },

    respondToApproval: async (requestId, approved, options) => {
      const sessionId = get().sessionId;
      if (!sessionId) return;
      // The drive that parked here may still be applying its own read
      // of the log; the card is cleared only once it is over, or that
      // read would redraw it over the answer's run.
      await afterDrives(sessionId);
      if (!isCurrent(sessionId)) return;
      const pending = get().pendingApproval;
      if (!pending) return;
      // A click aimed at a card that is no longer the open one must not
      // reach the engine as an answer to the replacement.
      if (pending.requestId !== requestId) return;
      const token = openToken;
      set({ pendingApproval: null });
      const { ok, sawLog } = await drive(sessionId, (onEvent) =>
        api.resolveApproval(
          sessionId,
          requestId,
          { approved, message: options?.message, remember: options?.remember },
          onEvent,
        ),
      );
      // The card was cleared optimistically. Only when the respond ITSELF
      // failed and the log could not be read afterwards is it stranded —
      // put the stashed card back rather than leaving a parked session
      // cardless (the engine still holds it; worst case an extra click
      // gets the accurate "already answered" error). A respond that
      // succeeded consumed the card: restoring it then would draw a ghost
      // over whatever the run parked on next (eighth round).
      restoreIfStranded(token, sessionId, ok, sawLog, {
        pendingApproval: pending,
        status: "awaiting_approval",
      });
    },

    answer: async (saw, answers) => {
      const sessionId = get().sessionId;
      if (!sessionId) return;
      // Same wait as respondToApproval, for the same reason.
      await afterDrives(sessionId);
      if (!isCurrent(sessionId)) return;
      const pending = get().pendingQuestions;
      if (!pending) return;
      // A submit aimed at a card that is no longer the open one must not
      // reach the engine as an answer to the replacement. The comparison
      // is the render-bound card's CONTENT, not just the id (models
      // reuse call ids — eleventh round) and not the object reference
      // (settle() rebuilds an identical object routinely, and the engine
      // itself accepts byte-identical sets — twelfth round).
      if (!sameQuestionCard(pending, saw)) return;
      const token = openToken;
      set({ pendingQuestions: null });
      const { ok, sawLog } = await drive(sessionId, (onEvent) =>
        // The submit names what the user SAW — the render-bound card.
        api.answerQuestion(
          sessionId,
          saw.callId,
          saw.questions,
          answers,
          onEvent,
        ),
      );
      // The same double-failure protection the approval card gets: a
      // rejected answer whose follow-up log read also failed must not
      // leave the session idle and cardless while the engine still holds
      // the unanswered question (eighth round).
      restoreIfStranded(token, sessionId, ok, sawLog, {
        pendingQuestions: pending,
        status: "awaiting_answer",
      });
    },

    reloadCard: async () => {
      const sessionId = get().sessionId;
      if (!sessionId) return;
      await refreshFromLog(sessionId, openToken);
    },

    continueRun: async () => {
      const sessionId = get().sessionId;
      if (!sessionId) return;
      await drive(sessionId, (onEvent) => api.runTurn(sessionId, onEvent));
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
  pendingQuestions: PendingQuestions | null;
  status: SessionStatus;
} {
  const idle = {
    pendingApproval: null,
    pendingQuestions: null,
    status: "idle" as SessionStatus,
  };

  // Only the last assistant turn can still be waiting on something: an
  // unanswered call in an earlier turn would have made every later model
  // request invalid.
  let last = -1;
  let calls: NonNullable<
    Extract<SessionEntry, { t: "assistant" }>["tool_calls"]
  > = [];
  for (let i = entries.length - 1; i >= 0; i -= 1) {
    const entry = entries[i];
    if (entry.t === "assistant") {
      last = i;
      calls = entry.tool_calls ?? [];
      break;
    }
  }
  if (last < 0) return idle;

  // Identity within the turn is a call's *position*, never its id — models
  // reuse ids, and a flat id set let one call's result answer every call
  // sharing it (mirrors replay() in Rust). One result resolves one call;
  // one request claims one call, matched on the tool name the log recorded.
  const resolved = new Set<number>();
  // A request the user already answered: the engine logs the decision
  // before executing the call and the result only after, so while an
  // approved slow tool runs the request has no result yet but is not
  // waiting on anyone — reopening must not offer its card again (fifth
  // review).
  const decided = new Set<string>();
  const requests: {
    entry: Extract<SessionEntry, { t: "approval_request" }>;
    index: number;
  }[] = [];
  for (let i = last + 1; i < entries.length; i += 1) {
    const entry = entries[i];
    if (entry.t === "approval_decision") {
      decided.add(entry.request_id);
    } else if (entry.t === "tool") {
      const hit = calls.findIndex(
        (c, j) => c.id === entry.call_id && !resolved.has(j),
      );
      if (hit >= 0) resolved.add(hit);
    } else if (entry.t === "approval_request") {
      // A call an earlier request claimed but that has no result stays
      // matchable: dispatch is serial, so a second request for the same
      // still-open call can only be the runtime re-presenting its card
      // (a swept baseline, a failed re-take), and the latest request wins
      // the pending selection below (mirrors replay() in Rust).
      const hit = calls.findIndex(
        (c, j) =>
          c.id === entry.call_id && c.name === entry.tool && !resolved.has(j),
      );
      if (hit >= 0) {
        requests.push({ entry, index: hit });
      }
    }
  }

  // The latest request whose call has no result decides, decided or not
  // — replay()'s `awaiting`, which an approval's presence settles before
  // any question is looked at. Decided but unanswered, no card is
  // rebuilt: the engine logs the decision before executing and the
  // result after, so either the tool is running now or the app died in
  // between, and a read the engine will re-run without asking must not
  // be asked here. The engine's `waiting` on the transcript says the log
  // is still open; the store turns that into `interrupted` when no card
  // came out of this read. Walking on past it drew what the engine is
  // not waiting on — an ask_user call the same turn announced but the
  // engine never reached, or the withdrawn request a re-presented card
  // superseded — and both cards refused every answer (seventh-round
  // review).
  let awaiting: (typeof requests)[number] | null = null;
  for (let i = requests.length - 1; i >= 0; i -= 1) {
    if (!resolved.has(requests[i].index)) {
      awaiting = requests[i];
      break;
    }
  }
  if (awaiting) {
    const { entry, index } = awaiting;
    if (decided.has(entry.id)) return idle;
    return {
      pendingApproval: {
        requestId: entry.id,
        callId: entry.call_id,
        tool: entry.tool,
        tier: entry.risk,
        summary: entry.summary,
        // The call's own arguments, as the turn announced them: a restored
        // card lists the same paths a live one does.
        args: calls[index].arguments ?? null,
        destructive: entry.risk === "delete",
        // The engine's own answer, written when it made the card. Absent
        // in older logs, which reads as no offer.
        canRemember: entry.can_remember ?? false,
        pausedAfter: entry.paused_after,
        backupError: entry.backup_error,
        // Absent reads as false — the conservative side; no meaning is
        // inferred for pre-release logs (mirrors replay() in Rust).
        backupRearm: entry.backup_rearm ?? false,
        escalation: entry.escalation,
        trashDetail: entry.trash_detail,
        preview: entry.preview,
        paths: entry.paths ?? [],
      },
      pendingQuestions: null,
      status: "awaiting_approval",
    };
  }

  const asked = calls.find((c, j) => c.name === ASK_USER && !resolved.has(j));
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
    pendingQuestions: { callId: asked.id, questions },
    status: "awaiting_answer",
  };
}

/**
 * The engine is parked waiting on the user. One definition (eleventh
 * round: the pair was hand-written in three places, so a future parked
 * status added to one would miss the others).
 */
/**
 * Store an engine-supplied status. Every OTHER status in this store is a
 * literal derived from the log; these are the only two places a value
 * from the engine is written straight through, so the "is this a status
 * we know" question belongs here rather than at each reader.
 *
 * An unrecognized status is not something to guess at. Rendering it as
 * parked strands the session with a card that can never load; rendering
 * it as idle makes a run that is still waiting look finished. Consecutive
 * review rounds shipped both, because the code had to answer a boolean
 * for a value it has no meaning for (fifteenth round). Say so instead.
 */
function engineStatus(
  status: SessionStatus,
  current: string | null,
): { status: SessionStatus; error?: string | null } {
  if (!knownStatus(status)) return { status: "idle", error: UNKNOWN_STATUS };
  // A recognized status means the mismatch is over, so the banner goes —
  // but only that banner: setting it unconditionally would wipe a real
  // error the user still needs. Left sticky, one unknown status made a
  // healthy session look broken for the rest of the view (sixteenth
  // round).
  return { status, ...(current === UNKNOWN_STATUS ? { error: null } : {}) };
}

/** Shown when the engine reports a state this build has no meaning for. */
export const UNKNOWN_STATUS =
  "This task reported a state this version of the app doesn't recognize. Updating the app should resolve it.";

/**
 * Whether `status` is one this build knows. The engine and the interface
 * are versioned together in a release, but a dev run can pair a rebuilt
 * core with an older bundle, and then a status outside the union arrives
 * as a plain string that every predicate below would answer wrongly.
 */
export function knownStatus(status: SessionStatus): boolean {
  switch (status) {
    case "idle":
    case "running":
    case "interrupted":
    case "awaiting_approval":
    case "awaiting_answer":
      return true;
    default: {
      const unhandled: never = status;
      void unhandled;
      return false;
    }
  }
}

export function isParkedStatus(
  status: SessionStatus,
): status is "awaiting_approval" | "awaiting_answer" {
  switch (status) {
    case "awaiting_approval":
    case "awaiting_answer":
      return true;
    case "idle":
    case "running":
    case "interrupted":
      return false;
    default: {
      // A parked status ADDED to the engine lands here and fails to
      // compile until this function decides what it is. The `===` chain
      // this replaced only caught a RENAMED status: a new one compiled
      // clean and silently degraded to "idle", rendering a session that
      // is blocked on the user as finished, with no card and no reload
      // affordance (thirteenth round).
      // The compile-time check is the point; the runtime value is a
      // string the bundle does not know, and the honest answer for it is
      // "not parked". Returning `unhandled` returned that string, which is
      // truthy — so an unknown status rendered as permanently parked, with
      // a reload affordance that could never produce a card (fourteenth
      // round: the fix for a silent-idle bug shipped a silent-parked one).
      const unhandled: never = status;
      void unhandled;
      return false;
    }
  }
}

/**
 * True when the run is parked waiting on the user but no card is on
 * screen — the engine's card exists in the log; this view just failed to
 * load it (a lost live event plus a failed transcript read). TaskView
 * renders a reload affordance for it; deriving at render time covers
 * every way the state could arise, not just the one that was observed
 * (the user's 2026-08-12 decision).
 */
export function needsCardReload(
  status: SessionStatus,
  pendingApproval: PendingApproval | null,
  pendingQuestions: PendingQuestions | null,
): boolean {
  return isParkedStatus(status) && !pendingApproval && !pendingQuestions;
}

/**
 * How each tool error reads in the transcript. The engine's error types are
 * a closed set; naming them all beats printing "failed" for three of the
 * four and calling a policy refusal a malfunction.
 */
const ERROR_LABELS: Record<string, string> = {
  outside_working_folders: "outside allowed folders",
  invalid_arguments: "the model's request was malformed",
  io_error: "couldn't read or write the file",
  backup_bookkeeping_failed:
    "nothing was changed — the backup record couldn't be written",
  stale_overwrite:
    "nothing was changed — the file has to be read again before it's replaced",
  key_rejected: "search key rejected — replace it in Settings",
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

  // A run can only resume the turn at the very end of the transcript — a
  // fresh turn's calls are all genuinely new, and its user message is the
  // last item. Matching across the whole transcript let a reused call id
  // vanish into an older turn's row and stamp it with the new outcome. A
  // message QUEUED while the run worked is logged behind the step but is
  // not a new turn: the turn's assistant sits behind it (fourth round).
  let at = items.length - 1;
  while (at >= 0 && items[at].kind === "user" && items[at].queued) at -= 1;
  const last = items[at];
  if (last?.kind !== "assistant" || !last.actions?.length) {
    return { items, live };
  }

  // Pair positionally within the turn, the way replay() and toItems do:
  // each row takes the earliest unclaimed live row with its id. A
  // recorded outcome always wins over a live one — and a live row for a
  // call the log has already settled is claimed, not drawn again.
  const claimed = new Set<number>();
  const take = (callId: string): number => {
    const hit = live.findIndex(
      (l, j) => l.callId === callId && !claimed.has(j),
    );
    if (hit >= 0) claimed.add(hit);
    return hit;
  };
  // Pending rows claim first — a live row is theirs to stamp — and only
  // then do settled rows claim what is left, so a live row for a call the
  // log already settled is not drawn again. In that order: a settled row
  // claiming ahead of a pending one with the same id swallowed the
  // pending call's outcome (fifth review).
  const stamped = new Map<
    number,
    NonNullable<TranscriptItem["actions"]>[number]
  >();
  last.actions.forEach((a, i) => {
    if (a.status) return;
    const hit = take(a.callId);
    if (hit >= 0) stamped.set(i, live[hit]);
  });
  last.actions.forEach((a) => {
    if (a.status) take(a.callId);
  });
  const actions = last.actions.map((a, i) => {
    const hit = stamped.get(i);
    return hit ? { ...a, status: hit.status, note: hit.note } : a;
  });

  const rest = live.filter((_, j) => !claimed.has(j));
  if (claimed.size === 0) return { items, live: rest };
  return {
    items: items.map((it, i) => (i === at ? { ...last, actions } : it)),
    live: rest,
  };
}

function givenAnswers(
  args: unknown,
  result: unknown,
): { answers?: { question: string; answer: string }[]; skipped?: boolean } {
  const asked = validQuestions(args);
  if (!asked) return {};
  const reply = result as { skipped?: unknown; answers?: unknown } | null;
  if (reply?.skipped === true) return { skipped: true };
  const given = reply?.answers;
  if (typeof given !== "object" || given === null) return {};
  const answers = asked.questions.flatMap((q) => {
    const answer = (given as Record<string, unknown>)[q.question];
    return typeof answer === "string" ? [{ question: q.question, answer }] : [];
  });
  return answers.length ? { answers } : {};
}

/** Fold log entries into renderable items, attaching tool runs to turns. */
export function toItems(
  entries: SessionEntry[],
  answered: Record<string, string> = {},
  files: Record<string, CardFile[]> = {},
  labels: Record<string, string[]> = {},
): TranscriptItem[] {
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

  /**
   * Pair the turn at `index` with the requests and results logged between
   * it and the next turn, each call with its own, in log order.
   */
  const collectTurn = (
    index: number,
    calls: { id: string; name: string; arguments?: unknown }[],
    stepLabels: string[] = [],
  ) => {
    const requests: { callId: string; tool: string; summary: string }[] = [];
    const results: {
      callId: string;
      name: string;
      status: string;
      note?: string;
      value: unknown;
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
          value: entry.result,
          note:
            entry.status === "error"
              ? (ERROR_LABELS[errType ?? ""] ?? ERROR_LABELS.failed)
              : undefined,
        });
      }
    }
    // Match each call to its own request and result. Two passes: an exact
    // (id, tool) match first, then id alone for anything still unpaired.
    // Doing it in one greedy pass let the first call with a given id claim a
    // label written for a different, later one — only some calls are gated,
    // so an ungated read wore the gated write's summary.
    const reqFor: number[] = calls.map(() => -1);
    const resFor: number[] = calls.map(() => -1);
    const takenReq = new Set<number>();
    const takenRes = new Set<number>();

    for (const exact of [true, false]) {
      calls.forEach((c, i) => {
        if (reqFor[i] < 0) {
          const r = requests.findIndex(
            (x, j) =>
              x.callId === c.id &&
              !takenReq.has(j) &&
              (!exact || x.tool === c.name),
          );
          if (r >= 0) {
            reqFor[i] = r;
            takenReq.add(r);
          }
        }
        if (resFor[i] < 0) {
          const s = results.findIndex(
            (x, j) =>
              x.callId === c.id &&
              !takenRes.has(j) &&
              (!exact || x.name === c.name),
          );
          if (s >= 0) {
            resFor[i] = s;
            takenRes.add(s);
          }
        }
      });
    }

    return calls.map((c, i) => ({
      summary:
        reqFor[i] >= 0
          ? requests[reqFor[i]].summary
          : c.name === UPDATE_PLAN
            ? PLAN_ROW_LABEL
            : (stepLabels[i] ?? UNLABELLED_ROW),
      outcome: resFor[i] >= 0 ? results[resFor[i]] : undefined,
    }));
  };

  const items: TranscriptItem[] = [];
  // Where a message goes is the engine's call: `answered` says which
  // step's request held it, and every message a step answered is drawn
  // right before that step, in log order — for a queued one logged while
  // an earlier reply streamed, that is after the reply that never saw it.
  // A queued message no step has answered is still pending: it goes
  // after the last step (below whatever is streaming), or stays where it
  // is when no step follows it. A fresh message with no step yet stays
  // where it is.
  const lastStep = entries.reduce(
    (at, e, i) => (e.t === "assistant" ? i : at),
    -1,
  );
  const beforeStep = new Map<string, TranscriptItem[]>();
  const afterLastStep: TranscriptItem[] = [];
  for (const [index, entry] of entries.entries()) {
    switch (entry.t) {
      case "user": {
        const step = answered[entry.id];
        const item: TranscriptItem = {
          key: entry.id,
          kind: "user",
          text: entry.content,
          ...(entry.queued ? { queued: true, pending: !step } : {}),
        };
        if (step) {
          // Every message a step answered sits right before it, in log
          // order — a fresh one is there already; a queued one logged
          // while an earlier reply streamed moves down to join it.
          const before = beforeStep.get(step) ?? [];
          before.push(item);
          beforeStep.set(step, before);
        } else if (entry.queued && index < lastStep) afterLastStep.push(item);
        else items.push(item);
        break;
      }
      case "assistant": {
        for (const item of beforeStep.get(entry.id) ?? []) items.push(item);
        const calls = entry.tool_calls ?? [];
        const paired = collectTurn(index, calls, labels[entry.id]);
        const actions = calls
          .map((c, i) => ({
            callId: c.id,
            summary: paired[i].summary,
            status: paired[i].outcome?.status,
            note: paired[i].outcome?.note,
            ...(c.name === ASK_USER && paired[i].outcome?.status === "ok"
              ? givenAnswers(c.arguments, paired[i].outcome?.value)
              : {}),
          }))
          .filter(
            (_, i) =>
              calls[i].name !== UPDATE_PLAN ||
              paired[i].outcome?.status !== "ok",
          );
        const unsettled = paired.some((p) => p.outcome === undefined);
        const text = entry.content ?? "";
        const thinking = entry.thinking ?? "";
        const cutShort = entry.stop === "length";
        // A turn with neither text nor calls is an interruption artefact;
        // an empty bubble would only confuse. A reply that closed its
        // turn without words still has its file cards to show, and one the
        // length limit stopped still has that to say.
        if (
          text ||
          actions.length ||
          thinking ||
          cutShort ||
          files[entry.id]?.length
        ) {
          items.push({
            key: entry.id,
            kind: "assistant",
            text,
            actions: actions.length ? actions : undefined,
            ...(unsettled ? { unsettled: true } : {}),
            interrupted: entry.interrupted,
            ...(entry.model ? { model: entry.model } : {}),
            ...(cutShort ? { cutShort } : {}),
            ...(thinking
              ? {
                  thinking,
                  ...(entry.thinking_ms !== undefined
                    ? { thinkingMs: entry.thinking_ms }
                    : {}),
                }
              : {}),
          });
        }
        if (index === lastStep) items.push(...afterLastStep);
        break;
      }
      default:
        break;
    }
  }
  return items;
}
