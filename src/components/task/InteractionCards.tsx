/**
 * The two things the agent can stop and wait for.
 *
 * They are deliberately different objects: an approval is an authorisation
 * decision about an action the model wants to take, a question is the model
 * gathering requirements. Same pause mechanism, different meaning, so they
 * do not look alike.
 */

import { useEffect, useRef, useState } from "react";
import {
  AlertTriangle,
  PauseCircle,
  ShieldQuestion,
  Trash2,
} from "lucide-react";
import type { AskUserArgs, PendingApproval, TrashItem } from "@/ipc/types";
import {
  defaultFocus,
  confinementLine,
  describeTrashItem,
  shouldTakeFocus,
} from "./approvalCard";
import "./InteractionCards.css";

export function ApprovalCard({
  request,
  folders = [],
  onRespond,
}: {
  request: PendingApproval;
  /** The task's working folders, for the shell card's confinement line. */
  folders?: string[];
  onRespond: (
    approved: boolean,
    options?: { message?: string; remember?: boolean },
  ) => void;
}) {
  const [denying, setDenying] = useState(false);
  const [note, setNote] = useState("");
  const escalated = request.escalation != null;
  const focus = defaultFocus(request);
  const denyRef = useRef<HTMLButtonElement>(null);
  const allowRef = useRef<HTMLButtonElement>(null);
  // Focus is taken explicitly, a frame after the card appears — not with
  // autoFocus. In the real window the composer kept focus straight through
  // the card mounting and Enter did nothing (first manual run of the
  // delete flow, 2026-08-20); the sidebar's rename field needed the same
  // treatment. Keyed on the request id so a new card in the same slot
  // takes focus too, and on `denying` so backing out of the note returns
  // to the default button. Never taken from a text field someone is
  // writing in (shouldTakeFocus): the composer stays live while a run
  // works, and a stray Space must not land on Allow.
  useEffect(() => {
    if (denying) return;
    const id = requestAnimationFrame(() => {
      if (!shouldTakeFocus(document.activeElement)) return;
      (focus === "deny" ? denyRef : allowRef).current?.focus();
    });
    return () => cancelAnimationFrame(id);
  }, [request.requestId, focus, denying]);
  return (
    <section
      className={`ec-card ec-card--approval${request.destructive ? " is-destructive" : ""}${escalated ? " is-escalation" : ""}`}
      aria-label="Permission needed"
    >
      <header className="ec-card__head">
        {request.destructive ? (
          <Trash2 size={15} strokeWidth={1.75} />
        ) : request.pausedAfter != null ? (
          <PauseCircle size={15} strokeWidth={1.75} />
        ) : (
          <ShieldQuestion size={15} strokeWidth={1.75} />
        )}
        <span className="ec-card__title">{request.summary}</span>
      </header>

      {request.destructive ? (
        <p className="ec-card__warn">
          <AlertTriangle size={13} strokeWidth={1.75} />
          Items go to the Trash and can be restored.
        </p>
      ) : null}

      {request.trashDetail?.reason ? (
        // The model's own one line on why, verbatim and quoted as such.
        <p className="ec-card__reason">“{request.trashDetail.reason}”</p>
      ) : null}

      {request.tier === "shell" && !escalated ? (
        // The confinement statement is only printed because Seatbelt makes
        // it literally true — see sandbox/seatbelt.rs.
        <p className="ec-card__confine">
          {confinementLine(folders, request.backupError == null)}
        </p>
      ) : null}

      {escalated ? (
        <div>
          <p className="ec-card__warn">
            <AlertTriangle size={13} strokeWidth={1.75} />
            Its usual confinement can’t be applied here.
          </p>
          <p className="ec-card__pause">
            {request.escalation} — allowing runs this command with full file and
            network access.
          </p>
        </div>
      ) : null}

      {request.backupError != null ? (
        <p className="ec-card__warn">
          <AlertTriangle size={13} strokeWidth={1.75} />
          {request.tier === "shell" ? (
            // A tree clone failed (or was cleared while this card sat
            // parked); nothing is retaken on approval.
            <>
              These folders couldn’t be backed up first — allowing runs the
              command with no copy to restore.
            </>
          ) : request.backupRearm ? (
            // Re-arm on override: approving retakes a backup of the file as
            // it is right now, so the loss is bounded to this one card. If
            // that retake fails, the card comes back as the branch below.
            <>
              This file couldn’t be backed up first. Allowing saves a copy of it
              as it is right now and proceeds; the version from before this
              task’s changes can’t be brought back.
            </>
          ) : (
            // The retake itself failed: this card promises nothing it
            // cannot do, and approving it runs exactly this bare.
            <>
              No copy of this file could be saved — allowing changes it with
              nothing to go back to.
            </>
          )}
        </p>
      ) : null}

      {request.pausedAfter != null ? (
        // "Changes", not "files": the count is auto-approved write actions,
        // and twenty edits to one document must not read as twenty files.
        <p className="ec-card__pause">
          This turn has already made {request.pausedAfter} changes
          automatically. Allowing continues without asking for the rest of this
          turn.
        </p>
      ) : null}

      {request.preview != null ? (
        // The engine's own text of what will be written, shown whole: a
        // skill is read into every later task, so this is where the user
        // reads it before it is kept.
        <pre className="ec-card__code ec-card__code--tall selectable">
          {request.preview}
        </pre>
      ) : (
        <ArgsPreview
          args={request.args}
          paths={request.paths}
          items={request.trashDetail?.items}
        />
      )}

      {denying ? (
        <div className="ec-card__deny">
          <input
            className="ec-input"
            autoFocus
            placeholder="What should it do instead? (optional)"
            value={note}
            onChange={(e) => setNote(e.target.value)}
            onKeyDown={(e) => {
              if (e.key === "Enter")
                onRespond(false, { message: note || undefined });
              if (e.key === "Escape") {
                // Back out of the note, nothing further.
                e.preventDefault();
                e.stopPropagation();
                setDenying(false);
              }
            }}
          />
          <div className="ec-card__actions">
            <button
              className="ec-btn ec-btn--ghost"
              onClick={() => setDenying(false)}
            >
              Back
            </button>
            <button
              className="ec-btn ec-btn--outline"
              onClick={() => onRespond(false, { message: note || undefined })}
            >
              Send response
            </button>
          </div>
        </div>
      ) : (
        <div className="ec-card__actions">
          {/* Where Enter lands is one rule (defaultFocus): destructive
              actions, boundary lifts, and backup-error cards open on
              "Don't allow" — Enter must not approve them blind (a
              re-presented card can appear at the exact spot an ordinary
              card just vacated) — and every other card opens on Allow.
              The focus itself is taken by the effect above. */}
          <button
            ref={denyRef}
            className="ec-btn ec-btn--ghost"
            onClick={() => setDenying(true)}
          >
            Don't allow
          </button>
          {/* Deletions and shell commands are never rememberable. */}
          {request.canRemember ? (
            <button
              className="ec-btn ec-btn--outline"
              onClick={() => onRespond(true, { remember: true })}
            >
              Always allow
            </button>
          ) : null}
          <button
            ref={allowRef}
            className="ec-btn ec-btn--filled"
            onClick={() => onRespond(true)}
          >
            {escalated
              ? "Allow without confinement"
              : request.pausedAfter != null
                ? "Keep approving"
                : "Allow"}
          </button>
        </div>
      )}
    </section>
  );
}

