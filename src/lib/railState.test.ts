import { describe, expect, it } from "vitest";
import type { SessionEntry } from "@/ipc/types";
import {
  addSource,
  planFromLog,
  sourceHost,
  sourceLabel,
  sourcesFromLog,
  validPlan,
} from "./railState";

const step = (
  id: string,
  calls: { id: string; name: string; arguments: unknown }[],
): SessionEntry => ({
  t: "assistant",
  id,
  ts: 1,
  content: null,
  tool_calls: calls,
  model: "m",
  interrupted: false,
});

const result = (
  callId: string,
  name: string,
  status: "ok" | "error" | "denied",
  value: unknown = {},
): SessionEntry => ({
  t: "tool",
  ts: 0,
  call_id: callId,
  name,
  status,
  result: value,
});

const plan = (titles: string[], active = 0) => ({
  steps: titles.map((title, i) => ({
    title,
    status: i < active ? "done" : i === active ? "active" : "pending",
  })),
});

describe("planFromLog", () => {
  it("takes the last plan call the engine accepted, and skips a rejected one", () => {
    const entries = [
      step("a1", [
        { id: "p1", name: "update_plan", arguments: plan(["Read", "Write"]) },
      ]),
      result("p1", "update_plan", "ok", { ok: true }),
      step("a2", [
        {
          id: "p2",
          name: "update_plan",
          arguments: { ...plan(["Read", "Write"], 1), note: "half way" },
        },
      ]),
      result("p2", "update_plan", "ok", { ok: true }),
      step("a3", [
        {
          id: "p3",
          name: "update_plan",
          arguments: { steps: [{ title: "only one", status: "active" }] },
        },
      ]),
      result("p3", "update_plan", "error", {
        error: "update_plan requires 2-10 steps",
      }),
    ];
    expect(planFromLog(entries)).toEqual({
      steps: [
        { title: "Read", status: "done" },
        { title: "Write", status: "active" },
      ],
      note: "half way",
    });
  });

  it("matches results to calls within their step, reused ids included", () => {
    const entries = [
      step("a1", [
        { id: "p", name: "update_plan", arguments: plan(["A", "B"]) },
        { id: "p", name: "update_plan", arguments: plan(["C", "D"]) },
      ]),
      result("p", "update_plan", "ok", { ok: true }),
      result("p", "update_plan", "ok", { ok: true }),
      step("a2", [{ id: "x", name: "read_file", arguments: {} }]),
      result("x", "read_file", "ok", {}),
    ];
    expect(planFromLog(entries)?.steps.map((s) => s.title)).toEqual(["C", "D"]);
    expect(planFromLog([])).toBeNull();
  });
});

describe("validPlan", () => {
  it("mirrors the engine's rules", () => {
    expect(validPlan(plan(["A", "B"]))).not.toBeNull();
    expect(validPlan({ steps: [{ title: "A", status: "active" }] })).toBeNull();
    expect(
      validPlan(plan(Array.from({ length: 11 }, (_, i) => `S${i}`))),
    ).toBeNull();
    expect(
      validPlan({
        steps: [
          { title: " ", status: "pending" },
          { title: "B", status: "pending" },
        ],
      }),
    ).toBeNull();
    expect(
      validPlan({
        steps: [
          { title: "x".repeat(81), status: "pending" },
          { title: "B", status: "pending" },
        ],
      }),
    ).toBeNull();
    expect(
      validPlan({
        steps: [
          { title: "A", status: "active" },
          { title: "B", status: "active" },
        ],
      }),
    ).toBeNull();
    expect(
      validPlan({
        steps: [
          { title: "A", status: "later" },
          { title: "B", status: "pending" },
        ],
      }),
    ).toBeNull();
    expect(validPlan({ ...plan(["A", "B"]), note: 3 })?.note).toBeNull();
    expect(validPlan(null)).toBeNull();
  });
});

describe("sourcesFromLog", () => {
  it("lists successful page reads once each, in reading order, and nothing else", () => {
    const entries = [
      step("a1", [{ id: "s1", name: "web_search", arguments: {} }]),
      result("s1", "web_search", "ok", {
        results: [{ url: "https://x.test/1", title: "X" }],
      }),
      step("a2", [{ id: "f1", name: "web_fetch", arguments: {} }]),
      result("f1", "web_fetch", "ok", {
        url: "https://a.test/one",
        title: "One",
      }),
      step("a3", [{ id: "f2", name: "web_fetch", arguments: {} }]),
      result("f2", "web_fetch", "error", {
        url: "https://a.test/two",
        title: "Two",
      }),
      step("a4", [{ id: "f3", name: "web_fetch", arguments: {} }]),
      result("f3", "web_fetch", "ok", {
        url: "https://a.test/one",
        title: "One again",
      }),
      step("a5", [{ id: "f4", name: "web_fetch", arguments: {} }]),
      result("f4", "web_fetch", "ok", { url: "https://b.test/", title: null }),
    ];
    expect(sourcesFromLog(entries)).toEqual([
      { url: "https://a.test/one", title: "One" },
      { url: "https://b.test/", title: "" },
    ]);
  });

  it("returns the same list when a page is already there", () => {
    const list = [{ url: "https://a.test/", title: "A" }];
    expect(addSource(list, { url: "https://a.test/", title: "Again" })).toBe(
      list,
    );
    expect(
      addSource(list, { url: "https://b.test/", title: "B" }),
    ).toHaveLength(2);
  });
});

describe("sourceHost", () => {
  it("names the site, and nothing for an address without one", () => {
    expect(sourceHost({ url: "https://evil.test/phish", title: "bank" })).toBe(
      "evil.test",
    );
    expect(sourceHost({ url: "not a url", title: "" })).toBeNull();
  });
});

describe("sourceLabel", () => {
  it("prefers the title, then the host, then the address as written", () => {
    expect(sourceLabel({ url: "https://a.test/x", title: " A page " })).toBe(
      "A page",
    );
    expect(sourceLabel({ url: "https://a.test/x?y=1", title: "" })).toBe(
      "a.test",
    );
    expect(sourceLabel({ url: "not a url", title: "" })).toBe("not a url");
  });
});
