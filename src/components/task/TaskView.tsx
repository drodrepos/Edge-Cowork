import { useEffect, useRef, useState } from "react";
import * as Menu from "@radix-ui/react-dropdown-menu";
import {
  ArrowUp,
  Check,
  ChevronRight,
  Copy,
  GitBranch,
  Layers,
  MoreHorizontal,
  PanelRight,
  Square,
  SquarePen,
  X,
} from "lucide-react";
import { taskModel, useAppStore } from "@/stores/appStore";
import {
  isParkedStatus,
  mergeLiveActions,
  needsCardReload,
  useTaskStore,
} from "@/stores/taskStore";
import type { TranscriptItem } from "@/stores/taskStore";
import {
  Button,
  ConfirmDialog,
  EmptyState,
  Icon,
  IconButton,
} from "@/components/ui/primitives";
import { deleteTaskBody } from "@/lib/deleteTaskBody";
import { formatDuration } from "@/lib/formatDuration";
import { FileCards } from "./FileCards";
import { ReplyMarkdown } from "./ReplyMarkdown";
import { RunError } from "./RunError";
import { ApprovalCard, QuestionCard } from "./InteractionCards";
import { BranchDialog } from "./BranchDialog";
import { defaultBranchTitle, isBranchPoint } from "./branching";
import { composerState } from "./composerState";
import { ModelChip } from "./ModelChip";
import { canChoose } from "./modelChipLabel";
import { splitTrailingPending, turnSpacing } from "./transcriptLayout";
import { workingLabel } from "./workingLabel";
import { FolderChip } from "./FolderChip";
import { PermissionModeChip } from "./PermissionModeChip";
import { SearchChip } from "./SearchChip";
import { RightRail, useNarrowWindow } from "./RightRail";
import "@/design/prose.css";
import "./TaskView.css";

const NO_FOLDERS: readonly string[] = [];

