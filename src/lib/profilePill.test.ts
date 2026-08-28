import { describe, expect, it } from "vitest";
import type { Profile } from "@/ipc/types";
import { profilePill, UNKNOWN_PROFILE } from "./profilePill";

const profiles: Profile[] = [
  { id: "p1", name: "Personal", instructions: "", created_at: 1 },
  { id: "p2", name: "Work", instructions: "", created_at: 2 },
];

describe("profilePill", () => {
  it("marks only rows from a profile other than the active one", () => {
    const view = { profiles, activeProfileId: "p1", profileFilter: null };
    expect(profilePill("p1", view)).toBeNull();
    expect(profilePill("p2", view)).toBe("Work");
  });

  it("names a vanished profile as unknown even with one profile left", () => {
    const view = {
      profiles: profiles.slice(0, 1),
      activeProfileId: "p1",
      profileFilter: null,
    };
    expect(profilePill("gone", view)).toBe(UNKNOWN_PROFILE);
  });

  it("shows no pills in a filtered view", () => {
    const view = { profiles, activeProfileId: "p1", profileFilter: "p2" };
    expect(profilePill("p2", view)).toBeNull();
    expect(profilePill("gone", view)).toBeNull();
  });
});
