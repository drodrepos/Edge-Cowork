/**
 * Typed wrappers over the Tauri commands. Everything the UI does to the
 * backend goes through this file — no bare `invoke` calls elsewhere.
 */

import { Channel, invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import type {
  AgentEvent,
  AppSettings,
  Appearance,
  AskUserArgs,
  AttachOutcome,
  BackupStats,
  Bootstrap,
  DiscoveredEndpoint,
  FilePicture,
  GrantRecord,
  KeyChange,
  ModelConfig,
  NewTask,
  NotificationPermission,
  OpenTask,
  Origin,
  PermissionMode,
  Profile,
  ProfileChange,
  Project,
  ProjectsListing,
  RestartOutcome,
  SearchKind,
  SentMessage,
  SessionMeta,
  SessionStatus,
  SkillSummary,
  SkillText,
  Transcript,
  UpdateState,
} from "./types";

export const getBootstrap = () => invoke<Bootstrap>("get_bootstrap");

// -- first run

export const agreeToDisclaimer = (version: string) =>
  invoke<AppSettings>("agree_to_disclaimer", { version });

export const finishTips = () => invoke<void>("finish_tips");

export const quitApp = () => invoke<void>("quit_app");

export const onMenuSettings = (handler: () => void) =>
  listen("menu://settings", () => handler());

export const onMenuShowTips = (handler: () => void) =>
  listen("menu://show-tips", () => handler());

// -- updates

export const onMenuCheckUpdates = (handler: () => void) =>
  listen("menu://check-updates", () => handler());

export const onUpdateState = (handler: (state: UpdateState) => void) =>
  listen<UpdateState>("updates://state", (event) => handler(event.payload));

export const getUpdateState = () => invoke<UpdateState>("get_update_state");

export const setUpdateChecks = (enabled: boolean) =>
  invoke<UpdateState>("set_update_checks", { enabled });

export const checkForUpdates = () => invoke<UpdateState>("check_for_updates");

export const downloadUpdate = () => invoke<UpdateState>("download_update");

export const restartToUpdate = (force: boolean) =>
  invoke<RestartOutcome>("restart_to_update", { force });

export const updateNow = () => invoke<UpdateState>("update_now");

export const setAppearance = (appearance: Appearance) =>
  invoke<void>("set_appearance", { appearance });

// -- notifications

export const setNotifications = (enabled: boolean) =>
  invoke<void>("set_notifications", { enabled });

export const notificationPermission = () =>
  invoke<NotificationPermission>("notification_permission");

export const openNotificationSettings = () =>
  invoke<void>("open_notification_settings");

/** Fires when a task's row changed on disk: every status the engine
    writes, and every run's end, park, or failure. */
export const onTaskChanged = (handler: () => void) =>
  listen("task://changed", () => handler());

/** Fires when the user clicks a task's notification. */
export const onOpenTask = (handler: (open: OpenTask) => void) =>
  listen<OpenTask>("notification://open", (event) => handler(event.payload));

// -- sessions

export const listSessions = () => invoke<SessionMeta[]>("list_sessions");

export const createSession = (title?: string, projectId?: string) =>
  invoke<NewTask>("create_session", {
    title: title ?? null,
    projectId: projectId ?? null,
  });

export const renameSession = (sessionId: string, title: string) =>
  invoke<SessionMeta>("rename_session", { sessionId, title });

export const deleteSession = (sessionId: string) =>
  invoke<void>("delete_session", { sessionId });

// -- projects

export const saveProject = (project: Project) =>
  invoke<ProjectsListing>("save_project", { project });

export const deleteProject = (projectId: string) =>
  invoke<ProjectsListing>("delete_project", { projectId });

export const branchSession = (
  sessionId: string,
  entryId: string,
  title: string,
) => invoke<SessionMeta>("branch_session", { sessionId, entryId, title });

export const getTranscript = (sessionId: string) =>
  invoke<Transcript>("get_transcript", { sessionId });

// -- runs

export const sendMessage = (sessionId: string, content: string) =>
  invoke<SentMessage>("send_message", { sessionId, content });

/**
 * Drive the session, streaming engine events into `onEvent`. Resolves with
 * the status the session settled on (idle, or parked awaiting input).
 */
export function runTurn(
  sessionId: string,
  onEvent: (event: AgentEvent) => void,
): Promise<SessionStatus> {
  const channel = new Channel<AgentEvent>();
  channel.onmessage = onEvent;
  return invoke<SessionStatus>("run_turn", { sessionId, onEvent: channel });
}

/**
 * Answer a parked approval and continue the run. `requestId` names the
 * card being answered: the engine rejects a stale id, so a click that
 * races a card swap can never answer a card the user has not seen.
 */
export function resolveApproval(
  sessionId: string,
  requestId: string,
  decision: { approved: boolean; message?: string; remember?: boolean },
  onEvent: (event: AgentEvent) => void,
): Promise<SessionStatus> {
  const channel = new Channel<AgentEvent>();
  channel.onmessage = onEvent;
  return invoke<SessionStatus>("resolve_approval", {
    sessionId,
    requestId,
    approved: decision.approved,
    message: decision.message ?? null,
    remember: decision.remember ?? false,
    onEvent: channel,
  });
}

/**
 * Answer a parked question set and continue the run. `callId` AND
 * `questions` name the card being answered — the id plus the exact
 * question set displayed, because models reuse call ids — so a submit
 * that races a card swap can never answer questions the user has not
 * seen. Pass null answers to skip, which tells the model to proceed
 * with sensible defaults.
 */
export function answerQuestion(
  sessionId: string,
  callId: string,
  questions: AskUserArgs,
  answers: Record<string, string> | null,
  onEvent: (event: AgentEvent) => void,
): Promise<SessionStatus> {
  const channel = new Channel<AgentEvent>();
  channel.onmessage = onEvent;
  return invoke<SessionStatus>("answer_question", {
    sessionId,
    callId,
    questions,
    answers,
    onEvent: channel,
  });
}

export const stopTask = (sessionId: string) =>
  invoke<boolean>("stop_task", { sessionId });

// -- profiles

export const listProfiles = () => invoke<Profile[]>("list_profiles");

export const saveProfile = (profile: Profile) =>
  invoke<Profile[]>("save_profile", { profile });

/** Removes a profile after moving its tasks to `moveTasksTo`. */
export const deleteProfile = (profileId: string, moveTasksTo: string) =>
  invoke<ProfileChange>("delete_profile", { profileId, moveTasksTo });

/** Moves every task whose profile no longer exists into `profileId`. */
export const adoptOrphanedTasks = (profileId: string) =>
  invoke<ProfileChange>("adopt_orphaned_tasks", { profileId });

export const setActiveProfile = (profileId: string) =>
  invoke<void>("set_active_profile", { profileId });

/** Applies from the next drive; also becomes the default for new tasks. */
export const setPermissionMode = (sessionId: string, mode: PermissionMode) =>
  invoke<SessionMeta>("set_permission_mode", { sessionId, mode });

// -- backups

export const backupStats = () => invoke<BackupStats>("backup_stats");

/** Deletes every session's backups; sessions themselves are untouched. */
export const clearBackups = () => invoke<BackupStats>("clear_backups");

/** Reveal a session's backups folder in Finder (restore is Finder-level). */
export const revealBackups = (sessionId: string) =>
  invoke<void>("reveal_backups", { sessionId });

/** Resolves false when the save panel is cancelled. */
export const exportTranscript = (title: string, text: string) =>
  invoke<boolean>("export_transcript", { title, text });

// -- skills

export const listSkills = () => invoke<SkillSummary[]>("list_skills");

export const duplicateSkill = (name: string) =>
  invoke<SkillSummary[]>("duplicate_skill", { name });

export const revealSkillsFolder = () => invoke<void>("reveal_skills_folder");

/** One listed skill, whole: its guidance and its other files' names. */
export const readSkill = (origin: Origin, name: string) =>
  invoke<SkillText>("read_skill", { origin, name });

/** Select one of the user's own skills in Finder. */
export const revealSkill = (name: string) =>
  invoke<void>("reveal_skill", { name });

// -- the details rail

export const setRailOpen = (open: boolean) =>
  invoke<void>("set_rail_open", { open });

/** Select an entry of the task's folders in Finder. */
export const revealPath = (sessionId: string, path: string) =>
  invoke<void>("reveal_path", { sessionId, path });

/** The first page of a file of the task's folders, as the file is now,
    or null when the picture whose mark is `have` is still the file's.
    Rejects, in the host's words, when the file cannot be reached. */
export const filePicture = (
  sessionId: string,
  path: string,
  have: string | null,
) => invoke<FilePicture | null>("file_picture", { sessionId, path, have });

/** Open a file of the task's folders in its own program. */
export const openFile = (sessionId: string, path: string) =>
  invoke<void>("open_file", { sessionId, path });

// -- folder grants

export const listGrants = () => invoke<GrantRecord[]>("list_grants");

/** Removes the persistent grant only; sessions that attached it keep access. */
export const revokeGrant = (path: string) =>
  invoke<GrantRecord[]>("revoke_grant", { path });

/** `persist` is the dialog's "Always allow". One reply carries both the
    updated meta and the refreshed grant list. */
export const attachFolder = (
  sessionId: string,
  path: string,
  persist: boolean,
) => invoke<AttachOutcome>("attach_folder", { sessionId, path, persist });

export const detachFolder = (sessionId: string, path: string) =>
  invoke<SessionMeta>("detach_folder", { sessionId, path });

// -- settings and models

export const getSettings = () => invoke<AppSettings>("get_settings");

export const saveModelConfig = (config: ModelConfig, key: KeyChange) =>
  invoke<AppSettings>("save_model_config", { config, key });

export const deleteModelConfig = (configId: string) =>
  invoke<AppSettings>("delete_model_config", { configId });

/** The model becomes the task's, when a task is open, and Active. */
export const chooseModel = (configId: string, sessionId: string | null) =>
  invoke<SessionMeta | null>("choose_model", { configId, sessionId });

/** Rejects with the reason when the check could not tell. */
export const checkToolUse = (configId: string) =>
  invoke<AppSettings>("check_tool_use", { configId });

// -- web search

export const addSearchProvider = (kind: SearchKind, apiKey: string) =>
  invoke<AppSettings>("add_search_provider", { kind, apiKey });

/** Overwrites the provider's saved key; the provider and every task's
    selection stay as they are. */
export const setSearchApiKey = (providerId: string, apiKey: string) =>
  invoke<AppSettings>("set_search_api_key", { providerId, apiKey });

/** Removes the provider and its key; tasks that selected it read as Search off. */
export const deleteSearchProvider = (providerId: string) =>
  invoke<AppSettings>("delete_search_provider", { providerId });

/** Null is Search off. Applies from the next drive; also becomes the
    default for new tasks. */
export const setSearchProvider = (
  sessionId: string,
  providerId: string | null,
) => invoke<SessionMeta>("set_search_provider", { sessionId, providerId });

export const detectLocalServers = () =>
  invoke<DiscoveredEndpoint[]>("detect_local_servers");
