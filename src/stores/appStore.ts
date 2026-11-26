/**
 * App-wide state: settings, profiles, and the session list.
 *
 * The backend owns the truth; this store is a cache that every mutation
 * writes through, so a reload always agrees with disk.
 */

import { create } from "zustand";
import * as api from "@/ipc/commands";
import { toItems, useTaskStore } from "@/stores/taskStore";
import { transcriptMarkdown } from "@/lib/transcriptExport";
import type {
  AppSettings,
  Appearance,
  DamagedProject,
  Disclaimer,
  GrantRecord,
  KeyChange,
  ModelConfig,
  PermissionMode,
  Profile,
  ProfileChange,
  Project,
  SearchKind,
  SessionMeta,
  UpdateState,
} from "@/ipc/types";

/**
 * Bumped by every local mutation and by each scan that starts. A scan whose
 * epoch is stale when it resolves is discarded rather than overwriting newer
 * state with an older snapshot of the disk.
 */
let listEpoch = 0;

interface AppStore {
  ready: boolean;
  appVersion: string;
  settings: AppSettings | null;
  /** The disclaimer still to be agreed to. */
  disclaimer: Disclaimer | null;
  /** Where updating stands; replaced whole by each engine event. */
  updates: UpdateState | null;
  /** Models whose tool-use check is running or waiting its turn, once per
      check asked for. */
  checkingModels: string[];
  /** Why a model's last check could not tell, by model id. */
  checkProblems: Record<string, string>;
  profiles: Profile[];
  projects: Project[];
  /** Project folders whose file could not be read: shown in the sidebar
      with a Remove control, never silently skipped. */
  damagedProjects: DamagedProject[];
  sessions: SessionMeta[];
  /** Persistent folder grants, most recently used first. */
  grants: GrantRecord[];
  activeProfileId: string;
  /** Sidebar filter: null shows every profile's sessions. */
  profileFilter: string | null;
  /** The project whose window fills the main area, or null when a task
      (or nothing) is open there instead. */
  openProjectId: string | null;
  creatingProject: boolean;
  error: string | null;
  /** A quiet, transient message — the error line's calm sibling. Keyed
      so the same text twice still reads as a new notice. */
  notice: { id: number; text: string } | null;

  /** Resolves with the task a notification click asked for during
      launch, if any. */
  bootstrap: () => Promise<string | null>;
  agreeToDisclaimer: () => Promise<void>;
  setUpdates: (updates: UpdateState) => void;
  finishTips: () => Promise<void>;
  setAppearance: (appearance: Appearance) => Promise<void>;
  setNotifications: (enabled: boolean) => Promise<void>;
  /** The task view's details rail, remembered across launches. */
  setRailOpen: (open: boolean) => Promise<void>;
  refreshSessions: () => Promise<void>;
  /** New task, in a project when one is given (its folders seed the task). */
  createSession: (projectId?: string) => Promise<SessionMeta>;
  saveProject: (project: Project) => Promise<void>;
  deleteProject: (projectId: string) => Promise<void>;
  setOpenProject: (projectId: string | null) => void;
  setCreatingProject: (open: boolean) => void;
  /** Cut a new task from a session's history at one of its entries. */
  branchSession: (
    sessionId: string,
    entryId: string,
    title: string,
  ) => Promise<SessionMeta>;
  renameSession: (id: string, title: string) => Promise<void>;
  deleteSession: (id: string) => Promise<void>;
  /** Resolves false when the save panel is cancelled. */
  exportTranscript: (id: string) => Promise<boolean>;
  setProfileFilter: (profileId: string | null) => void;
  saveProfile: (profile: Profile) => Promise<void>;
  setActiveProfile: (profileId: string) => Promise<void>;
  /** Removes a profile after moving its tasks to `moveTasksTo`. Resolves
      with the problem to show when the move could not finish — the lists
      are applied either way, as the backend reports them. */
  deleteProfile: (
    profileId: string,
    moveTasksTo: string,
  ) => Promise<string | null>;
  /** Moves every task whose profile no longer exists into `profileId`. */
  adoptOrphanedTasks: (profileId: string) => Promise<string | null>;
  /** Opening a task from another profile switches the active profile to
      match, with a notice. The task's own profile never changes. */
  followTaskProfile: (sessionId: string) => Promise<void>;
  attachFolder: (
    sessionId: string,
    path: string,
    persist: boolean,
  ) => Promise<void>;
  detachFolder: (sessionId: string, path: string) => Promise<void>;
  revokeGrant: (path: string) => Promise<void>;
  setPermissionMode: (sessionId: string, mode: PermissionMode) => Promise<void>;
  saveModel: (config: ModelConfig, key: KeyChange) => Promise<void>;
  deleteModel: (configId: string) => Promise<void>;
  chooseModel: (configId: string, sessionId: string | null) => Promise<void>;
  checkToolUse: (configId: string) => Promise<void>;
  addSearchProvider: (kind: SearchKind, apiKey: string) => Promise<void>;
  replaceSearchKey: (providerId: string, apiKey: string) => Promise<void>;
  deleteSearchProvider: (providerId: string) => Promise<void>;
  setSearchProvider: (
    sessionId: string,
    providerId: string | null,
  ) => Promise<void>;
  setError: (message: string | null) => void;
  setNotice: (text: string | null) => void;
}

