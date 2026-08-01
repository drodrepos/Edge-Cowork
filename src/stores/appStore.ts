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

  refreshSessions: async () => set({ sessions: await api.listSessions() }),

  createSession: async () => {
    const session = await api.createSession();
    set({ sessions: [session, ...get().sessions] });
    return session;
  },

  renameSession: async (id, title) => {
    const updated = await api.renameSession(id, title);
    set({ sessions: get().sessions.map((s) => (s.id === id ? updated : s)) });
  },

  deleteSession: async (id) => {
    await api.deleteSession(id);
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

/** The model new tasks will use, if one is configured. */
export function activeModel(settings: AppSettings | null): ModelConfig | null {
  if (!settings?.active_model_id) return null;
  return settings.model_configs.find((m) => m.id === settings.active_model_id) ?? null;
}
