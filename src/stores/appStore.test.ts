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
  branchSession: vi.fn(),
  saveProject: vi.fn(),
  deleteProject: vi.fn(),
  attachFolder: vi.fn(),
  detachFolder: vi.fn(),
  listGrants: vi.fn(),
  revokeGrant: vi.fn(),
  setPermissionMode: vi.fn(),
}));

import * as api from "@/ipc/commands";
import {
  filterSessions,
  holdSessionList,
  resetSessionListScheduler,
  useAppStore,
} from "./appStore";
import { useTaskStore } from "./taskStore";

const meta = (id: string, title: string): SessionMeta => ({
  id,
  // Pre-release builds stamp 0 (pre-versioned); 1 arrives with v1.0.
  format_version: 0,
  title,
  profile_id: "p1",
  project_id: null,
  parent_session_id: null,
  branch_entry_id: null,
  auto_titled: true,
  status: "idle",
  permission_mode: "ask_to_make_changes",
  model_label: "m",
  session_grants: [],
  created_at: 1,
  updated_at: 1,
});

beforeEach(() => {
  vi.clearAllMocks();
  // The scheduler is module state: a case that leaves a scan in flight would
  // otherwise block every later one.
  resetSessionListScheduler();
  useTaskStore.getState().clear();
  // Every field a case can dirty gets reset, or describe-block order
  // decides what later cases see (the projects block leaked
  // openProjectId into everything after it — unit review).
  useAppStore.setState({
    ready: true,
    sessions: [],
    projects: [],
    damagedProjects: [],
    openProjectId: null,
  });
});

describe("sidebar freshness", () => {
  it("re-reads the session list when a run changes state", async () => {
    // A send can retitle the session and a settled run bumps updated_at;
    // without this refresh the sidebar shows stale titles forever.
    (api.listSessions as Mock).mockResolvedValue([
      meta("A", "Sort my downloads"),
    ]);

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
    (api.createSession as Mock).mockResolvedValue({
      session: meta("B", "brand new"),
      replaced: [],
    });
    await useAppStore.getState().createSession();

    // The stale scan lands last, without B in it.
    resolveScan([meta("A", "a")]);
    await scan;

    expect(useAppStore.getState().sessions.map((s) => s.id)).toEqual([
      "B",
      "A",
    ]);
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

    expect(useAppStore.getState().sessions.map((s) => s.id)).toEqual([
      "A",
      "B",
    ]);

    // Releasing the hold lets the deferred read through.
    (api.listSessions as Mock).mockResolvedValue([
      meta("B", "b"),
      meta("A", "a"),
    ]);
    holdSessionList(false);
    await vi.waitFor(() =>
      expect(useAppStore.getState().sessions.map((s) => s.id)).toEqual([
        "B",
        "A",
      ]),
    );
  });

  it("applies a scan when nothing has changed under it", async () => {
    (api.listSessions as Mock).mockResolvedValue([
      meta("A", "renamed on disk"),
    ]);
    useAppStore.setState({ sessions: [] });
    await useAppStore.getState().refreshSessions();
    expect(useAppStore.getState().sessions.map((s) => s.title)).toEqual([
      "renamed on disk",
    ]);
  });
});

describe("projects", () => {
  it("creates a task inside the given project", async () => {
    (api.createSession as Mock).mockResolvedValue({
      session: { ...meta("A", "t"), project_id: "proj-1" },
      replaced: [],
    });
    await useAppStore.getState().createSession("proj-1");
    expect(api.createSession).toHaveBeenCalledWith(undefined, "proj-1");
  });

  it("swaps a recycled blank in by id and drops the blanks New task swept", async () => {
    useAppStore.setState({
      sessions: [
        meta("blank-1", "New task"),
        meta("blank-2", "New task"),
        meta("K", "Keep"),
      ],
    });
    useTaskStore.setState({ sessionId: "blank-2" });
    (api.createSession as Mock).mockResolvedValue({
      session: meta("blank-1", "New task"),
      replaced: ["blank-2"],
    });
    await useAppStore.getState().createSession();
    expect(useAppStore.getState().sessions.map((s) => s.id)).toEqual([
      "blank-1",
      "K",
    ]);
    // The swept blank was the open view: it must not stay on screen.
    expect(useTaskStore.getState().sessionId).toBeNull();
  });

  it("closes the project window only when its own project is deleted", async () => {
    (api.deleteProject as Mock).mockResolvedValue({
      projects: [],
      damaged: [],
    });
    useAppStore.setState({ openProjectId: "proj-1" });
    await useAppStore.getState().deleteProject("proj-1");
    expect(useAppStore.getState().openProjectId).toBeNull();

    useAppStore.setState({ openProjectId: "proj-2" });
    await useAppStore.getState().deleteProject("proj-9");
    expect(useAppStore.getState().openProjectId).toBe("proj-2");
  });
});

describe("filterSessions", () => {
  const rows = [
    { ...meta("A", "Trip planning"), profile_id: "p1", project_id: "prj" },
    { ...meta("B", "Quarterly report"), profile_id: "p2" },
  ];

  it("ANDs profile, project, and search together", () => {
    const ids = (f: Parameters<typeof filterSessions>[1]): string[] =>
      filterSessions(rows, f).map((s) => s.id);

    expect(ids({ profile: null, project: null, query: "" })).toEqual([
      "A",
      "B",
    ]);
    expect(ids({ profile: "p1", project: null, query: "" })).toEqual(["A"]);
    expect(ids({ profile: null, project: "prj", query: "" })).toEqual(["A"]);
    expect(ids({ profile: null, project: null, query: "  QUARTER " })).toEqual([
      "B",
    ]);
    expect(ids({ profile: "p2", project: "prj", query: "" })).toEqual([]);
  });
});

