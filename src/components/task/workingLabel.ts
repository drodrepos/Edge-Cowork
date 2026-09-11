/** The line under the transcript while a run works and nothing streams:
    "Thinking…" while the live step reasons, even under this run's action
    rows; "Working…" only before any row has appeared. */
export function workingLabel(state: {
  running: boolean;
  streaming: string;
  thinking: boolean;
  liveActionCount: number;
}): "Thinking…" | "Working…" | null {
  if (!state.running || state.streaming) return null;
  if (state.thinking) return "Thinking…";
  return state.liveActionCount ? null : "Working…";
}
