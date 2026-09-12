/**
 * The task's details rail: the model's plan as a checklist, the working
 * folders as a tree, and the pages it read. Everything here is a view of
 * what the log and the folders already hold; the rail changes nothing,
 * and folders enter and leave a task through the composer's chip alone.
 */

import { useEffect, useState, type CSSProperties } from "react";
import {
  Check,
  ChevronRight,
  ExternalLink,
  File,
  Folder,
  Link,
} from "lucide-react";
import * as api from "@/ipc/commands";
import type { FolderEntry, FolderListing, PlanStep } from "@/ipc/types";
import { useAppStore } from "@/stores/appStore";
import {
  isFolderOpen,
  pruneOpenFolders,
  setFolderOpen,
  useTaskStore,
} from "@/stores/taskStore";
import { IconButton } from "@/components/ui/primitives";
import { formatBytes } from "@/lib/formatBytes";
import { sourceHost, sourceLabel } from "@/lib/railState";
import { folderName } from "./FolderChip";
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

export function RightRail({
  sessionId,
  over,
}: {
  sessionId: string;
  /** Drawn over the conversation rather than beside it. */
  over: boolean;
}) {
  const plan = useTaskStore((s) => s.plan);
  const sources = useTaskStore((s) => s.sources);
  const filesTick = useTaskStore((s) => s.filesTick);
  const folders = useAppStore(
    (s) => s.sessions.find((meta) => meta.id === sessionId)?.session_grants,
  );
  const setError = useAppStore((s) => s.setError);
  const report = (e: unknown) => setError(String(e));
  useEffect(() => {
    pruneOpenFolders(sessionId, folders ?? []);
  }, [sessionId, folders]);

  return (
    <aside
      className={`ec-rail${over ? " ec-rail--over" : ""}`}
      aria-label="Task details"
    >
      {plan ? (
        <section className="ec-rail__section">
          <h3 className="ec-rail__caption">Progress</h3>
          <ol className="ec-rail__steps">
            {plan.steps.map((step, i) => (
              <PlanRow key={i} step={step} />
            ))}
          </ol>
          {plan.note ? <p className="ec-rail__note">{plan.note}</p> : null}
        </section>
      ) : null}

      <section className="ec-rail__section">
        <h3 className="ec-rail__caption">Working folders</h3>
        {folders && folders.length > 0 ? (
          <ul className="ec-rail__tree">
            {folders.map((path) => (
              <FolderNode
                key={`${sessionId}\n${path}`}
                sessionId={sessionId}
                path={path}
                name={folderName(path)}
                depth={0}
                chain={[]}
                frozen={false}
                tick={filesTick}
                onError={report}
              />
            ))}
          </ul>
        ) : (
          <p className="ec-rail__empty">
            No folders yet. Add one with the folder chip below.
          </p>
        )}
        <button
          className="ec-rail__link"
          onClick={() => void api.revealBackups(sessionId).catch(report)}
        >
          Show file backups
        </button>
      </section>

      {sources.length > 0 ? (
        <section className="ec-rail__section">
          <h3 className="ec-rail__caption">Sources</h3>
          <ul className="ec-rail__sources">
            {sources.map((source) => (
              <li key={source.url}>
                <button
                  className="ec-rail__source"
                  title={source.url}
                  onClick={() => void api.openWebPage(source.url).catch(report)}
                >
                  <Link size={12} strokeWidth={1.75} />
                  <span className="ec-rail__name">{sourceLabel(source)}</span>
                  <SourceHost source={source} />
                </button>
              </li>
            ))}
          </ul>
        </section>
      ) : null}
    </aside>
  );
}

/** The site beside a source's title, so where a click leads is on the
    row and not only in its hover hint. Absent when the title IS the site. */
