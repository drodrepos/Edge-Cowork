/**
 * The guard that keeps a pane switch from silently discarding an editor's
 * unsaved draft (a typed API key included). The reviewer's reproduction —
 * "Manage profiles… while the model editor is mid-fill" — is component
 * behavior verified by hand; what is unit-testable is the contract the
 * gate relies on.
 */

import { beforeEach, describe, expect, it } from "vitest";
import { hasDirtyEditor, markEditorDirty, resetEditorDirty } from "./editGuard";

describe("editGuard", () => {
  beforeEach(() => resetEditorDirty());

  it("blocks while an editor holds edits and releases when it lets go", () => {
    const editor = Symbol("model-editor");
    expect(hasDirtyEditor()).toBe(false);

    markEditorDirty(editor, true);
    expect(hasDirtyEditor()).toBe(true);

    // Saving or cancelling reports clean; the switch is free again.
    markEditorDirty(editor, false);
    expect(hasDirtyEditor()).toBe(false);
  });

  it("stays blocked until every dirty editor is released", () => {
    const model = Symbol("model-editor");
    const profile = Symbol("profile-editor");
    markEditorDirty(model, true);
    markEditorDirty(profile, true);

    markEditorDirty(model, false);
    expect(hasDirtyEditor()).toBe(true);

    markEditorDirty(profile, false);
    expect(hasDirtyEditor()).toBe(false);
  });

  it("clearing an already-clean editor is a no-op", () => {
    markEditorDirty(Symbol("never-dirty"), false);
    expect(hasDirtyEditor()).toBe(false);
  });
});
