/**
 * The composer's supervision chip: how much the agent asks before acting.
 * Two modes only, in plain language — switchable mid-task, and the choice
 * carries over as the default for the next task.
 */

import * as Menu from "@radix-ui/react-dropdown-menu";
import { Check, ShieldCheck } from "lucide-react";
import type { PermissionMode } from "@/ipc/types";
import { useAppStore } from "@/stores/appStore";
import { Icon } from "@/components/ui/primitives";

const MODES: { value: PermissionMode; label: string; sub: string }[] = [
  {
    value: "ask_every_time",
    label: "Ask every time",
    sub: "Every action shows you a card first.",
  },
  {
    value: "ask_to_make_changes",
    label: "Ask to make changes",
    sub: "Reading is automatic; changes and commands still ask.",
  },
];

export function PermissionModeChip({ sessionId }: { sessionId: string }) {
  const session = useAppStore((s) =>
    s.sessions.find((meta) => meta.id === sessionId),
  );
  const setPermissionMode = useAppStore((s) => s.setPermissionMode);
  const setError = useAppStore((s) => s.setError);

  // No session, no chip: a hardcoded fallback here would be a second,
  // independent statement of the backend's default — and a wrong label on
  // a permission control misstates what the gate will actually do.
  if (!session) return null;
  const current = session.permission_mode;
  const label = MODES.find((m) => m.value === current)?.label ?? current;

  return (
    <Menu.Root>
      <Menu.Trigger asChild>
        <button
          className="ec-composer__chip ec-composer__chip--mode"
          title={`Approvals: ${label}`}
        >
          <Icon as={ShieldCheck} size={14} />
          <span className="ec-composer__chip-label">{label}</span>
        </button>
      </Menu.Trigger>
      <Menu.Portal>
        <Menu.Content className="ec-menu" align="start" sideOffset={4}>
          {MODES.map((mode) => (
            <Menu.Item
              key={mode.value}
              className="ec-menu__item"
              onSelect={() => {
                if (mode.value === current) return;
                setPermissionMode(sessionId, mode.value).catch((e) =>
                  setError(String(e)),
                );
              }}
            >
              <span className="ec-menu__stack ec-menu__grow">
                <span>{mode.label}</span>
                <span className="ec-menu__sub">{mode.sub}</span>
              </span>
              {mode.value === current ? (
                <Icon as={Check} size={13} />
              ) : null}
            </Menu.Item>
          ))}
        </Menu.Content>
      </Menu.Portal>
    </Menu.Root>
  );
}
