import * as Menu from "@radix-ui/react-dropdown-menu";
import { Check, Cloud, Monitor } from "lucide-react";
import { taskModel, useAppStore } from "@/stores/appStore";
import { Icon } from "@/components/ui/primitives";
import { modelChipLabel, modelMenuItems } from "./modelChipLabel";

export function ModelChip({
  sessionId,
  onManageModels,
}: {
  sessionId: string;
  onManageModels: () => void;
}) {
  const session = useAppStore((s) =>
    s.sessions.find((meta) => meta.id === sessionId),
  );
  const settings = useAppStore((s) => s.settings);
  const chooseModel = useAppStore((s) => s.chooseModel);
  const setError = useAppStore((s) => s.setError);

  if (!session || !settings) return null;
  const model = taskModel(settings, session);
  const label = modelChipLabel(model);
  const items = modelMenuItems(settings.model_configs, model?.id ?? null);

  return (
    <Menu.Root>
      <Menu.Trigger asChild>
        <button
          className="ec-composer__chip ec-composer__chip--model"
          title={model ? `Model: ${label}` : label}
        >
          {model?.kind === "cloud" ? (
            <Icon as={Cloud} size={14} />
          ) : (
            <Icon as={Monitor} size={14} />
          )}
          <span className="ec-composer__chip-label ec-composer__chip-label--model">
            {label}
          </span>
        </button>
      </Menu.Trigger>
      <Menu.Portal>
        <Menu.Content className="ec-menu" align="start" sideOffset={4}>
          {items.map((item) => (
            <Menu.Item
              key={item.id}
              className="ec-menu__item"
              disabled={item.refusal !== null}
              onSelect={() => {
                if (item.chosen && item.id === settings.active_model_id) return;
                chooseModel(item.id, sessionId).catch((e) =>
                  setError(String(e)),
                );
              }}
            >
              <span className="ec-menu__grow ec-menu__stack">
                <span>{item.label}</span>
                {item.refusal ? (
                  <span className="ec-menu__sub">{item.refusal}</span>
                ) : null}
              </span>
              {item.chosen ? <Icon as={Check} size={13} /> : null}
            </Menu.Item>
          ))}
          {items.length ? <Menu.Separator className="ec-menu__separator" /> : null}
          <Menu.Item className="ec-menu__item" onSelect={onManageModels}>
            Manage models…
          </Menu.Item>
        </Menu.Content>
      </Menu.Portal>
    </Menu.Root>
  );
}
