import { describe, expect, it } from "vitest";
import { splitTrailingPending, turnSpacing } from "./transcriptLayout";

const user = (key: string, pending?: boolean) => ({
  key,
  kind: "user" as const,
  text: key,
  ...(pending === undefined ? {} : { queued: true, pending }),
});
const reply = (key: string) => ({ key, kind: "assistant" as const, text: key });

describe("splitTrailingPending", () => {
  it("takes only the trailing pending run below the stream", () => {
    const items = [user("u1"), reply("a1"), user("u2", true), user("u3", true)];
    const { settled, waiting } = splitTrailingPending(items);
    expect(settled.map((i) => i.key)).toEqual(["u1", "a1"]);
    expect(waiting.map((i) => i.key)).toEqual(["u2", "u3"]);
  });

  it("keeps a pending message in place when a settled one follows it", () => {
    // After a Stop and a fresh message: the queued one stays above it.
    const items = [user("u1"), reply("a1"), user("u2", true), user("u3")];
    const { settled, waiting } = splitTrailingPending(items);
    expect(settled.map((i) => i.key)).toEqual(["u1", "a1", "u2", "u3"]);
    expect(waiting).toEqual([]);
  });

  it("splits nothing when nothing is pending", () => {
    const items = [user("u1"), reply("a1"), user("u2", false)];
    expect(splitTrailingPending(items).waiting).toEqual([]);
  });
});

describe("turnSpacing", () => {
  const read = { callId: "c1", summary: "Read LLM-overview.md", status: "ok" };
  const write = { callId: "c2", summary: "Write LLM-short.md", status: "ok" };
  const turn = (extra: object) => ({
    key: "a",
    kind: "assistant" as const,
    text: "",
    ...extra,
  });

  it("puts a turn of thinking and actions only in the compact run", () => {
    expect(turnSpacing(turn({ text: "\n\n", actions: [read] }), false)).toBe("steps");
    expect(turnSpacing(turn({ actions: [read] }), false)).toBe("steps");
    expect(turnSpacing(turn({ thinking: "Looking", actions: [read] }), false)).toBe("steps");
  });

  it("keeps a turn whose actions ran close to the next, live or settled", () => {
    const narration = turn({ text: "Now I'll write it.", actions: [write] });
    expect(turnSpacing(narration, false)).toBe("mid-run");
  });

  it("gives a stopped or cut-short turn, or one with file cards, the normal space below", () => {
    expect(turnSpacing(turn({ text: "Now I'll", actions: [write], interrupted: true }), false)).toBe("opens-with-steps");
    expect(turnSpacing(turn({ text: "Now I'll", actions: [write], cutShort: true }), false)).toBe("opens-with-steps");
    expect(turnSpacing(turn({ text: "Done.", actions: [write] }), true)).toBe("opens-with-steps");
    expect(turnSpacing(turn({ actions: [write], interrupted: true }), false)).toBe("opens-with-steps");
    expect(turnSpacing(turn({ actions: [write] }), true)).toBe("opens-with-steps");
  });

  it("joins a reply after thinking to the run, and keeps its space below", () => {
    expect(turnSpacing(turn({ text: "Here it is.", thinking: "Hmm" }), false)).toBe("opens-with-steps");
  });

  it("leaves a plain reply and the user's messages alone", () => {
    expect(turnSpacing(turn({ text: "Done." }), false)).toBe(null);
    expect(turnSpacing({ key: "u", kind: "user", text: "Hi" }, false)).toBe(null);
  });
});