export function TaskView({
  onNewTask,
  onOpenSettings,
  onManageSearch,
  onRevealTask,
  onOpenProject,
  inert = false,
}: {
  onNewTask: () => void;
  onOpenSettings: () => void;
  onManageSearch: () => void;
  /** Opens a task wherever it is, clearing any filter that would hide it
      — a fresh branch, or the banner's link back to the parent. */
  onRevealTask: (id: string) => void;
  /** The header breadcrumb's link: fills the main area with the task's
      project window. */
  onOpenProject: (id: string) => void;
  /** Set while a panel covers this view: its controls must leave the tab
      order rather than accepting keystrokes the user cannot see. */
  inert?: boolean;
}) {
  const {
    sessionId,
    items,
    streaming,
    thinking,
    liveActions,
    status,
    lastRun,
    error,
    pendingApproval,
    pendingQuestions,
    interrupted,
  } = useTaskStore();
  const files = useTaskStore((s) => s.files);
  const toolRuns = useTaskStore((s) => s.changedVersion);
  const send = useTaskStore((s) => s.send);
  const stop = useTaskStore((s) => s.stop);
  const respondToApproval = useTaskStore((s) => s.respondToApproval);
  const answer = useTaskStore((s) => s.answer);
  const reloadCard = useTaskStore((s) => s.reloadCard);
  const continueRun = useTaskStore((s) => s.continueRun);
  const settings = useAppStore((s) => s.settings);
  // The approval card's confinement line names this task's folders.
  const session = useAppStore((s) =>
    s.sessions.find((meta) => meta.id === sessionId),
  );
  const model = taskModel(settings, session);
  const folders = session?.session_grants ?? NO_FOLDERS;
  const branchSession = useAppStore((s) => s.branchSession);
  const renameSession = useAppStore((s) => s.renameSession);
  const exportTranscript = useAppStore((s) => s.exportTranscript);
  const deleteSession = useAppStore((s) => s.deleteSession);
  const sessions = useAppStore((s) => s.sessions);
  const setAppError = useAppStore((s) => s.setError);
  const setRailOpen = useAppStore((s) => s.setRailOpen);
  const setCreatingProject = useAppStore((s) => s.setCreatingProject);
  const railOpen = settings?.rail_open ?? true;
  const narrow = useNarrowWindow();
  const [peek, setPeek] = useState(false);
  useEffect(() => {
    setPeek(false);
  }, [narrow, sessionId]);
  const railShown = narrow ? peek : railOpen;
  const toggleRail = () => {
    if (narrow) setPeek(!peek);
    else void setRailOpen(!railOpen).catch((e) => setAppError(String(e)));
  };
  /** The breadcrumb's target — absent when the task is in no project (or
      the project was deleted; the crumb then simply doesn't render). */
  const taskProject = useAppStore((s) =>
    s.projects.find((p) => p.id === session?.project_id),
  );
  // The banner's target. Absent when the parent was deleted; the link
  // then degrades to plain words rather than a dead click.
  const parent = useAppStore((s) =>
    s.sessions.find((meta) => meta.id === session?.parent_session_id),
  );
  // The pending "Branch from here", bound at click time — the session,
  // the entry, and the suggested title all belong to the card the user
  // clicked, not to whatever task is open when they confirm.
  const [branching, setBranching] = useState<{
    sessionId: string;
    entryId: string;
    suggested: string;
  } | null>(null);

  // Unsent text belongs to the task it was typed in: switching away must
  // neither destroy it nor carry it into another conversation.
  const drafts = useRef(new Map<string, string>());
  const [draft, setDraftText] = useState("");
  const setDraft = (text: string) => {
    if (sessionId) drafts.current.set(sessionId, text);
    setDraftText(text);
  };

  const scrollRef = useRef<HTMLDivElement>(null);
  const inputRef = useRef<HTMLTextAreaElement>(null);
  /** Whether the view should chase the newest output. Scrolling up breaks
      the chase so the user can read history mid-stream; returning to the
      bottom resumes it. */
  const followRef = useRef(true);
  const running = status === "running";
  const activity = workingLabel({
    running,
    streaming,
    thinking,
    liveActionCount: liveActions.length,
  });
  // Parked is a STATUS, not just a loaded card: in the reload-affordance
  // state (parked, card unloadable) a message still queues behind the
  // unanswered card, and the composer says so (tenth round).
  const parked =
    Boolean(pendingApproval || pendingQuestions) || isParkedStatus(status);
  useEffect(() => {
    if (parked) setPeek(false);
  }, [parked]);
  // A resumed run re-announces a call the transcript already lists; show one
  // row for it, not two in disagreeing states.
  const { items: shownItems, live: freshLive } = mergeLiveActions(
    items,
    liveActions,
  );
  // A queued message no request has taken yet is shown where the model
  // will meet it: the trailing ones below whatever is streaming now, an
  // earlier one in its place. The store's markers decide, so a message
  // moves up into the flow the moment a request holds it.
  const { settled: settledItems, waiting: waitingItems } =
    splitTrailingPending(shownItems);
  // What the task offers, Continue included: the log holds something the
  // view could not draw a card for, and no run is live to finish it. One
  // rule, owned by the composer (seventh-round review).
  const composer = composerState({
    status,
    parked,
    interrupted,
    waiting: shownItems.filter((item) => item.pending).length,
  });

  // Opening a task restores its own draft and starts at the bottom.
  useEffect(() => {
    followRef.current = true;
    setDraftText(sessionId ? (drafts.current.get(sessionId) ?? "") : "");
  }, [sessionId]);

  // Answering a card means the user wants to watch what happens next, even
  // if they had scrolled up to read the request before deciding.
  useEffect(() => {
    if (running) followRef.current = true;
  }, [running]);

  // Follow the output while it streams — but only when the user was already
  // at the bottom. Pinning unconditionally made history unreadable while a
  // long reply streamed.
  useEffect(() => {
    const el = scrollRef.current;
    if (el && followRef.current) el.scrollTop = el.scrollHeight;
  }, [
    items.length,
    streaming,
    liveActions.length,
    pendingApproval,
    pendingQuestions,
  ]);

  // Grow the composer with its content. `field-sizing: content` does this
  // in CSS on newer WebKit; this measurement covers the engines that
  // predate it, and computes the same height where both apply.
  useEffect(() => {
    const el = inputRef.current;
    if (!el) return;
    el.style.height = "auto";
    el.style.height = `${Math.min(el.scrollHeight, 220)}px`;
  }, [draft]);

  const submit = async () => {
    const content = draft.trim();
    // No model is no bar either: the backend refuses before saving and
    // says why. Working or parked is no bar: the backend's reply says
    // whether the message queued, and the store drives only when it did not.
    if (!content || !sessionId) return;
    // Sending means the user wants to see the reply land.
    followRef.current = true;

    // Clear now, not after the await: `send()` only settles when the whole
    // run does — minutes later — and clearing then would wipe whatever had
    // been typed since, in whichever task was open by then.
    const target = sessionId;
    drafts.current.delete(target);
    setDraftText("");

    try {
      await send(content);
    } catch {
      // The message never reached the log, so give the text back — unless
      // something newer is already sitting in that task's composer.
      if (drafts.current.get(target)) return;
      drafts.current.set(target, content);
      if (useTaskStore.getState().sessionId === target) setDraftText(content);
    }
  };

  // The header's rename — the sidebar row's twin. Focus is taken a frame
  // after the input mounts (the WKWebView autoFocus rule), the draft is
  // cleared BEFORE leaving rename mode on cancel so the blur that follows
  // cannot commit it, and the menu's close-time focus restore is
  // suppressed only when an item was chosen (same Radix dance as the
  // sidebar).
  const [renamingTitle, setRenamingTitle] = useState(false);
  const [titleDraft, setTitleDraft] = useState("");
  const [confirmDeleteTask, setConfirmDeleteTask] = useState(false);
  const titleRef = useRef<HTMLInputElement>(null);
  const headMenuChose = useRef(false);
  useEffect(() => {
    if (!renamingTitle) return;
    const id = requestAnimationFrame(() => {
      titleRef.current?.focus();
      titleRef.current?.select();
    });
    return () => cancelAnimationFrame(id);
  }, [renamingTitle]);

  const commitTitle = async () => {
    const next = titleDraft.trim();
    setRenamingTitle(false);
    if (!sessionId || !next || next === session?.title) return;
    try {
      await renameSession(sessionId, next);
    } catch (e) {
      setAppError(`Could not rename that task: ${e}`);
    }
  };
  const cancelTitle = () => {
    // Clear the draft first: the blur that follows must not commit it.
    setTitleDraft("");
    setRenamingTitle(false);
  };
  const removeTask = async () => {
    setConfirmDeleteTask(false);
    if (!sessionId) return;
    try {
      // Clears the open view too (the store's rule for the open session).
      await deleteSession(sessionId);
    } catch (e) {
      setAppError(`Could not delete that task: ${e}`);
    }
  };

  const openBranchDialog = (entryId: string) => {
    if (!sessionId) return;
    setBranching({
      sessionId,
      entryId,
      suggested: defaultBranchTitle(
        session?.title ?? "",
        sessions
          .filter((meta) => meta.parent_session_id === sessionId)
          .map((meta) => meta.title),
      ),
    });
  };

  const confirmBranch = async (title: string) => {
    const cut = branching;
    setBranching(null);
    if (!cut) return;
    try {
      const child = await branchSession(cut.sessionId, cut.entryId, title);
      onRevealTask(child.id);
    } catch (e) {
      // The dialog is gone by now, so the failure surfaces app-wide.
      setAppError(`Could not branch this task: ${e}`);
    }
  };

  if (!sessionId) {
    return (
      <section className="ec-task" inert={inert}>
        <EmptyState title="No task open">
          Pick a task or project from the sidebar, or start something new.
          <div className="ec-empty__actions">
            <Button variant="outline" icon={SquarePen} onClick={onNewTask}>
              New task
            </Button>
            <Button
              variant="outline"
              icon={Layers}
              onClick={() => setCreatingProject(true)}
            >
              New project
            </Button>
          </div>
        </EmptyState>
      </section>
    );
  }

  return (
    <section className="ec-task" inert={inert}>
      {/* The header lives inside the drag strip — Tauri only starts a
          drag from the element carrying the attribute, so its children
          stay clickable. It says where this task IS ("Project › name")
          and carries the sidebar row's own rename/delete. */}
      <div className="ec-task__drag" data-tauri-drag-region>
        {session ? (
          <header className="ec-task__head">
            {taskProject ? (
              <button
                className="ec-task__crumb"
                title={`Open the ${taskProject.name} project`}
                onClick={() => onOpenProject(taskProject.id)}
              >
                <Icon as={Layers} size={14} />
                {taskProject.name} ›
              </button>
            ) : null}
            {renamingTitle ? (
              <input
                ref={titleRef}
                className="ec-task__renamefield"
                value={titleDraft}
                onChange={(e) => setTitleDraft(e.target.value)}
                onBlur={() => void commitTitle()}
                onKeyDown={(e) => {
                  if (e.key === "Enter") void commitTitle();
                  if (e.key === "Escape") {
                    // Claim the key so the window-level handler does not
                    // also close Settings behind this field.
                    e.preventDefault();
                    e.stopPropagation();
                    cancelTitle();
                  }
                }}
              />
            ) : (
              <span className="ec-task__name" title={session.title}>
                {session.title}
              </span>
            )}
            <Menu.Root>
              <Menu.Trigger asChild>
                <IconButton
                  icon={MoreHorizontal}
                  iconSize={16}
                  label={`Actions for ${session.title}`}
                  className="ec-task__headmenu"
                />
              </Menu.Trigger>
              <Menu.Portal>
                <Menu.Content
                  className="ec-menu"
                  align="start"
                  sideOffset={4}
                  onCloseAutoFocus={(e) => {
                    if (!headMenuChose.current) return;
                    headMenuChose.current = false;
                    e.preventDefault();
                  }}
                >
                  <Menu.Item
                    className="ec-menu__item"
                    onSelect={() => {
                      headMenuChose.current = true;
                      setTitleDraft(session.title);
                      setRenamingTitle(true);
                    }}
                  >
                    Rename
                  </Menu.Item>
                  <Menu.Item
                    className="ec-menu__item"
                    onSelect={() => {
                      exportTranscript(session.id).catch((e) =>
                        setAppError(`Could not export that task's transcript: ${e}`),
                      );
                    }}
                  >
                    Export transcript…
                  </Menu.Item>
                  <Menu.Item
                    className="ec-menu__item is-danger"
                    onSelect={() => {
                      headMenuChose.current = true;
                      setConfirmDeleteTask(true);
                    }}
                  >
                    Delete…
                  </Menu.Item>
                </Menu.Content>
              </Menu.Portal>
            </Menu.Root>
            <IconButton
              icon={PanelRight}
              iconSize={16}
              label={railShown ? "Hide details" : "Show details"}
              aria-pressed={railShown}
              className={`ec-task__railtoggle${railShown ? " is-on" : ""}`}
              onClick={toggleRail}
            />
          </header>
        ) : null}
      </div>

      <div className="ec-task__body">
        <div className="ec-task__main">
          <div className="ec-task__scrollwrap">
            <div
              className={`ec-task__scroll${railShown && narrow ? " is-peeking" : ""}`}
              ref={scrollRef}
              onScroll={() => {
                const el = scrollRef.current;
                if (!el) return;
                followRef.current =
                  el.scrollHeight - el.scrollTop - el.clientHeight < 48;
              }}
            >
              <div
                className={`ec-task__column${
                  items.length === 0 && !streaming
                    ? " ec-task__column--empty"
                    : ""
                }`}
              >
                {session?.parent_session_id ? (
                  parent ? (
                    <button
                      className="ec-task__branched"
                      onClick={() => onRevealTask(parent.id)}
                    >
                      <Icon as={GitBranch} size={12} />
                      Branched from {parent.title}
                    </button>
                  ) : (
                    <p className="ec-task__branched">
                      <Icon as={GitBranch} size={12} />
                      Branched from a task that was deleted
                    </p>
                  )
                ) : null}

                {shownItems.length === 0 && !streaming ? (
                  <EmptyState title="What should we work on?">
                    {model ? null : settings?.model_configs.some(canChoose) ? (
                      <p className="ec-task__setup">
                        Choose a model below to get started
                      </p>
                    ) : (
                      <button
                        className="ec-task__setup"
                        onClick={onOpenSettings}
                      >
                        Add a model in Settings to get started
                      </button>
                    )}
                  </EmptyState>
                ) : null}

                {settledItems.map((item) =>
                  item.kind === "user" ? (
                    <UserMessage key={item.key} item={item} />
                  ) : (
                    // Same group/tools structure as user messages on purpose: the
                    // copy control's reveal CSS then has one branch, not two that
                    // must be kept in sync.
                    <div
                      key={item.key}
                      className={groupClass(
                        turnSpacing(item, Boolean(files[item.key]?.length)),
                      )}
                    >
                      <div className="ec-msg ec-msg--assistant">
                        {item.thinking ? (
                          <ThinkingDisclosure
                            text={item.thinking}
                            ms={item.thinkingMs}
                          />
                        ) : null}
                        {item.actions?.length ? (
                          <ActionList actions={item.actions} />
                        ) : null}
                        {item.text.trim() ? (
                          <div className="ec-prose selectable">
                            <ReplyMarkdown text={item.text} />
                          </div>
                        ) : null}
                        {item.interrupted ? (
                          <span className="ec-msg__note">Stopped</span>
                        ) : null}
                        {item.cutShort ? (
                          <span className="ec-msg__note">
                            Cut short by the model’s length limit
                          </span>
                        ) : null}
                        {sessionId && files[item.key]?.length ? (
                          <FileCards
                            sessionId={sessionId}
                            files={files[item.key]}
                            folders={folders}
                            toolRuns={toolRuns}
                          />
                        ) : null}
                      </div>
                      {/* Copy takes the reply as written — markdown, not the
                    render. Branch appears only on a COMPLETED reply
                    (isBranchPoint): an action turn is mid-exchange, and a
                    cut there leaves the child hanging on a dangling step
                    — same shape as the user-message cuts ruled out in the
                    same live run (2026-08-23). Action rows are the app's
                    own receipts: no copy, no branch, no tools row. */}
                      {item.text.trim() ? (
                        <div className="ec-msg__tools">
                          <CopyButton text={item.text} label="Copy the reply" />
                          {isBranchPoint(item) ? (
                            <BranchButton
                              onClick={() => openBranchDialog(item.key)}
                            />
                          ) : null}
                          {item.model ? (
                            <span className="ec-msg__tool ec-msg__model">
                              {item.model}
                            </span>
                          ) : null}
                        </div>
                      ) : null}
                    </div>
                  ),
                )}

                {freshLive.length ? <ActionList actions={freshLive} /> : null}

                {pendingApproval ? (
                  <ApprovalCard
                    request={pendingApproval}
                    folders={session?.session_grants ?? []}
                    onRespond={(approved, options) =>
                      // The id is bound at render time: a click that races a card
                      // swap answers the card the user SAW, and the engine
                      // rejects it as stale rather than acting on the new one.
                      void respondToApproval(
                        pendingApproval.requestId,
                        approved,
                        options,
                      )
                    }
                  />
                ) : null}

                {pendingQuestions ? (
                  <QuestionCard
                    request={pendingQuestions.questions}
                    onAnswer={(answers) =>
                      // The WHOLE card is bound at render time — not just the
                      // id, which models reuse: the submit attests exactly the
                      // questions the user answered, and both the store and
                      // the engine reject anything else as stale.
                      void answer(pendingQuestions, answers)
                    }
                  />
                ) : null}

                {composer.continue ? (
                  // The app was closed partway through an action the log still
                  // holds open — an approved action, a denial whose result never
                  // landed, a question this view cannot draw. The log cannot say
                  // what happened, so no card is redrawn; continuing lets the
                  // engine find out and ask again if it must. One sentence that
                  // is true in every case.
                  <Notice
                    text="The task was interrupted before it could finish. Continue to pick up where it left off."
                    action="Continue"
                    onAction={() => void continueRun()}
                  />
                ) : null}

                {needsCardReload(status, pendingApproval, pendingQuestions) ? (
                  // Parked, but the card could not be loaded (a lost live event
                  // plus a failed transcript read). The card is safe in the log;
                  // never redraw a consumed one — offer the honest reload
                  // instead of a silent empty view.
                  <Notice
                    text="The task is waiting for your input, but the card couldn't be loaded."
                    action="Reload the card"
                    onAction={() => void reloadCard()}
                  />
                ) : null}

                {streaming ? (
                  <div className="ec-msg ec-msg--assistant">
                    <div className="ec-prose selectable">
                      <ReplyMarkdown text={streaming} />
                    </div>
                  </div>
                ) : null}

                {activity ? (
                  <p className="ec-task__working">{activity}</p>
                ) : null}

                {waitingItems.map((item) => (
                  <UserMessage key={item.key} item={item} />
                ))}

                {lastRun && !running ? (
                  <p className="ec-task__receipt tabular">
                    Worked for {formatDuration(lastRun.durationMs)}
                    {lastRun.actionCount > 0
                      ? ` · ${lastRun.actionCount} action${lastRun.actionCount === 1 ? "" : "s"}`
                      : ""}
                  </p>
                ) : null}

                {error ? <RunError message={error} /> : null}
              </div>
            </div>
            {railShown && narrow ? (
              <RightRail sessionId={sessionId} over />
            ) : null}
          </div>

          <div className="ec-composer">
            <div className="ec-composer__column">
              <textarea
                ref={inputRef}
                className="ec-composer__input selectable"
                placeholder={composer.placeholder}
                rows={1}
                value={draft}
                onChange={(e) => setDraft(e.target.value)}
                onKeyDown={(e) => {
                  // `isComposing` matters for IME input: Enter there confirms a
                  // candidate rather than meaning "send".
                  if (
                    e.key === "Enter" &&
                    !e.shiftKey &&
                    !e.nativeEvent.isComposing
                  ) {
                    e.preventDefault();
                    void submit();
                  }
                }}
              />
              <div className="ec-composer__footer">
                <FolderChip sessionId={sessionId} />
                <PermissionModeChip sessionId={sessionId} />
                <ModelChip
                  sessionId={sessionId}
                  onManageModels={onOpenSettings}
                />
                <SearchChip
                  sessionId={sessionId}
                  onManageSearch={onManageSearch}
                />
                <span className="ec-composer__spacer" />
                {composer.action === "queue" ? (
                  // Beside Stop while a run works — shown once there is
                  // something to queue, so Stop keeps its place; always shown
                  // while a card is up, where it is the only control.
                  composer.stop && !draft.trim() ? null : (
                    <button
                      className="ec-composer__send is-queue"
                      onClick={() => void submit()}
                      disabled={!draft.trim()}
                      aria-label="Queue"
                      title={composer.title}
                    >
                      <ArrowUp size={16} strokeWidth={2} />
                    </button>
                  )
                ) : (
                  <button
                    className="ec-composer__send"
                    onClick={() => void submit()}
                    disabled={!draft.trim()}
                    aria-label="Send"
                    title={composer.title}
                  >
                    <ArrowUp size={16} strokeWidth={2} />
                  </button>
                )}
                {composer.stop ? (
                  <button
                    className="ec-composer__send is-stop"
                    onClick={() => void stop()}
                    aria-label="Stop"
                    title="Stop"
                  >
                    <Square size={13} strokeWidth={2} />
                  </button>
                ) : null}
              </div>
            </div>
          </div>
        </div>
        {railShown && !narrow ? (
          <RightRail sessionId={sessionId} over={false} />
        ) : null}
      </div>

      {branching ? (
        <BranchDialog
          defaultTitle={branching.suggested}
          onCancel={() => setBranching(null)}
          onConfirm={(title) => void confirmBranch(title)}
        />
      ) : null}

      {session ? (
        <ConfirmDialog
          open={confirmDeleteTask}
          title="Delete this task?"
          body={deleteTaskBody(session, sessions)}
          confirmLabel="Delete"
          onCancel={() => setConfirmDeleteTask(false)}
          onConfirm={() => void removeTask()}
        />
      ) : null}
    </section>
  );
}