describe("branchSession", () => {
  it("puts the child at the top of the list and returns it", async () => {
    const child = {
      ...meta("B", "a — branch"),
      parent_session_id: "A",
      branch_entry_id: "a1",
    };
    (api.branchSession as Mock).mockResolvedValue(child);
    useAppStore.setState({ sessions: [meta("A", "a")] });

    const returned = await useAppStore
      .getState()
      .branchSession("A", "a1", "a — branch");

    expect(returned).toEqual(child);
    expect(api.branchSession).toHaveBeenCalledWith("A", "a1", "a — branch");
    expect(useAppStore.getState().sessions.map((s) => s.id)).toEqual([
      "B",
      "A",
    ]);
  });

  it("leaves the list alone when the backend refuses", async () => {
    (api.branchSession as Mock).mockRejectedValue(new Error("entry not found"));
    useAppStore.setState({ sessions: [meta("A", "a")] });

    await expect(
      useAppStore.getState().branchSession("A", "nope", "t"),
    ).rejects.toThrow("entry not found");
    expect(useAppStore.getState().sessions.map((s) => s.id)).toEqual(["A"]);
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

describe("folder grants", () => {
  it("attach updates the task's folders and the grant list from one reply", async () => {
    const updated = { ...meta("A", "t"), session_grants: ["/g/reports"] };
    (api.attachFolder as Mock).mockResolvedValue({
      meta: updated,
      grants: [{ path: "/g/reports", granted_at: 1, last_used_at: 2 }],
    });
    useAppStore.setState({ sessions: [meta("A", "t")], grants: [] });

    await useAppStore.getState().attachFolder("A", "/g/reports", true);

    expect(useAppStore.getState().sessions[0].session_grants).toEqual([
      "/g/reports",
    ]);
    // The backend owns MRU order and timestamps, and hands both back in the
    // attach reply — a second read would open a window where they disagree.
    expect(useAppStore.getState().grants.map((g) => g.path)).toEqual([
      "/g/reports",
    ]);
    expect(api.listGrants).not.toHaveBeenCalled();
  });

  it("keeps a refresh that lands while an attach is in flight", async () => {
    // Reviewer reproduction (2026-08-09): a run elsewhere settles while the
    // user attaches a folder; applying a sessions snapshot taken before the
    // await reverted that session's fresh title and status.
    let resolveAttach!: (v: unknown) => void;
    (api.attachFolder as Mock).mockImplementation(
      () => new Promise((r) => (resolveAttach = r)),
    );
    useAppStore.setState({
      sessions: [meta("A", "t"), meta("B", "old title")],
    });

    const attach = useAppStore.getState().attachFolder("A", "/g", false);
    // The refresh lands mid-attach.
    useAppStore.setState({
      sessions: [meta("A", "t"), meta("B", "new title")],
    });

    resolveAttach({
      meta: { ...meta("A", "t"), session_grants: ["/g"] },
      grants: [],
    });
    await attach;

    const sessions = useAppStore.getState().sessions;
    expect(sessions.find((s) => s.id === "B")?.title).toBe("new title");
    expect(sessions.find((s) => s.id === "A")?.session_grants).toEqual(["/g"]);
  });

  it("detach narrows the task but leaves persistent grants standing", async () => {
    (api.detachFolder as Mock).mockResolvedValue(meta("A", "t"));
    const standing = [{ path: "/g/reports", granted_at: 1, last_used_at: 2 }];
    useAppStore.setState({
      sessions: [{ ...meta("A", "t"), session_grants: ["/g/reports"] }],
      grants: standing,
    });

    await useAppStore.getState().detachFolder("A", "/g/reports");

    expect(useAppStore.getState().sessions[0].session_grants).toEqual([]);
    expect(useAppStore.getState().grants).toEqual(standing);
    expect(api.listGrants).not.toHaveBeenCalled();
  });

  it("revoke replaces the grant list with the backend's answer", async () => {
    (api.revokeGrant as Mock).mockResolvedValue([]);
    useAppStore.setState({
      grants: [{ path: "/g/reports", granted_at: 1, last_used_at: 2 }],
    });

    await useAppStore.getState().revokeGrant("/g/reports");

    expect(useAppStore.getState().grants).toEqual([]);
  });
});

describe("setPermissionMode", () => {
  it("updates the task's mode and the default for new tasks", async () => {
    const updated: SessionMeta = {
      ...meta("A", "t"),
      permission_mode: "ask_every_time",
    };
    (api.setPermissionMode as Mock).mockResolvedValue(updated);
    useAppStore.setState({
      sessions: [meta("A", "t")],
      settings: {
        appearance: "system",
        last_permission_mode: "ask_to_make_changes",
        model_configs: [],
        active_model_id: null,
        active_profile_id: null,
        custom_endpoints: [],
        search: null,
        onboarded: true,
      },
    });

    await useAppStore.getState().setPermissionMode("A", "ask_every_time");

    expect(useAppStore.getState().sessions[0].permission_mode).toBe(
      "ask_every_time",
    );
    expect(useAppStore.getState().settings?.last_permission_mode).toBe(
      "ask_every_time",
    );
  });
});
