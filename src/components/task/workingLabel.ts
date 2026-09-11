/** The line under the transcript while a run works: "Thinking…" while the
    live step reasons and none of its prose has arrived, whatever an earlier
    step left on screen; otherwise "Working…" until the run's first action
    row, and nothing once rows or prose are showing. */
export function workingLabel(state: {
  running: boolean;
  streaming: string;
  thinking: boolean;
  liveActionCount: number;
}): "Thinking…" | "Working…" | null {
  if (!state.running) return null;
  if (state.thinking) return "Thinking…";
  if (state.streaming || state.liveActionCount) return null;
  return "Working…";
}
