/**
 * The files a turn left changed, as cards under the reply that closed it:
 * each with its name, kind, Open, and Reveal in Finder, and for a kind
 * that opens, a picture of its first page. The list and each file's kind
 * come with the log read, so a card is drawn at its final size at once.
 * The host decides whether a picture is still the file's: the card asks
 * when it first comes on screen, again whenever the task's tools have
 * run, and when the window is returned to.
 */

import { memo, useEffect, useRef, useState } from "react";
import * as api from "@/ipc/commands";
import type { CardFile, FilePicture } from "@/ipc/types";
import {
  AWAITS_RESULTS,
  CARD_LIMIT,
  EARLIER_TURN,
  NO_PREVIEW,
} from "@/lib/fileCards";
import { changedLabel } from "@/lib/railState";
import { useWindowReturns } from "@/lib/useWindowReturns";
import { folderName } from "@/lib/folderName";
import "./FileCards.css";

export const FileCards = memo(function FileCards({
  sessionId,
  files,
  folders,
  toolRuns,
}: {
  sessionId: string;
  files: readonly CardFile[];
  folders: readonly string[];
  /** The count of tool results in the task's log: a file may have
      changed whenever it grows. */
  toolRuns: number;
}) {
  const returns = useWindowReturns();
  const shown = files.slice(0, CARD_LIMIT);
  const more = files.length - shown.length;
  const list = (part: CardFile[]) => (
    <ul className="ec-files__list">
      {part.map((file) => (
        <FileCard
          key={file.path}
          sessionId={sessionId}
          file={file}
          label={changedLabel(folders, file.path)}
          toolRuns={toolRuns}
          returns={returns}
        />
      ))}
    </ul>
  );
  const earlier = shown.filter((file) => file.earlier);
  const own = shown.filter((file) => !file.earlier);
  return (
    <div className="ec-files">
      {own.length ? list(own) : null}
      {earlier.length ? (
        <>
          <p className="ec-files__earlier">{EARLIER_TURN}</p>
          {list(earlier)}
        </>
      ) : null}
      {more > 0 ? (
        <p className="ec-files__more">
          and {more} more, listed under “Changed by this task” in the details.
        </p>
      ) : null}
    </div>
  );
});

const FileCard = memo(function FileCard({
  sessionId,
  file,
  label,
  toolRuns,
  returns,
}: {
  sessionId: string;
  file: CardFile;
  label: string;
  toolRuns: number;
  returns: number;
}) {
  const { path, opens } = file;
  const card = useRef<HTMLLIElement>(null);
  const [onScreen, setOnScreen] = useState(false);
  const [looked, setLooked] = useState<FilePicture | null>(null);
  /** Why the file could not be reached, in the host's words. */
  const [unreached, setUnreached] = useState<string | null>(null);
  /** Why a press of Open or Reveal failed. */
  const [problem, setProblem] = useState<string | null>(null);
  /** The mark of the picture held, handed back so the host can say
      nothing changed instead of sending it again. */
  const held = useRef<string | null>(null);

  useEffect(() => {
    const el = card.current;
    if (!el || !opens) return;
    const watch = new IntersectionObserver((entries) => {
      setOnScreen(entries[entries.length - 1].isIntersecting);
    });
    watch.observe(el);
    return () => watch.disconnect();
  }, [opens]);

  // Asked only while the card is on screen: on arriving there, and there
  // whenever the task's tools have run or the window is returned to. The
  // last answer stays up while the next is fetched, so a card never
  // empties and refills; a newer ask's answer wins. No answer means the
  // picture held is still the file's.
  useEffect(() => {
    if (!onScreen) return;
    let current = true;
    api.filePicture(sessionId, path, held.current).then(
      (answer) => {
        if (!current) return;
        setUnreached(null);
        if (answer) {
          held.current = answer.mark;
          setLooked(answer);
        }
      },
      (e) => {
        if (!current) return;
        held.current = null;
        setLooked(null);
        setUnreached(String(e));
      },
    );
    return () => {
      current = false;
    };
  }, [onScreen, sessionId, path, toolRuns, returns]);

  const act = (run: Promise<void>) => {
    setProblem(null);
    run.catch((e) => setProblem(String(e)));
  };

  return (
    <li className="ec-file" ref={card}>
      {opens ? (
        <div className="ec-file__page">
          {looked?.picture ? (
            <img
              src={`data:image/png;base64,${looked.picture}`}
              alt={`First page of ${folderName(path)}`}
              draggable={false}
            />
          ) : unreached ? (
            <p className="ec-file__unreached">{unreached}</p>
          ) : looked ? (
            <p className="ec-file__unreached">{NO_PREVIEW}</p>
          ) : null}
          {looked?.picture && looked.awaitsResults ? (
            <p className="ec-file__caption">{AWAITS_RESULTS}</p>
          ) : null}
        </div>
      ) : null}
      <div className="ec-file__text">
        <span className="ec-file__name" title={path}>
          {label}
        </span>
        <span className="ec-file__kind">{file.kind}</span>
        {problem ? <span className="ec-file__note">{problem}</span> : null}
      </div>
      <div className="ec-file__actions">
        {opens ? (
          <button
            className="ec-btn ec-btn--outline"
            disabled={unreached !== null}
            onClick={() => act(api.openFile(sessionId, path))}
          >
            Open
          </button>
        ) : null}
        <button
          className="ec-btn ec-btn--ghost"
          disabled={unreached !== null}
          onClick={() => act(api.revealPath(sessionId, path))}
        >
          Reveal in Finder
        </button>
      </div>
    </li>
  );
});
