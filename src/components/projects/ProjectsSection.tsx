/**
 * The sidebar's Projects block: the list and the new-project button. A
 * row opens the project's window in the main area — management (edit,
 * delete) lives there, not in a row menu — and + creates a project and
 * opens its window.
 */

import { useState } from "react";
import { Plus } from "lucide-react";
import type { Project } from "@/ipc/types";
import { useAppStore } from "@/stores/appStore";
import { IconButton } from "@/components/ui/primitives";
import { ProjectEditor } from "./ProjectEditor";

export function ProjectsSection({
  onOpenProject,
}: {
  onOpenProject: (id: string) => void;
}) {
  const projects = useAppStore((s) => s.projects);
  const openProjectId = useAppStore((s) => s.openProjectId);
  const saveProject = useAppStore((s) => s.saveProject);
  const [creating, setCreating] = useState(false);
  const [saveError, setSaveError] = useState<string | null>(null);

  const create = async (draft: Project) => {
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
    }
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
          onClick={() => setCreating(true)}
        />
      </div>

      <nav className="ec-projects">
        {projects.map((project) => (
          <div
            key={project.id}
            className={`ec-session${openProjectId === project.id ? " is-active" : ""}`}
          >
            <button
              className="ec-session__open"
              title={project.name}
              onClick={() => onOpenProject(project.id)}
            >
              <span className="ec-session__title">{project.name}</span>
            </button>
          </div>
        ))}
      </nav>

      {creating ? (
        <ProjectEditor
          project={null}
          error={saveError}
          onCancel={() => {
            setCreating(false);
            setSaveError(null);
          }}
          onSave={(draft) => void create(draft)}
        />
      ) : null}
    </>
  );
}
