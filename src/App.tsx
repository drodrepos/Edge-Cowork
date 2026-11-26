import { useCallback, useEffect, useRef, useState } from "react";
import { X } from "lucide-react";
import { Sidebar } from "@/components/shell/Sidebar";
import { TaskView } from "@/components/task/TaskView";
import { ProjectView } from "@/components/projects/ProjectView";
import { SettingsPanel, type Pane } from "@/components/settings/SettingsPanel";
import { Disclaimer } from "@/components/onboarding/Disclaimer";
import { SKIP_NOTICE, Tips, type TipsEnd } from "@/components/onboarding/Tips";
import { UpdateFloor } from "@/components/updates/UpdateFloor";
import { UpdateQuestion } from "@/components/updates/UpdateQuestion";
import { ConfirmDialog, Icon } from "@/components/ui/primitives";
import * as api from "@/ipc/commands";
import { refreshSessionsSoon, useAppStore } from "@/stores/appStore";
import { useTaskStore } from "@/stores/taskStore";
import { dismissTopLayer } from "@/lib/escapeStack";
import { hasDirtyEditor } from "@/lib/editGuard";
import "./App.css";

export default function App() {
  const { ready, settings, disclaimer, updates } = useAppStore();
  const bootstrap = useAppStore((s) => s.bootstrap);
  const createSession = useAppStore((s) => s.createSession);
  const setProfileFilter = useAppStore((s) => s.setProfileFilter);
  const setError = useAppStore((s) => s.setError);
  const appError = useAppStore((s) => s.error);
  const notice = useAppStore((s) => s.notice);
  const setNotice = useAppStore((s) => s.setNotice);
  const followTaskProfile = useAppStore((s) => s.followTaskProfile);
  const openSession = useTaskStore((s) => s.open);
  const sessionId = useTaskStore((s) => s.sessionId);
  const openProjectId = useAppStore((s) => s.openProjectId);
  const setOpenProject = useAppStore((s) => s.setOpenProject);
  const [showSettings, setShowSettings] = useState(false);
  const [showTips, setShowTips] = useState(false);
  // Which pane Settings shows. Held here, not in the panel: the profile
  // switcher and the model chip open Settings on the pane they mean, and
  // that has to work when the panel is already open on another one.
  const [settingsPane, setSettingsPane] = useState<Pane>("models");
  // A requested pane switch parked behind the discard confirmation, because
  // switching unmounts the pane's editor and any unsaved draft in it.
  const [pendingPane, setPendingPane] = useState<Pane | null>(null);
  const [bootError, setBootError] = useState<string | null>(null);
  const clearSearch = useRef<(() => void) | null>(null);
  const registerClearSearch = useCallback((clear: () => void) => {
    clearSearch.current = clear;
  }, []);

  // The host's window-wide events, listened for before the boot
  // call so nothing fired around it is missed.
  const revealRef = useRef<(id: string) => Promise<void>>(async () => {});
  const menuSettingsRef = useRef<() => void>(() => {});
  const menuTipsRef = useRef<() => void>(() => {});
  const menuUpdatesRef = useRef<() => void>(() => {});
  useEffect(() => {
    const subscriptions = [
      api.onTaskChanged(() => refreshSessionsSoon()),
      api.onOpenTask(({ sessionId }) => void revealRef.current(sessionId)),
      api.onMenuSettings(() => menuSettingsRef.current()),
      api.onMenuShowTips(() => menuTipsRef.current()),
      api.onMenuCheckUpdates(() => menuUpdatesRef.current()),
      api.onUpdateState((state) => useAppStore.getState().setUpdates(state)),
    ];
    return () => {
      for (const subscription of subscriptions) {
        subscription.then((unlisten) => unlisten()).catch(() => {});
      }
    };
  }, []);

  useEffect(() => {
    bootstrap()
      .then((openTask) => {
        if (openTask) void revealRef.current(openTask);
      })
      .catch((e) => setBootError(String(e)));
  }, [bootstrap]);

  // Escape closes exactly one layer, the innermost one. Anything that owns
  // dismissable state — an open editor, a rename field, a Radix menu —
  // handles the key and marks it consumed; only an unclaimed Escape reaches
  // Settings itself. Without this, Escape inside a half-filled model editor
  // tore down the whole panel and discarded the draft.
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape" && !e.defaultPrevented) {
        // An open editor claims Escape first, wherever focus happens to be.
        if (dismissTopLayer()) return;
        // One layer per press: Settings sits above the project window,
        // which sits above the chat.
        if (showSettings) {
          setShowSettings(false);
          setSettingsPane("models");
          return;
        }
        useAppStore.getState().setOpenProject(null);
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [showSettings]);

  // Follow the appearance setting, resolving "system" against the OS.
  useEffect(() => {
    const appearance = settings?.appearance ?? "system";
    const media = window.matchMedia("(prefers-color-scheme: dark)");
    const paint = () => {
      const dark =
        appearance === "dark" || (appearance === "system" && media.matches);
      document.documentElement.dataset.theme = dark ? "dark" : "light";
    };
    paint();
    media.addEventListener("change", paint);
    return () => media.removeEventListener("change", paint);
  }, [settings?.appearance]);

  // A notice fades on its own; a newer one restarts the clock. Errors
  // stay until dismissed — they ask for something; a notice only tells.
  useEffect(() => {
    if (!notice) return;
    const id = setTimeout(() => setNotice(null), 5000);
    return () => clearTimeout(id);
  }, [notice, setNotice]);

  const tipsOffered = useRef(false);
  useEffect(() => {
    if (!ready || disclaimer || !settings || settings.onboarded) return;
    if (!updates || updates.floor || updates.checks === null) return;
    if (tipsOffered.current) return;
    tipsOffered.current = true;
    setShowTips(true);
  }, [ready, disclaimer, settings, updates]);

  // Every way of opening a task lands here. A task from another profile
  // switches the active profile to match (plan, 2026-08-23), announced
  // by a quiet notice: the task keeps running under its OWN profile —
  // the switch only re-aims new tasks and the footer. The transcript is
  // what the user asked for, so the switch is not awaited ahead of it.
  const openTask = async (id: string) => {
    endTips("close");
    closeSettings();
    // Opening a task always hands the main area back to the chat.
    setOpenProject(null);
    void followTaskProfile(id).catch((e) =>
      setError(`Could not switch profiles: ${e}`),
    );
    await openSession(id);
  };

  // Open a task and make sure it can actually be seen. Every path that
  // lands the user on a task they asked for by name goes through here: a
  // new task, a fresh branch, and the branch links back to a parent. The
  // synchronous steps run before the transcript read, or the old view
  // (and Settings) sits on screen for the duration of a long log. The
  // search filter always clears (it can hide anything by title); the
  // profile filter only falls when it actually hides the target — a
  // branch and its parent share a profile, so following a branch link
  // never resets it.
  const revealTask = async (id: string) => {
    clearSearch.current?.();
    const { sessions, profileFilter } = useAppStore.getState();
    const target = sessions.find((s) => s.id === id);
    if (profileFilter && target && target.profile_id !== profileFilter) {
      setProfileFilter(null);
    }
    await openTask(id);
  };

  revealRef.current = revealTask;

  /** Fills the main area with a project's window. */
  const openProjectView = (id: string) => {
    closeSettings();
    setOpenProject(id);
  };

  // The screen context wins (user ruling, 2026-08-23): while a project
  // window is open, the sidebar's New task creates in that project — two
  // same-looking buttons must not mean different things — and at all
  // other times it is a plain, unaffiliated task.
  const newTask = async () => {
    try {
      setError(null);
      const session = await createSession(
        useAppStore.getState().openProjectId ?? undefined,
      );
      await revealTask(session.id);
    } catch (e) {
      // Silently swallowing this left the button looking dead: no task, no
      // message, nothing in the sidebar.
      setError(`Could not start a new task: ${e}`);
    }
  };

  const newTaskIn = async (projectId: string) => {
    try {
      setError(null);
      const session = await createSession(projectId);
      await revealTask(session.id);
    } catch (e) {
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

  // Every pane change funnels through here — the panel's own tabs, the
  // model chip, the profile switcher — so one gate protects them all: a
  // switch unmounts the current pane's editor, and an editor holding
  // unsaved edits gets an explicit discard confirmation, never a silent one.
  const openSettingsAt = (pane: Pane) => {
    if (showSettings && pane !== settingsPane && hasDirtyEditor()) {
      setPendingPane(pane);
      return;
    }
    setSettingsPane(pane);
    setShowSettings(true);
  };

  // Settings always opens on Models — the pane people revisit — so closing
  // resets the pane; deliberate deep links still land where they aim.
  const closeSettings = () => {
    setShowSettings(false);
    setSettingsPane("models");
  };

  const firstRun = settings?.onboarded === false;

  function endTips(end: TipsEnd) {
    if (!showTips) return;
    setShowTips(false);
    if (firstRun) {
      void useAppStore
        .getState()
        .finishTips()
        .catch(() => {});
      if (end === "skip") setNotice(SKIP_NOTICE);
    }
    if (end === "settings") openSettingsAt("models");
  }

  menuSettingsRef.current = () => {
    endTips(firstRun ? "skip" : "close");
    setShowSettings(true);
  };

  menuTipsRef.current = () => {
    if (showTips) return;
    closeSettings();
    setShowTips(true);
  };

  menuUpdatesRef.current = () => {
    endTips(firstRun ? "skip" : "close");
    openSettingsAt("updates");
    void api
      .checkForUpdates()
      .then((state) => useAppStore.getState().setUpdates(state))
      .catch((e) => setError(`Could not check for updates: ${e}`));
  };

  // The brand mark is the way home (user request, 2026-08-27): back to
  // the launch screen with nothing open. Only the main area changes —
  // search and the profile filter stay as set — and a working task keeps
  // working; runs outlive the view that started them.
  const goHome = () => {
    closeSettings();
    setOpenProject(null);
    useTaskStore.getState().clear();
  };

  if (updates?.floor) return <UpdateFloor updates={updates} />;
  if (disclaimer) return <Disclaimer disclaimer={disclaimer} />;
  if (updates && updates.checks === null) return <UpdateQuestion />;

  return (
    // The desk layout: the warm backdrop fills the window and the sidebar
    // lives directly on it; the conversation surface is the one card
    // floating on top. The backdrop doubles as a window drag handle — Tauri
    // only starts a drag when the clicked element itself carries the
    // attribute, so clicks on children are unaffected.
    <div className="ec-app" data-tauri-drag-region>
      <Sidebar
        // The highlighted row mirrors the main area: when a project
        // window covers it, no task row reads as open.
        activeSessionId={openProjectId ? null : sessionId}
        onOpenSession={(id) => void openTask(id)}
        onRevealSession={(id) => void revealTask(id)}
        onOpenProject={openProjectView}
        onNewTask={() => void newTask()}
        onHome={goHome}
        // The gear is a toggle: opening and closing from the same corner
        // beats a trip across the window to the X.
        onOpenSettings={() =>
          showSettings ? closeSettings() : setShowSettings(true)
        }
        onManageProfiles={() => openSettingsAt("profiles")}
        onOpenUpdates={() => openSettingsAt("updates")}
        registerClearSearch={registerClearSearch}
      />
      <main className="ec-app__main">
        {/* While Settings covers the task view, its controls leave the tab
            order and the accessibility tree — otherwise Tab walks into a
            composer the user cannot see and keystrokes land there. The
            sidebar stays reachable on purpose, so this is not a modal. */}
        {/* The project window OVERLAYS an always-mounted TaskView — the
            Settings pattern — never replaces it: unmounting the chat
            destroyed its unsent composer drafts and took a live run's
            Stop and cards out of the tree (unit review). */}
        <TaskView
          inert={showSettings || openProjectId != null}
          onNewTask={() => void newTask()}
          // The chip and the empty-state nudge are both about models.
          onOpenSettings={() => openSettingsAt("models")}
          onManageSearch={() => openSettingsAt("search")}
          onRevealTask={(id) => void revealTask(id)}
          onOpenProject={openProjectView}
        />
        {openProjectId ? (
          <ProjectView
            projectId={openProjectId}
            inert={showSettings}
            onOpenTask={(id) => void revealTask(id)}
            onNewTaskInProject={() => void newTaskIn(openProjectId)}
          />
        ) : null}
        {showSettings ? (
          <SettingsPanel
            pane={settingsPane}
            openTaskId={openProjectId ? null : sessionId}
            onSelectPane={openSettingsAt}
            onClose={closeSettings}
          />
        ) : null}
        {showTips ? <Tips firstRun={firstRun} onEnd={endTips} /> : null}
        <ConfirmDialog
          open={pendingPane !== null}
          title="Discard unsaved changes?"
          body="The editor open in Settings has changes that haven't been saved. Switching panes will discard them."
          confirmLabel="Discard"
          onCancel={() => setPendingPane(null)}
          onConfirm={() => {
            const pane = pendingPane;
            setPendingPane(null);
            if (pane) {
              setSettingsPane(pane);
              setShowSettings(true);
            }
          }}
        />
        {/* Failures that belong to no one task — creating a task, renaming
            one from the sidebar — surface here; the transcript's error line
            only shows the open task's. Above Settings on purpose. The
            notice is the error line's calm sibling: same place, neutral
            colour, fades on its own, never a modal. */}
        {appError || notice ? (
          <div className="ec-app__messages">
            {appError ? (
              <p className="ec-app__error" role="alert">
                {appError}
                <button
                  className="ec-app__errdismiss"
                  aria-label="Dismiss"
                  onClick={() => setError(null)}
                >
                  <Icon as={X} size={13} />
                </button>
              </p>
            ) : null}
            {notice ? (
              <p key={notice.id} className="ec-app__notice" role="status">
                {notice.text}
                <button
                  className="ec-app__errdismiss"
                  aria-label="Dismiss"
                  onClick={() => setNotice(null)}
                >
                  <Icon as={X} size={13} />
                </button>
              </p>
            ) : null}
          </div>
        ) : null}
      </main>
    </div>
  );
}