export const useAppStore = create<AppStore>((set, get) => ({
  ready: false,
  appVersion: "",
  settings: null,
  disclaimer: null,
  updates: null,
  checkingModels: [],
  checkProblems: {},
  profiles: [],
  projects: [],
  damagedProjects: [],
  sessions: [],
  grants: [],
  activeProfileId: "",
  profileFilter: null,
  openProjectId: null,
  creatingProject: false,
  error: null,
  notice: null,

  bootstrap: async () => {
    const data = await api.getBootstrap();
    set({
      ready: true,
      appVersion: data.appVersion,
      settings: data.settings,
      profiles: data.profiles,
      projects: data.projects,
      damagedProjects: data.damagedProjects,
      sessions: data.sessions,
      grants: data.grants,
      activeProfileId: data.activeProfileId,
      disclaimer: data.disclaimer,
      updates: data.updates,
    });
    return data.openTask;
  },

  setUpdates: (updates) => set({ updates }),

  agreeToDisclaimer: async () => {
    const disclaimer = get().disclaimer;
    if (!disclaimer) return;
    const settings = await api.agreeToDisclaimer(disclaimer.version);
    set({ settings, disclaimer: null });
  },

  finishTips: async () => {
    await api.finishTips();
    const settings = get().settings;
    if (settings) set({ settings: { ...settings, onboarded: true } });
  },

  setAppearance: async (appearance) => {
    await api.setAppearance(appearance);
    const settings = get().settings;
    if (settings) set({ settings: { ...settings, appearance } });
  },

  setNotifications: async (enabled) => {
    await api.setNotifications(enabled);
    const settings = get().settings;
    if (settings) set({ settings: { ...settings, notifications: enabled } });
  },

  setRailOpen: async (open) => {
    await api.setRailOpen(open);
    const settings = get().settings;
    if (settings) set({ settings: { ...settings, rail_open: open } });
  },

  /**
   * Replace the list from disk. A scan takes a while, so any local change
   * that lands while one is in flight wins: applying a snapshot taken before
   * that change would resurrect a deleted task or hide a new one.
   */
  refreshSessions: async () => {
    const startedAt = ++listEpoch;
    const sessions = await api.listSessions();
    // Stale snapshot (a local change landed mid-scan), or the list is held
    // because a row is being edited. Either way, schedule a fresh read
    // rather than dropping it: what the disk gained meanwhile would
    // otherwise never appear. Checking the hold *here* rather than before
    // the read is what makes it reliable — only applying the result
    // re-sorts the DOM and blurs the editor.
    if (startedAt !== listEpoch || listHeld()) {
      scheduleRefresh();
      return;
    }
    set({ sessions });
  },

  createSession: async (projectId) => {
    const { session, replaced } = await api.createSession(undefined, projectId);
    listEpoch += 1; // invalidate any scan started before this task existed
    // The fresh task may be a recycled blank the list already shows —
    // replace by id — and the blanks it swept away leave the list. One
    // of those may be the open view; clear it as the delete path does.
    const gone = new Set(replaced);
    set({
      sessions: [
        session,
        ...get().sessions.filter((s) => s.id !== session.id && !gone.has(s.id)),
      ],
    });
    const open = useTaskStore.getState().sessionId;
    if (open && gone.has(open)) useTaskStore.getState().clear();
    return session;
  },

  saveProject: async (project) => {
    const listing = await api.saveProject(project);
    set({ projects: listing.projects, damagedProjects: listing.damaged });
  },

  deleteProject: async (projectId) => {
    const listing = await api.deleteProject(projectId);
    // A window showing a deleted project would be a view of nothing; the
    // main area falls back to the open task.
    set({
      projects: listing.projects,
      damagedProjects: listing.damaged,
      openProjectId:
        get().openProjectId === projectId ? null : get().openProjectId,
    });
  },

  setOpenProject: (projectId) => set({ openProjectId: projectId }),

  setCreatingProject: (open) => set({ creatingProject: open }),

  branchSession: async (sessionId, entryId, title) => {
    const session = await api.branchSession(sessionId, entryId, title);
    listEpoch += 1;
    set({ sessions: [session, ...get().sessions] });
    return session;
  },

  renameSession: async (id, title) => {
    const updated = await api.renameSession(id, title);
    listEpoch += 1;
    set({ sessions: get().sessions.map((s) => (s.id === id ? updated : s)) });
  },

  deleteSession: async (id) => {
    await api.deleteSession(id);
    listEpoch += 1;
    set({ sessions: get().sessions.filter((s) => s.id !== id) });
    // Deleting the session you are looking at has to close the view too,
    // or the transcript stays on screen with a composer that writes to a
    // session which no longer exists.
    if (useTaskStore.getState().sessionId === id) {
      useTaskStore.getState().clear();
    }
    useTaskStore.getState().forget(id);
  },

  exportTranscript: async (id) => {
    const { sessions, projects } = get();
    const session = sessions.find((s) => s.id === id);
    if (!session) return false;
    const transcript = await api.getTranscript(id);
    const when = (ms: number) =>
      new Date(ms).toLocaleString(undefined, { dateStyle: "long", timeStyle: "short" });
    const parentId = session.parent_session_id;
    const shown = useTaskStore.getState();
    const isOpen = shown.sessionId === id;
    const error = isOpen ? shown.error?.split("\n")[0].trim() : undefined;
    const status = isOpen ? shown.status : session.status;
    const closing =
      status === "running" || session.status === "running"
        ? "The task was still working when this was exported."
        : error
          ? `When this was exported, the task showed this error: ${error}`
          : status === "awaiting_approval"
            ? "The task was waiting for your approval when this was exported."
            : status === "awaiting_answer"
              ? "The task was waiting for your answer when this was exported."
              : undefined;
    const text = transcriptMarkdown(
      {
        title: session.title,
        created: when(session.created_at),
        exported: when(Date.now()),
        project: projects.find((p) => p.id === session.project_id)?.name,
        folders: session.session_grants,
        ...(parentId
          ? { branchedFrom: sessions.find((s) => s.id === parentId)?.title ?? null }
          : {}),
        ...(closing ? { closing } : {}),
      },
      toItems(transcript.entries, transcript.answered, transcript.files, transcript.labels),
      transcript.files,
    );
    return api.exportTranscript(session.title, text);
  },

  setProfileFilter: (profileId) => set({ profileFilter: profileId }),

  saveProfile: async (profile) =>
    set({ profiles: await api.saveProfile(profile) }),

  setActiveProfile: async (profileId) => {
    await api.setActiveProfile(profileId);
    const settings = get().settings;
    set({
      activeProfileId: profileId,
      settings: settings
        ? { ...settings, active_profile_id: profileId }
        : settings,
    });
  },

  deleteProfile: (profileId, moveTasksTo) =>
    applyProfileChange(() => api.deleteProfile(profileId, moveTasksTo)),

  adoptOrphanedTasks: (profileId) =>
    applyProfileChange(() => api.adoptOrphanedTasks(profileId)),

  // Follows run one after another (fix-round review): two opens within
  // one IPC round trip raced — the second read a pre-await snapshot and
  // skipped its switch, then the first landed on a task no longer open.
  // In order, each reads the state the previous one left, and the task
  // opened last decides.
  followTaskProfile: (sessionId) => {
    const link = followChain.then(async () => {
      const { sessions, profiles, activeProfileId } = get();
      const task = sessions.find((s) => s.id === sessionId);
      if (!task || task.profile_id === activeProfileId) return;
      // A task whose profile no longer exists has nothing to switch to:
      // its row says "Unknown profile", and the Profiles pane offers
      // the move.
      const profile = profiles.find((p) => p.id === task.profile_id);
      if (!profile) return;
      await get().setActiveProfile(profile.id);
      get().setNotice(`Switched to the ${profile.name} profile`);
    });
    // A failed follow must not stall every later one. Strictly in order,
    // with no time bound (third round): a bound let a slow follow land
    // late and override the newer one — the race this chain exists to
    // prevent — and set_active_profile is a synchronous command that
    // returns or takes the process with it.
    followChain = link.catch(() => {});
    return link;
  },

  attachFolder: async (sessionId, path, persist) => {
    // One await, then one synchronous set: reading get().sessions across a
    // second await applied a pre-await snapshot over whatever a concurrent
    // refresh had put there, and a rejected second call skipped the meta
    // update entirely.
    const { meta, grants } = await api.attachFolder(sessionId, path, persist);
    listEpoch += 1;
    set({
      sessions: get().sessions.map((s) => (s.id === sessionId ? meta : s)),
      grants,
    });
  },

  detachFolder: async (sessionId, path) => {
    const updated = await api.detachFolder(sessionId, path);
    listEpoch += 1;
    set({
      sessions: get().sessions.map((s) => (s.id === sessionId ? updated : s)),
    });
  },

  revokeGrant: async (path) => set({ grants: await api.revokeGrant(path) }),

  setPermissionMode: async (sessionId, mode) => {
    const updated = await api.setPermissionMode(sessionId, mode);
    listEpoch += 1;
    const settings = get().settings;
    set({
      sessions: get().sessions.map((s) => (s.id === sessionId ? updated : s)),
      // The backend also remembers the mode as the next task's default.
      settings: settings
        ? { ...settings, last_permission_mode: mode }
        : settings,
    });
  },

  saveModel: async (config, key) =>
    set({ settings: await api.saveModelConfig(config, key) }),

  deleteModel: async (configId) =>
    set({ settings: await api.deleteModelConfig(configId) }),

  chooseModel: async (configId, sessionId) => {
    const updated = await api.chooseModel(configId, sessionId);
    if (updated) listEpoch += 1;
    const settings = get().settings;
    set({
      sessions: updated
        ? get().sessions.map((s) => (s.id === updated.id ? updated : s))
        : get().sessions,
      settings: settings
        ? { ...settings, active_model_id: configId }
        : settings,
    });
  },

  checkToolUse: async (configId) => {
    set((s) => {
      const { [configId]: _cleared, ...checkProblems } = s.checkProblems;
      return { checkingModels: [...s.checkingModels, configId], checkProblems };
    });
    try {
      const settings = await api.checkToolUse(configId);
      set((s) => {
        const { [configId]: _answered, ...checkProblems } = s.checkProblems;
        return { settings, checkProblems };
      });
    } catch (e) {
      const reason = String(e);
      set((s) => ({
        checkProblems: { ...s.checkProblems, [configId]: reason },
      }));
    } finally {
      set((s) => {
        const checkingModels = [...s.checkingModels];
        checkingModels.splice(checkingModels.indexOf(configId), 1);
        return { checkingModels };
      });
    }
  },

  addSearchProvider: async (kind, apiKey) =>
    set({ settings: await api.addSearchProvider(kind, apiKey) }),

  replaceSearchKey: async (providerId, apiKey) =>
    set({ settings: await api.setSearchApiKey(providerId, apiKey) }),

  deleteSearchProvider: async (providerId) =>
    set({ settings: await api.deleteSearchProvider(providerId) }),

  setSearchProvider: async (sessionId, providerId) => {
    const updated = await api.setSearchProvider(sessionId, providerId);
    listEpoch += 1;
    const settings = get().settings;
    set({
      sessions: get().sessions.map((s) => (s.id === sessionId ? updated : s)),
      settings: settings
        ? { ...settings, last_search_provider_id: providerId }
        : settings,
    });
  },

  setError: (message) => set({ error: message }),

  setNotice: (text) => set({ notice: text ? { id: ++noticeSeq, text } : null }),
}));

