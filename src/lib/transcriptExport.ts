import { unified } from "unified";
import remarkBreaks from "remark-breaks";
import remarkGfm from "remark-gfm";
import remarkParse from "remark-parse";
import remarkStringify, { type Options } from "remark-stringify";
import type { CardFile } from "@/ipc/types";
import type { TranscriptItem } from "@/stores/taskStore";
import { EARLIER_TURN } from "@/lib/fileCards";
import { changedLabel } from "@/lib/railState";
import { formatDuration } from "@/lib/formatDuration";

export interface TranscriptHead {
  title: string;
  created: string;
  exported: string;
  project?: string;
  folders: readonly string[];
  /** Absent for a task that is not a branch; null when the task it was
      cut from has been deleted. */
  branchedFrom?: string | null;
  /** A last line for what the log cannot show: a run still working, or
      the error on screen. */
  closing?: string;
}

const reader = unified().use(remarkParse).use(remarkGfm).use(remarkBreaks);
type TextHandler = NonNullable<NonNullable<Options["handlers"]>["text"]>;

/** The writer's own escaping, then escapes taken back that only cost
    readability: an underscore between letters or digits cannot start
    emphasis, a dot after "w" starts a web address only after "www", and a
    typed http or https address reads as typed. */
const text_: TextHandler = (node, _parent, state, info) =>
  state
    .safe(node.value, info)
    .replace(/(?<=[A-Za-z0-9])\\_(?=[A-Za-z0-9])/g, "_")
    .replace(/(?<=(?:^|[^A-Za-z0-9])https?)\\:(?=\/\/)/gi, ":")
    .replace(/(?<=[Ww])\\\.(?=[-.\w])/g, (escaped, at: number, all: string) =>
      /(?:^|[^A-Za-z0-9])www$/i.test(all.slice(0, at)) ? escaped : ".",
    );

const writer = unified().use(remarkGfm).use(remarkStringify, {
  handlers: { text: text_ },
  bullet: "-",
  bulletOther: "*",
  emphasis: "*",
  strong: "*",
  fences: true,
  rule: "-",
  listItemIndent: "one",
});

type Root = ReturnType<typeof reader.parse>;
type List = Extract<Root["children"][number], { type: "list" }>;
type ListItem = List["children"][number];
type Block = ListItem["children"][number];
type Inline = Extract<Block, { type: "paragraph" }>["children"][number];
type Action = NonNullable<TranscriptItem["actions"]>[number];

const text = (value: string): Inline => ({ type: "text", value });
const paragraph = (...children: Inline[]): Block => ({ type: "paragraph", children });
const strong = (value: string): Block => paragraph({ type: "strong", children: [text(value)] });
const emphasis = (value: string): Block =>
  paragraph({ type: "emphasis", children: [text(value)] });
const heading = (depth: 1 | 2, value: string): Block => ({
  type: "heading",
  depth,
  children: [text(value)],
});
const item = (...children: Block[]): ListItem => ({ type: "listItem", spread: false, children });
const list = (items: ListItem[]): Block => ({
  type: "list",
  ordered: false,
  spread: false,
  children: items,
});
const line = (value: string, ...nested: Block[]): ListItem =>
  item(paragraph(text(value)), ...nested);

/** Text the screen shows as typed: every character literal, every line
    break kept. */
function plain(value: string): Block[] {
  return value
    .trim()
    .split(/\n\s*\n/)
    .map((block) =>
      paragraph(
        ...block
          .split("\n")
          .flatMap((row, i): Inline[] => (i ? [{ type: "break" }, text(row)] : [text(row)])),
      ),
    );
}

type Node = {
  type: string;
  value?: string;
  url?: string;
  alt?: string;
  children?: Node[];
  depth?: number;
  identifier?: string;
  label?: string;
};

const LABELLED = new Set([
  "definition",
  "linkReference",
  "imageReference",
  "footnoteDefinition",
  "footnoteReference",
]);

const opensSafely = (url: string | undefined) => !!url && (/^https?:/i.test(url) || url.startsWith("#"));

/** Markdown read as the screen reads a reply, shaped to sit inside the
    file: headings below the file's own, and link and footnote labels its
    own. As on screen, nothing loads when the file opens: an image becomes
    a link to its address. Only web and in-page links stay links; any
    other is its text. A reply's HTML is left out, as the screen leaves it
    out; the reasoning's is kept as visible text, as the screen shows it. */
