import type { Thinking } from "@/ipc/types";

/** Every rung of the Thinking setting with the words the app uses for it,
    Model default first. */
export const THINKING_OPTIONS: readonly [Thinking, string][] = [
  ["default", "Model default"],
  ["off", "Off"],
  ["low", "Low"],
  ["medium", "Medium"],
  ["high", "High"],
  ["xhigh", "Extra high"],
];

export function thinkingName(value: Thinking): string {
  return THINKING_OPTIONS.find(([v]) => v === value)?.[1] ?? value;
}
