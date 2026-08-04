/**
 * Whether a Settings editor is holding unsaved edits.
 *
 * Switching panes unmounts the pane's editor, and now that the open pane
 * belongs to the app, surfaces outside the panel — the profile switcher,
 * the model chip — can request a switch while an editor is mid-edit. They
 * consult this first, so a half-typed model config (or its API key) is
 * never silently discarded. Module-level like the escape stack, for the
 * same reason: the editors live several components below the state that
 * needs the answer.
 */

import { useEffect, useRef } from "react";

const dirtyEditors = new Set<symbol>();

/** True while any mounted editor holds edits that saving hasn't captured. */
export function hasDirtyEditor(): boolean {
  return dirtyEditors.size > 0;
}

/** Register or clear one editor's dirty state. */
export function markEditorDirty(token: symbol, dirty: boolean) {
  if (dirty) {
    dirtyEditors.add(token);
  } else {
    dirtyEditors.delete(token);
  }
}

/** Test seam: forget every registration between cases. */
export function resetEditorDirty() {
  dirtyEditors.clear();
}

/**
 * Editors call this each render with whether they hold unsaved edits;
 * unmounting always releases the claim, so a discarded or saved editor can
 * never leave a stale block on pane switching.
 */
export function useEditorDirty(dirty: boolean) {
  const token = useRef<symbol | null>(null);
  if (token.current === null) token.current = Symbol("editor");
  useEffect(() => {
    const t = token.current as symbol;
    markEditorDirty(t, dirty);
    return () => {
      markEditorDirty(t, false);
    };
  }, [dirty]);
}
