import type { ModelConfig, SearchProviderConfig } from "@/ipc/types";
import { searchKindName } from "@/lib/searchKinds";

export const SEARCH_OFF = "Search off";
export const SEARCH_INCLUDED = "Search · included with model";
export const SEARCH_INCLUDED_NOTE =
  "This model searches the web on its own, so no separate selection applies.";

export type SearchChipState =
  | { mode: "locked"; label: string; note: string }
  | {
      mode: "menu";
      label: string;
      selectedId: string | null;
      storedId: string | null;
      providers: { id: string; name: string }[];
    };

export function searchChipState(input: {
  model: ModelConfig | null;
  providers: SearchProviderConfig[];
  selectedId: string | null;
}): SearchChipState {
  if (input.model?.searches_web) {
    return {
      mode: "locked",
      label: SEARCH_INCLUDED,
      note: SEARCH_INCLUDED_NOTE,
    };
  }
  const providers = input.providers.map((p) => ({
    id: p.id,
    name: searchKindName(p.kind),
  }));
  const selected = providers.find((p) => p.id === input.selectedId) ?? null;
  return {
    mode: "menu",
    label: selected ? selected.name : SEARCH_OFF,
    selectedId: selected ? selected.id : null,
    storedId: input.selectedId,
    providers,
  };
}