function SourceHost({ source }: { source: { url: string; title: string } }) {
  const host = sourceHost(source);
  if (!host || host === sourceLabel(source)) return null;
  return <span className="ec-rail__host">{host}</span>;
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

/**
 * A folder in the tree, listed one level at a time when opened, and
 * listed again whenever the task's actions may have changed it (the
 * store's tick). A listing the host refuses shows its reason in place,
 * with the last listing kept beneath it but frozen: nothing under a
 * failed folder is re-read or responds until the folder reads again. A
 * folder whose real path is already open above it is a loop, drawn as
 * such and never opened further.
 */
function FolderNode({
  sessionId,
  path,
  name,
  depth,
  chain,
  frozen,
  tick,
  onError,
}: {
  sessionId: string;
  path: string;
  name: string;
  depth: number;
  /** The real paths of the folders open above this one. */
  chain: readonly string[];
  /** Under a folder whose listing failed: shown, not read or used. */
  frozen: boolean;
  tick: number;
  onError: (e: unknown) => void;
}) {
  const [open, setOpenState] = useState(() => isFolderOpen(sessionId, path));
  const setOpen = (next: boolean) => {
    setFolderOpen(sessionId, path, next);
    setOpenState(next);
  };
  const [listing, setListing] = useState<FolderListing | null>(null);
  const [failure, setFailure] = useState<string | null>(null);
  const loop = listing !== null && chain.includes(listing.path);
  const [thaw, setThaw] = useState(0);
  useEffect(() => {
    if (!frozen) setThaw((n) => n + 1);
  }, [frozen]);

  useEffect(() => {
    if (!open || frozen || loop) return;
    let stale = false;
    api
      .listFolder(sessionId, path)
      .then((next) => {
        if (stale) return;
        setListing(next);
        setFailure(null);
      })
      .catch((e) => {
        if (!stale) setFailure(String(e));
      });
    return () => {
      stale = true;
    };
    // Freezing is not in the deps on purpose: a listing already in
    // flight when the folder above fails still lands; thawing refetches.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [open, loop, sessionId, path, tick, thaw]);

  return (
    <li className="ec-rail__node" style={{ "--depth": depth } as CSSProperties}>
      <div className="ec-rail__row">
        <button
          className="ec-rail__disclosure"
          aria-expanded={open}
          title={path}
          onClick={() => setOpen(!open)}
        >
          <ChevronRight
            size={12}
            strokeWidth={1.75}
            className={`ec-rail__chevron${open ? " is-open" : ""}`}
          />
          <Folder size={13} strokeWidth={1.75} />
          <span className="ec-rail__name">{name}</span>
        </button>
        <RevealButton sessionId={sessionId} path={path} onError={onError} />
      </div>
      {open && failure ? (
        <p className="ec-rail__empty ec-rail__empty--nested">{failure}</p>
      ) : null}
      {open && loop ? (
        <p className="ec-rail__empty ec-rail__empty--nested">
          A link back to a folder already open above.
        </p>
      ) : null}
      {open && !listing && !failure ? (
        <p className="ec-rail__empty ec-rail__empty--nested">Reading…</p>
      ) : null}
      {open && listing && !loop ? (
        <ul
          className={`ec-rail__tree${failure ? " is-stale" : ""}`}
          inert={failure !== null}
        >
          {listing.entries.map((entry) =>
            entry.kind === "dir" ? (
              <FolderNode
                key={entry.name}
                sessionId={sessionId}
                path={`${listing.path}/${entry.name}`}
                name={entry.name}
                depth={depth + 1}
                chain={[...chain, listing.path]}
                frozen={frozen || failure !== null}
                tick={tick}
                onError={onError}
              />
            ) : (
              <FileRow
                key={entry.name}
                sessionId={sessionId}
                path={`${listing.path}/${entry.name}`}
                entry={entry}
                onError={onError}
              />
            ),
          )}
          {listing.entries.length === 0 && listing.unreadable === 0 ? (
            <li className="ec-rail__empty ec-rail__empty--nested">Empty</li>
          ) : null}
          {listing.moreDirs > 0 ? (
            <li className="ec-rail__empty ec-rail__empty--nested">
              and {listing.moreDirs} more folders
            </li>
          ) : null}
          {listing.moreFiles > 0 ? (
            <li className="ec-rail__empty ec-rail__empty--nested">
              and {listing.moreFiles} more files
            </li>
          ) : null}
          {listing.unreadable > 0 ? (
            <li className="ec-rail__empty ec-rail__empty--nested">
              {unreadableLine(listing)}
            </li>
          ) : null}
        </ul>
      ) : null}
    </li>
  );
}

/** How many entries the listing could not read, said after the entries
    it could, or on its own when there were none. */
function unreadableLine(listing: FolderListing): string {
  const count =
    listing.unreadable === 1
      ? "1 entry could not be read"
      : `${listing.unreadable} entries could not be read`;
  return listing.entries.length > 0 ? `and ${count}` : count;
}

function FileRow({
  sessionId,
  path,
  entry,
  onError,
}: {
  sessionId: string;
  path: string;
  entry: FolderEntry;
  onError: (e: unknown) => void;
}) {
  if (entry.kind === "symlink") {
    return (
      <li className="ec-rail__row">
        <span
          className="ec-rail__leaf ec-rail__leaf--link"
          title={`${path} — a link that leads outside the task's folders, back into this folder, or nowhere`}
        >
          <Link size={13} strokeWidth={1.75} />
          <span className="ec-rail__name">{entry.name}</span>
        </span>
      </li>
    );
  }
  return (
    <li className="ec-rail__row">
      <span className="ec-rail__leaf" title={path}>
        <File size={13} strokeWidth={1.75} />
        <span className="ec-rail__name">{entry.name}</span>
        {entry.size != null ? (
          <span className="ec-rail__size tabular">
            {formatBytes(entry.size)}
          </span>
        ) : null}
      </span>
      <RevealButton sessionId={sessionId} path={path} onError={onError} />
    </li>
  );
}

function RevealButton({
  sessionId,
  path,
  onError,
}: {
  sessionId: string;
  path: string;
  onError: (e: unknown) => void;
}) {
  return (
    <IconButton
      icon={ExternalLink}
      iconSize={12}
      label="Reveal in Finder"
      className="ec-rail__reveal"
      onClick={() => void api.revealPath(sessionId, path).catch(onError)}
    />
  );
}
