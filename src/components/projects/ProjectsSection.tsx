/**
 * The sidebar's Projects block: the list and the new-project row. A
 * row opens the project's window in the main area — management (edit,
 * delete) lives there, not in a row menu — and New project creates a
 * project and opens its window. A project whose file cannot be read is
 * listed too, as "Unreadable project" with a Remove control: skipped
 * silently, it took its instructions out of every task's runs with
 * nothing on screen to act on (live run, 2026-08-23).
 */

import { useState } from "react";
import { Layers, Plus, X } from "lucide-react";
import type { DamagedProject, Project } from "@/ipc/types";
import { useAppStore } from "@/stores/appStore";
import { ConfirmDialog, Icon, IconButton } from "@/components/ui/primitives";
import { ProjectEditor } from "./ProjectEditor";

export function ProjectsSection({
  onOpenProject,
  query,
}: {
  onOpenProject: (id: string) => void;
  /** The sidebar's search text — it sits above both lists, so it
      filters both (user feedback, 2026-08-23). */
  query: string;
}) {
  const projects = useAppStore((s) => s.projects);
  const damaged = useAppStore((s) => s.damagedProjects);
  const openProjectId = useAppStore((s) => s.openProjectId);
  const saveProject = useAppStore((s) => s.saveProject);
  const deleteProject = useAppStore((s) => s.deleteProject);
  const setError = useAppStore((s) => s.setError);
  const creating = useAppStore((s) => s.creatingProject);
  const setCreating = useAppStore((s) => s.setCreatingProject);
  const [saving, setSaving] = useState(false);
  const [saveError, setSaveError] = useState<string | null>(null);
  const [removing, setRemoving] = useState<DamagedProject | null>(null);
  const needle = query.trim().toLowerCase();
  const shown = needle
    ? projects.filter((p) => p.name.toLowerCase().includes(needle))
    : projects;

  const create = async (draft: Project) => {
    if (saving) return;
    setSaving(true);
    try {
      await saveProject(draft);
      // Close only on success: closing first threw the whole typed draft
      // away whenever the backend refused (unit review).
      setCreating(false);
      setSaveError(null);
      // A just-made project opens straight away — its window is where
      // the first task starts.
      onOpenProject(draft.id);
    } catch (e) {
      setSaveError(String(e));
    } finally {
      setSaving(false);
    }
  };

  const remove = async (target: DamagedProject) => {
    setRemoving(null);
    try {
      await deleteProject(target.id);
    } catch (e) {
      setError(`Could not remove the project: ${e}`);
    }
  };

  return (
    <>
      <div className="ec-sidebar__section">
        <h2 className="ec-heading">Projects</h2>
      </div>

      <nav className="ec-projects">
        {shown.map((project) => (
          <div
            key={project.id}
            className={`ec-session ec-session--project${openProjectId === project.id ? " is-active" : ""}`}
          >
            <button
              className="ec-session__open"
              title={project.name}
              onClick={() => onOpenProject(project.id)}
            >
              <Icon as={Layers} size={16} />
              <span className="ec-session__title">{project.name}</span>
            </button>
          </div>
        ))}
        {/* Unreadable projects have no name to match, so they sit out a
            search; otherwise they are always shown. */}
        {!needle
          ? damaged.map((d) => (
              <div
                key={d.id}
                className="ec-session ec-session--project ec-projects__damaged"
                title={`${d.id}\n${d.error}`}
              >
                <span className="ec-session__open">
                  <Icon as={Layers} size={16} />
                  <span className="ec-session__title">Unreadable project</span>
                </span>
                <IconButton
                  icon={X}
                  iconSize={14}
                  label="Remove this unreadable project"
                  className="ec-projects__remove"
                  onClick={() => setRemoving(d)}
                />
              </div>
            ))
          : null}
      </nav>
      <button className="ec-projects__new" onClick={() => setCreating(true)}>
        <Icon as={Plus} size={16} />
        New project
      </button>

      {creating ? (
        <ProjectEditor
          project={null}
          error={saveError}
          busy={saving}
          onCancel={() => {
            setCreating(false);
            setSaveError(null);
          }}
          onSave={(draft) => void create(draft)}
        />
      ) : null}

      <ConfirmDialog
        open={removing !== null}
        title="Remove this unreadable project?"
        body={
          removing
            ? `Its settings file can't be read (${removing.error}). Removing it keeps its tasks in your history — they just leave the project. To repair it instead, fix the file in the app's data folder under projects/${removing.id}.`
            : ""
        }
        confirmLabel="Remove"
        onCancel={() => setRemoving(null)}
        onConfirm={() => {
          const target = removing;
          if (target) void remove(target);
        }}
      />
    </>
  );
}