export function QuestionCard({
  request,
  onAnswer,
}: {
  request: AskUserArgs;
  onAnswer: (answers: Record<string, string> | null) => void;
}) {
  const [chosen, setChosen] = useState<Record<string, string>>({});
  const [writing, setWriting] = useState<string | null>(null);
  const [freeText, setFreeText] = useState("");

  const answered = request.questions.every((q) => chosen[q.question]);

  return (
    <section className="ec-card ec-card--question" aria-label="Question">
      {request.questions.map((question) => (
        <div key={question.question} className="ec-q">
          <span className="ec-q__header">{question.header}</span>
          <p className="ec-q__text">{question.question}</p>

          <div className="ec-q__options">
            {question.options.map((option, index) => (
              <button
                key={option.label}
                className={`ec-q__option${
                  chosen[question.question] === option.label ? " is-chosen" : ""
                }`}
                onClick={() => {
                  setChosen({ ...chosen, [question.question]: option.label });
                  setWriting(null);
                }}
              >
                <span className="ec-q__num">{index + 1}</span>
                <span className="ec-q__body">
                  <span className="ec-q__label">{option.label}</span>
                  <span className="ec-q__desc">{option.description}</span>
                </span>
              </button>
            ))}

            {/* The escape hatch: the model's options are rarely exhaustive. */}
            {writing === question.question ? (
              <input
                className="ec-input"
                autoFocus
                placeholder="Answer in your own words…"
                value={freeText}
                onChange={(e) => setFreeText(e.target.value)}
                onBlur={() => {
                  if (freeText.trim()) {
                    setChosen({
                      ...chosen,
                      [question.question]: freeText.trim(),
                    });
                  }
                  setWriting(null);
                }}
                onKeyDown={(e) => {
                  if (e.key === "Enter") e.currentTarget.blur();
                  if (e.key === "Escape") {
                    e.preventDefault();
                    e.stopPropagation();
                    setWriting(null);
                  }
                }}
              />
            ) : (
              <button
                className="ec-q__option ec-q__option--other"
                onClick={() => {
                  setFreeText(chosen[question.question] ?? "");
                  setWriting(question.question);
                }}
              >
                Something else…
              </button>
            )}
          </div>
        </div>
      ))}

      <div className="ec-card__actions">
        <button className="ec-btn ec-btn--ghost" onClick={() => onAnswer(null)}>
          Skip
        </button>
        <button
          className="ec-btn ec-btn--filled"
          disabled={!answered}
          onClick={() => onAnswer(chosen)}
        >
          Continue
        </button>
      </div>
    </section>
  );
}

