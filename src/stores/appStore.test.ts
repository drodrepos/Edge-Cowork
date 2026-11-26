/**
 * Cross-store wiring: the app store owns the session list, the task store
 * owns the open session, and the two must stay in agreement without ever
 * importing each other in a cycle.
 */

import { beforeEach, describe, expect, it, vi } from "vitest";
import type { Mock } from "vitest";
import type { AppSettings, SessionMeta } from "@/ipc/types";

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
  chooseModel: vi.fn(),
  setSearchProvider: vi.fn(),
  addSearchProvider: vi.fn(),
  setSearchApiKey: vi.fn(),
  deleteSearchProvider: vi.fn(),
  setActiveProfile: vi.fn(),
  deleteProfile: vi.fn(),
  adoptOrphanedTasks: vi.fn(),
  checkToolUse: vi.fn(),
  agreeToDisclaimer: vi.fn(),
  finishTips: vi.fn(),
  exportTranscript: vi.fn(),
}));

import * as api from "@/ipc/commands";
import {
  filterSessions,
  holdSessionList,
  resetFollowChainForTests,
  resetSessionListScheduler,
  taskModel,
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
  model_id: null,
  session_grants: [],
  search_provider_id: null,
  created_at: 1,
  updated_at: 1,
});

beforeEach(() => {
  vi.clearAllMocks();
  // The scheduler is module state: a case that leaves a scan in flight would
  // otherwise block every later one.
  resetSessionListScheduler();
  resetFollowChainForTests();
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
    creatingProject: false,
    profiles: [],
    activeProfileId: "",
    profileFilter: null,
    notice: null,
    error: null,
    settings: null,
    disclaimer: null,
  });
});

const profile = (id: string, name: string) => ({
  id,
  name,
  instructions: "",
  created_at: 1,
});

describe("followTaskProfile", () => {
  it("switches the active profile to the opened task's and says so", async () => {
    useAppStore.setState({
      profiles: [profile("p1", "Personal"), profile("p2", "Work")],
      activeProfileId: "p1",
      sessions: [{ ...meta("s1", "theirs"), profile_id: "p2" }],
    });
    (api.setActiveProfile as Mock).mockResolvedValue(undefined);
    await useAppStore.getState().followTaskProfile("s1");
    expect(api.setActiveProfile).toHaveBeenCalledWith("p2");
    expect(useAppStore.getState().activeProfileId).toBe("p2");
    expect(useAppStore.getState().notice?.text).toBe(
      "Switched to the Work profile",
    );
    // The task itself keeps its own profile; only the app's aim moved.
    expect(useAppStore.getState().sessions[0].profile_id).toBe("p2");
  });

  it("leaves the active profile alone for its own tasks and for unknown ones", async () => {
    useAppStore.setState({
      profiles: [profile("p1", "Personal")],
      activeProfileId: "p1",
      sessions: [
        { ...meta("mine", "mine"), profile_id: "p1" },
        { ...meta("lost", "lost"), profile_id: "gone" },
      ],
    });
    await useAppStore.getState().followTaskProfile("mine");
    await useAppStore.getState().followTaskProfile("lost");
    expect(api.setActiveProfile).not.toHaveBeenCalled();
    expect(useAppStore.getState().notice).toBeNull();
  });

  it("runs follows in order, so the task opened last decides the profile", async () => {
    // Fix-round review: two opens within one IPC round trip raced — the
    // second read a pre-await snapshot and skipped its switch, then the
    // first landed and left the active profile on a task no longer open.
    useAppStore.setState({
      profiles: [profile("p1", "Personal"), profile("p2", "Work")],
      activeProfileId: "p1",
      sessions: [
        { ...meta("a", "theirs"), profile_id: "p2" },
        { ...meta("b", "mine"), profile_id: "p1" },
      ],
    });
    let release: () => void = () => {};
    (api.setActiveProfile as Mock)
      .mockImplementationOnce(
        () =>
          new Promise<void>((resolve) => {
            release = resolve;
          }),
      )
      .mockResolvedValue(undefined);
    const first = useAppStore.getState().followTaskProfile("a");
    const second = useAppStore.getState().followTaskProfile("b");
    // The chain runs its callbacks on later ticks; let the first reach
    // the API (and park on the deferred promise) before releasing it.
    await vi.waitFor(() => expect(api.setActiveProfile).toHaveBeenCalled());
    release();
    await Promise.all([first, second]);
    expect((api.setActiveProfile as Mock).mock.calls.map((c) => c[0])).toEqual([
      "p2",
      "p1",
    ]);
    expect(useAppStore.getState().activeProfileId).toBe("p1");
    expect(useAppStore.getState().notice?.text).toBe(
      "Switched to the Personal profile",
    );
  });

  it("keys each notice so the same words twice still read as new", () => {
    const { setNotice } = useAppStore.getState();
    setNotice("Switched to the Work profile");
    const first = useAppStore.getState().notice;
    setNotice("Switched to the Work profile");
    expect(useAppStore.getState().notice?.id).not.toBe(first?.id);
    setNotice(null);
    expect(useAppStore.getState().notice).toBeNull();
  });
});

