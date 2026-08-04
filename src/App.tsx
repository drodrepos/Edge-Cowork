import { useCallback, useEffect, useRef, useState } from "react";
import { X } from "lucide-react";
import { Sidebar } from "@/components/shell/Sidebar";
import { TaskView } from "@/components/task/TaskView";
import { SettingsPanel, type Pane } from "@/components/settings/SettingsPanel";
import { useAppStore } from "@/stores/appStore";
import { useTaskStore } from "@/stores/taskStore";
import { dismissTopLayer } from "@/lib/escapeStack";
import "./App.css";

export default function App() {
  const { ready, settings } = useAppStore();
  const bootstrap = useAppStore((s) => s.bootstrap);
  const createSession = useAppStore((s) => s.createSession);
  const setProfileFilter = useAppStore((s) => s.setProfileFilter);
  const setError = useAppStore((s) => s.setError);
  const appError = useAppStore((s) => s.error);
  const openSession = useTaskStore((s) => s.open);
  const sessionId = useTaskStore((s) => s.sessionId);
  const [showSettings, setShowSettings] = useState(false);
  // Which pane Settings shows. Held here, not in the panel: the profile
  // switcher and the model chip open Settings on the pane they mean, and
  // that has to work when the panel is already open on another one.
  const [settingsPane, setSettingsPane] = useState<Pane>("models");
  const [bootError, setBootError] = useState<string | null>(null);
  const clearSearch = useRef<(() => void) | null>(null);
  const registerClearSearch = useCallback((clear: () => void) => {
    clearSearch.current = clear;
  }, []);

  useEffect(() => {
    bootstrap().catch((e) => setBootError(String(e)));
  }, [bootstrap]);

  // ⌘, opens Settings, as on every Mac.
  //
  // Escape closes exactly one layer, the innermost one. Anything that owns
  // dismissable state — an open editor, a rename field, a Radix menu —
  // handles the key and marks it consumed; only an unclaimed Escape reaches
  // Settings itself. Without this, Escape inside a half-filled model editor
  // tore down the whole panel and discarded the draft.
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.metaKey && e.key === ",") {
        e.preventDefault();
        setShowSettings(true);
      }
      if (e.key === "Escape" && !e.defaultPrevented) {
        // An open editor claims Escape first, wherever focus happens to be.
        if (dismissTopLayer()) return;
        setShowSettings(false);
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, []);

  // Follow the appearance setting, resolving "system" against the OS.
  useEffect(() => {
    const appearance = settings?.appearance ?? "system";
    const media = window.matchMedia("(prefers-color-scheme: dark)");
    const paint = () => {
      const dark = appearance === "dark" || (appearance === "system" && media.matches);
      document.documentElement.dataset.theme = dark ? "dark" : "light";
    };
    paint();
    media.addEventListener("change", paint);
    return () => media.removeEventListener("change", paint);
  }, [settings?.appearance]);

  const newTask = async () => {
    try {
      setError(null);
      const session = await createSession();
      await openSession(session.id);
      setShowSettings(false);
      // Both filters have to go, or the task just created is missing from
      // the list it was added to: the search box hides it by title, and a
      // profile filter set to anything but the active profile hides it by
      // owner.
      clearSearch.current?.();
      setProfileFilter(null);
    } catch (e) {
      // Silently swallowing this left the button looking dead: no task, no
      // message, nothing in the sidebar.
      setError(`Could not start a new task: ${e}`);
    }
  };

  if (bootError) {
    return (
      <div className="ec-boot">
        <p>Edge Cowork could not start.</p>
        <p className="ec-boot__detail mono">{bootError}</p>
      </div>
    );
  }

  if (!ready) return <div className="ec-boot" />;

  const openSettingsAt = (pane: Pane) => {
    setSettingsPane(pane);
    setShowSettings(true);
  };

  return (
    // The desk layout: the warm backdrop fills the window and the sidebar
    // lives directly on it; the conversation surface is the one card
    // floating on top. The backdrop doubles as a window drag handle — Tauri
    // only starts a drag when the clicked element itself carries the
    // attribute, so clicks on children are unaffected.
    <div className="ec-app" data-tauri-drag-region>
      <Sidebar
        activeSessionId={sessionId}
        onOpenSession={(id) => {
          setShowSettings(false);
          void openSession(id);
        }}
        onNewTask={() => void newTask()}
        // The gear is a toggle: opening and closing from the same corner
        // beats a trip across the window to the X.
        onOpenSettings={() => setShowSettings((open) => !open)}
        onManageProfiles={() => openSettingsAt("profiles")}
        registerClearSearch={registerClearSearch}
      />
      <main className="ec-app__main">
        {/* While Settings covers the task view, its controls leave the tab
            order and the accessibility tree — otherwise Tab walks into a
            composer the user cannot see and keystrokes land there. The
            sidebar stays reachable on purpose, so this is not a modal. */}
        <TaskView
          inert={showSettings}
          // The chip and the empty-state nudge are both about models.
          onOpenSettings={() => openSettingsAt("models")}
        />
        {showSettings ? (
          <SettingsPanel
            pane={settingsPane}
            onSelectPane={setSettingsPane}
            onClose={() => setShowSettings(false)}
          />
        ) : null}
        {/* Failures that belong to no one task — creating a task, renaming
            one from the sidebar — surface here; the transcript's error line
            only shows the open task's. Above Settings on purpose. */}
        {appError ? (
          <p className="ec-app__error" role="alert">
            {appError}
            <button
              className="ec-app__errdismiss"
              aria-label="Dismiss"
              onClick={() => setError(null)}
            >
              <X size={13} strokeWidth={2} />
            </button>
          </p>
        ) : null}
      </main>
    </div>
  );
}
