/**
 * The IPC contract.
 *
 * Wire types are generated from the Rust serde definitions by ts-rs
 * (`cargo test -p edge-core export_bindings`) into ./generated — never edit
 * those files by hand, regenerate them. CI fails when they drift from the
 * Rust source.
 *
 * Only shapes with no generated counterpart live here: `Bootstrap` is
 * assembled in src-tauri (kept out of the generator so the CI rust job does
 * not have to compile the whole desktop shell), and `PendingApproval` is
 * frontend-derived state, not a wire type.
 */

export type { AgentEvent } from "./generated/AgentEvent";
export type { Appearance } from "./generated/Appearance";
export type { ApprovalOutcome } from "./generated/ApprovalOutcome";
export type { AppSettings } from "./generated/AppSettings";
export type { AskOption } from "./generated/AskOption";
export type { AskQuestion } from "./generated/AskQuestion";
export type { AskUserArgs } from "./generated/AskUserArgs";
export type { DiscoveredEndpoint } from "./generated/DiscoveredEndpoint";
export type { GrantRecord } from "./generated/GrantRecord";
export type { KeyChange } from "./generated/KeyChange";
export type { ModelConfig } from "./generated/ModelConfig";
export type { ModelKind } from "./generated/ModelKind";
export type { PermissionMode } from "./generated/PermissionMode";
export type { PlanStep } from "./generated/PlanStep";
export type { DamagedProject } from "./generated/DamagedProject";
export type { Profile } from "./generated/Profile";
export type { Project } from "./generated/Project";
export type { ProjectsListing } from "./generated/ProjectsListing";
export type { RiskTier } from "./generated/RiskTier";
export type { SearchKind } from "./generated/SearchKind";
export type { SearchProviderConfig } from "./generated/SearchProviderConfig";
export type { SessionEntry } from "./generated/SessionEntry";
export type { SessionMeta } from "./generated/SessionMeta";
export type { SessionStatus } from "./generated/SessionStatus";
export type { SkillSummary } from "./generated/SkillSummary";
export type { SkillText } from "./generated/SkillText";
export type { Origin } from "./generated/Origin";
export type { StepStatus } from "./generated/StepStatus";
export type { StopReason } from "./generated/StopReason";
export type { Thinking } from "./generated/Thinking";
export type { ToolCall } from "./generated/ToolCall";
export type { ToolResultStatus } from "./generated/ToolResultStatus";
export type { TrashDetail } from "./generated/TrashDetail";
export type { TrashItem } from "./generated/TrashItem";
export type { TrashItemKind } from "./generated/TrashItemKind";
export type { Usage } from "./generated/Usage";

import type { AppSettings } from "./generated/AppSettings";
import type { DamagedProject } from "./generated/DamagedProject";
import type { GrantRecord } from "./generated/GrantRecord";
import type { Profile } from "./generated/Profile";
import type { Project } from "./generated/Project";
import type { RiskTier } from "./generated/RiskTier";
import type { SessionEntry } from "./generated/SessionEntry";
import type { SessionMeta } from "./generated/SessionMeta";
import type { TrashDetail } from "./generated/TrashDetail";

/** Everything the frontend needs on first paint; camelCase per src-tauri. */
export interface Bootstrap {
  settings: AppSettings;
  profiles: Profile[];
  projects: Project[];
  /** Project folders whose file could not be read — shown so they can be
      removed, never silently skipped. */
  damagedProjects: DamagedProject[];
  sessions: SessionMeta[];
  /** Persistent folder grants, most recently used first. */
  grants: GrantRecord[];
  activeProfileId: string;
  appVersion: string;
  /** A task a notification click asked for while the app was still
      launching; opened once the view is up. */
  openTask: string | null;
  /** The disclaimer still to be agreed to. */
  disclaimer: Disclaimer | null;
  updates: UpdateState;
}

/** Where updating stands, as the engine sees it; sent whole on each change. */
export type UpdateStatus =
  | { kind: "unknown" }
  | { kind: "upToDate" }
  | { kind: "available"; version: string }
  | { kind: "downloading"; version: string; done: number; total: number | null }
  | { kind: "ready"; version: string }
  | { kind: "installing"; version: string };

export interface UpdateState {
  status: UpdateStatus;
  /** A check the user started is in flight. */
  checking: boolean;
  /** Why the last action the user started failed. */
  error: string | null;
  /** The answer to the first-run question; null until it is asked. */
  checks: boolean | null;
  lastChecked: number | null;
  /** The safe version floor this copy is below, if any. */
  floor: string | null;
  notesUrl: string | null;
  releasesUrl: string | null;
}

export type RestartOutcome = "restarting" | "taskRunning" | "failed";

/** The disclaimer's text, from `DISCLAIMER.md`, and the version it is. */
export interface Disclaimer {
  text: string;
  version: string;
}

