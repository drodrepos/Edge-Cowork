import type { SessionStatus } from "@/ipc/types";

export interface ComposerState {
  /** The input's placeholder. */
  placeholder: string;
  /** The primary control: start a run now, or queue for later. */
  action: "send" | "queue";
  /** The primary control's title and accessible name. */
  title: string;
  /** Whether the Stop control shows — a run is in flight. */
  stop: boolean;
}

/**
 * What the composer offers, from what the task is doing. The composer is
 * live in every state: while a run works, a message queues behind it;
 * while a card is up, it queues behind the answer; when the task is idle
 * it starts a run, which takes whatever is still queued along with it.
 */
export function composerState(input: {
  status: SessionStatus;
  /** A card is up, or the status says one should be. */
  parked: boolean;
  /** The task was interrupted mid-action and offers Continue: the log
      is open, so a message queues behind it. */
  interrupted?: boolean;
  /** Queued messages no request has taken yet. */
  waiting: number;
}): ComposerState {
  if (input.interrupted && !input.parked && input.status !== "running") {
    return {
      placeholder: "Press Continue above, or queue a message for after…",
      action: "queue",
      title: "Queue for after the task continues",
      stop: false,
    };
  }
  if (input.parked) {
    return {
      placeholder: "Answer above, or queue a message for after…",
      action: "queue",
      title: "Queue for after you answer",
      stop: false,
    };
  }
  if (input.status === "running") {
    return {
      placeholder: "Message for after this reply…",
      action: "queue",
      title: "Queue for after this reply",
      stop: true,
    };
  }
  return {
    placeholder:
      input.waiting > 0 ? "Send a message to continue…" : "Describe the task…",
    action: "send",
    title: "Send",
    stop: false,
  };
}
