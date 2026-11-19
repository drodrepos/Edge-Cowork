import * as Menu from "@radix-ui/react-dropdown-menu";
import { Check, Globe, Lock } from "lucide-react";
import { taskModel, useAppStore } from "@/stores/appStore";
import { searchChipState } from "./searchChipState";
import { Icon } from "@/components/ui/primitives";

export function SearchChip({
  sessionId,
  onManageSearch,
}: {
  sessionId: string;
  onManageSearch: () => void;
}) {
  const session = useAppStore((s) =>
    s.sessions.find((meta) => meta.id === sessionId),
  );
  const settings = useAppStore((s) => s.settings);
  const setSearchProvider = useAppStore((s) => s.setSearchProvider);
  const setError = useAppStore((s) => s.setError);

  if (!session || !settings) return null;
  const state = searchChipState({
    model: taskModel(settings, session),
    providers: settings.search_providers,
    selectedId: session.search_provider_id ?? null,
  });

  const select = (providerId: string | null) => {
    if (state.mode === "menu" && providerId === state.storedId) return;
    setSearchProvider(sessionId, providerId).catch((e) => setError(String(e)));
  };

  return (
    <Menu.Root>
      <Menu.Trigger asChild>
        <button
          className={`ec-composer__chip ec-composer__chip--web${
            state.mode === "menu" && state.selectedId === null ? " is-off" : ""
          }`}
          title={`Web search: ${
            state.mode === "locked"
              ? "Included with model"
              : state.selectedId === null
                ? "Off"
                : state.label
          }`}
        >
          {state.mode === "locked" ? (
            <Icon as={Lock} size={14} />
          ) : (
            <Icon as={Globe} size={14} />
          )}
          <span className="ec-composer__chip-label">{state.label}</span>
        </button>
      </Menu.Trigger>
      <Menu.Portal>
        <Menu.Content className="ec-menu" align="start" sideOffset={4}>
          {state.mode === "locked" ? (
            <Menu.Label className="ec-menu__note">{state.note}</Menu.Label>
          ) : (
            <>
              <Menu.Item
                className="ec-menu__item"
                onSelect={() => select(null)}
              >
                <span className="ec-menu__grow">Off</span>
                {state.selectedId === null ? (
                  <Icon as={Check} size={13} />
                ) : null}
              </Menu.Item>
              {state.providers.map((provider) => (
                <Menu.Item
                  key={provider.id}
                  className="ec-menu__item"
                  onSelect={() => select(provider.id)}
                >
                  <span className="ec-menu__grow">{provider.name}</span>
                  {state.selectedId === provider.id ? (
                    <Icon as={Check} size={13} />
                  ) : null}
                </Menu.Item>
              ))}
              <Menu.Separator className="ec-menu__separator" />
              <Menu.Item className="ec-menu__item" onSelect={onManageSearch}>
                Manage search…
              </Menu.Item>
            </>
          )}
        </Menu.Content>
      </Menu.Portal>
    </Menu.Root>
  );
}
