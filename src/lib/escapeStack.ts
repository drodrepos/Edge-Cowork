/**
 * Which layer an Escape keypress belongs to.
 *
 * Dismissable surfaces register themselves here while they are open, and the
 * window-level handler pops the innermost one. A per-element `onKeyDown`
 * cannot do this job: nothing autofocuses inside our editors, so focus is
 * routinely on a sibling button or on `document.body`, and the handler never
 * fires — Escape then fell through and tore down the whole Settings panel,
 * discarding the draft inside it.
 *
 * Radix surfaces stay out of this: they consume Escape themselves and mark
 * the event handled, which the window handler checks first.
 */
const stack: Array<() => void> = [];

/** Register a layer while it is open. Returns the unregister function. */
export function pushEscapeLayer(close: () => void): () => void {
  stack.push(close);
  return () => {
    const i = stack.lastIndexOf(close);
    if (i >= 0) stack.splice(i, 1);
  };
}

/**
 * Dismiss the innermost registered layer. Returns false when none is open,
 * leaving the caller to handle Escape itself.
 */
export function dismissTopLayer(): boolean {
  const close = stack.pop();
  if (!close) return false;
  close();
  return true;
}

/** Test seam: forget every registered layer. */
export function resetEscapeLayers() {
  stack.length = 0;
}
