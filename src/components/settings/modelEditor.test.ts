import { describe, expect, it } from "vitest";
import { THINKING_OPTIONS, extraBodyText, parseExtraBody } from "./modelEditor";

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
      expect(parseExtraBody(bad), bad).toEqual({
        ok: false,
        reason: "invalid",
      });
    }
  });

  it("refuses the fields the app sets itself, naming the one it found", () => {
    expect(
      parseExtraBody('{"stream": false, "reasoning_effort": "high"}'),
    ).toEqual({
      ok: false,
      reason: "reserved",
      key: "stream",
    });
    for (const key of ["model", "messages", "tools"]) {
      expect(parseExtraBody(`{"${key}": 1}`)).toMatchObject({
        ok: false,
        reason: "reserved",
        key,
      });
    }
  });

  it("refuses a key or token by name, whatever its case", () => {
    expect(parseExtraBody('{"api_key": "sk-x"}')).toEqual({
      ok: false,
      reason: "credential",
      key: "api_key",
    });
    expect(parseExtraBody('{"Authorization": "Bearer x"}')).toMatchObject({
      reason: "credential",
      key: "Authorization",
    });
  });

  it("keeps max_tokens, which only contains a credential word", () => {
    expect(parseExtraBody('{"max_tokens": 2048}')).toEqual({
      ok: true,
      value: { max_tokens: 2048 },
    });
  });
});

describe("extraBodyText", () => {
  it("is empty for no fields and pretty JSON otherwise", () => {
    expect(extraBodyText(undefined)).toBe("");
    expect(extraBodyText({ a: 1 })).toBe('{\n  "a": 1\n}');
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
