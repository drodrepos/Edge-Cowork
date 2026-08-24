/**
 * The sidebar's Projects block: the project list, the new-project button,
 * and each row's edit/delete menu. Selecting a project filters the task
 * list to it and aims "New task" at it; selecting it again clears the
 * filter. Deletion never touches the project's tasks — the dialog says
 * exactly what stays and what stops (user ruling, 2026-08-23).
 */

import { useRef, useState } from "react";
import * as Menu from "@radix-ui/react-dropdown-menu";
import { MoreHorizontal, Plus } from "lucide-react";
import type { Project } from "@/ipc/types";
import { useAppStore } from "@/stores/appStore";
import { ConfirmDialog, IconButton } from "@/components/ui/primitives";
import { ProjectEditor } from "./ProjectEditor";

export function ProjectsSection() {
  const projects = useAppStore((s) => s.projects);
  const sessions = useAppStore((s) => s.sessions);
  const projectFilter = useAppStore((s) => s.projectFilter);
  const setProjectFilter = useAppStore((s) => s.setProjectFilter);
  const saveProject = useAppStore((s) => s.saveProject);
  const deleteProject = useAppStore((s) => s.deleteProject);
  const setError = useAppStore((s) => s.setError);
  /** null = closed; { project: null } = creating; { project } = editing. */
  const [editor, setEditor] = useState<{ project: Project | null } | null>(
    null,
  );
  const [confirmDelete, setConfirmDelete] = useState<Project | null>(null);
  /** Same Radix dance as the session rows: only a chosen item suppresses
      the menu's close-time focus restore — the editor and the confirm
      dialog take focus themselves. */
  const selectedRef = useRef(false);

  const save = async (draft: Project) => {
    setEditor(null);
    try {
      await saveProject(draft);
    } catch (e) {
      setError(`Could not save the project: ${e}`);
    }
  };

  const remove = async (project: Project) => {
    setConfirmDelete(null);
    try {
      await deleteProject(project.id);
    } catch (e) {
      setError(`Could not delete the project: ${e}`);
    }
  };

  /** The ruled notice: tasks remain, and stop receiving the project's
      instructions only when it had any. */
  const deleteBody = (project: Project) => {
    const count = sessions.filter((s) => s.project_id === project.id).length;
    const tasks =
      count === 0
        ? "No tasks belong to it."
        : `${count} task${count === 1 ? "" : "s"} belong${count === 1 ? "s" : ""} to it — they stay in your history; they just leave the project.`;
    const instructions = project.instructions.trim()
      ? " Their future runs will no longer use this project's instructions."
      : "";
    return `“${project.name}” will be removed. ${tasks}${instructions}`;
  };

  return (
    <>
      <div className="ec-sidebar__section">
        <span className="ec-sidebar__caption">Projects</span>
        <IconButton
          icon={Plus}
          iconSize={13}
          label="New project"
          className="ec-projects__new"
          onClick={() => setEditor({ project: null })}
        />
      </div>

      <nav className="ec-projects">
        {projects.map((project) => (
          <div
            key={project.id}
            className={`ec-session${projectFilter === project.id ? " is-active" : ""}`}
          >
            <button
              className="ec-session__open"
              title={project.name}
              onClick={() =>
                setProjectFilter(
                  projectFilter === project.id ? null : project.id,
                )
              }
            >
              <span className="ec-session__title">{project.name}</span>
            </button>

            <Menu.Root>
              <Menu.Trigger asChild>
                <IconButton
                  icon={MoreHorizontal}
                  label={`Actions for ${project.name}`}
                  className="ec-session__menu"
                />
              </Menu.Trigger>
              <Menu.Portal>
                <Menu.Content
                  className="ec-menu"
                  align="end"
                  sideOffset={4}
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
                      setEditor({ project });
                    }}
                  >
                    Edit…
                  </Menu.Item>
                  <Menu.Item
                    className="ec-menu__item is-danger"
                    onSelect={() => {
                      selectedRef.current = true;
                      setConfirmDelete(project);
                    }}
                  >
                    Delete…
                  </Menu.Item>
                </Menu.Content>
              </Menu.Portal>
            </Menu.Root>
          </div>
        ))}
      </nav>

      {editor ? (
        <ProjectEditor
          project={editor.project}
          onCancel={() => setEditor(null)}
          onSave={(draft) => void save(draft)}
        />
      ) : null}

      <ConfirmDialog
        open={confirmDelete !== null}
        title="Delete this project?"
        body={confirmDelete ? deleteBody(confirmDelete) : ""}
        confirmLabel="Delete"
        onCancel={() => setConfirmDelete(null)}
        onConfirm={() => {
          const target = confirmDelete;
          if (target) void remove(target);
        }}
      />
    </>
  );
}
