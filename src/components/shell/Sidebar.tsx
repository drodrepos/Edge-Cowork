import { useEffect, useLayoutEffect, useRef, useState } from "react";
import * as Menu from "@radix-ui/react-dropdown-menu";
import {
  Check,
  GitBranch,
  MoreHorizontal,
  Search,
  Settings,
  SquarePen,
  User,
} from "lucide-react";
import type { SessionMeta } from "@/ipc/types";
import {
  filterSessions,
  holdSessionList,
  useAppStore,
} from "@/stores/appStore";
import { ConfirmDialog, Icon, IconButton } from "@/components/ui/primitives";
import { ProjectsSection } from "@/components/projects/ProjectsSection";
import { UpdateLine } from "@/components/updates/UpdateLine";
import { deleteTaskBody } from "@/lib/deleteTaskBody";
import { profilePill } from "@/lib/profilePill";
import { ROW_MARK_LABELS, rowMark } from "./rowMark";
import { type RowPlace, shouldReveal } from "./recentsScroll";
import "./Sidebar.css";

export function Sidebar({
  activeSessionId,
  onOpenSession,
  onRevealSession,
  onOpenProject,
  onNewTask,
  onHome,
  onOpenSettings,
  onManageProfiles,
  onOpenUpdates,
  registerClearSearch,
}: {
  activeSessionId: string | null;
  onOpenSession: (id: string) => void;
  /** Opens a task the current filters might hide — the branch glyph's
      walk to a parent that a search or profile filter has filtered out. */
  onRevealSession: (id: string) => void;
  /** Fills the main area with a project's window. */
  onOpenProject: (id: string) => void;
  onNewTask: () => void;
  /** The brand mark: back to the launch screen with nothing open. */
  onHome: () => void;
  onOpenSettings: () => void;
  /** Opens Settings on the Profiles pane, not wherever it last was. */
  onManageProfiles: () => void;
  onOpenUpdates: () => void;
  /** Lets the app clear the filter when it opens a task the filter hides. */
  registerClearSearch?: (clear: () => void) => void;
}) {
  const { sessions, profiles, profileFilter, activeProfileId } = useAppStore();
  const setProfileFilter = useAppStore((s) => s.setProfileFilter);
  const setActiveProfile = useAppStore((s) => s.setActiveProfile);
  const renameSession = useAppStore((s) => s.renameSession);
  const deleteSession = useAppStore((s) => s.deleteSession);
  const exportTranscript = useAppStore((s) => s.exportTranscript);
  const setError = useAppStore((s) => s.setError);
  const [renamingId, setRenamingId] = useState<string | null>(null);
  const [draftTitle, setDraftTitle] = useState("");
  const [query, setQuery] = useState("");
  // Deleting a session removes its files from disk for good, so it is the
  // one sidebar action that goes through a confirm dialog.
  const [confirmDelete, setConfirmDelete] = useState<SessionMeta | null>(null);

  // Recents stays global — a project's own tasks are listed in its
  // window, not by filtering this list.
  const visible = filterSessions(sessions, {
    profile: profileFilter,
    project: null,
    query,
  });
  // For the branch glyphs: does a row's parent still exist? A Set, not a
  // per-row scan of the list — the sidebar re-renders on every store
  // update, and a scan inside the map made that quadratic.
  const sessionIds = new Set(sessions.map((s) => s.id));
  const activeProfile = profiles.find((p) => p.id === activeProfileId);
  const pillView = { profiles, activeProfileId, profileFilter };

  // The rename input takes focus itself once mounted; the menu's focus
  // restoration is suppressed for that path (see onCloseAutoFocus below).
  const renameRef = useRef<HTMLInputElement>(null);
  const focusedFor = useRef<string | null>(null);
  /** Set when a menu item was chosen, so dismissal keeps Radix's focus
      restoration and only deliberate navigation suppresses it. */
  const selectedRef = useRef(false);
  /** Same, for the profile menu: choosing "Manage profiles…" hands focus to
      the Settings panel, and Radix's close-time restore must not yank it
      back to the trigger after the panel has already taken it. */
  const manageSelectedRef = useRef(false);
  useEffect(() => {
    if (!renamingId) {
      focusedFor.current = null;
      return;
    }
    if (focusedFor.current === renamingId) return;
    const id = requestAnimationFrame(() => {
      const el = renameRef.current;
      if (!el) return;
      focusedFor.current = renamingId;
      el.focus();
      el.select();
    });
    return () => cancelAnimationFrame(id);
  }, [renamingId]);

  // While a row is being edited, a background refresh must not re-sort the
  // list out from under it: the reorder blurs the field and the blur commits.
  // Only hold while actually renaming — an unconditional cleanup would
  // release (and immediately run) a deferred refresh on the very render that
  // opens the editor.
  useEffect(() => {
    if (!renamingId) return;
    holdSessionList(true);
    return () => holdSessionList(false);
  }, [renamingId]);

  // A new task must never be hidden behind a stale filter.
  useEffect(() => {
    registerClearSearch?.(() => setQuery(""));
  }, [registerClearSearch]);

  const listRef = useRef<HTMLElement>(null);
  const activeIndex = visible.findIndex((s) => s.id === activeSessionId);
  const lastPlace = useRef<RowPlace>({ id: null, index: -1 });
  useLayoutEffect(() => {
    // A project window clears the highlight without closing the task.
    if (activeSessionId === null) return;
    const next = { id: activeSessionId, index: activeIndex };
    const reveal = shouldReveal(lastPlace.current, next);
    lastPlace.current = next;
    const list = listRef.current;
    if (!reveal || !list) return;
    list
      .querySelector<HTMLElement>(`[data-session-id="${CSS.escape(activeSessionId)}"]`)
      ?.scrollIntoView({ block: "nearest" });
  }, [activeSessionId, activeIndex]);

  const commitRename = async (id: string) => {
    // Blur fires on cancel too; only a real change is worth an IPC write.
    const title = draftTitle.trim();
    const current = sessions.find((s) => s.id === id)?.title;
    setRenamingId(null);
    if (!title || title === current) return;
    try {
      await renameSession(id, title);
    } catch (e) {
      // The row silently kept its old name and the failure surfaced only as
      // an unhandled rejection in the console.
      setError(`Could not rename that task: ${e}`);
    }
  };

  const cancelRename = () => {
    // Clear the draft first: the blur that follows must not commit it.
    setDraftTitle("");
    setRenamingId(null);
  };

  return (
    <aside className="ec-sidebar">
      <div className="ec-sidebar__drag" data-tauri-drag-region />

      {/* "Edge" is the family mark, the second word names this product —
          the weight contrast is what will tie Edge apps together. */}
      <h1 className="ec-sidebar__brand">
        <button className="ec-sidebar__home" title="Home" onClick={onHome}>
          <strong>Edge</strong>{" "}
          <span className="ec-sidebar__product">Cowork</span>
        </button>
      </h1>

      <button className="ec-sidebar__new" onClick={onNewTask}>
        <Icon as={SquarePen} size={16} />
        New task
      </button>

      {/* Search only earns its space once there is history to lose. */}
      {sessions.length > 0 ? (
        <div className="ec-sidebar__search">
          <Icon as={Search} size={16} />
          <input
            value={query}
            placeholder="Search tasks and projects"
            onChange={(e) => setQuery(e.target.value)}
            onKeyDown={(e) => {
              // Escape clears a search the conventional way and claims
              // the key — unclaimed, it closes an open project window
              // instead (fix-round review). An empty field lets it
              // fall through.
              if (e.key === "Escape" && query) {
                e.preventDefault();
                setQuery("");
              }
            }}
            aria-label="Search tasks and projects"
          />
        </div>
      ) : null}

      <ProjectsSection onOpenProject={onOpenProject} query={query} />

      <div className="ec-sidebar__section">
        <h2 className="ec-heading">Recents</h2>
        <select
          className="ec-sidebar__filter"
          value={profileFilter ?? "all"}
          onChange={(e) =>
            setProfileFilter(e.target.value === "all" ? null : e.target.value)
          }
          aria-label="Filter tasks by profile"
        >
          <option value="all">All profiles</option>
          {profiles.map((p) => (
            <option key={p.id} value={p.id}>
              {p.name}
            </option>
          ))}
        </select>
      </div>

      <nav className="ec-sidebar__list" ref={listRef}>
        {visible.length === 0 ? (
          <p className="ec-sidebar__empty">
            {sessions.length === 0 ? "No tasks yet." : "No tasks match."}
          </p>
        ) : (
          visible.map((session) => {
            // Bound outside the JSX so the click handler keeps the
            // narrowing.
            const parentId = session.parent_session_id ?? null;
            const parentExists = parentId != null && sessionIds.has(parentId);
            const pill = profilePill(session.profile_id, pillView);
            const mark = rowMark(session, activeSessionId);
            return (
              <div
                key={session.id}
                data-session-id={session.id}
                className={`ec-session${parentId != null ? " ec-session--branch" : ""}${session.id === activeSessionId ? " is-active" : ""}`}
              >
                {renamingId === session.id ? (
                  <input
                    className="ec-session__rename"
                    // Focus is taken in a layout effect, not with autoFocus:
                    // the Radix menu restores focus to its trigger *after*
                    // this input mounts, which blurred it instantly and
                    // committed the rename before a key could be pressed.
                    ref={renameRef}
                    value={draftTitle}
                    onChange={(e) => setDraftTitle(e.target.value)}
                    onBlur={() => commitRename(session.id)}
                    onKeyDown={(e) => {
                      if (e.key === "Enter") commitRename(session.id);
                      if (e.key === "Escape") {
                        // Claim the key so the window-level handler does not
                        // also close Settings behind this field.
                        e.preventDefault();
                        e.stopPropagation();
                        cancelRename();
                      }
                    }}
                  />
                ) : (
                  <button
                    className="ec-session__open"
                    // The row ellipsizes long titles (branches append
                    // "— branch" freely); hover shows the whole thing.
                    title={pill ? `${session.title} (${pill})` : session.title}
                    onClick={() => onOpenSession(session.id)}
                  >
                    {mark ? (
                      <span
                        className={`ec-session__mark ec-session__mark--${mark}`}
                        role="img"
                        aria-label={ROW_MARK_LABELS[mark]}
                        title={ROW_MARK_LABELS[mark]}
                      />
                    ) : null}
                    {/* Mark the exception, not the norm: only a task from
                      a profile other than the active one wears its
                      profile's name, and only when the list mixes them. */}
                    {pill ? (
                      <span className="ec-session__pill">
                        {pill}
                      </span>
                    ) : null}
                    <span className="ec-session__title">{session.title}</span>
                  </button>
                )}

                {/* The branch marker: this task was cut from another. Always
                  visible — it says what the row IS, unlike the hover-only
                  actions menu — and clicking it walks to the parent. */}
                {parentId != null ? (
                  parentExists ? (
                    <IconButton
                      icon={GitBranch}
                      iconSize={14}
                      label="Open the task this was branched from"
                      className="ec-session__branch"
                      onClick={() => onRevealSession(parentId)}
                    />
                  ) : (
                    <span
                      className="ec-session__branch ec-session__branch--gone"
                      title="Branched from a task that was deleted"
                    >
                      <Icon as={GitBranch} size={14} />
                    </span>
                  )
                ) : null}

                <Menu.Root>
                  <Menu.Trigger asChild>
                    <IconButton
                      icon={MoreHorizontal}
                      label={`Actions for ${session.title}`}
                      className="ec-session__menu"
                    />
                  </Menu.Trigger>
                  <Menu.Portal>
                    <Menu.Content
                      className="ec-menu"
                      align="end"
                      sideOffset={4}
                      // Suppress Radix's trigger-refocus only when an item was
                      // chosen — those paths move focus deliberately (the
                      // rename input, the confirm dialog) and the restore would
                      // yank it back. Dismissing with Escape or a click outside
                      // still returns focus to the trigger, so keyboard users
                      // do not get dropped to the top of the document.
                      onCloseAutoFocus={(e) => {
                        if (!selectedRef.current) return;
                        selectedRef.current = false;
                        e.preventDefault();
                      }}
                    >
                      <Menu.Item
                        className="ec-menu__item"
                        onSelect={() => {
                          selectedRef.current = true;
                          setRenamingId(session.id);
                          setDraftTitle(session.title);
                        }}
                      >
                        Rename
                      </Menu.Item>
                      <Menu.Item
                        className="ec-menu__item"
                        onSelect={() => {
                          exportTranscript(session.id).catch((e) =>
                            setError(`Could not export that task's transcript: ${e}`),
                          );
                        }}
                      >
                        Export transcript…
                      </Menu.Item>
                      <Menu.Item
                        className="ec-menu__item is-danger"
                        onSelect={() => {
                          selectedRef.current = true;
                          setConfirmDelete(session);
                        }}
                      >
                        Delete…
                      </Menu.Item>
                    </Menu.Content>
                  </Menu.Portal>
                </Menu.Root>
              </div>
            );
          })
        )}
      </nav>

      <UpdateLine onOpen={onOpenUpdates} />
      <footer className="ec-sidebar__footer">
        {/* The active profile is always visible; clicking it switches. */}
        <Menu.Root>
          <Menu.Trigger asChild>
            <button className="ec-sidebar__profile" title="Switch profile">
              <Icon as={User} size={16} />
              {activeProfile?.name ?? "No profile"}
            </button>
          </Menu.Trigger>
          <Menu.Portal>
            <Menu.Content
              className="ec-menu"
              align="start"
              sideOffset={4}
              onCloseAutoFocus={(e) => {
                if (!manageSelectedRef.current) return;
                manageSelectedRef.current = false;
                e.preventDefault();
              }}
            >
              {profiles.map((profile) => (
                <Menu.Item
                  key={profile.id}
                  className="ec-menu__item"
                  onSelect={() => void setActiveProfile(profile.id)}
                >
                  <span className="ec-menu__grow">{profile.name}</span>
                  {profile.id === activeProfileId ? (
                    <Icon as={Check} size={13} />
                  ) : null}
                </Menu.Item>
              ))}
              <Menu.Separator className="ec-menu__separator" />
              <Menu.Item
                className="ec-menu__item"
                onSelect={() => {
                  manageSelectedRef.current = true;
                  onManageProfiles();
                }}
              >
                Manage profiles…
              </Menu.Item>
            </Menu.Content>
          </Menu.Portal>
        </Menu.Root>
        <IconButton icon={Settings} label="Settings" onClick={onOpenSettings} />
      </footer>

      <ConfirmDialog
        open={confirmDelete !== null}
        title="Delete this task?"
        body={confirmDelete ? deleteTaskBody(confirmDelete, sessions) : ""}
        confirmLabel="Delete"
        onCancel={() => setConfirmDelete(null)}
        onConfirm={() => {
          const target = confirmDelete;
          setConfirmDelete(null);
          if (target) void deleteSession(target.id);
        }}
      />
    </aside>
  );
}
