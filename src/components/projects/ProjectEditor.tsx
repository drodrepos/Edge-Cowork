/**
 * Create or edit a project: a goal's name, its instructions, and the
 * folders its tasks start with. Folder membership IS the standing
 * permission — every new task in the project opens with these folders —
 * so the list carries the grant dialog's plain warning once, instead of
 * a per-folder ceremony. The backend vets each newly added path on save
 * with the same rules as attaching a folder to a task, and a save
 * failure keeps the dialog up with the draft, error inline — closing
 * first threw away everything typed (unit review).
 */

import { useRef, useState } from "react";
import { open } from "@tauri-apps/plugin-dialog";
import { Plus, X } from "lucide-react";
import type { Project } from "@/ipc/types";
import { folderName } from "@/lib/folderName";
import { Button, ConfirmDialog, IconButton } from "@/components/ui/primitives";
import {
  INSTRUCTIONS_TRIMMED_HINT,
  PROJECT_INSTRUCTION_BYTES,
  utf8Length,
} from "@/lib/instructionsCap";
import "./ProjectEditor.css";

export function ProjectEditor({
  project,
  error = null,
  busy = false,
  onCancel,
  onSave,
}: {
  /** The project being edited, or null to create a new one. */
  project: Project | null;
  /** A save failure, shown inline — the dialog stays up with the draft. */
  error?: string | null;
  /** True while a save is in flight: confirm is disabled, so a repeated
      Enter cannot submit twice (fix-round review). */
  busy?: boolean;
  onCancel: () => void;
  onSave: (draft: Project) => void;
}) {
  const [name, setName] = useState(project?.name ?? "");
  const [instructions, setInstructions] = useState(project?.instructions ?? "");
  const [grants, setGrants] = useState<string[]>(project?.grants ?? []);
  const [pickError, setPickError] = useState<string | null>(null);
  // One id for the life of this dialog: a retry after a refused save
  // (or a double Enter) then upserts the same project instead of minting
  // a twin (fix-round review).
  const [draftId] = useState(() => project?.id ?? crypto.randomUUID());
  const nameRef = useRef<HTMLInputElement>(null);
  const instructionBytes = utf8Length(instructions);

  const submit = () => {
    if (!name.trim() || busy) return;
    // The newest message wins the inline slot: a save error replaces a
    // stale picker error, and vice versa.
    setPickError(null);
    onSave({
      id: draftId,
      name: name.trim(),
      instructions,
      grants,
      created_at: project?.created_at ?? Date.now(),
    });
  };

  const addFolder = async () => {
    let picked: string | string[] | null;
    try {
      picked = await open({ directory: true, multiple: false });
    } catch (e) {
      // A dialog failure with no feedback would make the button look
      // simply dead (FolderChip's rule).
      setPickError(String(e));
      return;
    }
    if (typeof picked !== "string") return;
    setPickError(null);
    setGrants((current) =>
      current.includes(picked) ? current : [...current, picked],
    );
  };

  const shown = pickError ?? error;

  return (
    <ConfirmDialog
      open
      title={project ? "Edit project" : "New project"}
      body="A project groups related tasks: they start with its folders and its instructions join their runs."
      confirmLabel={project ? "Save" : "Create"}
      confirmVariant="filled"
      confirmDisabled={!name.trim() || busy}
      onOpenAutoFocus={(e) => {
        // Focus the name; on an existing project, select it for replacing.
        e.preventDefault();
        nameRef.current?.focus();
        nameRef.current?.select();
      }}
      onCancel={onCancel}
      onConfirm={submit}
    >
      <div className="ec-projed">
        <input
          ref={nameRef}
          className="ec-input"
          aria-label="Project name"
          placeholder="Name"
          value={name}
          onChange={(e) => setName(e.target.value)}
          onKeyDown={(e) => {
            // Enter creates from the name field (IME-guarded), as the
            // branch dialog does; Enter in the instructions textarea
            // stays a newline.
            if (e.key === "Enter" && !e.nativeEvent.isComposing) submit();
          }}
        />
        <textarea
          className="ec-input ec-projed__instructions"
          aria-label="Project instructions"
          aria-describedby={
            instructionBytes > PROJECT_INSTRUCTION_BYTES
              ? "ec-project-cap"
              : undefined
          }
          placeholder="Instructions for every task in this project (optional)"
          value={instructions}
          onChange={(e) => setInstructions(e.target.value)}
        />
        {instructionBytes > PROJECT_INSTRUCTION_BYTES ? (
          <p id="ec-project-cap" className="ec-projed__hint">
            {INSTRUCTIONS_TRIMMED_HINT}
          </p>
        ) : null}

        <div className="ec-projed__folders">
          {grants.map((path) => (
            <div key={path} className="ec-projed__folder">
              {/* Name AND path: two folders can share a name, and an
                  error names the path (fix-round review). */}
              <span className="ec-projed__folderid">
                <span className="ec-projed__foldername">
                  {folderName(path)}
                </span>
                <span className="ec-projed__folderpath mono">{path}</span>
              </span>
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
          <Button
            className="ec-projed__add"
            variant="outline"
            icon={Plus}
            onClick={() => void addFolder()}
          >
            Add folder…
          </Button>
        </div>
        <p className="ec-projed__hint">
          New tasks in this project can read and change files in these folders.
          Deleting always asks first and goes to the Trash.
        </p>
        {shown ? <p className="ec-projed__error">{shown}</p> : null}
      </div>
    </ConfirmDialog>
  );
}