function BranchButton({ onClick }: { onClick: () => void }) {
  return (
    <IconButton
      icon={GitBranch}
      iconSize={13}
      label="Branch from here"
      className="ec-msg__tool"
      onClick={onClick}
    />
  );
}

function CopyButton({ text, label }: { text: string; label: string }) {
  const [copied, setCopied] = useState(false);
  const timer = useRef<number | null>(null);
  useEffect(
    () => () => {
      if (timer.current !== null) window.clearTimeout(timer.current);
    },
    [],
  );

  const copy = async () => {
    // The check only shows for a write that actually happened — claiming
    // "Copied" after a failure would send the user off to paste whatever
    // was on the clipboard before.
    let wrote = false;
    try {
      await navigator.clipboard.writeText(text);
      wrote = true;
    } catch {
      // Older WKWebView builds refuse the async clipboard API; the
      // selection route still works there, and reports its own outcome.
      const holder = document.createElement("textarea");
      holder.value = text;
      holder.setAttribute("readonly", "");
      holder.style.position = "fixed";
      holder.style.opacity = "0";
      document.body.appendChild(holder);
      try {
        holder.select();
        wrote = document.execCommand("copy");
      } catch {
        wrote = false;
      } finally {
        holder.remove();
      }
    }
    if (!wrote) return;
    setCopied(true);
    if (timer.current !== null) window.clearTimeout(timer.current);
    timer.current = window.setTimeout(() => setCopied(false), 1500);
  };

  return (
    <IconButton
      icon={copied ? Check : Copy}
      iconSize={13}
      label={label}
      title={copied ? "Copied" : "Copy"}
      className={`ec-msg__tool ec-msg__copy${copied ? " is-copied" : ""}`}
      onClick={() => void copy()}
    />
  );
}

