export interface DisclaimerPoint {
  lead: string;
  text: string;
}

export interface DisclaimerDoc {
  title: string;
  intro: string;
  points: DisclaimerPoint[];
}

export type Inline = { text: string } | { link: string; href: string };

const POINT = /^\*\*(.+?)\*\*\s+([\s\S]+)$/;
const LINK = /\[([^\]]+)\]\((https:\/\/[^)\s]+)\)/g;

export function parseDisclaimer(markdown: string): DisclaimerDoc {
  const [head, intro, ...rest] = markdown
    .trim()
    .split(/\n\s*\n/)
    .map((paragraph) => paragraph.replace(/\s*\n\s*/g, " ").trim());
  if (!head?.startsWith("# ") || !intro) {
    throw new Error("The disclaimer needs a title and an introduction.");
  }
  const points = rest.map((paragraph) => {
    const match = POINT.exec(paragraph);
    if (!match) throw new Error(`Not a disclaimer point: ${paragraph}`);
    return { lead: match[1], text: match[2] };
  });
  return { title: head.slice(2).trim(), intro, points };
}

export function inlineParts(text: string): Inline[] {
  const parts: Inline[] = [];
  let at = 0;
  for (const match of text.matchAll(LINK)) {
    if (match.index > at) parts.push({ text: text.slice(at, match.index) });
    parts.push({ link: match[1], href: match[2] });
    at = match.index + match[0].length;
  }
  if (at < text.length) parts.push({ text: text.slice(at) });
  return parts;
}
