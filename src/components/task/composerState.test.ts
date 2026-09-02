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
      continue: false,
    });
  });

  it("queues behind a card, whatever the status word says", () => {
    for (const status of ["awaiting_approval", "running", "idle"] as const) {
      const s = composerState({ status, parked: true, waiting: 0 });
      expect(s.action).toBe("queue");
      expect(s.stop).toBe(false);
      expect(s.continue).toBe(false);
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
      continue: true,
    });
    // A card, or a run, outranks it: they say what the task is doing, and
    // Continue is not offered beside them. The composer owns this rule —
    // the view reads `continue` from it, as it reads `stop` (seventh
    // round: the view applied the same rule first, so nothing here ran).
    const carded = composerState({
      status: "awaiting_approval",
      parked: true,
      interrupted: true,
      waiting: 0,
    });
    expect(carded.title).toBe("Queue for after you answer");
    expect(carded.continue).toBe(false);
    const working = composerState({
      status: "running",
      parked: false,
      interrupted: true,
      waiting: 0,
    });
    expect(working.stop).toBe(true);
    expect(working.continue).toBe(false);
  });

  it("sends when idle, and says so when queued messages are waiting", () => {
    expect(
      composerState({ status: "idle", parked: false, waiting: 0 }),
    ).toEqual({
      placeholder: "Describe the task…",
      action: "send",
      title: "Send",
      stop: false,
      continue: false,
    });
    expect(
      composerState({ status: "idle", parked: false, waiting: 2 }).placeholder,
    ).toBe("Send a message to continue…");
    expect(
      composerState({ status: "interrupted", parked: false, waiting: 1 }),
    ).toMatchObject({ action: "send", stop: false });
  });
});
