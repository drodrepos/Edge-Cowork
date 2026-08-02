/**
 * Cross-store wiring: the app store owns the session list, the task store
 * owns the open session, and the two must stay in agreement without ever
 * importing each other in a cycle.
 */

import { beforeEach, describe, expect, it, vi } from "vitest";
import type { Mock } from "vitest";
import type { SessionMeta } from "@/ipc/types";

vi.mock("@/ipc/commands", () => ({
  getBootstrap: vi.fn(),
  getTranscript: vi.fn(),
  sendMessage: vi.fn(),
  runTurn: vi.fn(),
  resolveApproval: vi.fn(),
  answerQuestion: vi.fn(),
  stopTask: vi.fn(),
  listSessions: vi.fn(),
  deleteSession: vi.fn(),
  createSession: vi.fn(),
}));

import * as api from "@/ipc/commands";
import {
  holdSessionList,
  resetSessionListScheduler,
  useAppStore,
} from "./appStore";
import { useTaskStore } from "./taskStore";

const meta = (id: string, title: string): SessionMeta => ({
  id,
  title,
  profile_id: "p1",
  project_id: null,
  parent_session_id: null,
  branch_entry_id: null,
  auto_titled: true,
  status: "idle",
  permission_mode: "ask_to_make_changes",
  model_label: "m",
  created_at: 1,
  updated_at: 1,
});

beforeEach(() => {
  vi.clearAllMocks();
  // The scheduler is module state: a case that leaves a scan in flight would
  // otherwise block every later one.
  resetSessionListScheduler();
  useTaskStore.getState().clear();
  useAppStore.setState({ ready: true, sessions: [] });
});

describe("sidebar freshness", () => {
  it("re-reads the session list when a run changes state", async () => {
    // A send can retitle the session and a settled run bumps updated_at;
    // without this refresh the sidebar shows stale titles forever.
    (api.listSessions as Mock).mockResolvedValue([meta("A", "Sort my downloads")]);

    useTaskStore.setState({ status: "running" });
    useTaskStore.setState({ status: "idle" });

    await vi.waitFor(() => {
      expect(api.listSessions).toHaveBeenCalled();
      expect(useAppStore.getState().sessions.map((s) => s.title)).toEqual([
        "Sort my downloads",
      ]);
    });
  });

  it("keeps the current list when the refresh fails", async () => {
    useAppStore.setState({ sessions: [meta("A", "Keep me")] });
    (api.listSessions as Mock).mockRejectedValue("disk gone");

    useTaskStore.setState({ status: "running" });

    // The rejection must be swallowed, not surface as an unhandled error.
    await new Promise((r) => setTimeout(r, 0));
    expect(useAppStore.getState().sessions.map((s) => s.title)).toEqual([
      "Keep me",
    ]);
  });
});

describe("list ordering", () => {
  it("discards a disk scan that a local change has overtaken", async () => {
    // The scan walks every meta.json, so a create/delete can easily land
    // first. Applying the older snapshot resurrected deleted tasks and hid
    // brand-new ones.
    let resolveScan!: (v: SessionMeta[]) => void;
    (api.listSessions as Mock).mockImplementation(
      () => new Promise<SessionMeta[]>((r) => (resolveScan = r)),
    );

    useAppStore.setState({ sessions: [meta("A", "a")] });
    const scan = useAppStore.getState().refreshSessions();

    // The user creates a task while the scan is still in flight.
    (api.createSession as Mock).mockResolvedValue(meta("B", "brand new"));
    await useAppStore.getState().createSession();

    // The stale scan lands last, without B in it.
    resolveScan([meta("A", "a")]);
    await scan;

    expect(useAppStore.getState().sessions.map((s) => s.id)).toEqual(["B", "A"]);
  });

  it("does not re-sort the list while a row is being renamed", async () => {
    // Applying a scan mid-rename moves the row's DOM node, which blurs the
    // input and makes its blur handler commit a half-typed title.
    let resolveScan!: (v: SessionMeta[]) => void;
    (api.listSessions as Mock).mockImplementation(
      () => new Promise<SessionMeta[]>((r) => (resolveScan = r)),
    );

    useAppStore.setState({ sessions: [meta("A", "a"), meta("B", "b")] });
    const scan = useAppStore.getState().refreshSessions();

    // The user starts renaming while that scan is in flight.
    holdSessionList(true);
    resolveScan([meta("B", "b"), meta("A", "a")]); // re-sorted on disk
    await scan;

    expect(useAppStore.getState().sessions.map((s) => s.id)).toEqual(["A", "B"]);

    // Releasing the hold lets the deferred read through.
    (api.listSessions as Mock).mockResolvedValue([meta("B", "b"), meta("A", "a")]);
    holdSessionList(false);
    await vi.waitFor(() =>
      expect(useAppStore.getState().sessions.map((s) => s.id)).toEqual(["B", "A"]),
    );
  });

  it("applies a scan when nothing has changed under it", async () => {
    (api.listSessions as Mock).mockResolvedValue([meta("A", "renamed on disk")]);
    useAppStore.setState({ sessions: [] });
    await useAppStore.getState().refreshSessions();
    expect(useAppStore.getState().sessions.map((s) => s.title)).toEqual([
      "renamed on disk",
    ]);
  });
});

describe("deleteSession", () => {
  it("closes the task view when the open session is deleted", async () => {
    (api.deleteSession as Mock).mockResolvedValue(undefined);
    useAppStore.setState({ sessions: [meta("A", "t")] });
    useTaskStore.setState({ sessionId: "A", status: "idle" });

    await useAppStore.getState().deleteSession("A");

    expect(useTaskStore.getState().sessionId).toBeNull();
    expect(useAppStore.getState().sessions).toEqual([]);
  });

  it("leaves the task view alone when a different session is deleted", async () => {
    (api.deleteSession as Mock).mockResolvedValue(undefined);
    useAppStore.setState({ sessions: [meta("A", "a"), meta("B", "b")] });
    useTaskStore.setState({ sessionId: "A", status: "idle" });

    await useAppStore.getState().deleteSession("B");

    expect(useTaskStore.getState().sessionId).toBe("A");
    expect(useAppStore.getState().sessions.map((s) => s.id)).toEqual(["A"]);
  });
});
