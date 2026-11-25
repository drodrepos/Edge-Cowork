export interface Visit {
  doc: number;
  top: number;
}

export interface Trail {
  visits: Visit[];
  at: number;
}

export function startTrail(doc = 0): Trail {
  return { visits: [{ doc, top: 0 }], at: 0 };
}

/** Opening `doc` from the list or a link, leaving the current one at
    scroll position `top`. Anything ahead of the current visit is dropped. */
export function visit(trail: Trail, doc: number, top: number): Trail {
  if (trail.visits[trail.at].doc === doc) return trail;
  return {
    visits: [
      ...trail.visits.slice(0, trail.at),
      { ...trail.visits[trail.at], top },
      { doc, top: 0 },
    ],
    at: trail.at + 1,
  };
}

/** Back (-1) or Forward (1), leaving the current visit at `top`. */
export function step(trail: Trail, by: -1 | 1, top: number): Trail {
  const at = trail.at + by;
  if (at < 0 || at >= trail.visits.length) return trail;
  return {
    visits: trail.visits.map((v, i) => (i === trail.at ? { ...v, top } : v)),
    at,
  };
}

export type LinkKind = { doc: number } | "web" | "plain";

/** What a link in a doc does: open another doc here, open a web page in
    the browser, or nothing. An address written out as an example, whose
    text is the address itself, is not a link. */
export function linkKind(href: string, text: unknown, files: string[]): LinkKind {
  const doc = files.indexOf(href);
  if (doc >= 0) return { doc };
  if (/^https?:/i.test(href) && text !== href) return "web";
  return "plain";
}
