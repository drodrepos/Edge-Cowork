/**
 * App-wide state: settings, profiles, and the session list.
 *
 * The backend owns the truth; this store is a cache that every mutation
 * writes through, so a reload always agrees with disk.
 */

import { create } from "zustand";
import * as api from "@/ipc/commands";
import { useTaskStore } from "@/stores/taskStore";
import type {
  Appearance,
  AppSettings,
  DamagedProject,
  GrantRecord,
  ModelConfig,
  PermissionMode,
  Profile,
  ProfileChange,
  Project,
  SessionMeta,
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
  error: string | null;
  /** A quiet, transient message — the error line's calm sibling. Keyed
      so the same text twice still reads as a new notice. */
  notice: { id: number; text: string } | null;

  bootstrap: () => Promise<void>;
  setAppearance: (appearance: Appearance) => Promise<void>;
  refreshSessions: () => Promise<void>;
  /** New task, in a project when one is given (its folders seed the task). */
  createSession: (projectId?: string) => Promise<SessionMeta>;
  saveProject: (project: Project) => Promise<void>;
  deleteProject: (projectId: string) => Promise<void>;
  setOpenProject: (projectId: string | null) => void;
  /** Cut a new task from a session's history at one of its entries. */
  branchSession: (
    sessionId: string,
    entryId: string,
    title: string,
  ) => Promise<SessionMeta>;
  renameSession: (id: string, title: string) => Promise<void>;
  deleteSession: (id: string) => Promise<void>;
  setProfileFilter: (profileId: string | null) => void;
  saveProfile: (profile: Profile) => Promise<void>;
  setActiveProfile: (profileId: string) => Promise<void>;
  /** Removes a profile after moving its tasks to `moveTasksTo`. */
  deleteProfile: (profileId: string, moveTasksTo: string) => Promise<void>;
  /** Moves every task whose profile no longer exists into `profileId`. */
  adoptOrphanedTasks: (profileId: string) => Promise<void>;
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
  saveModel: (config: ModelConfig) => Promise<void>;
  deleteModel: (configId: string) => Promise<void>;
  setActiveModel: (configId: string) => Promise<void>;
  setModelApiKey: (configId: string, apiKey: string | null) => Promise<void>;
  setError: (message: string | null) => void;
  setNotice: (text: string | null) => void;
}

export const useAppStore = create<AppStore>((set, get) => ({
  ready: false,
  appVersion: "",
  settings: null,
  profiles: [],
  projects: [],
  damagedProjects: [],
  sessions: [],
  grants: [],
  activeProfileId: "",
  profileFilter: null,
  openProjectId: null,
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
    });
  },

  setAppearance: async (appearance) => {
    await api.setAppearance(appearance);
    const settings = get().settings;
    if (settings) set({ settings: { ...settings, appearance } });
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

  deleteProfile: async (profileId, moveTasksTo) =>
    applyProfileChange(() => api.deleteProfile(profileId, moveTasksTo)),

  adoptOrphanedTasks: async (profileId) =>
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
    // A failed follow must not stall every later one — nor a follow that
    // never settles (second fix round): the ones behind it wait a bounded
    // time, then go ahead.
    followChain = Promise.race([link.catch(() => {}), sleep(FOLLOW_WAIT_MS)]);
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

  saveModel: async (config) =>
    set({ settings: await api.saveModelConfig(config) }),

  deleteModel: async (configId) =>
    set({ settings: await api.deleteModelConfig(configId) }),

  setActiveModel: async (configId) => {
    await api.setActiveModel(configId);
    const settings = get().settings;
    if (settings) set({ settings: { ...settings, active_model_id: configId } });
  },

  setModelApiKey: async (configId, apiKey) =>
    set({ settings: await api.setModelApiKey(configId, apiKey) }),

  setError: (message) => set({ error: message }),

  setNotice: (text) => set({ notice: text ? { id: ++noticeSeq, text } : null }),
}));

let noticeSeq = 0;
let followChain: Promise<void> = Promise.resolve();
/** How long a follow waits on the one before it before going ahead. */
const FOLLOW_WAIT_MS = 10_000;

function sleep(ms: number): Promise<void> {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

/** Test seam: forget a follow left pending between cases. */
export function resetFollowChainForTests() {
  followChain = Promise.resolve();
}

/**
 * Run a profile move and apply its reply: both lists and the active
 * profile in one step — the moved tasks changed owner in place (order
 * kept), and removing the active profile re-aims it at the one that took
 * its tasks. A filter naming a profile that is gone falls back to All
 * (fix-round review: it stayed, and Recents read "No tasks match."
 * behind a blank control). A move that could not finish still changed
 * what it could — tasks, and possibly the profile record too — so disk
 * is re-read before the error goes up. Not awaited (second fix round):
 * the error must reach the dialog even if that read hangs on the same
 * volume that failed the move.
 */
async function applyProfileChange(move: () => Promise<ProfileChange>) {
  let change: ProfileChange;
  try {
    change = await move();
  } catch (e) {
    void resyncFromDisk();
    throw e;
  }
  applyLists(change);
}

/** Profiles, tasks, and the active profile as the disk has them. */
async function resyncFromDisk() {
  try {
    const data = await api.getBootstrap();
    applyLists({
      profiles: data.profiles,
      sessions: data.sessions,
      activeProfileId: data.activeProfileId,
    });
  } catch {
    // The next run-state change re-reads the list; the pane's next
    // action re-reads the rest.
  }
}

function applyLists(change: ProfileChange) {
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

/** The model new tasks will use, if one is configured. */
export function activeModel(settings: AppSettings | null): ModelConfig | null {
  if (!settings?.active_model_id) return null;
  return (
    settings.model_configs.find((m) => m.id === settings.active_model_id) ??
    null
  );
}
