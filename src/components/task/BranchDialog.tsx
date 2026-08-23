/**
 * "Branch from here": name the new task, then cut it. Mounted only while
 * open, so the suggested title seeds the draft naturally. Creating a
 * branch destroys nothing, so the confirm is filled, not red.
 */

import { useRef, useState } from "react";
import { ConfirmDialog } from "@/components/ui/primitives";

export function BranchDialog({
  defaultTitle,
  onCancel,
  onConfirm,
}: {
  defaultTitle: string;
  onCancel: () => void;
  onConfirm: (title: string) => void;
}) {
  const [title, setTitle] = useState(defaultTitle);
  const inputRef = useRef<HTMLInputElement>(null);
  // A cleared field falls back to the suggestion rather than making an
  // unnamed task.
  const confirm = () => onConfirm(title.trim() || defaultTitle);

  return (
    <ConfirmDialog
      open
      title="Branch from here"
      body="Starts a new task with the conversation up to this point. The original task isn’t changed."
      confirmLabel="Branch"
      confirmVariant="filled"
      onOpenAutoFocus={(e) => {
        // Focus the title with the suggestion selected: keeping it is
        // just Enter, replacing it is just typing.
        e.preventDefault();
        inputRef.current?.focus();
        inputRef.current?.select();
      }}
      onCancel={onCancel}
      onConfirm={confirm}
    >
      <input
        ref={inputRef}
        className="ec-input ec-dialog__input"
        aria-label="Title for the new task"
        value={title}
        onChange={(e) => setTitle(e.target.value)}
        onKeyDown={(e) => {
          // `isComposing` matters for IME input: Enter there confirms a
          // candidate, not the dialog — same rule as the composer's.
          if (e.key === "Enter" && !e.nativeEvent.isComposing) confirm();
        }}
      />
    </ConfirmDialog>
  );
}
