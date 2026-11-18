/**
 * The task's details rail: the model's plan as a checklist, the working
 * folders by name, and the files this task has changed. Everything here
 * is a view of what the engine already holds; the rail reads nothing
 * from disk and changes nothing, and folders enter and leave a task
 * through the composer's chip alone.
 */

import { useEffect, useState } from "react";
import { Check, ExternalLink, File, Folder } from "lucide-react";
import * as api from "@/ipc/commands";
import type { PlanStep } from "@/ipc/types";
import { useAppStore } from "@/stores/appStore";
import { useTaskStore } from "@/stores/taskStore";
import { Icon, IconButton } from "@/components/ui/primitives";
import { changedLabel } from "@/lib/railState";
import { folderName } from "@/lib/folderName";
import "./RightRail.css";

/** Whether the window is too narrow for the rail to sit beside the
    conversation, so it opens over it instead when asked. */
export function useNarrowWindow(): boolean {
  const [narrow, setNarrow] = useState(() => window.matchMedia(NARROW).matches);
  useEffect(() => {
    const media = window.matchMedia(NARROW);
    const update = () => setNarrow(media.matches);
    update();
    media.addEventListener("change", update);
    return () => media.removeEventListener("change", update);
  }, []);
  return narrow;
}

const NARROW = "(max-width: 999px)";

/** The rail is a glance, not a report: it shows the newest of this many
    changed files and says how many earlier ones there are. */
const CHANGED_ROWS = 200;

export function RightRail({
  sessionId,
  over,
}: {
  sessionId: string;
  /** Drawn over the conversation rather than beside it. */
  over: boolean;
}) {
  const plan = useTaskStore((s) => s.plan);
  const changed = useTaskStore((s) => s.changed);
  const folders = useAppStore(
    (s) => s.sessions.find((meta) => meta.id === sessionId)?.session_grants,
  );
  const setError = useAppStore((s) => s.setError);
  const report = (e: unknown) => setError(String(e));

  return (
    <aside
      className={`ec-rail${over ? " ec-rail--over" : ""}`}
      aria-label="Task details"
    >
      {plan ? (
        <section className="ec-rail__section">
          <h3 className="ec-heading ec-rail__caption">Progress</h3>
          <ol className="ec-rail__steps">
            {plan.steps.map((step, i) => (
              <PlanRow key={i} step={step} />
            ))}
          </ol>
          {plan.note ? <p className="ec-rail__note">{plan.note}</p> : null}
        </section>
      ) : null}

      <section className="ec-rail__section">
        <h3 className="ec-heading ec-rail__caption">Working folders</h3>
        {folders && folders.length > 0 ? (
          <ul className="ec-rail__list">
            {folders.map((path) => (
              <PathRow
                key={path}
                sessionId={sessionId}
                path={path}
                name={folderName(path)}
                icon="folder"
                onError={report}
              />
            ))}
          </ul>
        ) : (
          <p className="ec-rail__empty">
            No folders yet. Add one with the folder chip below.
          </p>
        )}
        {changed.length > 0 ? (
          <>
            <h4 className="ec-heading ec-rail__subcaption">Changed by this task</h4>
            <ul className="ec-rail__list">
              {changed.length > CHANGED_ROWS ? (
                <li className="ec-rail__empty">
                  {changed.length - CHANGED_ROWS} earlier
                </li>
              ) : null}
              {changed.slice(-CHANGED_ROWS).map((path) => (
                <PathRow
                  key={path}
                  sessionId={sessionId}
                  path={path}
                  name={changedLabel(folders ?? [], path)}
                  icon="file"
                  onError={report}
                />
              ))}
            </ul>
          </>
        ) : null}
        <button
          className="ec-rail__link"
          onClick={() => void api.revealBackups(sessionId).catch(report)}
        >
          Show file backups
        </button>
      </section>
    </aside>
  );
}

/** One step: an outlined circle, the accent outline with a pulse while
    active, a filled check with the title struck through once done. */
function PlanRow({ step }: { step: PlanStep }) {
  return (
    <li
      className={`ec-rail__step is-${step.status}`}
      aria-current={step.status === "active" ? "step" : undefined}
    >
      <span className="ec-rail__tick" aria-hidden="true">
        {step.status === "done" ? <Check size={9} strokeWidth={3} /> : null}
      </span>
      <span className="ec-rail__step-title">{step.title}</span>
    </li>
  );
}

/** A folder or file the task knows by path: its name, the full path on
    hover, and Reveal in Finder, which the host allows only inside the
    task's folders. */
function PathRow({
  sessionId,
  path,
  name,
  icon,
  onError,
}: {
  sessionId: string;
  path: string;
  name: string;
  icon: "folder" | "file";
  onError: (e: unknown) => void;
}) {
  return (
    <li className="ec-rail__row">
      <span className="ec-rail__leaf" title={path}>
        {icon === "folder" ? (
          <Icon as={Folder} size={14} />
        ) : (
          <Icon as={File} size={14} />
        )}
        <span className="ec-rail__name">{name}</span>
      </span>
      <IconButton
        icon={ExternalLink}
        iconSize={14}
        label="Reveal in Finder"
        className="ec-rail__reveal"
        onClick={() => void api.revealPath(sessionId, path).catch(onError)}
      />
    </li>
  );
}
