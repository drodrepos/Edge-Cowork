import { describe, expect, it } from "vitest";
import { splitTrailingPending } from "./transcriptLayout";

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