let noticeSeq = 0;
let followChain: Promise<void> = Promise.resolve();

/** Test seam: forget a follow left pending between cases. */
export function resetFollowChainForTests() {
  followChain = Promise.resolve();
}

/**
 * Run a profile move and apply its reply: both lists and the active
 * profile in one step — the moved tasks changed owner in place (order
 * kept), and removing the active profile re-aims it at the one that took
 * its tasks. A filter naming a profile that is gone falls back to All. A
 * move that could not finish still comes back this way (third round):
 * the backend reports the lists as disk has them plus the problem, so
 * nothing here re-reads to work out what a failure left behind — the
 * problem is handed to the caller to show. A rejection means nothing
 * changed or the final read failed; the guarded refresh (epoch-checked,
 * hold-aware) is asked for a fresh list, and the error goes up at once.
 */
async function applyProfileChange(
  move: () => Promise<ProfileChange>,
): Promise<string | null> {
  let change: ProfileChange;
  try {
    change = await move();
  } catch (e) {
    void useAppStore
      .getState()
      .refreshSessions()
      .catch(() => {});
    throw e;
  }
  listEpoch += 1;
  const { settings, profileFilter } = useAppStore.getState();
  useAppStore.setState({
    profiles: change.profiles,
    sessions: change.sessions,
    activeProfileId: change.activeProfileId,
    profileFilter:
      profileFilter && !change.profiles.some((p) => p.id === profileFilter)
        ? null
        : profileFilter,
    settings: settings
      ? { ...settings, active_profile_id: change.activeProfileId }
      : settings,
  });
  return change.problem;
}

