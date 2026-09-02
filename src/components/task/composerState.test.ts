import { describe, expect, it } from "vitest";
import { composerState } from "./composerState";

describe("composerState", () => {
  it("queues behind a working run, with Stop beside it", () => {
    const s = composerState({ status: "running", parked: false, waiting: 0 });
    expect(s).toEqual({
      placeholder: "Message for after this reply…",
      action: "queue",
      title: "Queue for after this reply",
      stop: true,
    });
  });

  it("queues behind a card, whatever the status word says", () => {
    for (const status of ["awaiting_approval", "running", "idle"] as const) {
      const s = composerState({ status, parked: true, waiting: 0 });
      expect(s.action).toBe("queue");
      expect(s.stop).toBe(false);
      expect(s.placeholder).toBe("Answer above, or queue a message for after…");
      expect(s.title).toBe("Queue for after you answer");
    }
  });

  it("queues behind an interruption, and says to continue", () => {
    const s = composerState({
      status: "idle",
      parked: false,
      interrupted: true,
      waiting: 0,
    });
    expect(s).toEqual({
      placeholder: "Press Continue above, or queue a message for after…",
      action: "queue",
      title: "Queue for after the task continues",
      stop: false,
    });
    // A card, or a run, outranks it: they say what the task is doing.
    expect(
      composerState({
        status: "awaiting_approval",
        parked: true,
        interrupted: true,
        waiting: 0,
      }).title,
    ).toBe("Queue for after you answer");
    expect(
      composerState({
        status: "running",
        parked: false,
        interrupted: true,
        waiting: 0,
      }).stop,
    ).toBe(true);
  });

  it("sends when idle, and says so when queued messages are waiting", () => {
    expect(
      composerState({ status: "idle", parked: false, waiting: 0 }),
    ).toEqual({
      placeholder: "Describe the task…",
      action: "send",
      title: "Send",
      stop: false,
    });
    expect(
      composerState({ status: "idle", parked: false, waiting: 2 }).placeholder,
    ).toBe("Send a message to continue…");
    expect(
      composerState({ status: "interrupted", parked: false, waiting: 1 }),
    ).toMatchObject({ action: "send", stop: false });
  });
});