/**
 * Show what the action will actually touch, when we can say usefully: the
 * call's own paths, and beside each one the engine itemised for the Trash
 * — kind and size as it found them when it made the card — that line.
 * One list, decorated, never replaced: an overwriting move still shows
 * the source it moves as well as the destination it displaces, and a
 * card whose Trash list is empty (or from before the detail existed)
 * still lists its paths (review of 2026-08-21).
 */
function ArgsPreview({
  args,
  paths: named,
  items,
}: {
  args: unknown;
  paths?: string[];
  items?: TrashItem[];
}) {
  const record =
    args && typeof args === "object" ? (args as Record<string, unknown>) : {};

  const command = typeof record.command === "string" ? record.command : null;
  if (command) {
    return <pre className="ec-card__code selectable">{command}</pre>;
  }

  // The engine's list of every path the call names; a card from an
  // older log has none, and lists the call's own path arguments.
  const paths = named?.length
    ? [...named]
    : [record.path, record.source, record.destination]
        .filter((v): v is string => typeof v === "string")
        .concat(
          Array.isArray(record.paths)
            ? (record.paths.filter((p) => typeof p === "string") as string[])
            : [],
        );
  const meta = new Map((items ?? []).map((item) => [item.path, item]));
  // The engine's list is derived from the call's paths, so this only adds
  // rows when the two have drifted (or the arguments were unreadable).
  for (const item of items ?? []) {
    if (!paths.includes(item.path)) paths.push(item.path);
  }
  const rows = paths.filter((path, i) => paths.indexOf(path) === i);
  if (!rows.length) return null;

  return (
    <ul className="ec-card__paths">
      {rows.map((path) => {
        const item = meta.get(path);
        return (
          <li key={path}>
            <span className="mono selectable ec-card__path">{path}</span>
            {item ? (
              <span className="ec-card__meta">{describeTrashItem(item)}</span>
            ) : null}
          </li>
        );
      })}
    </ul>
  );
}
