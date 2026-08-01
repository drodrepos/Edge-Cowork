import { useEffect, useRef, useState } from "react";
import { ArrowUp, Check, Cloud, Monitor, Square, X } from "lucide-react";
import ReactMarkdown from "react-markdown";
import remarkGfm from "remark-gfm";
import { activeModel, useAppStore } from "@/stores/appStore";
import { useTaskStore } from "@/stores/taskStore";
import { EmptyState } from "@/components/ui/primitives";
import { ApprovalCard, QuestionCard } from "./InteractionCards";
import "./TaskView.css";

export function TaskView({ onOpenSettings }: { onOpenSettings: () => void }) {
  const {
    sessionId,
    items,
    streaming,
    liveActions,
    status,
    lastRun,
    error,
    pendingApproval,
    pendingQuestions,
  } = useTaskStore();
  const send = useTaskStore((s) => s.send);
  const stop = useTaskStore((s) => s.stop);
  const respondToApproval = useTaskStore((s) => s.respondToApproval);
  const answer = useTaskStore((s) => s.answer);
  const settings = useAppStore((s) => s.settings);
  const model = activeModel(settings);

  const [draft, setDraft] = useState("");
  const scrollRef = useRef<HTMLDivElement>(null);
  const running = status === "running";
  const parked = Boolean(pendingApproval || pendingQuestions);

  // Follow the output while it streams.
  useEffect(() => {
    const el = scrollRef.current;
    if (el) el.scrollTop = el.scrollHeight;
  }, [items.length, streaming, liveActions.length, pendingApproval, pendingQuestions]);

  const submit = async () => {
    const content = draft.trim();
    // The same guards the Send button enforces — the Enter path used to skip
    // the model check and send into a void.
    if (!content || running || parked || !sessionId || !model) return;
    // Hold the text until the send is accepted, so a failure does not eat
    // what the user typed.
    try {
      await send(content);
      setDraft("");
    } catch {
      // send() has already surfaced the reason; the draft stays put.
    }
  };

  if (!sessionId) {
    return (
      <section className="ec-task">
        <EmptyState title="Select a task, or start a new one." />
      </section>
    );
  }

  return (
    <section className="ec-task">
      <div className="ec-task__drag" data-tauri-drag-region />

      <div className="ec-task__scroll" ref={scrollRef}>
        <div
          className={`ec-task__column${
            items.length === 0 && !streaming ? " ec-task__column--empty" : ""
          }`}
        >
          {items.length === 0 && !streaming ? (
            <EmptyState title="What should we work on?">
              {model ? null : (
                <button className="ec-task__setup" onClick={onOpenSettings}>
                  Add a model in Settings to get started
                </button>
              )}
            </EmptyState>
          ) : null}

          {items.map((item) =>
            item.kind === "user" ? (
              <div key={item.key} className="ec-msg ec-msg--user selectable">
                {item.text}
              </div>
            ) : (
              <div key={item.key} className="ec-msg ec-msg--assistant">
                {item.actions?.length ? (
                  <ActionList actions={item.actions} />
                ) : null}
                {item.text ? (
                  <div className="ec-prose selectable">
                    <ReactMarkdown remarkPlugins={[remarkGfm]} skipHtml>
                      {item.text}
                    </ReactMarkdown>
                  </div>
                ) : null}
                {item.interrupted ? (
                  <span className="ec-msg__note">Stopped</span>
                ) : null}
              </div>
            ),
          )}

          {liveActions.length ? <ActionList actions={liveActions} /> : null}

          {pendingApproval ? (
            <ApprovalCard
              request={pendingApproval}
              onRespond={(approved, options) =>
                void respondToApproval(approved, options)
              }
            />
          ) : null}

          {pendingQuestions ? (
            <QuestionCard
              request={pendingQuestions}
              onAnswer={(answers) => void answer(answers)}
            />
          ) : null}

          {streaming ? (
            <div className="ec-msg ec-msg--assistant">
              <div className="ec-prose selectable">
                <ReactMarkdown remarkPlugins={[remarkGfm]} skipHtml>
                  {streaming}
                </ReactMarkdown>
              </div>
            </div>
          ) : null}

          {running && !streaming && !liveActions.length ? (
            <p className="ec-task__working">Working…</p>
          ) : null}

          {lastRun && !running ? (
            <p className="ec-task__receipt tabular">
              Worked for {formatDuration(lastRun.durationMs)}
              {lastRun.actionCount > 0
                ? ` · ${lastRun.actionCount} action${lastRun.actionCount === 1 ? "" : "s"}`
                : ""}
            </p>
          ) : null}

          {error ? (
            <p className="ec-task__error">
              <X size={14} strokeWidth={1.75} />
              {error}
            </p>
          ) : null}
        </div>
      </div>

      <div className="ec-composer">
        <div className="ec-composer__column">
          <textarea
            className="ec-composer__input selectable"
            placeholder={
              parked ? "Answer above to continue…" : "Describe the task…"
            }
            rows={1}
            value={draft}
            onChange={(e) => setDraft(e.target.value)}
            onKeyDown={(e) => {
              // `isComposing` matters for IME input: Enter there confirms a
              // candidate rather than meaning "send".
              if (e.key === "Enter" && !e.shiftKey && !e.nativeEvent.isComposing) {
                e.preventDefault();
                void submit();
              }
            }}
          />
          <div className="ec-composer__footer">
            <button className="ec-composer__model" onClick={onOpenSettings}>
              {model?.kind === "cloud" ? (
                <Cloud size={14} strokeWidth={1.75} />
              ) : (
                <Monitor size={14} strokeWidth={1.75} />
              )}
              {model?.label ?? "No model"}
            </button>
            <span className="ec-composer__spacer" />
            {running ? (
              <button
                className="ec-composer__send is-stop"
                onClick={() => void stop()}
                aria-label="Stop"
                title="Stop"
              >
                <Square size={13} strokeWidth={2} />
              </button>
            ) : (
              <button
                className="ec-composer__send"
                onClick={() => void submit()}
                disabled={!draft.trim() || !model || parked}
                aria-label="Send"
                title={parked ? "Answer the card above first" : "Send"}
              >
                <ArrowUp size={16} strokeWidth={2} />
              </button>
            )}
          </div>
        </div>
      </div>
    </section>
  );
}