/** The step's reasoning behind one line. The open state lives here, so
    every step starts folded whenever the task is opened. */
function ThinkingDisclosure({ text, ms }: { text: string; ms?: number }) {
  const [open, setOpen] = useState(false);
  return (
    <div className="ec-thinking">
      <button
        type="button"
        className="ec-thinking__toggle"
        aria-expanded={open}
        onClick={() => setOpen((o) => !o)}
      >
        <span className={`ec-thinking__chevron${open ? " is-open" : ""}`}>
          <Icon as={ChevronRight} size={12} />
        </span>
        {ms === undefined ? "Thoughts" : `Thought for ${formatDuration(ms)}`}
      </button>
      {open ? <pre className="ec-thinking__body selectable">{text}</pre> : null}
    </div>
  );
}

/** A notice in the transcript with one thing to do about it. */
function Notice({
  text,
  action,
  onAction,
}: {
  text: string;
  action: string;
  onAction: () => void;
}) {
  return (
    <div className="ec-msg ec-msg--assistant">
      <p className="ec-task__working">{text}</p>
      <button className="ec-task__setup" onClick={onAction}>
        {action}
      </button>
    </div>
  );
}

/**
 * One of the user's messages, wherever it sits — in the flow, or below
 * the streaming reply while it is still queued. One definition for both
 * places (fix-round review: the two hand copies would have drifted).
 * Copy only — no branch on your own messages: cutting at one would copy
 * it into the child unanswered, so the only move left is stacking a
 * second message under it. The useful cut is always the reply above
 * (live run of 2026-08-23).
 */
