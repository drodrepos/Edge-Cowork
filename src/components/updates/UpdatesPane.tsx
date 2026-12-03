import { useState } from "react";
import { Button, ConfirmDialog } from "@/components/ui/primitives";
import * as api from "@/ipc/commands";
import type { UpdateState } from "@/ipc/types";
import { lastCheckedText } from "@/lib/updateText";
import { useAppStore } from "@/stores/appStore";
import { Progress } from "./Progress";
import "./updates.css";

export function UpdatesPane() {
  const updates = useAppStore((s) => s.updates);
  const appVersion = useAppStore((s) => s.appVersion);
  const setUpdates = useAppStore((s) => s.setUpdates);
  const [confirmRestart, setConfirmRestart] = useState(false);
  const [problem, setProblem] = useState<string | null>(null);
  if (!updates) return null;

  const run = async (action: () => Promise<UpdateState>) => {
    setProblem(null);
    try {
      setUpdates(await action());
    } catch (e) {
      setProblem(String(e));
    }
  };

  const restart = async (force: boolean) => {
    setProblem(null);
    try {
      if ((await api.restartToUpdate(force)) === "taskRunning") setConfirmRestart(true);
    } catch (e) {
      setProblem(String(e));
    }
  };

  const { status, checking } = updates;
  const error = problem ?? updates.error;
  const checkButton = (
    <Button
      variant="outline"
      disabled={checking}
      onClick={() => void run(api.checkForUpdates)}
    >
      {checking ? "Checking…" : "Check for Updates"}
    </Button>
  );
  const notes = updates.notesUrl ? (
    <a className="ec-upd__link" href={updates.notesUrl}>
      What's new in {"version" in status ? status.version : ""}
    </a>
  ) : null;

  return (
    <>
      <h2 className="ec-settings__pane-title">Updates</h2>
      <p className="ec-settings__lede">
        You are using Edge Cowork v{appVersion.replace(/\.0$/, "")}.
      </p>
      <div className="ec-upd__box">
        {status.kind === "upToDate" ? (
          <p className="ec-upd__status">Edge Cowork is up to date.</p>
        ) : null}
        {status.kind === "available" ? (
          <>
            <p className="ec-upd__status">Version {status.version} is available.</p>
            {notes ? <p className="ec-upd__sub">{notes}</p> : null}
          </>
        ) : null}
        {status.kind === "downloading" ? (
          <>
            <p className="ec-upd__status">Downloading version {status.version}…</p>
            <Progress done={status.done} total={status.total} />
            <p className="ec-upd__sub">You can keep working while it downloads.</p>
          </>
        ) : null}
        {status.kind === "ready" || status.kind === "installing" ? (
          <>
            <p className="ec-upd__status">
              {status.kind === "ready"
                ? `Version ${status.version} is ready to install.`
                : `Installing version ${status.version}…`}
            </p>
            <p className="ec-upd__sub">
              Edge Cowork restarts and opens on the new version. Your tasks and
              settings are kept. {notes}
            </p>
          </>
        ) : null}
        {error ? (
          <p className="ec-settings__error" role="alert">
            {error}
          </p>
        ) : null}
        {status.kind === "unknown" || status.kind === "upToDate" ? checkButton : null}
        {status.kind === "available" ? (
          <Button
            variant="filled"
            disabled={checking}
            onClick={() => void run(api.downloadUpdate)}
          >
            {checking ? "Checking…" : "Download"}
          </Button>
        ) : null}
        {status.kind === "ready" || status.kind === "installing" ? (
          <Button
            variant="filled"
            disabled={checking || status.kind === "installing"}
            onClick={() => void restart(false)}
          >
            {status.kind === "installing" ? "Restarting…" : "Restart to Update"}
          </Button>
        ) : null}
        <p className="ec-upd__checked">Last checked: {lastCheckedText(updates.lastChecked)}</p>
      </div>
      <label className="ec-check">
        <input
          type="checkbox"
          checked={updates.checks === true}
          onChange={(e) => void run(() => api.setUpdateChecks(e.target.checked))}
        />
        <span className="ec-check__text">
          <span>Check for updates automatically</span>
          <span className="ec-field__hint">
            At most once a day: when Edge Cowork opens, and again each day if
            the app remains open. Like any website visit, GitHub sees your
            Mac's IP address. Nothing else is sent, and Edge Cowork performs
            no user analytics or tracking.
          </span>
        </span>
      </label>
      {updates.checks === true ? null : (
        <p className="ec-settings__note">
          With this off, you will not hear about bug fixes or security updates
          unless you check yourself.
        </p>
      )}
      <ConfirmDialog
        open={confirmRestart}
        title="Restart to update?"
        body="A task is running. Restarting stops it."
        confirmLabel="Restart"
        confirmVariant="filled"
        onCancel={() => setConfirmRestart(false)}
        onConfirm={() => {
          setConfirmRestart(false);
          void restart(true);
        }}
      />
    </>
  );
}