describe("profile moves", () => {
  it("removing a profile replaces both lists and the active profile from one reply", async () => {
    useAppStore.setState({
      profiles: [profile("p1", "Personal"), profile("p2", "Work")],
      activeProfileId: "p2",
      sessions: [
        { ...meta("a", "a"), profile_id: "p2", updated_at: 3 },
        { ...meta("b", "b"), profile_id: "p1", updated_at: 2 },
      ],
    });
    (api.deleteProfile as Mock).mockResolvedValue({
      profiles: [profile("p1", "Personal")],
      // The moved task changed owner in place and kept its order.
      sessions: [
        { ...meta("a", "a"), profile_id: "p1", updated_at: 3 },
        { ...meta("b", "b"), profile_id: "p1", updated_at: 2 },
      ],
      activeProfileId: "p1",
    });
    await useAppStore.getState().deleteProfile("p2", "p1");
    expect(api.deleteProfile).toHaveBeenCalledWith("p2", "p1");
    const state = useAppStore.getState();
    expect(state.profiles.map((p) => p.id)).toEqual(["p1"]);
    expect(state.sessions.map((s) => [s.id, s.profile_id])).toEqual([
      ["a", "p1"],
      ["b", "p1"],
    ]);
    expect(state.activeProfileId).toBe("p1");
  });

  it("adopting orphaned tasks applies the same reply shape", async () => {
    useAppStore.setState({
      profiles: [profile("p1", "Personal")],
      activeProfileId: "p1",
      sessions: [{ ...meta("lost", "lost"), profile_id: "gone" }],
    });
    (api.adoptOrphanedTasks as Mock).mockResolvedValue({
      profiles: [profile("p1", "Personal")],
      sessions: [{ ...meta("lost", "lost"), profile_id: "p1" }],
      activeProfileId: "p1",
    });
    await useAppStore.getState().adoptOrphanedTasks("p1");
    expect(useAppStore.getState().sessions[0].profile_id).toBe("p1");
  });

  it("removing the profile the sidebar is filtered to clears the filter", async () => {
    // Fix-round review: the filter kept naming the removed profile, so
    // Recents read "No tasks match." behind a blank filter control.
    useAppStore.setState({
      profiles: [profile("p1", "Personal"), profile("p2", "Work")],
      activeProfileId: "p1",
      profileFilter: "p2",
      sessions: [{ ...meta("a", "a"), profile_id: "p2" }],
    });
    (api.deleteProfile as Mock).mockResolvedValue({
      profiles: [profile("p1", "Personal")],
      sessions: [{ ...meta("a", "a"), profile_id: "p1" }],
      activeProfileId: "p1",
    });
    await useAppStore.getState().deleteProfile("p2", "p1");
    expect(useAppStore.getState().profileFilter).toBeNull();
  });

  it("keeps a filter that still names a profile", async () => {
    useAppStore.setState({
      profiles: [profile("p1", "Personal"), profile("p2", "Work")],
      activeProfileId: "p1",
      profileFilter: "p1",
      sessions: [],
    });
    (api.deleteProfile as Mock).mockResolvedValue({
      profiles: [profile("p1", "Personal")],
      sessions: [],
      activeProfileId: "p1",
    });
    await useAppStore.getState().deleteProfile("p2", "p1");
    expect(useAppStore.getState().profileFilter).toBe("p1");
  });

  it("a move that could not finish applies the lists it returns and hands back the problem", async () => {
    // Third round: the backend's reply carries the outcome — the lists
    // as disk has them plus the message — so the frontend never
    // re-reads to guess what a failure left behind (user ruling:
    // verify, never guess).
    useAppStore.setState({
      profiles: [profile("p1", "Personal"), profile("p2", "Work")],
      activeProfileId: "p1",
      sessions: [
        { ...meta("moved", "moved"), profile_id: "p2" },
        { ...meta("stuck", "stuck"), profile_id: "p2" },
      ],
    });
    (api.deleteProfile as Mock).mockResolvedValue({
      profiles: [profile("p1", "Personal"), profile("p2", "Work")],
      sessions: [
        { ...meta("moved", "moved"), profile_id: "p1" },
        { ...meta("stuck", "stuck"), profile_id: "p2" },
      ],
      activeProfileId: "p1",
      problem: "Moved 1 of 2 tasks…",
    });
    const problem = await useAppStore.getState().deleteProfile("p2", "p1");
    expect(problem).toMatch(/Moved 1 of 2/);
    expect(
      useAppStore.getState().sessions.map((s) => [s.id, s.profile_id]),
    ).toEqual([
      ["moved", "p1"],
      ["stuck", "p2"],
    ]);
    // The profile itself was kept, as the backend said.
    expect(useAppStore.getState().profiles).toHaveLength(2);
    expect(api.listSessions).not.toHaveBeenCalled();
  });

  it("a removal whose re-aim failed still drops the profile and clears its filter", async () => {
    useAppStore.setState({
      profiles: [profile("p1", "Personal"), profile("p2", "Work")],
      activeProfileId: "p2",
      profileFilter: "p2",
      sessions: [{ ...meta("a", "a"), profile_id: "p2" }],
    });
    (api.deleteProfile as Mock).mockResolvedValue({
      profiles: [profile("p1", "Personal")],
      sessions: [{ ...meta("a", "a"), profile_id: "p1" }],
      activeProfileId: "p1",
      problem:
        "“Work” was removed and its tasks moved to “Personal”, but the active profile could not be switched: io.",
    });
    const problem = await useAppStore.getState().deleteProfile("p2", "p1");
    expect(problem).toMatch(/could not be switched/);
    expect(useAppStore.getState().profiles.map((p) => p.id)).toEqual(["p1"]);
    expect(useAppStore.getState().profileFilter).toBeNull();
    expect(useAppStore.getState().activeProfileId).toBe("p1");
  });

  it("a hard failure rethrows at once and re-reads only through the guarded refresh", async () => {
    // Third-round review reproduction: an unguarded re-read landing
    // after a local delete resurrected the deleted task. The only
    // re-read after a hard failure is refreshSessions, whose epoch check
    // discards a scan a local change has overtaken.
    useAppStore.setState({
      profiles: [profile("p1", "Personal"), profile("p2", "Work")],
      activeProfileId: "p1",
      sessions: [
        { ...meta("a", "a"), profile_id: "p1" },
        { ...meta("b", "b"), profile_id: "p1" },
      ],
    });
    (api.deleteProfile as Mock).mockRejectedValue("io error: disk gone");
    // The reviewer's shape: an unguarded full re-read still out when the
    // local delete lands. After the fix nothing calls it at all.
    let finishBootstrap: (v: unknown) => void = () => {};
    (api.getBootstrap as Mock).mockReturnValue(
      new Promise((resolve) => {
        finishBootstrap = resolve;
      }),
    );
    let finishScan: (v: SessionMeta[]) => void = () => {};
    (api.listSessions as Mock)
      .mockReturnValueOnce(
        new Promise<SessionMeta[]>((resolve) => {
          finishScan = resolve;
        }),
      )
      .mockResolvedValue([{ ...meta("a", "a"), profile_id: "p1" }]);
    (api.deleteSession as Mock).mockResolvedValue(undefined);

    const outcome = await Promise.race([
      useAppStore
        .getState()
        .deleteProfile("p2", "p1")
        .then(
          () => "resolved",
          () => "rejected",
        ),
      new Promise<string>((resolve) => setTimeout(() => resolve("hung"), 300)),
    ]);
    expect(outcome).toBe("rejected");
    // Nothing on disk changed, so the lists stand.
    expect(useAppStore.getState().profiles).toHaveLength(2);

    // A local delete while that scan is still out; the stale scan must
    // not bring "b" back.
    await useAppStore.getState().deleteSession("b");
    finishBootstrap({
      profiles: [profile("p1", "Personal"), profile("p2", "Work")],
      sessions: [
        { ...meta("a", "a"), profile_id: "p1" },
        { ...meta("b", "b"), profile_id: "p1" },
      ],
      activeProfileId: "p1",
    });
    finishScan([
      { ...meta("a", "a"), profile_id: "p1" },
      { ...meta("b", "b"), profile_id: "p1" },
    ]);
    await vi.waitFor(() =>
      expect(useAppStore.getState().sessions.map((s) => s.id)).toEqual(["a"]),
    );
    expect(api.getBootstrap).not.toHaveBeenCalled();
  });

  it("a refused move leaves the lists as they were and surfaces the reason", async () => {
    useAppStore.setState({
      profiles: [profile("p1", "Personal"), profile("p2", "Work")],
      activeProfileId: "p1",
      sessions: [{ ...meta("a", "a"), profile_id: "p2" }],
    });
    (api.deleteProfile as Mock).mockRejectedValue(
      "Choose a different profile to move its tasks to.",
    );
    // Nothing changed, so the disk still says what the store says.
    (api.listSessions as Mock).mockResolvedValue([
      { ...meta("a", "a"), profile_id: "p2" },
    ]);
    await expect(
      useAppStore.getState().deleteProfile("p2", "p1"),
    ).rejects.toMatch(/different profile/);
    expect(useAppStore.getState().profiles).toHaveLength(2);
    expect(useAppStore.getState().sessions[0].profile_id).toBe("p2");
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
        search_providers: [],
        last_search_provider_id: null,
        notifications: true,
        rail_open: true,
        onboarded: true,
        agreement: null,
        update_checks: null,
        last_update_check: null,
        update_found: null,
        update_floor: null,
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

describe("chooseModel", () => {
  const base = () => ({
    appearance: "system" as const,
    last_permission_mode: "ask_to_make_changes" as const,
    model_configs: [],
    active_model_id: "old",
    active_profile_id: null,
    search_providers: [],
    last_search_provider_id: null,
    notifications: true,
    rail_open: true,
    onboarded: true,
    agreement: null,
    update_checks: null,
    last_update_check: null,
    update_found: null,
    update_floor: null,
  });

  it("switches the model in the open task and makes it Active", async () => {
    const updated: SessionMeta = { ...meta("A", "t"), model_id: "m2" };
    (api.chooseModel as Mock).mockResolvedValue(updated);
    useAppStore.setState({
      sessions: [meta("A", "t"), meta("B", "u")],
      settings: base(),
    });

    await useAppStore.getState().chooseModel("m2", "A");

    expect(api.chooseModel).toHaveBeenCalledWith("m2", "A");
    const [a, b] = useAppStore.getState().sessions;
    expect(a.model_id).toBe("m2");
    expect(b.model_id).toBeNull();
    expect(useAppStore.getState().settings?.active_model_id).toBe("m2");
  });

  it("with no task open only sets Active", async () => {
    (api.chooseModel as Mock).mockResolvedValue(null);
    useAppStore.setState({ sessions: [meta("A", "t")], settings: base() });

    await useAppStore.getState().chooseModel("m2", null);

    expect(useAppStore.getState().sessions[0].model_id).toBeNull();
    expect(useAppStore.getState().settings?.active_model_id).toBe("m2");
  });
});

describe("taskModel", () => {
  const settings = {
    model_configs: [{ id: "m1", label: "One" }],
    active_model_id: "m1",
  } as unknown as import("@/ipc/types").AppSettings;

  it("reads the task's own model, never the Active one", () => {
    expect(taskModel(settings, { ...meta("A", "t"), model_id: "m1" })?.label).toBe("One");
    expect(taskModel(settings, meta("A", "t"))).toBeNull();
  });

  it("reads a removed model as none", () => {
    expect(taskModel(settings, { ...meta("A", "t"), model_id: "gone" })).toBeNull();
  });
});

describe("tool-use checks", () => {
  const settings = (tool_use: "works" | "not_checked") =>
    ({
      model_configs: [{ id: "m1", tool_use }],
    }) as unknown as import("@/ipc/types").AppSettings;

  beforeEach(() => {
    useAppStore.setState({ checkingModels: [], checkProblems: {} });
  });

  it("a check that could not tell, overtaken by one that could, leaves no reason behind", async () => {
    let failFirst!: (reason: unknown) => void;
    let answerSecond!: (value: unknown) => void;
    (api.checkToolUse as Mock)
      .mockReturnValueOnce(new Promise((_, reject) => (failFirst = reject)))
      .mockReturnValueOnce(new Promise((resolve) => (answerSecond = resolve)));

    const first = useAppStore.getState().checkToolUse("m1");
    const second = useAppStore.getState().checkToolUse("m1");
    expect(useAppStore.getState().checkingModels).toEqual(["m1", "m1"]);

    failFirst("The model server didn't answer.\ndetail");
    await first;
    expect(useAppStore.getState().checkingModels).toEqual(["m1"]);
    // The whole reason, so the row can show the server's words under
    // Details.
    expect(useAppStore.getState().checkProblems).toEqual({
      m1: "The model server didn't answer.\ndetail",
    });

    answerSecond(settings("works"));
    await second;
    expect(useAppStore.getState().checkingModels).toEqual([]);
    expect(useAppStore.getState().checkProblems).toEqual({});
    expect(useAppStore.getState().settings?.model_configs[0].tool_use).toBe(
      "works",
    );
  });

  it("a new check clears the last one's reason while it runs", async () => {
    useAppStore.setState({ checkProblems: { m1: "old reason" } });
    let answer!: (value: unknown) => void;
    (api.checkToolUse as Mock).mockReturnValueOnce(
      new Promise((resolve) => (answer = resolve)),
    );
    const running = useAppStore.getState().checkToolUse("m1");
    expect(useAppStore.getState().checkProblems).toEqual({});
    answer(settings("not_checked"));
    await running;
  });
});

describe("first run", () => {
  it("agrees to the version shown and lets the app through", async () => {
    const settings = { onboarded: false, agreement: { version: "v1", agreed_at: 1 } };
    (api.agreeToDisclaimer as Mock).mockResolvedValueOnce(settings);
    useAppStore.setState({ disclaimer: { text: "# T", version: "v1" } });

    await useAppStore.getState().agreeToDisclaimer();

    expect(api.agreeToDisclaimer).toHaveBeenCalledWith("v1");
    expect(useAppStore.getState().disclaimer).toBeNull();
    expect(useAppStore.getState().settings).toBe(settings);
  });

  it("keeps the disclaimer up when the agreement is refused", async () => {
    (api.agreeToDisclaimer as Mock).mockRejectedValueOnce("changed");
    useAppStore.setState({ disclaimer: { text: "# T", version: "v1" } });

    await expect(useAppStore.getState().agreeToDisclaimer()).rejects.toBe("changed");

    expect(useAppStore.getState().disclaimer).not.toBeNull();
  });

  it("marks the tips seen", async () => {
    (api.finishTips as Mock).mockResolvedValueOnce(undefined);
    useAppStore.setState({
      settings: { onboarded: false } as unknown as AppSettings,
    });

    await useAppStore.getState().finishTips();

    expect(useAppStore.getState().settings?.onboarded).toBe(true);
  });
});

describe("exportTranscript", () => {
  const emptyLog = {
    entries: [],
    answered: {},
    labels: {},
    waiting: false,
    changed: [],
    changedVersion: 0,
    files: {},
  };

  it("names the task's project and the task it was branched from", async () => {
    (api.getTranscript as Mock).mockResolvedValue(emptyLog);
    (api.exportTranscript as Mock).mockResolvedValue(true);
    useAppStore.setState({
      sessions: [
        { ...meta("t1", "Budget draft") },
        { ...meta("t2", "Budget review"), project_id: "pr1", parent_session_id: "t1" },
      ],
      projects: [{ id: "pr1", name: "Finance" } as never],
    });

    expect(await useAppStore.getState().exportTranscript("t2")).toBe(true);

    const [title, text] = (api.exportTranscript as Mock).mock.calls[0];
    expect(title).toBe("Budget review");
    expect(text).toContain("- Project: Finance");
    expect(text).toContain("- Branched from Budget draft");
  });

  it("says a branch's source was deleted, and leaves the line out for a task that is not a branch", async () => {
    (api.getTranscript as Mock).mockResolvedValue(emptyLog);
    (api.exportTranscript as Mock).mockResolvedValue(false);
    useAppStore.setState({
      sessions: [{ ...meta("t2", "Orphan"), parent_session_id: "gone" }, meta("t3", "Plain")],
    });

    expect(await useAppStore.getState().exportTranscript("t2")).toBe(false);
    await useAppStore.getState().exportTranscript("t3");

    const texts = (api.exportTranscript as Mock).mock.calls.map((call) => call[1] as string);
    expect(texts[0]).toContain("- Branched from a task that was deleted");
    expect(texts[1]).not.toContain("Branched");
    expect(texts[1]).not.toContain("Project");
  });
  it("ends with a line for a run still working, or the error the open task shows without its detail", async () => {
    (api.getTranscript as Mock).mockResolvedValue(emptyLog);
    (api.exportTranscript as Mock).mockResolvedValue(true);
    useAppStore.setState({
      sessions: [{ ...meta("t1", "Working"), status: "running" }, meta("t2", "Failed")],
    });
    useTaskStore.setState({
      sessionId: "t2",
      status: "idle",
      error: "Couldn't reach the model server.\nraw detail from the server",
    });

    await useAppStore.getState().exportTranscript("t1");
    await useAppStore.getState().exportTranscript("t2");

    const texts = (api.exportTranscript as Mock).mock.calls.map((call) => call[1] as string);
    expect(texts[0]).toContain("*The task was still working when this was exported.*");
    expect(texts[1]).toContain(
      "*When this was exported, the task showed this error: Couldn't reach the model server.*",
    );
    expect(texts[1]).not.toContain("raw detail");
  });
  it("ends with a line for a task waiting on a card or a question", async () => {
    (api.getTranscript as Mock).mockResolvedValue(emptyLog);
    (api.exportTranscript as Mock).mockResolvedValue(true);
    useAppStore.setState({
      sessions: [
        { ...meta("t1", "Card"), status: "awaiting_approval" },
        { ...meta("t2", "Question"), status: "awaiting_answer" },
      ],
    });

    await useAppStore.getState().exportTranscript("t1");
    await useAppStore.getState().exportTranscript("t2");

    const texts = (api.exportTranscript as Mock).mock.calls.map((call) => call[1] as string);
    expect(texts[0]).toContain("*The task was waiting for your approval when this was exported.*");
    expect(texts[1]).toContain("*The task was waiting for your answer when this was exported.*");
  });
});