function UserMessage({ item }: { item: TranscriptItem }) {
  return (
    <div
      className={`ec-msg-group ec-msg-group--user${
        item.pending ? " ec-msg-group--queued" : ""
      }`}
    >
      <div className="ec-msg ec-msg--user selectable">{item.text}</div>
      {item.pending ? <span className="ec-msg__note">Queued</span> : null}
      <div className="ec-msg__tools">
        <CopyButton text={item.text} label="Copy your message" />
      </div>
    </div>
  );
}

function ActionList({
  actions,
}: {
  actions: {
    callId: string;
    summary: string;
    status?: string;
    note?: string;
  }[];
}) {
  return (
    <ul className="ec-actions">
      {actions.map((action, index) => {
        // An action that failed or was refused must not look like one that
        // succeeded — this is the app reporting what it did to real files.
        // The two non-success states carry different temperatures: a denial
        // is the user's own decision (calm gray), a failure is something
        // going wrong (red).
        const failed = action.status === "error";
        const denied = action.status === "denied";
        const done = action.status === "ok";
        return (
          <li
            // Position, not call id: models reuse ids, and two rows sharing
            // a React key mis-reconcile.
            key={`${action.callId}-${index}`}
            className={`ec-actions__row${failed ? " is-failed" : ""}`}
          >
            <span
              className={`ec-actions__dot${done ? " is-done" : ""}${
                failed ? " is-failed" : ""
              }${denied ? " is-denied" : ""}`}
              aria-hidden
            >
              {done ? <Check size={11} strokeWidth={2.5} /> : null}
              {failed || denied ? <X size={11} strokeWidth={2.5} /> : null}
            </span>
            <span className="ec-actions__label">{action.summary}</span>
            {failed ? (
              <span className="ec-actions__note">
                {action.note ?? "failed"}
              </span>
            ) : null}
            {denied ? (
              <span className="ec-actions__note ec-actions__note--denied">
                not allowed
              </span>
            ) : null}
          </li>
        );
      })}
    </ul>
  );
}

function groupClass(spacing: ReturnType<typeof turnSpacing>): string {
  return spacing ? `ec-msg-group ec-msg-group--${spacing}` : "ec-msg-group";
}
