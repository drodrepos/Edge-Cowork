import { describe, expect, it } from "vitest";
import { workingLabel } from "./workingLabel";

const base = {
  running: true,
  streaming: "",
  thinking: false,
  liveActionCount: 0,
};

describe("workingLabel", () => {
  it("reads Working… before anything has happened", () => {
    expect(workingLabel(base)).toBe("Working…");
  });

  it("reads Thinking… while the step reasons, action rows or not", () => {
    expect(workingLabel({ ...base, thinking: true })).toBe("Thinking…");
    expect(workingLabel({ ...base, thinking: true, liveActionCount: 3 })).toBe(
      "Thinking…",
    );
  });

  it("lets the action rows stand alone once they exist", () => {
    expect(workingLabel({ ...base, liveActionCount: 2 })).toBeNull();
  });

  it("goes as soon as prose streams, and when nothing runs", () => {
    expect(
      workingLabel({ ...base, thinking: true, streaming: "He" }),
    ).toBeNull();
    expect(
      workingLabel({ ...base, running: false, thinking: true }),
    ).toBeNull();
  });
});
