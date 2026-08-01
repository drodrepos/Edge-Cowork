/**
 * The IPC contract. These types mirror the serde shapes in edge-core and
 * src-tauri; if one side changes, this file changes with it.
 */

export type Appearance = "light" | "dark" | "system";
export type PermissionMode = "ask_every_time" | "ask_to_make_changes";
export type ModelKind = "local" | "cloud";
export type SearchMode = "harness" | "provider" | "none";

export type SessionStatus =
  | "idle"
  | "running"
  | "awaiting_approval"
  | "awaiting_answer"
  | "interrupted";

export type RiskTier =
  | "read"
  | "write"
  | "delete"
  | "shell"
  | "network"
  | "interaction";

export type ToolResultStatus = "ok" | "denied" | "error";

export interface ModelConfig {
  id: string;
  label: string;
  kind: ModelKind;
  base_url: string;
  model: string;
  has_api_key: boolean;
  context_window: number;
  temperature: number;
  search_mode: SearchMode;
}

export interface SearchConfig {
  provider: string;
  has_api_key: boolean;
}

export interface AppSettings {
  appearance: Appearance;
  last_permission_mode: PermissionMode;
  model_configs: ModelConfig[];
  active_model_id: string | null;
  active_profile_id: string | null;
  custom_endpoints: string[];
  search: SearchConfig | null;
  onboarded: boolean;
}

export interface Profile {
  id: string;
  name: string;
  instructions: string;
  created_at: number;
}

export interface SessionMeta {
  id: string;
  title: string;
  profile_id: string;
  project_id?: string | null;
  parent_session_id?: string | null;
  branch_entry_id?: string | null;
  status: SessionStatus;
  permission_mode: PermissionMode;
  model_label: string;
  created_at: number;
  updated_at: number;
}

export interface DiscoveredEndpoint {
  base_url: string;
  model_ids: string[];
}

export interface Bootstrap {
  settings: AppSettings;
  profiles: Profile[];
  sessions: SessionMeta[];
  activeProfileId: string;
  appVersion: string;
}

// ---------------------------------------------------------------- entries

export interface ToolCall {
  id: string;
  name: string;
  arguments: unknown;
}

/** One line of a session's log, tagged by `t` exactly as Rust writes it. */
export type SessionEntry =
  | { t: "user"; id: string; ts: number; content: string; queued?: boolean }
  | {
      t: "assistant";
      id: string;
      ts: number;
      content?: string | null;
      tool_calls?: ToolCall[];
      model: string;
      usage?: { input_tokens: number; output_tokens: number } | null;
      stop?: string | null;
      interrupted?: boolean;
    }
  | {
      t: "tool";
      call_id: string;
      name: string;
      status: ToolResultStatus;
      result: unknown;
    }
  | {
      t: "approval_request";
      id: string;
      call_id: string;
      tool: string;
      summary: string;
      risk: RiskTier;
    }
  | {
      t: "approval_decision";
      request_id: string;
      decision: "approved" | "denied";
      message?: string | null;
      remember?: boolean;
    }
  | { t: "event"; kind: string; data: unknown };

// ----------------------------------------------------------------- events

export interface PlanStep {
  title: string;
  status: "pending" | "active" | "done";
}

export interface AskOption {
  label: string;
  description: string;
}

export interface AskQuestion {
  question: string;
  header: string;
  options: AskOption[];
  multi_select?: boolean;
}

export interface AskUserRequest {
  questions: AskQuestion[];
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
}

/** Streamed from the engine while a turn runs. */
export type AgentEvent =
  | { type: "turnStarted"; turnId: string }
  | { type: "textDelta"; delta: string }
  | { type: "toolStarted"; callId: string; tool: string; summary: string }
  | {
      type: "toolFinished";
      callId: string;
      status: ToolResultStatus;
      summary: string;
    }
  | {
      type: "permissionRequest";
      requestId: string;
      callId: string;
      tool: string;
      tier: RiskTier;
      summary: string;
      args: unknown;
      destructive: boolean;
      canRemember: boolean;
    }
  | { type: "askUser"; callId: string; questions: AskUserRequest }
  | { type: "progress"; steps: PlanStep[]; note?: string }
  | { type: "taskState"; state: SessionStatus }
  | { type: "turnFinished"; durationMs: number; actionCount: number }
  | { type: "error"; message: string; recoverable: boolean };
