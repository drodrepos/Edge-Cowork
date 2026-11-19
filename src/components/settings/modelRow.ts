import type { ModelConfig } from "@/ipc/types";
import { canChoose } from "@/components/task/modelChipLabel";

/** What a row in Your models shows: the Active marker; "This task" on the
    open task's model when it is not the Active one; and Select whenever
    choosing it would change something — the Active model, or the model of
    the task open behind Settings. */
export function modelRow(
  config: ModelConfig,
  activeId: string | null,
  openTask: { modelId: string | null } | null,
): { active: boolean; thisTask: boolean; select: boolean } {
  const active = config.id === activeId;
  const inOpenTask = openTask !== null && openTask.modelId === config.id;
  return {
    active,
    thisTask: inOpenTask && !active,
    select:
      canChoose(config) &&
      !(active && (openTask === null || inOpenTask)),
  };
}
