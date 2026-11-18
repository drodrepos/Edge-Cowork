/**
 * The composer's folder chip — the only place a folder enters a task's
 * sandbox. The menu quick-picks folders the user marked "Always allow"
 * (instant attach, no dialog); anything new goes through the three-button
 * grant dialog. Grants are born here, in task context, never in Settings.
 */

import { useState } from "react";
import * as Dialog from "@radix-ui/react-dialog";
import * as Menu from "@radix-ui/react-dropdown-menu";
import { open } from "@tauri-apps/plugin-dialog";
import { Check, Folder } from "lucide-react";
import { useAppStore } from "@/stores/appStore";
import { Button, Icon } from "@/components/ui/primitives";
import { folderName } from "@/lib/folderName";

/** Longer lists belong to Settings › Folder access, not a composer menu. */
const QUICK_PICK_LIMIT = 5;

export function FolderChip({ sessionId }: { sessionId: string }) {
  const grants = useAppStore((s) => s.grants);
  const session = useAppStore((s) =>
    s.sessions.find((meta) => meta.id === sessionId),
  );
  const attachFolder = useAppStore((s) => s.attachFolder);
  const detachFolder = useAppStore((s) => s.detachFolder);
  const setError = useAppStore((s) => s.setError);
  /** The folder waiting on the grant dialog, when one is. */
  const [pendingPath, setPendingPath] = useState<string | null>(null);

  const attached = session?.session_grants ?? [];
  const quickPick = grants
    .filter((grant) => !attached.includes(grant.path))
    .slice(0, QUICK_PICK_LIMIT);

  const attach = async (path: string, persist: boolean) => {
    try {
      await attachFolder(sessionId, path, persist);
    } catch (e) {
      setError(String(e));
    }
  };

  const detach = async (path: string) => {
    try {
      await detachFolder(sessionId, path);
    } catch (e) {
      setError(String(e));
    }
  };

  const chooseFolder = async () => {
    let picked: string | string[] | null;
    try {
      picked = await open({ directory: true, multiple: false });
    } catch (e) {
      // A dialog failure with no feedback would make the menu item look
      // simply dead.
      setError(String(e));
      return;
    }
    if (typeof picked !== "string") return;
    // A folder already marked "Always allow" attaches without ceremony —
    // that is the promise the button made. (Comparison is against the
    // stored canonical path; a picker path that spells the same folder
    // differently just sees the dialog once more, which is safe.)
    if (grants.some((grant) => grant.path === picked)) {
      void attach(picked, false);
    } else {
      setPendingPath(picked);
    }
  };

  const label =
    attached.length === 0
      ? "Add folders"
      : attached.length === 1
        ? folderName(attached[0])
        : `${folderName(attached[0])} +${attached.length - 1}`;

  return (
    <>
      <Menu.Root>
        <Menu.Trigger asChild>
          <button
            className="ec-composer__chip ec-composer__chip--folder"
            title={
              attached.length === 0
                ? "Working folders"
                : `Working folders: ${attached.map((path) => folderName(path)).join(", ")}`
            }
          >
            <Icon as={Folder} size={14} />
            <span className="ec-composer__chip-label">{label}</span>
          </button>
        </Menu.Trigger>
        <Menu.Portal>
          <Menu.Content className="ec-menu" align="start" sideOffset={4}>
            {attached.map((path) => (
              <Menu.Item
                key={path}
                className="ec-menu__item"
                title={`${path}\nClick to remove it from this task`}
                onSelect={() => void detach(path)}
              >
                <span className="ec-menu__grow">{folderName(path)}</span>
                <Icon as={Check} size={13} />
              </Menu.Item>
            ))}
            {attached.length > 0 && quickPick.length > 0 ? (
              <Menu.Separator className="ec-menu__separator" />
            ) : null}
            {quickPick.map((grant) => (
              <Menu.Item
                key={grant.path}
                className="ec-menu__item"
                title={grant.path}
                onSelect={() => void attach(grant.path, false)}
              >
                <span className="ec-menu__grow">{folderName(grant.path)}</span>
              </Menu.Item>
            ))}
            {attached.length > 0 || quickPick.length > 0 ? (
              <Menu.Separator className="ec-menu__separator" />
            ) : null}
            <Menu.Item
              className="ec-menu__item"
              onSelect={() => void chooseFolder()}
            >
              Choose another folder…
            </Menu.Item>
          </Menu.Content>
        </Menu.Portal>
      </Menu.Root>

      <FolderGrantDialog
        path={pendingPath}
        onCancel={() => setPendingPath(null)}
        onAllow={(persist) => {
          const path = pendingPath;
          setPendingPath(null);
          if (path) void attach(path, persist);
        }}
      />
    </>
  );
}

/**
 * The three-button grant dialog: Cancel / Always allow / Allow. "Allow"
 * covers this task; "Always allow" additionally keeps the folder in the
 * quick-pick so future tasks attach it without this dialog. Focus lands on
 * Allow — granting is the action the user came here to take; the deletion
 * sentence is the only red on the card.
 */
function FolderGrantDialog({
  path,
  onCancel,
  onAllow,
}: {
  path: string | null;
  onCancel: () => void;
  onAllow: (persist: boolean) => void;
}) {
  return (
    <Dialog.Root
      open={path !== null}
      onOpenChange={(next) => {
        if (!next) onCancel();
      }}
    >
      <Dialog.Portal>
        <Dialog.Overlay className="ec-dialog__overlay" />
        <Dialog.Content className="ec-dialog">
          <Dialog.Title className="ec-dialog__title">
            Add “{path ? folderName(path) : ""}” to this task?
          </Dialog.Title>
          <Dialog.Description className="ec-dialog__body">
            Edge Cowork will be able to read and change files in this folder
            while it works on this task.
          </Dialog.Description>
          <p className="ec-dialog__body ec-dialog__danger">
            It can also delete files here — deleting always asks you first.
          </p>
          <p className="ec-dialog__body">
            Files the app deletes go to the Trash. A command you approve can
            change or remove files directly, so the app saves a copy of this
            folder before each one runs — and says on the command's card if it
            couldn't.
          </p>
          <p className="ec-dialog__body">
            “Always allow” keeps this folder in your list so future tasks can
            attach it without asking again.
          </p>
          <div className="ec-dialog__actions">
            <Button variant="ghost" onClick={onCancel}>
              Cancel
            </Button>
            <Button variant="outline" onClick={() => onAllow(true)}>
              Always allow
            </Button>
            <Button variant="filled" autoFocus onClick={() => onAllow(false)}>
              Allow
            </Button>
          </div>
        </Dialog.Content>
      </Dialog.Portal>
    </Dialog.Root>
  );
}