function markdown(source: string, labels: string, html: "drop" | "show"): Block[] {
  const tree = reader.runSync(reader.parse(source)) as Root;
  const defined = new Map<string, string>();
  const collect = (node: Node) => {
    if (node.type === "definition" && node.identifier !== undefined) {
      defined.set(node.identifier, node.url ?? "");
    }
    node.children?.forEach(collect);
  };
  collect(tree as unknown as Node);

  const textOf = (value: string): Node => ({ type: "text", value });
  const reshape = (child: Node, parent: Node): Node[] => {
    const url =
      child.type === "linkReference" || child.type === "imageReference"
        ? defined.get(child.identifier ?? "")
        : child.url;
    switch (child.type) {
      case "html":
        if (html === "drop") return [];
        return parent.type === "root" || parent.type === "blockquote" || parent.type === "listItem"
          ? [{ type: "paragraph", children: [textOf(child.value ?? "")] }]
          : [textOf(child.value ?? "")];
      case "image":
      case "imageReference": {
        const label = child.alt || url || "";
        return /^https?:/i.test(url ?? "")
          ? [{ type: "link", url, children: [textOf(label)] }]
          : label
            ? [textOf(label)]
            : [];
      }
      case "link":
      case "linkReference":
        return opensSafely(url) ? [child] : (child.children ?? []);
      case "definition":
        return opensSafely(url) ? [child] : [];
      default:
        return [child];
    }
  };
  const shape = (node: Node) => {
    if (node.type === "heading" && node.depth) node.depth = Math.min(6, node.depth + 2);
    if (LABELLED.has(node.type) && node.identifier !== undefined) {
      node.label = `${labels}-${node.label ?? node.identifier}`;
      node.identifier = `${labels}-${node.identifier}`;
    }
    if (!node.children) return;
    node.children = node.children.flatMap((child) => reshape(child, node));
    node.children.forEach(shape);
  };
  shape(tree as unknown as Node);
  return tree.children as Block[];
}

function actionItem(action: Action): ListItem {
  const label = action.summary;
  switch (action.status) {
    case "ok": {
      const answers = action.skipped
        ? [line("You skipped these questions.")]
        : (action.answers ?? []).map(({ question, answer }) => line(`${question} — ${answer}`));
      return line(`✓ ${label}`, ...(answers.length ? [list(answers)] : []));
    }
    case "denied":
      return line(`✗ ${label} — not allowed`);
    case "error":
      return line(`✗ ${label} — ${action.note ?? "failed"}`);
    default:
      return line(`○ ${label}`);
  }
}

function fileBlocks(files: readonly CardFile[], folders: readonly string[]): Block[] {
  const names = (part: readonly CardFile[]) =>
    list(part.map((file) => line(changedLabel(folders, file.path))));
  const own = files.filter((file) => !file.earlier);
  const earlier = files.filter((file) => file.earlier);
  return [
    ...(own.length ? [strong("Files changed"), names(own)] : []),
    ...(earlier.length ? [strong(EARLIER_TURN), names(earlier)] : []),
  ];
}

function stepBlocks(
  step: TranscriptItem,
  n: number,
  files: readonly CardFile[],
  folders: readonly string[],
): Block[] {
  const blocks: Block[] = [];
  if (step.thinking?.trim()) {
    blocks.push(
      strong(
        step.thinkingMs === undefined
          ? "Thoughts"
          : `Thought for ${formatDuration(step.thinkingMs)}`,
      ),
      { type: "blockquote", children: markdown(step.thinking, `t${n}`, "show") },
    );
  }
  if (step.actions?.length) blocks.push(list(step.actions.map(actionItem)));
  if (step.text.trim()) blocks.push(...markdown(step.text, `r${n}`, "drop"));
  if (step.interrupted) blocks.push(emphasis("Stopped"));
  if (step.cutShort) blocks.push(emphasis("Cut short by the model’s length limit"));
  blocks.push(...fileBlocks(files, folders));
  return blocks;
}

/** A task as Markdown, built from the same items and file cards the
    screen draws. */
export function transcriptMarkdown(
  head: TranscriptHead,
  items: readonly TranscriptItem[],
  files: Readonly<Record<string, CardFile[]>>,
): string {
  const facts = [line(`Created: ${head.created}`), line(`Exported: ${head.exported}`)];
  if (head.project) facts.push(line(`Project: ${head.project}`));
  if (head.folders.length) {
    facts.push(line("Working folders:", list(head.folders.map((folder) => line(folder)))));
  }
  if (head.branchedFrom !== undefined) {
    facts.push(
      line(
        head.branchedFrom === null
          ? "Branched from a task that was deleted"
          : `Branched from ${head.branchedFrom}`,
      ),
    );
  }
  const blocks: Block[] = [heading(1, head.title), list(facts)];

  let index = 0;
  let replies = 0;
  while (index < items.length) {
    const entry = items[index];
    if (entry.kind === "user") {
      blocks.push(heading(2, entry.pending ? "You · queued" : "You"));
      if (entry.text.trim()) blocks.push(...plain(entry.text));
      index += 1;
      continue;
    }
    const run: TranscriptItem[] = [];
    while (index < items.length && items[index].kind === "assistant") {
      run.push(items[index]);
      index += 1;
    }
    const models = [...new Set(run.flatMap((step) => (step.model ? [step.model] : [])))];
    blocks.push(heading(2, models.length ? `Reply · ${models.join(", ")}` : "Reply"));
    for (const step of run) {
      replies += 1;
      blocks.push(...stepBlocks(step, replies, files[step.key] ?? [], head.folders));
    }
  }
  if (head.closing) blocks.push(emphasis(head.closing));

  return writer.stringify({ type: "root", children: blocks });
}
