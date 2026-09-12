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
 * action rows, every call answered, and not cut off mid-stream. An action
 * turn's settled-ness does not make it one — completed exchange, not
 * completed calls, is the rule. An accepted plan update draws no row and
 * counts as none: it is the rail's bookkeeping, not an action the answer
 * waits on, and the receipt leaves it out on the same grounds. A call
 * with no result yet keeps the reply from being one whether or not it
 * drew a row, as the store refuses such a cut.
 */
export function isBranchPoint(item: {
  text: string;
  actions?: unknown[];
  unsettled?: boolean;
  interrupted?: boolean;
}): boolean {
  return (
    item.text.length > 0 &&
    !(item.actions?.length ?? 0) &&
    !item.unsettled &&
    !item.interrupted
  );
}

/**
 * The title the branch dialog opens with. A branch is named at creation,
 * not derived later — this is only the suggestion the user keeps or
 * replaces. `siblingTitles` are the parent's existing branches: a second
 * branch of the same task is offered "— branch 2", then 3, so two kept
 * suggestions never read the same in the sidebar (live run, 2026-09-01).
 * A name the user typed is never touched.
 */
export function defaultBranchTitle(
  parentTitle: string,
  siblingTitles: readonly string[] = [],
): string {
  const title = parentTitle.trim();
  const base = title ? `${title} — branch` : "Branch";
  const taken = new Set(siblingTitles.map((t) => t.trim()));
  if (!taken.has(base)) return base;
  for (let n = 2; ; n += 1) {
    const candidate = `${base} ${n}`;
    if (!taken.has(candidate)) return candidate;
  }
}
