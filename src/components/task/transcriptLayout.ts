import type { TranscriptItem } from "@/stores/taskStore";

/**
 * Which items go below the streaming reply: only the trailing run of
 * pending ones — queued messages no request has taken, logged after
 * everything settled. A pending message followed by a settled one stays
 * in place, so the screen keeps the order the model receives (queueing
 * unit review: hoisting every pending item put a newer message above an
 * older queued one).
 */
export function splitTrailingPending(items: readonly TranscriptItem[]): {
  settled: TranscriptItem[];
  waiting: TranscriptItem[];
} {
  let end = items.length;
  while (end > 0 && items[end - 1].pending) end -= 1;
  return { settled: items.slice(0, end), waiting: items.slice(end) };
}
