/**
 * The branch affordance's pure rules — kept out of the components so they
 * can be tested without a DOM.
 *
 * Branching is offered only on the model's COMPLETED replies. Two live-run
 * rulings (2026-08-23) draw that line. A user message is not a branch
 * point: cutting there copies it into the child unanswered, so the only
 * move left is stacking a second message under it. An action turn is not
 * one either: the model is mid-exchange — its answer to the request lives
 * in the closing reply that follows — so a cut there leaves the child
 * hanging on a dangling step, the same shape as the user-message cut. The
 * log format itself still allows both kinds of cut; this is a UI decision.
 */

/**
 * Whether a transcript item is a branch point: a reply with prose, no
 * announced actions, and not cut off mid-stream. An action turn's
 * settled-ness does not make it one — completed exchange, not completed
 * calls, is the rule.
 */
export function isBranchPoint(item: {
  text: string;
  actions?: unknown[];
  interrupted?: boolean;
}): boolean {
  return (
    item.text.length > 0 && !(item.actions?.length ?? 0) && !item.interrupted
  );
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
