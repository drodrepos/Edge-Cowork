/**
 * The branch affordance's pure rules — kept out of the components so they
 * can be tested without a DOM.
 *
 * Branching is offered only on the model's turns. Cutting at one of the
 * user's own messages would copy it into the child unanswered — the only
 * move left there is stacking a second message under it, which is
 * strictly worse than branching at the reply above and typing fresh
 * (live run of 2026-08-23). The log format itself still allows user-entry
 * cuts; this is a UI decision, revisitable if editable prompts arrive.
 */

/**
 * Whether a turn is settled enough to branch from: every action it
 * announced has a recorded outcome (ok, denied, or error). A turn with an
 * open card — or an action still executing — is not a branch point: the
 * child would hold the SAME undecided action over the same folders, and
 * deciding it in one session falsifies the card still showing in the
 * other (live run of 2026-08-23). The engine refuses such cuts too; this
 * keeps the control off turns the engine would refuse.
 */
export function canBranchFrom(actions?: { status?: string }[]): boolean {
  return (actions ?? []).every((action) => action.status != null);
}

/**
 * The title the branch dialog opens with. A branch is named at creation,
 * not derived later — this is only the suggestion the user keeps or
 * replaces.
 */
export function defaultBranchTitle(parentTitle: string): string {
  const title = parentTitle.trim();
  return title ? `${title} — branch` : "Branch";
}