/** What a profile move hands back in one reply: the profiles as they
    stand, every task (moved ones changed owner in place, order kept),
    and the active profile — removing the active one re-aims it. */
export interface ProfileChange {
  profiles: Profile[];
  sessions: SessionMeta[];
  activeProfileId: string;
  /** Set when the move could not finish: the lists above are still what
      disk has, and this is the message to show. */
  problem: string | null;
}

/** A task's log with the engine's own account of which step answered
    each user message (user entry id → assistant entry id). A queued
    message absent from `answered` is still waiting. */
export interface Transcript {
  entries: SessionEntry[];
  answered: Record<string, string>;
  /** Assistant entry id → what each of its calls' rows says, by the call's
      position in the step. */
  labels: Record<string, string[]>;
  /** The log holds an open interaction, so a message sent now queues
      behind it — the engine's own reading, the same one the send
      decision uses. */
  waiting: boolean;
  /** The files this task has changed, as the engine reads them from the
      log: first touched first, each once, at its latest path — and the
      count of tool results that produced the list, so the view keeps the
      newer of this and the engine's live announcement. */
  changed: string[];
  changedVersion: number;
  /** Finished reply's entry id → the files the task changed since the
      finished reply before it: that reply's file cards. */
  files: Record<string, CardFile[]>;
}

/** One file on a reply's cards: whether its kind is one a card opens
    and pictures is the host's to say. */
export interface CardFile {
  path: string;
  opens: boolean;
  /** What kind of file it is, in the words a card shows. */
  kind: string;
  /** Changed in an earlier turn that did not finish, not in the turn
      this reply closed: the engine's reading of the log. */
  earlier: boolean;
}

/** A file's first page as it is now, a base64 PNG when the system drew
    one, and whether it is a workbook whose formulas have no stored
    results yet. */
export interface FilePicture {
  picture: string | null;
  awaitsResults: boolean;
  /** Names the file as it was when the picture was drawn; handed back
      with the next ask. Empty when nothing was drawn. */
  mark: string;
}

/** What a send hands back: the entry's id, and whether the message is
    queued — behind a run live in the backend, or behind a parked card —
    rather than the start of a run. Only a fresh message is driven. */
export interface SentMessage {
  id: string;
  queued: boolean;
}

/** What New task hands back: the fresh task — possibly a recycled blank
    under an id the list already shows, so replace by id — and the ids of
    the other blank tasks it swept away. */
export interface NewTask {
  session: SessionMeta;
  replaced: string[];
}

/**
 * attach_folder's reply: the task's new scope plus the refreshed grant
 * list in one round trip, so the two can never disagree mid-update.
 */
export interface AttachOutcome {
  meta: SessionMeta;
  /** Most recently used first. */
  grants: GrantRecord[];
}

/** The Settings backups line: size plus the retention window the GC
    actually enforces — stated from one source so copy can never drift. */
export interface BackupStats {
  totalBytes: number;
  retentionDays: number;
}

/** Where macOS stands on notifications from this app. `unavailable` is a
    run outside an app bundle (the dev binary), where macOS delivers none. */
export type NotificationPermission =
  "granted" | "denied" | "undetermined" | "unavailable";

/** The user clicked a notification: open this task. */
export interface OpenTask {
  sessionId: string;
}

/** A gated tool call waiting on the user's decision. */
export interface PendingApproval {
  requestId: string;
  callId: string;
  tool: string;
  tier: RiskTier;
  summary: string;
  args: unknown;
  destructive: boolean;
  canRemember: boolean;
  /** Set when this is the blast-radius pause card: mutations a remembered
      rule auto-approved this run before the gate stopped to check in. */
  pausedAfter?: number;
  /** Set when the pre-mutation backup failed: approving this card is the
      explicit "proceed without backup" override. */
  backupError?: string;
  /** Beside backupError: approving first re-takes a backup of the file's
      current version. False when nothing will be re-taken (shell trees; a
      re-take that already failed). */
  backupRearm?: boolean;
  /** The boundary approving would lift (fail-closed confinement): this is
      the escalation card, visually distinct and never rememberable. */
  escalation?: string;
  /** Destructive cards only: each entry bound for the Trash with its kind
      and size, and the model's stated reason — computed when the card was
      made and carried by the log, so a restored card shows the same list. */
  trashDetail?: TrashDetail;
  /** The exact text the call would write, when the engine composes it
      (a skill save): shown whole, and carried by the log so a restored
      card shows the same. */
  preview?: string;
  /** Every path the call names, spelled as the call wrote them: the files
      it reads (a picture a new document places) as well as the one it
      writes. Carried by the log; empty on cards from older logs, which
      list the call's own path arguments. */
  paths: string[];
}
