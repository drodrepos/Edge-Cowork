export { THINKING_OPTIONS } from "@/lib/thinkingLevels";

/** Body fields the app sets itself; the adapter ignores them too. */
export const RESERVED_FIELDS = ["model", "messages", "stream", "tools"];

/** Names a key or token would travel under; the API key field is the
    only home for those, since it stores them in the keychain. */
export const CREDENTIAL_FIELDS = [
  "api_key",
  "apikey",
  "key",
  "token",
  "access_token",
  "auth",
  "authorization",
  "bearer",
  "secret",
  "password",
];

export type ExtraBody =
  | { ok: true; value: Record<string, unknown> | undefined }
  | { ok: false; reason: "invalid" }
  | { ok: false; reason: "reserved" | "credential"; key: string };

/** The extra-fields box: empty means none; anything else must be a JSON
    object that names neither an app-set field nor a credential. */
export function parseExtraBody(text: string): ExtraBody {
  const trimmed = text.trim();
  if (!trimmed) return { ok: true, value: undefined };
  let value: unknown;
  try {
    value = JSON.parse(trimmed);
  } catch {
    return { ok: false, reason: "invalid" };
  }
  if (!value || typeof value !== "object" || Array.isArray(value)) {
    return { ok: false, reason: "invalid" };
  }
  for (const key of Object.keys(value)) {
    if (RESERVED_FIELDS.includes(key))
      return { ok: false, reason: "reserved", key };
    if (CREDENTIAL_FIELDS.includes(key.toLowerCase())) {
      return { ok: false, reason: "credential", key };
    }
  }
  return { ok: true, value: value as Record<string, unknown> };
}

/** What the box shows for a saved config. */
export function extraBodyText(
  extra: Record<string, unknown> | undefined,
): string {
  return extra ? JSON.stringify(extra, null, 2) : "";
}
