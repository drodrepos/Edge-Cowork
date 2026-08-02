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
  ModelConfig,
  Profile,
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
  sessions: SessionMeta[];
  activeProfileId: string;
  /** Sidebar filter: null shows every profile's sessions. */
  profileFilter: string | null;
  error: string | null;

  bootstrap: () => Promise<void>;
  setAppearance: (appearance: Appearance) => Promise<void>;
  refreshSessions: () => Promise<void>;
  createSession: () => Promise<SessionMeta>;
  renameSession: (id: string, title: string) => Promise<void>;
  deleteSession: (id: string) => Promise<void>;
  setProfileFilter: (profileId: string | null) => void;
  saveProfile: (profile: Profile) => Promise<void>;
  setActiveProfile: (profileId: string) => Promise<void>;
  saveModel: (config: ModelConfig) => Promise<void>;
  deleteModel: (configId: string) => Promise<void>;
  setActiveModel: (configId: string) => Promise<void>;
  setModelApiKey: (configId: string, apiKey: string | null) => Promise<void>;
  setError: (message: string | null) => void;
}

export const useAppStore = create<AppStore>((set, get) => ({
  ready: false,
  appVersion: "",
  settings: null,
  profiles: [],
  sessions: [],
  activeProfileId: "",
  profileFilter: null,
  error: null,

  bootstrap: async () => {
    const data = await api.getBootstrap();
    set({
      ready: true,
      appVersion: data.appVersion,
      settings: data.settings,
      profiles: data.profiles,
      sessions: data.sessions,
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
    if (startedAt !== listEpoch) return;
    set({ sessions });
  },

  createSession: async () => {
    const session = await api.createSession();
    listEpoch += 1; // invalidate any scan started before this task existed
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
  },

  setProfileFilter: (profileId) => set({ profileFilter: profileId }),

  saveProfile: async (profile) => set({ profiles: await api.saveProfile(profile) }),

  setActiveProfile: async (profileId) => {
    await api.setActiveProfile(profileId);
    const settings = get().settings;
    set({
      activeProfileId: profileId,
      settings: settings ? { ...settings, active_profile_id: profileId } : settings,
    });
  },

  saveModel: async (config) => set({ settings: await api.saveModelConfig(config) }),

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
}));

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
function refreshSoon() {
  // A refresh re-sorts the list, which moves rows in the DOM. If the user is
  // editing one, that reorder blurs the input and the blur handler commits a
  // half-typed title. Hold refreshes until the edit is over.
  if (refreshing || held) {
    trailing = true;
    return;
  }
  refreshing = true;
  useAppStore
    .getState()
    .refreshSessions()
    .catch(() => {
      // A failed refresh keeps the current list; the next transition retries.
    })
    .finally(() => {
      refreshing = false;
      if (trailing) {
        trailing = false;
        refreshSoon();
      }
    });
}
useTaskStore.subscribe((state, prev) => {
  if (state.status === prev.status) return;
  if (!useAppStore.getState().ready) return;
  refreshSoon();
});

/**
 * Suspend sidebar refreshes while the user is editing a row, then run any
 * refresh that was deferred. Held state is a UI concern, so it lives beside
 * the subscription rather than in the store.
 */
export function holdSessionList(hold: boolean) {
  held = hold;
  if (!hold && trailing) {
    trailing = false;
    refreshSoon();
  }
}

/** The model new tasks will use, if one is configured. */
export function activeModel(settings: AppSettings | null): ModelConfig | null {
  if (!settings?.active_model_id) return null;
  return settings.model_configs.find((m) => m.id === settings.active_model_id) ?? null;
}
