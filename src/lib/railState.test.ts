import { describe, expect, it } from "vitest";
import type { SessionEntry } from "@/ipc/types";
import { applyFileChange, planFromLog, validPlan } from "./railState";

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

describe("applyFileChange", () => {
  it("adds a written path once in first-touched order and removes a path with its children", () => {
    let list = applyFileChange([], "/g/b.md", "written");
    list = applyFileChange(list, "/g/a.md", "written");
    list = applyFileChange(list, "/g/b.md", "written");
    list = applyFileChange(list, "/g/sub/c.md", "written");
    list = applyFileChange(list, "/g/subway.md", "written");
    expect(list).toEqual(["/g/b.md", "/g/a.md", "/g/sub/c.md", "/g/subway.md"]);
    list = applyFileChange(list, "/g/sub", "removed");
    expect(list).toEqual(["/g/b.md", "/g/a.md", "/g/subway.md"]);
    list = applyFileChange(list, "/g/b.md", "removed");
    expect(list).toEqual(["/g/a.md", "/g/subway.md"]);
    expect(applyFileChange(list, "/g/none.md", "removed")).toEqual(list);
  });
});
