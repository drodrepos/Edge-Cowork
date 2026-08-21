/**
 * The approval card's pure rules — kept out of the component so they can
 * be tested without a DOM.
 */

import type { PendingApproval, TrashItem } from "@/ipc/types";

/**
 * Which button Enter lands on when a card appears.
 *
 * Allow is the default only for the ordinary card. A destructive card, a
 * boundary lift, and a backup-error card put the default on "Don't allow"
 * instead: Enter must not approve any of them blind (a re-presented card
 * can appear at the exact spot an ordinary card just vacated), and the
 * keyboard path should refuse rather than stall — focus on Deny for
 * destructive requests is the plan's own rule.
 */
export function defaultFocus(
  request: Pick<PendingApproval, "destructive" | "escalation" | "backupError">,
): "allow" | "deny" {
  if (
    request.destructive ||
    request.escalation != null ||
    request.backupError != null
  ) {
    return "deny";
  }
  return "allow";
}

/** Bytes as a person reads them: "512 B", "1.5 KB", "12 KB", "1.2 MB". */
export function formatBytes(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`;
  const units = ["KB", "MB", "GB", "TB"];
  let value = bytes / 1024;
  let unit = 0;
  while (value >= 1024 && unit < units.length - 1) {
    value /= 1024;
    unit += 1;
  }
  return `${value.toFixed(value < 10 ? 1 : 0)} ${units[unit]}`;
}

const count = new Intl.NumberFormat("en-US");

/**
 * The line beside a Trash item: what it is and how big. A folder's count
 * is the blast-radius signal; past the walk cap it reads as a floor
 * ("1,000+ items") and the byte figure, also a floor, is dropped.
 */
export function describeTrashItem(item: TrashItem): string {
  switch (item.kind) {
    case "file":
      return item.bytes == null ? "file" : `file · ${formatBytes(item.bytes)}`;
    case "folder": {
      const n = item.items ?? 0;
      if (item.capped) return `folder · ${count.format(n)}+ items`;
      if (n === 0) return "folder · empty";
      const items = `${count.format(n)} ${n === 1 ? "item" : "items"}`;
      return item.bytes == null
        ? `folder · ${items}`
        : `folder · ${items} · ${formatBytes(item.bytes)}`;
    }
    case "link":
      return "link · the link moves, what it points to stays";
    case "missing":
      return "not found";
    case "outside":
      return "outside the working folders";
  }
}