// Runs change what the sidebar shows — a send can retitle the session, and
// settling updates its status and sort order on disk. Re-reading the list on
// every run-state transition keeps the sidebar honest without threading
// callbacks through the task store (which must not import this one back).
//
// The read walks every session's meta.json, so rapid transitions coalesce:
// at most one scan in flight, plus one trailing scan if anything changed
// while it ran. Dropping the trailing scan instead would leave the sidebar
// missing a run's final title/status update whenever the last transition
// landed mid-read.
let refreshing = false;
let trailing = false;
let held = false;

/** True while a row is being edited and the list must not re-sort. */
export function listHeld() {
  return held;
}

/** Ask for a refresh; it runs as soon as one is allowed. */
function scheduleRefresh() {
  trailing = true;
  drainRefresh();
}

/** A task's row changed in the backend — a status the engine wrote, a
    run's end — so the list is re-read, after the write. */
export function refreshSessionsSoon() {
  scheduleRefresh();
}

function drainRefresh() {
  if (refreshing || held || !trailing) return;
  trailing = false;
  refreshing = true;
  useAppStore
    .getState()
    .refreshSessions()
    .catch(() => {
      // A failed refresh keeps the current list; the next transition retries.
    })
    .finally(() => {
      refreshing = false;
      drainRefresh();
    });
}

