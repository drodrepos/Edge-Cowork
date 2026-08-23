/**
 * "Branch from here": name the new task, then cut it. Mounted only while
 * open, so the suggested title seeds the draft naturally. Creating a
 * branch destroys nothing, so nothing here is red.
 */

import { useRef, useState } from "react";
import * as Dialog from "@radix-ui/react-dialog";
import { Button } from "@/components/ui/primitives";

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
    <Dialog.Root
      open
      onOpenChange={(next) => {
        if (!next) onCancel();
      }}
    >
      <Dialog.Portal>
        <Dialog.Overlay className="ec-dialog__overlay" />
        <Dialog.Content
          className="ec-dialog"
          onOpenAutoFocus={(e) => {
            // Focus the title with the suggestion selected: keeping it is
            // just Enter, replacing it is just typing.
            e.preventDefault();
            inputRef.current?.focus();
            inputRef.current?.select();
          }}
        >
          <Dialog.Title className="ec-dialog__title">
            Branch from here
          </Dialog.Title>
          <Dialog.Description className="ec-dialog__body">
            Starts a new task with the conversation up to this point. The
            original task isn’t changed.
          </Dialog.Description>
          <input
            ref={inputRef}
            className="ec-input ec-dialog__input"
            aria-label="Title for the new task"
            value={title}
            onChange={(e) => setTitle(e.target.value)}
            onKeyDown={(e) => {
              if (e.key === "Enter") confirm();
            }}
          />
          <div className="ec-dialog__actions">
            <Button variant="outline" onClick={onCancel}>
              Cancel
            </Button>
            <Button variant="filled" onClick={confirm}>
              Branch
            </Button>
          </div>
        </Dialog.Content>
      </Dialog.Portal>
    </Dialog.Root>
  );
}
