/**
 * Create or edit a project: a goal's name, its instructions, and the
 * folders its tasks start with. Folder membership IS the standing
 * permission — every new task in the project opens with these folders —
 * so the list carries the grant dialog's plain warning once, instead of
 * a per-folder ceremony. The backend re-vets every path on save with the
 * same rules as attaching a folder to a task.
 */

import { useRef, useState } from "react";
import { open } from "@tauri-apps/plugin-dialog";
import { X } from "lucide-react";
import type { Project } from "@/ipc/types";
import { folderName } from "@/components/task/FolderChip";
import { ConfirmDialog, IconButton } from "@/components/ui/primitives";
import "./ProjectEditor.css";

/** Mirrors the backend cap (`projects::MAX_INSTRUCTIONS`); stated in the
    hint rather than silently enforced. */
const MAX_INSTRUCTIONS = 4000;

export function ProjectEditor({
  project,
  onCancel,
  onSave,
}: {
  /** The project being edited, or null to create a new one. */
  project: Project | null;
  onCancel: () => void;
  onSave: (draft: Project) => void;
}) {
  const [name, setName] = useState(project?.name ?? "");
  const [instructions, setInstructions] = useState(project?.instructions ?? "");
  const [grants, setGrants] = useState<string[]>(project?.grants ?? []);
  const nameRef = useRef<HTMLInputElement>(null);

  const addFolder = async () => {
    const picked = await open({ directory: true, multiple: false }).catch(
      () => null,
    );
    if (typeof picked !== "string") return;
    setGrants((current) =>
      current.includes(picked) ? current : [...current, picked],
    );
  };

  return (
    <ConfirmDialog
      open
      title={project ? "Edit project" : "New project"}
      body="A project groups related tasks: they start with its folders and its instructions join their runs."
      confirmLabel={project ? "Save" : "Create"}
      confirmVariant="filled"
      confirmDisabled={!name.trim()}
      onOpenAutoFocus={(e) => {
        // Focus the name; on an existing project, select it for replacing.
        e.preventDefault();
        nameRef.current?.focus();
        nameRef.current?.select();
      }}
      onCancel={onCancel}
      onConfirm={() =>
        onSave({
          id: project?.id ?? crypto.randomUUID(),
          name: name.trim(),
          instructions,
          grants,
          created_at: project?.created_at ?? Date.now(),
        })
      }
    >
      <div className="ec-projed">
        <input
          ref={nameRef}
          className="ec-input"
          aria-label="Project name"
          placeholder="Name"
          value={name}
          onChange={(e) => setName(e.target.value)}
        />
        <textarea
          className="ec-input ec-projed__instructions"
          aria-label="Project instructions"
          placeholder="Instructions for every task in this project (optional)"
          value={instructions}
          onChange={(e) => setInstructions(e.target.value)}
        />
        {instructions.length > MAX_INSTRUCTIONS ? (
          <p className="ec-projed__hint">
            Instructions past {MAX_INSTRUCTIONS.toLocaleString("en-US")}{" "}
            characters are trimmed, with a visible marker.
          </p>
        ) : null}

        <div className="ec-projed__folders">
          {grants.map((path) => (
            <div key={path} className="ec-projed__folder" title={path}>
              <span className="ec-projed__foldername">{folderName(path)}</span>
              <IconButton
                icon={X}
                iconSize={12}
                label={`Remove ${folderName(path)} from this project`}
                onClick={() =>
                  setGrants((current) => current.filter((p) => p !== path))
                }
              />
            </div>
          ))}
          <button className="ec-projed__add" onClick={() => void addFolder()}>
            Add folder…
          </button>
        </div>
        <p className="ec-projed__hint">
          New tasks in this project can read and change files in these folders.
          Deleting always asks first and goes to the Trash.
        </p>
      </div>
    </ConfirmDialog>
  );
}
