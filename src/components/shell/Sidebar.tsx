import { useState } from "react";
import { MessageSquarePlus, MoreHorizontal, Settings, User } from "lucide-react";
import { useAppStore } from "@/stores/appStore";
import { IconButton } from "@/components/ui/primitives";
import "./Sidebar.css";

export function Sidebar({
  activeSessionId,
  onOpenSession,
  onNewTask,
  onOpenSettings,
}: {
  activeSessionId: string | null;
  onOpenSession: (id: string) => void;
  onNewTask: () => void;
  onOpenSettings: () => void;
}) {
  const { sessions, profiles, profileFilter, activeProfileId } = useAppStore();
  const setProfileFilter = useAppStore((s) => s.setProfileFilter);
  const renameSession = useAppStore((s) => s.renameSession);
  const deleteSession = useAppStore((s) => s.deleteSession);
  const [menuFor, setMenuFor] = useState<string | null>(null);
  const [renamingId, setRenamingId] = useState<string | null>(null);
  const [draftTitle, setDraftTitle] = useState("");

  const visible = profileFilter
    ? sessions.filter((s) => s.profile_id === profileFilter)
    : sessions;
  const activeProfile = profiles.find((p) => p.id === activeProfileId);
  const profileName = (id: string) =>
    profiles.find((p) => p.id === id)?.name ?? "Unknown";

  const commitRename = async (id: string) => {
    const title = draftTitle.trim();
    if (title) await renameSession(id, title);
    setRenamingId(null);
  };

  return (
    <aside className="ec-sidebar">
      <div className="ec-sidebar__drag" data-tauri-drag-region />

      <button className="ec-sidebar__new" onClick={onNewTask}>
        <MessageSquarePlus size={16} strokeWidth={1.75} />
        New task
      </button>

      <div className="ec-sidebar__section">
        <span className="ec-sidebar__caption">Recents</span>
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

      <nav className="ec-sidebar__list">
        {visible.length === 0 ? (
          <p className="ec-sidebar__empty">No tasks yet.</p>
        ) : (
          visible.map((session) => (
            <div
              key={session.id}
              className={`ec-session${session.id === activeSessionId ? " is-active" : ""}`}
            >
              {renamingId === session.id ? (
                <input
                  className="ec-session__rename"
                  autoFocus
                  value={draftTitle}
                  onChange={(e) => setDraftTitle(e.target.value)}
                  onBlur={() => commitRename(session.id)}
                  onKeyDown={(e) => {
                    if (e.key === "Enter") commitRename(session.id);
                    if (e.key === "Escape") setRenamingId(null);
                  }}
                />
              ) : (
                <button
                  className="ec-session__open"
                  onClick={() => onOpenSession(session.id)}
                >
                  <span className="ec-session__title">{session.title}</span>
                  {/* Which profile a task belongs to only matters when the
                      list is mixing them together. */}
                  {!profileFilter && profiles.length > 1 ? (
                    <span className="ec-session__badge">
                      {profileName(session.profile_id)}
                    </span>
                  ) : null}
                </button>
              )}

              <IconButton
                icon={MoreHorizontal}
                label={`Actions for ${session.title}`}
                className="ec-session__menu"
                onClick={() => setMenuFor(menuFor === session.id ? null : session.id)}
              />

              {menuFor === session.id ? (
                <div className="ec-session__popover" role="menu">
                  <button
                    onClick={() => {
                      setRenamingId(session.id);
                      setDraftTitle(session.title);
                      setMenuFor(null);
                    }}
                  >
                    Rename
                  </button>
                  <button
                    className="is-danger"
                    onClick={async () => {
                      setMenuFor(null);
                      await deleteSession(session.id);
                    }}
                  >
                    Delete
                  </button>
                </div>
              ) : null}
            </div>
          ))
        )}
      </nav>

      <footer className="ec-sidebar__footer">
        <span className="ec-sidebar__profile" title="Active profile">
          <User size={14} strokeWidth={1.75} />
          {activeProfile?.name ?? "No profile"}
        </span>
        <IconButton icon={Settings} label="Settings" onClick={onOpenSettings} />
      </footer>
    </aside>
  );
}
