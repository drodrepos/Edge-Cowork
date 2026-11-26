import { useEffect, useRef, useState } from "react";
import { Button } from "@/components/ui/primitives";
import * as api from "@/ipc/commands";
import type { UpdateState } from "@/ipc/types";
import { Progress } from "./Progress";
import "@/components/onboarding/onboarding.css";
import "./updates.css";

export function UpdateFloor({ updates }: { updates: UpdateState }) {
  const heading = useRef<HTMLHeadingElement>(null);
  const [started, setStarted] = useState(false);
  const [problem, setProblem] = useState<string | null>(null);
  const { status } = updates;
  const version = "version" in status ? status.version : null;
  const installing = status.kind === "installing";
  const working = installing || status.kind === "downloading" || started;
  const error = problem ?? updates.error;

  useEffect(() => {
    heading.current?.focus();
  }, []);

  const update = async () => {
    setStarted(true);
    setProblem(null);
    try {
      await api.updateNow();
    } catch (e) {
      setProblem(String(e));
    } finally {
      setStarted(false);
    }
  };

  return (
    <div className="ec-onb__backdrop is-opaque" data-tauri-drag-region>
      <section
        className="ec-onb ec-upd__dialog"
        role="dialog"
        aria-modal="true"
        aria-labelledby="ec-upd-floor"
      >
        <header className="ec-onb__head">
          <h1 id="ec-upd-floor" ref={heading} tabIndex={-1} className="ec-onb__title">
            Edge Cowork needs to update
          </h1>
        </header>
        <div className="ec-upd__text">
          <p>
            This update contains important fixes. Edge Cowork needs to update
            before it can continue.
          </p>
          {updates.notesUrl && version ? (
            <p>
              <a className="ec-upd__link" href={updates.notesUrl}>
                Read the release notes for {version}
              </a>
            </p>
          ) : null}
          {status.kind === "downloading" ? (
            <>
              <p>Downloading version {status.version}…</p>
              <Progress done={status.done} total={status.total} />
            </>
          ) : null}
          {installing ? (
            <p>Installing version {status.version}… Edge Cowork restarts when it is done.</p>
          ) : null}
          {error && !working ? (
            <>
              <p className="ec-upd__error" role="alert">
                {error}
              </p>
              {updates.releasesUrl ? (
                <p>
                  You can also download Edge Cowork from its{" "}
                  <a className="ec-upd__link" href={updates.releasesUrl}>
                    releases page
                  </a>
                  .
                </p>
              ) : null}
            </>
          ) : null}
        </div>
        <footer className="ec-onb__foot">
          <span className="ec-onb__grow" />
          <Button variant="outline" disabled={installing} onClick={() => void api.quitApp()}>
            Quit
          </Button>
          <Button variant="filled" disabled={working} onClick={() => void update()}>
            {installing ? "Restarting…" : working ? "Updating…" : error ? "Try Again" : "Update"}
          </Button>
        </footer>
      </section>
    </div>
  );
}
