/**
 * The move-tasks dialog's body, built from the count so number agrees
 * everywhere: "1 task belongs … It'll … its history" against "3 tasks
 * belong … They'll … their history" (fix-round review, and the user's
 * follow-up on "their"). `removing` is the profile being removed, or
 * null when adopting tasks whose profile already vanished.
 */

export function moveTasksBody(count: number, removing: string | null): string {
  // Only null means "gone": an empty name is still a name (second fix
  // round).
  if (removing !== null && count === 0) {
    return `“${removing}” will be removed. No tasks belong to it.`;
  }
  const one = count === 1;
  const owner =
    removing !== null ? `“${removing}”` : "a profile that no longer exists";
  return (
    `${countWithVerb(count)} to ${owner}. ` +
    `${one ? "It'll" : "They'll"} move to the profile you choose and keep ${one ? "its" : "their"} history; ` +
    `${one ? "its" : "their"} next runs use that profile's instructions. ` +
    "Earlier replies stay as they were, so the model may keep a habit for a while."
  );
}

/** The Profiles pane's row for tasks whose profile no longer exists. */
export function orphanRowText(count: number): string {
  return `${countWithVerb(count)} to a profile that no longer exists`;
}

/** "1 task belongs" / "N tasks belong". */
function countWithVerb(count: number): string {
  return count === 1 ? "1 task belongs" : `${count} tasks belong`;
}
