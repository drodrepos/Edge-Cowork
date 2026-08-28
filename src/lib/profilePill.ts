import type { Profile } from "@/ipc/types";

/** The pill a task row wears when it belongs to a profile that is not the
    active one — shown "Unknown profile" for an id that no longer exists. */
export const UNKNOWN_PROFILE = "Unknown profile";

/**
 * Which pill, if any, a sidebar row shows for its profile. Mark the
 * exception, not the norm (plan, 2026-08-23): only in the All-profiles
 * view, and only rows from a profile OTHER than the active one — the
 * active profile's rows stay unmarked. A filtered view names its profile
 * in the filter already. There is no profile-count gate: a task whose
 * profile vanished must stay visible as such even when one profile is
 * all that is left (the 2026-08-28 purge hid exactly that).
 */
export function profilePill(
  profileId: string,
  view: {
    profiles: Profile[];
    activeProfileId: string;
    profileFilter: string | null;
  },
): string | null {
  if (view.profileFilter) return null;
  if (profileId === view.activeProfileId) return null;
  return view.profiles.find((p) => p.id === profileId)?.name ?? UNKNOWN_PROFILE;
}
