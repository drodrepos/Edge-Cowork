import type { SearchKind } from "@/ipc/types";

export const SEARCH_KIND_NAMES: Record<SearchKind, string> = {
  brave: "Brave",
  exa: "Exa",
  firecrawl: "Firecrawl",
  parallel: "Parallel",
  perplexity: "Perplexity",
  tavily: "Tavily",
};

export const SEARCH_KINDS = Object.keys(SEARCH_KIND_NAMES) as SearchKind[];

export function searchKindName(kind: SearchKind): string {
  return SEARCH_KIND_NAMES[kind];
}
