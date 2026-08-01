import { useEffect, useState } from "react";
import { Sidebar } from "@/components/shell/Sidebar";
import { TaskView } from "@/components/task/TaskView";
import { SettingsPanel } from "@/components/settings/SettingsPanel";
import { useAppStore } from "@/stores/appStore";
import { useTaskStore } from "@/stores/taskStore";
import "./App.css";

export default function App() {
  const { ready, settings } = useAppStore();
  const bootstrap = useAppStore((s) => s.bootstrap);
  const createSession = useAppStore((s) => s.createSession);
  const openSession = useTaskStore((s) => s.open);
  const sessionId = useTaskStore((s) => s.sessionId);
  const [showSettings, setShowSettings] = useState(false);
  const [bootError, setBootError] = useState<string | null>(null);

  useEffect(() => {
    bootstrap().catch((e) => setBootError(String(e)));
  }, [bootstrap]);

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
    const session = await createSession();
    await openSession(session.id);
    setShowSettings(false);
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

  return (
    <div className="ec-app">
      <Sidebar
        activeSessionId={sessionId}
        onOpenSession={(id) => {
          setShowSettings(false);
          void openSession(id);
        }}
        onNewTask={() => void newTask()}
        onOpenSettings={() => setShowSettings(true)}
      />
      <main className="ec-app__main">
        <TaskView onOpenSettings={() => setShowSettings(true)} />
        {showSettings ? (
          <SettingsPanel onClose={() => setShowSettings(false)} />
        ) : null}
      </main>
    </div>
  );
}
