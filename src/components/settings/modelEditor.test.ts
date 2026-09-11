import { describe, expect, it } from "vitest";
import { THINKING_OPTIONS, parseExtraBody } from "./modelEditor";

describe("parseExtraBody", () => {
  it("reads an empty box as no extra fields", () => {
    expect(parseExtraBody("  \n")).toEqual({ ok: true, value: undefined });
  });

  it("accepts a JSON object", () => {
    expect(parseExtraBody('{"think": false, "top_k": 20}')).toEqual({
      ok: true,
      value: { think: false, top_k: 20 },
    });
  });

  it("rejects anything that is not an object", () => {
    for (const bad of ["[1]", "3", '"x"', "null", "{not json", "true"]) {
      expect(parseExtraBody(bad).ok, bad).toBe(false);
    }
  });
});

describe("THINKING_OPTIONS", () => {
  it("lists every rung the setting has, Model default first", () => {
    expect(THINKING_OPTIONS.map(([value]) => value)).toEqual([
      "default",
      "off",
      "low",
      "medium",
      "high",
      "xhigh",
    ]);
  });
});
