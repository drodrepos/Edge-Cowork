import type { ModelConfig } from "@/ipc/types";
import { thinkingName } from "@/lib/thinkingLevels";

export const NO_MODEL = "No model";

/** The composer's model chip: the model's name, with its Thinking level
    after a middle dot whenever the level is not the model's default. */
export function modelChipLabel(model: ModelConfig | null): string {
  if (!model) return NO_MODEL;
  if (model.thinking === "default") return model.label;
  return `${model.label} · ${thinkingName(model.thinking)}`;
}
