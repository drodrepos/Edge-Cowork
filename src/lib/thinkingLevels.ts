import type { Thinking } from "@/ipc/types";

/** The words the app uses for each rung; a rung added to the setting
    must be named here before the code typechecks. */
export const THINKING_NAMES: Record<Thinking, string> = {
  default: "Model default",
  off: "Off",
  low: "Low",
  medium: "Medium",
  high: "High",
  xhigh: "Extra high",
};

/** Picker order, Model default first. */
export const THINKING_ORDER: readonly Thinking[] = [
  "default",
  "off",
  "low",
  "medium",
  "high",
  "xhigh",
];

export const THINKING_OPTIONS: readonly [Thinking, string][] =
  THINKING_ORDER.map((value) => [value, THINKING_NAMES[value]]);

export function thinkingName(value: Thinking): string {
  return THINKING_NAMES[value];
}
