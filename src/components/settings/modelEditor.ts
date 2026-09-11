export { THINKING_OPTIONS } from "@/lib/thinkingLevels";

/** The extra-fields box: empty means none; anything else must be a JSON
    object. */
export function parseExtraBody(
  text: string,
): { ok: true; value: Record<string, unknown> | undefined } | { ok: false } {
  const trimmed = text.trim();
  if (!trimmed) return { ok: true, value: undefined };
  try {
    const value: unknown = JSON.parse(trimmed);
    if (value && typeof value === "object" && !Array.isArray(value)) {
      return { ok: true, value: value as Record<string, unknown> };
    }
  } catch {
    return { ok: false };
  }
  return { ok: false };
}
