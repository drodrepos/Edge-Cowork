import { useEffect, useRef, useState } from "react";
import { ArrowUp, Check, Cloud, Monitor, Square, X } from "lucide-react";
import ReactMarkdown from "react-markdown";
import remarkGfm from "remark-gfm";
import { activeModel, useAppStore } from "@/stores/appStore";
import { useTaskStore } from "@/stores/taskStore";
import { EmptyState } from "@/components/ui/primitives";
import "./TaskView.css";

export function TaskView({ onOpenSettings }: { onOpenSettings: () => void }) {
  const { sessionId, items, streaming, liveActions, status, lastRun, error } =
    useTaskStore();
  const send = useTaskStore((s) => s.send);
  const stop = useTaskStore((s) => s.stop);
  const settings = useAppStore((s) => s.settings);
  const model = activeModel(settings);

  const [draft, setDraft] = useState("");
  const scrollRef = useRef<HTMLDivElement>(null);
  const running = status === "running";

  // Follow the output while it streams.
  useEffect(() => {
    const el = scrollRef.current;
    if (el) el.scrollTop = el.scrollHeight;
  }, [items.length, streaming, liveActions.length]);

  const submit = async () => {
    const content = draft.trim();
    if (!content || running || !sessionId) return;
    setDraft("");
    await send(content);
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
        <div className="ec-task__column">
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
            placeholder="Describe the task…"
            rows={1}
            value={draft}
            onChange={(e) => setDraft(e.target.value)}
            onKeyDown={(e) => {
              if (e.key === "Enter" && !e.shiftKey) {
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
                disabled={!draft.trim() || !model}
                aria-label="Send"
                title="Send"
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
      {actions.map((action) => (
        <li key={action.callId} className="ec-actions__row">
          <span
            className={`ec-actions__dot${action.status ? " is-done" : ""}`}
            aria-hidden
          >
            {action.status ? <Check size={11} strokeWidth={2.5} /> : null}
          </span>
          <span className="ec-actions__label">{action.summary}</span>
        </li>
      ))}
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
