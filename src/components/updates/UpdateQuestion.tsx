import { useEffect, useRef, useState } from "react";
import { Button } from "@/components/ui/primitives";
import * as api from "@/ipc/commands";
import { useAppStore } from "@/stores/appStore";
import "@/components/onboarding/onboarding.css";
import "./updates.css";

export function UpdateQuestion() {
  const setUpdates = useAppStore((s) => s.setUpdates);
  const heading = useRef<HTMLHeadingElement>(null);
  const [busy, setBusy] = useState(false);
  const [problem, setProblem] = useState<string | null>(null);

  useEffect(() => {
    heading.current?.focus();
  }, []);

  const answer = async (enabled: boolean) => {
    setBusy(true);
    setProblem(null);
    try {
      setUpdates(await api.setUpdateChecks(enabled));
    } catch (e) {
      setProblem(String(e));
      setBusy(false);
    }
  };

  return (
    <div className="ec-onb__backdrop is-opaque" data-tauri-drag-region>
      <section
        className="ec-onb ec-upd__dialog"
        role="dialog"
        aria-modal="true"
        aria-labelledby="ec-upd-question"
      >
        <header className="ec-onb__head">
          <h1
            id="ec-upd-question"
            ref={heading}
            tabIndex={-1}
            className="ec-onb__title"
          >
            Check for updates when Edge Cowork opens?
          </h1>
        </header>
        <div className="ec-upd__text">
          <p>
            Once a day, Edge Cowork asks GitHub whether a newer version
            exists. Like any website visit, this shows GitHub your Mac's IP
            address, and nothing else about you or your Mac. Your files, tasks
            and models are never sent, and Edge Cowork performs no user
            analytics or tracking.
          </p>
          <p>
            If you choose No, you will not hear about bug fixes or security
            updates unless you manually select{" "}
            <strong>Check for Updates…</strong> in the Edge Cowork menu. You
            can change this in Settings › Updates.
          </p>
        </div>
        <footer className="ec-onb__foot">
          {problem ? (
            <span className="ec-onb__hint" role="alert">
              {problem}
            </span>
          ) : null}
          <span className="ec-onb__grow" />
          <Button variant="outline" disabled={busy} onClick={() => void answer(false)}>
            No
          </Button>
          <Button variant="filled" disabled={busy} onClick={() => void answer(true)}>
            Yes, check automatically
          </Button>
        </footer>
      </section>
    </div>
  );
}