useTaskStore.subscribe((state, prev) => {
  if (state.status === prev.status) return;
  if (!useAppStore.getState().ready) return;
  scheduleRefresh();
});

/**
 * Suspend sidebar refreshes while the user is editing a row, then run any
 * refresh that was deferred. A refresh re-sorts the list, which moves rows
 * in the DOM, blurs the open editor, and makes its blur handler commit a
 * half-typed title. Held state is a UI concern, so it lives beside the
 * subscription rather than in the store.
 */
export function holdSessionList(hold: boolean) {
  held = hold;
  if (!hold) drainRefresh();
}

/** Test seam: forget in-flight/deferred refresh state between cases. */
export function resetSessionListScheduler() {
  refreshing = false;
  trailing = false;
  held = false;
}

/**
 * The sidebar's one visibility rule: profile filter, project filter, and
 * title search all AND together. Pure, so it can be tested without a DOM.
 */
export function filterSessions(
  sessions: SessionMeta[],
  filters: { profile: string | null; project: string | null; query: string },
): SessionMeta[] {
  const needle = filters.query.trim().toLowerCase();
  return sessions.filter(
    (s) =>
      (!filters.profile || s.profile_id === filters.profile) &&
      (!filters.project || s.project_id === filters.project) &&
      (!needle || s.title.toLowerCase().includes(needle)),
  );
}

/** The task's model; null when none was chosen or it was removed. */
export function taskModel(
  settings: AppSettings | null,
  session: SessionMeta | undefined,
): ModelConfig | null {
  if (!settings || !session?.model_id) return null;
  return settings.model_configs.find((m) => m.id === session.model_id) ?? null;
}
