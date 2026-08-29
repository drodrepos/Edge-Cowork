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
  setActiveProfile: vi.fn(),
  deleteProfile: vi.fn(),
  adoptOrphanedTasks: vi.fn(),
}));

import * as api from "@/ipc/commands";
import {
  filterSessions,
  holdSessionList,
  resetFollowChainForTests,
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
    profiles: [],
    activeProfileId: "",
    profileFilter: null,
    notice: null,
    error: null,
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

  it("a follow that never settles does not block the ones after it", async () => {
    // Fix-round review (second round): one setActiveProfile call that
    // never resolved wedged the chain, and every later open silently
    // stopped switching profiles for the rest of the session.
    vi.useFakeTimers();
    try {
      useAppStore.setState({
        profiles: [
          profile("p1", "Personal"),
          profile("p2", "Work"),
          profile("p3", "Archive"),
        ],
        activeProfileId: "p1",
        sessions: [
          { ...meta("a", "work task"), profile_id: "p2" },
          { ...meta("b", "archive task"), profile_id: "p3" },
        ],
      });
      (api.setActiveProfile as Mock)
        .mockReturnValueOnce(new Promise(() => {}))
        .mockResolvedValue(undefined);
      void useAppStore.getState().followTaskProfile("a");
      const second = useAppStore.getState().followTaskProfile("b");
      await vi.advanceTimersByTimeAsync(15_000);
      await second;
      expect(
        (api.setActiveProfile as Mock).mock.calls.map((c) => c[0]),
      ).toEqual(["p2", "p3"]);
      expect(useAppStore.getState().activeProfileId).toBe("p3");
    } finally {
      vi.useRealTimers();
    }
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

  it("a move that stopped part-way re-reads disk before the error is shown", async () => {
    // Fix-round review: the tasks that DID move kept their old owner in
    // the store, so a moved task still wore the removed profile's pill and
    // opening it switched to that profile. Second round: the re-read is
    // not awaited — the error goes up at once — and it covers profiles
    // and the active profile too, not just sessions.
    useAppStore.setState({
      profiles: [profile("p1", "Personal"), profile("p2", "Work")],
      activeProfileId: "p1",
      sessions: [
        { ...meta("moved", "moved"), profile_id: "p2" },
        { ...meta("stuck", "stuck"), profile_id: "p2" },
      ],
    });
    (api.deleteProfile as Mock).mockRejectedValue("Moved 1 of 2 tasks…");
    (api.getBootstrap as Mock).mockResolvedValue({
      profiles: [profile("p1", "Personal"), profile("p2", "Work")],
      sessions: [
        { ...meta("moved", "moved"), profile_id: "p1" },
        { ...meta("stuck", "stuck"), profile_id: "p2" },
      ],
      activeProfileId: "p1",
    });
    await expect(
      useAppStore.getState().deleteProfile("p2", "p1"),
    ).rejects.toMatch(/Moved 1 of 2/);
    await vi.waitFor(() =>
      expect(
        useAppStore.getState().sessions.map((s) => [s.id, s.profile_id]),
      ).toEqual([
        ["moved", "p1"],
        ["stuck", "p2"],
      ]),
    );
    // The profile itself was kept, as the backend said.
    expect(useAppStore.getState().profiles).toHaveLength(2);
  });

  it("a failure after the profile is already gone drops it from the lists", async () => {
    // Fix-round review (second round): a settings write or the final
    // list read can fail AFTER the profile is removed on disk; re-reading
    // only sessions left a ghost profile in the pane and the filter,
    // and Save on its editor re-created it.
    useAppStore.setState({
      profiles: [profile("p1", "Personal"), profile("p2", "Work")],
      activeProfileId: "p1",
      profileFilter: "p2",
      sessions: [{ ...meta("a", "a"), profile_id: "p2" }],
    });
    (api.deleteProfile as Mock).mockRejectedValue(
      "Its tasks were moved to “Personal”, but the “Work” profile could not be removed: io. Try again.",
    );
    (api.getBootstrap as Mock).mockResolvedValue({
      profiles: [profile("p1", "Personal")],
      sessions: [{ ...meta("a", "a"), profile_id: "p1" }],
      activeProfileId: "p1",
    });
    await expect(
      useAppStore.getState().deleteProfile("p2", "p1"),
    ).rejects.toMatch(/could not be removed/);
    await vi.waitFor(() =>
      expect(useAppStore.getState().profiles.map((p) => p.id)).toEqual(["p1"]),
    );
    expect(useAppStore.getState().profileFilter).toBeNull();
    expect(useAppStore.getState().sessions[0].profile_id).toBe("p1");
  });

  it("the error goes up even when the re-read never finishes", async () => {
    // Fix-round review (second round): awaiting the re-read before
    // rethrowing pinned the move dialog busy — no error, no Cancel —
    // when the list read hung on the same volume that failed the move.
    useAppStore.setState({
      profiles: [profile("p1", "Personal"), profile("p2", "Work")],
      activeProfileId: "p1",
      sessions: [{ ...meta("a", "a"), profile_id: "p2" }],
    });
    (api.deleteProfile as Mock).mockRejectedValue("Moved 0 of 1 task…");
    (api.getBootstrap as Mock).mockReturnValue(new Promise(() => {}));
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
  });

  it("a refused move leaves the lists as they were and surfaces the reason", async () => {
    useAppStore.setState({
      profiles: [profile("p1", "Personal"), profile("p2", "Work")],
      activeProfileId: "p1",
      sessions: [{ ...meta("a", "a"), profile_id: "p2" }],
    });
    (api.deleteProfile as Mock).mockRejectedValue(
      "Moved 0 of 1 task to “Personal”; couldn't update “a”: io. The “Work” profile was kept. Try again once that task can be written.",
    );
    // Nothing moved, so the disk still says what the store says.
    (api.getBootstrap as Mock).mockResolvedValue({
      profiles: [profile("p1", "Personal"), profile("p2", "Work")],
      sessions: [{ ...meta("a", "a"), profile_id: "p2" }],
      activeProfileId: "p1",
    });
    await expect(
      useAppStore.getState().deleteProfile("p2", "p1"),
    ).rejects.toMatch(/was kept/);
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
