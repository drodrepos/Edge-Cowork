/**
 * The project window: selecting a project in the sidebar fills the main
 * area with the project itself — its instructions, its folders, and its
 * tasks — instead of filtering the sidebar (the filter-toggle model
 * confused more than it showed; user feedback, 2026-08-23). Opening a
 * task, here or in Recents, hands the area back to the chat.
 */

import { useState } from "react";
import { Folder, Layers, SquarePen } from "lucide-react";
import type { Project } from "@/ipc/types";
import { filterSessions, useAppStore } from "@/stores/appStore";
import { folderName } from "@/lib/folderName";
import { Button, ConfirmDialog, Icon } from "@/components/ui/primitives";
import { ProjectEditor } from "./ProjectEditor";
import "./ProjectView.css";

export function ProjectView({
  projectId,
  onOpenTask,
  onNewTaskInProject,
  inert = false,
}: {
  projectId: string;
  /** Opens a task in the main area (the window yields to the chat). */
  onOpenTask: (id: string) => void;
  /** Creates a task in this project and opens it. */
  onNewTaskInProject: () => void;
  /** Set while a panel covers this view (same rule as TaskView). */
  inert?: boolean;
}) {
  const project = useAppStore((s) =>
    s.projects.find((p) => p.id === projectId),
  );
  const sessions = useAppStore((s) => s.sessions);
  const saveProject = useAppStore((s) => s.saveProject);
  const deleteProject = useAppStore((s) => s.deleteProject);
  const setError = useAppStore((s) => s.setError);
  const [editing, setEditing] = useState(false);
  const [saving, setSaving] = useState(false);
  const [saveError, setSaveError] = useState<string | null>(null);
  const [confirmDelete, setConfirmDelete] = useState(false);

  // Deleted out from under the window (the store clears openProjectId in
  // the same update, so this render is transient).
  if (!project) return null;

  const tasks = filterSessions(sessions, {
    profile: null,
    project: project.id,
    query: "",
  });

  const save = async (draft: Project) => {
    if (saving) return;
    setSaving(true);
    try {
      await saveProject(draft);
      // Close only on success: closing first threw the whole edited
      // draft away whenever the backend refused (unit review).
      setEditing(false);
      setSaveError(null);
    } catch (e) {
      setSaveError(String(e));
    } finally {
      setSaving(false);
    }
  };

  const remove = async () => {
    setConfirmDelete(false);
    try {
      await deleteProject(project.id);
    } catch (e) {
      setError(`Could not delete the project: ${e}`);
    }
  };

  /** The ruled notice: tasks remain, and stop receiving the project's
      instructions only when it had any. */
  const deleteBody = () => {
    const count = tasks.length;
    const stay =
      count === 0
        ? "No tasks belong to it."
        : `${count} task${count === 1 ? "" : "s"} belong${count === 1 ? "s" : ""} to it — they stay in your history; they just leave the project.`;
    const instructions = project.instructions.trim()
      ? " Their future runs will no longer use this project's instructions."
      : "";
    return `“${project.name}” will be removed. ${stay}${instructions}`;
  };

  return (
    <section className="ec-task ec-project-view" inert={inert}>
      <div className="ec-task__drag" data-tauri-drag-region />
      <div className="ec-task__scroll">
        <div className="ec-task__column">
          <header className="ec-project-view__head">
            <h1 className="ec-project-view__name selectable">
              <span className="ec-project-view__mark">
                <Icon as={Layers} size={20} />
              </span>
              {project.name}
            </h1>
            <div className="ec-project-view__actions">
              <Button variant="outline" onClick={() => setEditing(true)}>
                Edit
              </Button>
              <Button
                variant="outline"
                className="ec-btn--danger-hover ec-project-view__delete"
                onClick={() => setConfirmDelete(true)}
              >
                Delete…
              </Button>
            </div>
          </header>

          <h2 className="ec-heading ec-project-view__caption">Instructions</h2>
          {project.instructions.trim() ? (
            <p className="ec-project-view__instructions selectable">
              {project.instructions}
            </p>
          ) : (
            <p className="ec-project-view__none">
              None — tasks here run without extra guidance. Add some with Edit.
            </p>
          )}

          <h2 className="ec-heading ec-project-view__caption">Folders</h2>
          {project.grants.length > 0 ? (
            <ul className="ec-project-view__folders">
              {project.grants.map((path) => (
                <li key={path}>
                  <Icon as={Folder} size={16} />
                  <span className="ec-project-view__folderid">
                    <span>{folderName(path)}</span>
                    <span className="ec-project-view__path mono">{path}</span>
                  </span>
                </li>
              ))}
            </ul>
          ) : (
            <p className="ec-project-view__none">
              None — new tasks here start with no working folders.
            </p>
          )}

          <h2 className="ec-heading ec-project-view__caption">Tasks</h2>
          <Button
            variant="outline"
            icon={SquarePen}
            className="ec-project-view__new"
            onClick={onNewTaskInProject}
          >
            New task in this project
          </Button>
          {tasks.length > 0 ? (
            <ul className="ec-project-view__tasks">
              {tasks.map((task) => (
                <li key={task.id}>
                  <button
                    className="ec-project-view__task"
                    title={task.title}
                    onClick={() => onOpenTask(task.id)}
                  >
                    {task.title}
                  </button>
                </li>
              ))}
            </ul>
          ) : (
            <p className="ec-project-view__none">No tasks yet.</p>
          )}
        </div>
      </div>

      {editing ? (
        <ProjectEditor
          project={project}
          error={saveError}
          busy={saving}
          onCancel={() => {
            setEditing(false);
            setSaveError(null);
          }}
          onSave={(draft) => void save(draft)}
        />
      ) : null}

      <ConfirmDialog
        open={confirmDelete}
        title="Delete this project?"
        body={deleteBody()}
        confirmLabel="Delete"
        onCancel={() => setConfirmDelete(false)}
        onConfirm={() => void remove()}
      />
    </section>
  );
}