function ActionList({
  actions,
}: {
  actions: { callId: string; summary: string; status?: string }[];
}) {
  return (
    <ul className="ec-actions">
      {actions.map((action) => {
        // An action that failed or was refused must not look like one that
        // succeeded — this is the app reporting what it did to real files.
        const failed = action.status === "error";
        const denied = action.status === "denied";
        const done = action.status === "ok";
        return (
          <li
            key={action.callId}
            className={`ec-actions__row${failed ? " is-failed" : ""}`}
          >
            <span
              className={`ec-actions__dot${done ? " is-done" : ""}${
                failed ? " is-failed" : ""
              }`}
              aria-hidden
            >
              {done ? <Check size={11} strokeWidth={2.5} /> : null}
              {failed || denied ? <X size={11} strokeWidth={2.5} /> : null}
            </span>
            <span className="ec-actions__label">{action.summary}</span>
            {failed ? <span className="ec-actions__note">failed</span> : null}
            {denied ? <span className="ec-actions__note">not allowed</span> : null}
          </li>
        );
      })}
    </ul>
  );
}

function formatDuration(ms: number): string {
  const totalSeconds = Math.max(1, Math.round(ms / 1000));
  if (totalSeconds < 60) return `${totalSeconds}s`;
  const minutes = Math.floor(totalSeconds / 60);
  const seconds = totalSeconds % 60;
  return `${minutes}m ${seconds}s`;
}
