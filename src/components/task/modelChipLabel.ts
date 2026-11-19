import type { ModelConfig } from "@/ipc/types";
import { thinkingName } from "@/lib/thinkingLevels";

export const NO_MODEL = "Choose a model";
export const CANNOT_USE_TOOLS = "Can't use the app's tools";

/** The composer's model chip: the model's name, with its Thinking level
    after a middle dot whenever the level is not the model's default. */
export function modelChipLabel(model: ModelConfig | null): string {
  if (!model) return NO_MODEL;
  if (model.thinking === "default") return model.label;
  return `${model.label} · ${thinkingName(model.thinking)}`;
}

export interface ModelMenuItem {
  id: string;
  label: string;
  chosen: boolean;
  /** Why the model cannot be chosen; null when it can. */
  refusal: string | null;
}

/** Whether a model can be chosen for a task or as Active: every model
    but one whose server refused the app's tools, the engine's one reason
    to refuse a choice (`check_choice`). */
export function canChoose(model: ModelConfig): boolean {
  return model.tool_use !== "unsupported";
}

/** Every model in Your models, in Settings' order. */
export function modelMenuItems(
  models: ModelConfig[],
  chosenId: string | null,
): ModelMenuItem[] {
  return models.map((m) => ({
    id: m.id,
    label: m.label,
    chosen: m.id === chosenId,
    refusal: canChoose(m) ? null : CANNOT_USE_TOOLS,
  }));
}
