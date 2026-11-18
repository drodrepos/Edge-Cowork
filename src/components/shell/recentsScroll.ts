export interface RowPlace {
  id: string | null;
  index: number;
}

export function shouldReveal(prev: RowPlace, next: RowPlace): boolean {
  if (next.id === null || next.index < 0) return false;
  return prev.id !== next.id || prev.index < 0 || next.index < prev.index;
}
