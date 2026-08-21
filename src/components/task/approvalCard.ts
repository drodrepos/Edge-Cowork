/**
 * The approval card's pure rules — kept out of the component so they can
 * be tested without a DOM.
 */

import type { PendingApproval, TrashItem } from "@/ipc/types";
import { formatBytes } from "@/lib/formatBytes";

/**
 * Whether a card that has just appeared may take focus from whatever holds
 * it. It may, unless that is a text field with something written in it:
 * the composer stays live while a run works, and a user mid-word must not
 * have their next Space land on Allow (review of 2026-08-21). An EMPTY text
 * field is the send-then-card path — the composer keeps focus after a
 * send — and that is exactly when the card should take it.
 */
export function shouldTakeFocus(active: Element | null): boolean {
  if (!active) return true;
  const el = active as Element & {
    value?: unknown;
    isContentEditable?: boolean;
  };
  if (el.isContentEditable) return false;
  const tag = el.tagName?.toUpperCase();
  if (tag === "TEXTAREA" || tag === "INPUT") {
    return typeof el.value !== "string" || el.value.length === 0;
  }
  return true;
}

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

const count = new Intl.NumberFormat("en-US");

/**
 * The line beside a Trash item: what it is and how big. A folder's count
 * is the blast-radius signal; past the walk cap it reads as a floor
 * ("1,000+ items") and the byte figure, also a floor, is dropped. A folder
 * with no count at all could not be listed — unknown, never "empty".
 */
export function describeTrashItem(item: TrashItem): string {
  switch (item.kind) {
    case "file":
      return item.bytes == null ? "file" : `file · ${formatBytes(item.bytes)}`;
    case "folder": {
      if (item.items == null) return "folder · contents couldn't be read";
      const n = item.items;
      if (item.capped) return `folder · ${count.format(n)}+ items`;
      if (n === 0) return "folder · empty";
      const items = `${count.format(n)} ${n === 1 ? "item" : "items"}`;
      return item.bytes == null
        ? `folder · ${items}`
        : `folder · ${items} · ${formatBytes(item.bytes)}`;
    }
    case "link":
      // The link itself moves; what it points to is untouched.
      return "link · target stays";
    case "missing":
      return "not found";
    case "outside":
      return "outside the working folders";
    case "repeat":
      return "same entry as one above";
    case "nested":
      return "inside a folder above · moves with it";
  }
}
