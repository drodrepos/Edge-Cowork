import { formatBytes } from "./formatBytes";

/** "Today at 9:41 AM", "Yesterday at 9:41 AM", or "Nov 3 at 9:41 AM"; "Never" with no check. */
export function lastCheckedText(at: number | null, now: Date = new Date()): string {
  if (at === null) return "Never";
  const when = new Date(at);
  const time = when.toLocaleTimeString(undefined, {
    hour: "numeric",
    minute: "2-digit",
  });
  const startOfToday = new Date(now.getFullYear(), now.getMonth(), now.getDate());
  const startOfWhen = new Date(when.getFullYear(), when.getMonth(), when.getDate());
  const days = Math.round((startOfToday.getTime() - startOfWhen.getTime()) / 86_400_000);
  if (days === 0) return `Today at ${time}`;
  if (days === 1) return `Yesterday at ${time}`;
  const date = when.toLocaleDateString(undefined, {
    month: "short",
    day: "numeric",
    ...(when.getFullYear() === now.getFullYear() ? {} : { year: "numeric" }),
  });
  return `${date} at ${time}`;
}

/** "4.2 MB of 11.8 MB", or just "4.2 MB" while the size is unknown. */
export function progressText(done: number, total: number | null): string {
  return total ? `${formatBytes(done)} of ${formatBytes(total)}` : formatBytes(done);
}

/** How far along a download is, from 0 to 1; 0 while the size is unknown. */
export function progressShare(done: number, total: number | null): number {
  return total ? Math.min(1, done / total) : 0;
}
