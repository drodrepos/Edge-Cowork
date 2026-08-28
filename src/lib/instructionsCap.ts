/**
 * Instruction caps, in the unit the backend measures: BYTES of UTF-8
 * (`profiles::MAX_INSTRUCTIONS`, `projects::MAX_INSTRUCTIONS`). An editor
 * that counted UTF-16 units — a textarea's `maxLength` — let non-ASCII
 * instructions be trimmed for the model with no hint shown (projects
 * unit review; the profile editor repeated it). Both editors measure
 * with this one helper and show the same hint.
 */

export const PROFILE_INSTRUCTION_BYTES = 2000;
export const PROJECT_INSTRUCTION_BYTES = 4000;

export const INSTRUCTIONS_TRIMMED_HINT =
  "Instructions this long are trimmed for the model, with a visible marker.";

/** Byte length of `text` as UTF-8. */
export function utf8Length(text: string): number {
  return new TextEncoder().encode(text).length;
}
