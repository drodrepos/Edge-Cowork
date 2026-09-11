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

  it("reads Thinking… over an earlier step's text still on screen", () => {
    expect(
      workingLabel({
        ...base,
        thinking: true,
        streaming: "I'll check the folder.",
        liveActionCount: 1,
      }),
    ).toBe("Thinking…");
  });

  it("lets prose and action rows stand alone", () => {
    expect(workingLabel({ ...base, liveActionCount: 2 })).toBeNull();
    expect(workingLabel({ ...base, streaming: "He" })).toBeNull();
  });

  it("shows nothing when nothing runs", () => {
    expect(
      workingLabel({ ...base, running: false, thinking: true }),
    ).toBeNull();
  });
});
