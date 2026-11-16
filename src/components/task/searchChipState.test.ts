import { describe, expect, it } from "vitest";
import type { ModelConfig, SearchProviderConfig } from "@/ipc/types";
import {
  SEARCH_INCLUDED,
  SEARCH_INCLUDED_NOTE,
  SEARCH_OFF,
  searchChipState,
} from "./searchChipState";

const model = (searches_web: boolean): ModelConfig => ({
  id: "m1",
  label: "M",
  kind: "cloud",
  base_url: "https://api.example.com/v1",
  model: "m",
  has_api_key: false,
  temperature: 0.7,
  thinking: "default",
  searches_web,
  tool_use: "not_checked",
});

const providers: SearchProviderConfig[] = [
  { id: "sp-exa", kind: "exa" },
  { id: "sp-brave", kind: "brave" },
];

describe("searchChipState", () => {
  it("locks with the included-with-model line when the model searches on its own", () => {
    const state = searchChipState({
      model: model(true),
      providers,
      selectedId: "sp-exa",
    });
    expect(state).toEqual({
      mode: "locked",
      label: SEARCH_INCLUDED,
      note: SEARCH_INCLUDED_NOTE,
    });
  });

  it("names the selected provider and lists every configured one in settings order", () => {
    const state = searchChipState({
      model: model(false),
      providers,
      selectedId: "sp-brave",
    });
    expect(state).toEqual({
      mode: "menu",
      label: "Brave",
      selectedId: "sp-brave",
      storedId: "sp-brave",
      providers: [
        { id: "sp-exa", name: "Exa" },
        { id: "sp-brave", name: "Brave" },
      ],
    });
  });

  it("reads no selection, a stale selection, and no model as Search off", () => {
    for (const input of [
      { model: model(false), providers, selectedId: null },
      { model: model(false), providers, selectedId: "sp-gone" },
      { model: null, providers, selectedId: "sp-gone" },
    ]) {
      const state = searchChipState(input);
      expect(state.mode).toBe("menu");
      expect(state.label).toBe(SEARCH_OFF);
      if (state.mode === "menu") {
        expect(state.selectedId).toBeNull();
        expect(state.storedId).toBe(input.selectedId);
      }
    }
  });

  it("keeps the stored id apart from the resolved one so a stale id can still be cleared", () => {
    const state = searchChipState({
      model: model(false),
      providers,
      selectedId: "sp-gone",
    });
    expect(state.mode).toBe("menu");
    if (state.mode === "menu") {
      expect(state.selectedId).toBeNull();
      expect(state.storedId).toBe("sp-gone");
    }
  });

  it("offers a menu with no providers rather than locking when none are configured", () => {
    const state = searchChipState({
      model: model(false),
      providers: [],
      selectedId: null,
    });
    expect(state).toEqual({
      mode: "menu",
      label: SEARCH_OFF,
      selectedId: null,
      storedId: null,
      providers: [],
    });
  });
});
