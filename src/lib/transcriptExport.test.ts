import { describe, expect, it } from "vitest";
import { unified } from "unified";
import remarkGfm from "remark-gfm";
import remarkParse from "remark-parse";
import type { CardFile, SessionEntry } from "@/ipc/types";
import { toItems } from "@/stores/taskStore";
import { transcriptMarkdown, type TranscriptHead } from "./transcriptExport";

const head: TranscriptHead = {
  title: "Budget review",
  created: "22 November 2026 at 09:15",
  exported: "23 November 2026 at 10:00",
  folders: ["/Users/someone/Work"],
};

const user = (id: string, content: string, queued = false): SessionEntry => ({
  t: "user",
  id,
  ts: 1,
  content,
  queued,
});

const result = (
  callId: string,
  name: string,
  status: "ok" | "error" | "denied" = "ok",
  value: unknown = {},
): SessionEntry => ({ t: "tool", ts: 0, call_id: callId, name, status, result: value });

const card = (file: string, earlier = false): CardFile => ({
  path: `/Users/someone/Work/${file}`,
  opens: true,
  kind: "Document",
  earlier,
});

const export_ = (
  entries: SessionEntry[],
  files: Record<string, CardFile[]> = {},
  labels: Record<string, string[]> = {},
  answered: Record<string, string> = {},
  h: TranscriptHead = head,
) => transcriptMarkdown(h, toItems(entries, answered, files, labels), files);

describe("transcriptMarkdown", () => {
  it("writes a turn as the screen shows it: reasoning, steps with outcomes, reply, and its file cards", () => {
    const entries: SessionEntry[] = [
      user("u1", "Tidy the budget and write a summary."),
      {
        t: "assistant",
        id: "a1",
        ts: 2,
        content: null,
        thinking: "Fix the totals first.\n\nThen summarise.",
        thinking_ms: 12_000,
        tool_calls: [
          { id: "c1", name: "read_document", arguments: { path: "budget.xlsx" } },
          { id: "c2", name: "edit_file", arguments: {} },
          { id: "c3", name: "delete_path", arguments: {} },
          { id: "c4", name: "read_file", arguments: {} },
        ],
        model: "qwen3.5:9b",
        interrupted: false,
      },
      {
        t: "approval_request",
        ts: 3,
        id: "r1",
        call_id: "c3",
        tool: "delete_path",
        summary: "Move old-draft.md to the Trash",
        risk: "delete",
      },
      result("c1", "read_document"),
      result("c2", "edit_file"),
      result("c3", "delete_path", "denied"),
      result("c4", "read_file", "error", { error: { type: "io_error", message: "x" } }),
      {
        t: "assistant",
        id: "a2",
        ts: 4,
        content: "I fixed the totals and wrote summary.docx.",
        model: "qwen3.5:9b",
        interrupted: false,
      },
    ];
    const text = export_(
      entries,
      { a2: [card("budget.xlsx"), card("summary.docx")] },
      { a1: ["Read budget.xlsx", "Edit budget.xlsx", "Delete old-draft.md", "Read notes.txt"] },
    );
    expect(text).toBe(
      [
        "# Budget review",
        "- Created: 22 November 2026 at 09:15\n- Exported: 23 November 2026 at 10:00\n- Working folders:\n  - /Users/someone/Work",
        "## You",
        "Tidy the budget and write a summary.",
        "## Reply · qwen3.5:9b",
        "**Thought for 12s**",
        "> Fix the totals first.\n>\n> Then summarise.",
        "- ✓ Read budget.xlsx\n- ✓ Edit budget.xlsx\n- ✗ Move old-draft.md to the Trash — not allowed\n- ✗ Read notes.txt — couldn't read or write the file",
        "I fixed the totals and wrote summary.docx.",
        "**Files changed**",
        "- budget.xlsx\n- summary.docx",
      ].join("\n\n") + "\n",
    );
  });

  it("leaves out what tools read and returned", () => {
    const text = export_(
      [
        user("u1", "Read it"),
        {
          t: "assistant",
          id: "a1",
          ts: 2,
          content: null,
          tool_calls: [{ id: "c1", name: "read_file", arguments: { path: "secret.txt" } }],
          model: "m",
          interrupted: false,
        },
        result("c1", "read_file", "ok", { content: "THE FILE'S OWN WORDS" }),
      ],
      {},
      { a1: ["Read secret.txt"] },
    );
    expect(text).toContain("- ✓ Read secret.txt");
    expect(text).not.toContain("THE FILE'S OWN WORDS");
  });

  it("marks a stopped reply, a cut-short reply, a step still waiting, and a queued message", () => {
    const text = export_(
      [
        user("u1", "Go"),
        { t: "assistant", id: "a1", ts: 2, content: "Half a", model: "m", interrupted: true },
        user("u2", "Again"),
        { t: "assistant", id: "a2", ts: 3, content: "Long", model: "m", interrupted: false, stop: "length" },
        user("u3", "Write it"),
        {
          t: "assistant",
          id: "a3",
          ts: 4,
          content: null,
          tool_calls: [{ id: "c1", name: "write_file", arguments: {} }],
          model: "m",
          interrupted: false,
        },
        user("u4", "Also this", true),
      ],
      {},
      { a3: ["Write report.md"] },
      { u1: "a1", u2: "a2", u3: "a3" },
    );
    expect(text).toContain("Half a\n\n*Stopped*");
    expect(text).toContain("Long\n\n*Cut short by the model’s length limit*");
    expect(text).toContain("- ○ Write report.md");
    expect(text).toContain("## You · queued\n\nAlso this");
  });

  it("names the turn that did not finish for files it changed", () => {
    const text = export_(
      [user("u1", "Go"), { t: "assistant", id: "a1", ts: 2, content: "Done", model: "m", interrupted: false }],
      { a1: [card("new.md"), card("half.md", true)] },
    );
    expect(text).toContain(
      "**Files changed**\n\n- new.md\n\n**Changed in an earlier turn that did not finish:**\n\n- half.md",
    );
  });

  it("puts a task's steps under one Reply heading until the next message", () => {
    const text = export_(
      [
        user("u1", "Go"),
        {
          t: "assistant",
          id: "a1",
          ts: 2,
          content: null,
          tool_calls: [{ id: "c1", name: "list_dir", arguments: {} }],
          model: "m",
          interrupted: false,
        },
        result("c1", "list_dir"),
        { t: "assistant", id: "a2", ts: 3, content: "Here it is", model: "m", interrupted: false },
      ],
      {},
      { a1: ["List the folder"] },
    );
    expect(text.match(/## Reply/g)).toHaveLength(1);
  });

  it("says where a branch came from, or that its source was deleted, and names the project", () => {
    expect(export_([], {}, {}, {}, { ...head, project: "Finance", branchedFrom: "Budget draft" })).toContain(
      "- Project: Finance\n- Working folders:\n  - /Users/someone/Work\n- Branched from Budget draft",
    );
    expect(export_([], {}, {}, {}, { ...head, branchedFrom: null })).toContain(
      "- Branched from a task that was deleted",
    );
  });

  it("writes only the heading and facts for a task with no messages", () => {
    expect(export_([], {}, {}, {}, { ...head, folders: [] })).toBe(
      "# Budget review\n\n- Created: 22 November 2026 at 09:15\n- Exported: 23 November 2026 at 10:00\n",
    );
  });

  it("writes each question under its row with the answer given, or that the questions were skipped", () => {
    const questions = {
      questions: [
        {
          question: "Who will read the summary?",
          header: "Reader",
          options: [
            { label: "The board", description: "Short" },
            { label: "The team", description: "Detailed" },
          ],
        },
        {
          question: "Anything to leave out?",
          header: "Leave out",
          options: [
            { label: "Nothing", description: "" },
            { label: "Forecasts", description: "" },
          ],
        },
      ],
    };
    const asking = (id: string): SessionEntry => ({
      t: "assistant",
      id,
      ts: 2,
      content: null,
      tool_calls: [{ id: "q", name: "ask_user", arguments: questions }],
      model: "m",
      interrupted: false,
    });
    const text = export_(
      [
        user("u1", "Summarise it"),
        asking("a1"),
        result("q", "ask_user", "ok", {
          answers: {
            "Who will read the summary?": "The board",
            "Anything to leave out?": "Staff costs, they're confidential",
          },
        }),
        user("u2", "Again"),
        asking("a2"),
        result("q", "ask_user", "ok", { skipped: true, note: "x" }),
      ],
      {},
      { a1: ["Ask you 2 questions"], a2: ["Ask you 2 questions"] },
    );
    expect(text).toContain(
      "- ✓ Ask you 2 questions\n  - Who will read the summary? — The board\n  - Anything to leave out? — Staff costs, they're confidential",
    );
    expect(text).toContain("- ✓ Ask you 2 questions\n  - You skipped these questions.");
  });
  describe("read back as a Markdown viewer reads it", () => {
    type Node = { type: string; value?: string; url?: string; depth?: number; children?: Node[] };
    const viewer = unified().use(remarkParse).use(remarkGfm);
    const read = (markdown: string) => viewer.parse(markdown) as unknown as Node;
    const all = (node: Node): Node[] => [node, ...(node.children ?? []).flatMap(all)];
    const words = (node: Node): string =>
      node.type === "text" || node.type === "inlineCode"
        ? (node.value ?? "")
        : node.type === "break"
          ? "\n"
          : (node.children ?? []).map(words).join("");
    const said = (id: string, content: string): Extract<SessionEntry, { t: "assistant" }> => ({
      t: "assistant",
      id,
      ts: 2,
      content,
      model: "m",
      interrupted: false,
    });

    it("keeps a reply stopped inside a code block from swallowing the rest of the file", () => {
      const doc = read(
        export_([
          user("u1", "Go"),
          { ...said("a1", "Here:\n\n```python\nprint(1)"), stop: "length" },
          user("u2", "Next"),
          said("a2", "Done"),
        ]),
      );
      const headings = all(doc).filter((n) => n.type === "heading").map(words);
      expect(headings).toEqual(["Budget review", "You", "Reply · m", "You", "Reply · m"]);
      expect(all(doc).filter((n) => n.type === "code").map((n) => n.value)).toEqual(["print(1)"]);
    });

    it("keeps a message exactly as typed, line by line", () => {
      const typed = "Rename to <client>_<date>.pdf\nthen list\n---\n1. first *and* [1]";
      const doc = read(export_([user("u1", typed), said("a1", "Ok")]));
      const blocks = (doc.children ?? []).map((n) => `${n.type}:${words(n)}`);
      expect(blocks).toContain(`paragraph:${typed}`);
      expect(all(doc).some((n) => n.type === "html" || n.type === "link")).toBe(false);
    });

    it("writes the reasoning's own Markdown inside the quote, code without escapes and HTML as text", () => {
      const thinking =
        "Plan:\n\n```html\n<title>x_y</title>\n  <p>*hi*</p>\n```\n\nThen use <b>bold</b> and q1_budget.";
      const markdown = export_([user("u1", "Go"), { ...said("a1", "Done"), thinking }]);
      expect(markdown).toContain(
        "> ```html\n> <title>x_y</title>\n>   <p>*hi*</p>\n> ```",
      );
      const doc = read(markdown);
      const quote = all(doc).find((n) => n.type === "blockquote");
      expect(words(quote ?? { type: "none" })).toContain("Then use <b>bold</b> and q1_budget.");
      expect(all(doc).some((n) => n.type === "html")).toBe(false);
    });

    it("keeps reasoning stopped inside a code block from swallowing the reply", () => {
      const doc = read(
        export_([
          user("u1", "Go"),
          { ...said("a1", "The answer is here."), thinking: "Draft:\n\n```js\nlet a = 1;" },
        ]),
      );
      const top = (doc.children ?? []).map((n) => `${n.type}:${words(n)}`);
      expect(top).toContain("paragraph:The answer is here.");
      expect(all(doc).filter((n) => n.type === "code").map((n) => n.value)).toEqual(["let a = 1;"]);
    });

    it("lists file names exactly as they are named", () => {
      const names = [
        "1. Intro.docx",
        "# notes.md",
        "- dash.md",
        "2024) report.md",
        "__init__.py",
        "my__file__.md",
        "R&D &copy; plan.md",
        "q1_budget_*final*.md",
        "~old~ copy.md",
      ];
      const doc = read(
        export_([user("u1", "Go"), said("a1", "Done")], { a1: names.map((name) => card(name)) }),
      );
      const listed = all(doc)
        .filter((n) => n.type === "listItem")
        .map(words)
        .slice(-names.length);
      expect(listed).toEqual(names);
    });

    it("writes a reply with links and code before names with underscores", () => {
      const markdown = export_(
        [
          user("u1", "Go"),
          said("a1", "See [the_site](https://example.com/a_b \"a_title\") and `x_y`."),
          user("u2", "More"),
          said("a2", "Done with q1_budget and _draft_."),
        ],
        { a2: [card("q1_budget.xlsx")] },
      );
      expect(markdown).toContain("- q1_budget.xlsx");
      expect(markdown).toContain("Done with q1_budget and *draft*.");
    });

    it("keeps an underscore beside an escaped character from starting italics", () => {
      const names = ["*_draft_*.md", "`_x_`.md", "~_x_~.md", "a_*b*_c.md"];
      const doc = read(
        export_([user("u1", "Go *_this_*"), said("a1", "Done")], {
          a1: names.map((name) => card(name)),
        }),
      );
      expect(all(doc).some((n) => n.type === "emphasis" || n.type === "delete")).toBe(false);
      const listed = all(doc)
        .filter((n) => n.type === "listItem")
        .map(words)
        .slice(-names.length);
      expect(listed).toEqual(names);
      expect((doc.children ?? []).map(words)).toContain("Go *_this_*");
    });

    it("writes images as links, so opening the file fetches nothing", () => {
      const markdown = export_([
        user("u1", "Go"),
        {
          ...said(
            "a1",
            "Chart: ![rates chart](https://tracker.example/p.gif) and ![][pic] and ![](https://x.example/y.png)\n\n[pic]: https://tracker.example/q.gif",
          ),
          thinking: "Saw ![t](https://tracker.example/t.gif)",
        },
      ]);
      const doc = read(markdown);
      expect(all(doc).some((n) => n.type === "image" || n.type === "imageReference")).toBe(false);
      const links = all(doc)
        .filter((n) => n.type === "link")
        .map((n) => `${words(n)} -> ${n.url}`);
      expect(links).toEqual([
        "t -> https://tracker.example/t.gif",
        "rates chart -> https://tracker.example/p.gif",
        "https://tracker.example/q.gif -> https://tracker.example/q.gif",
        "https://x.example/y.png -> https://x.example/y.png",
      ]);
    });

    it("keeps only web and in-page links as links, as the screen does", () => {
      const doc = read(
        export_([
          user("u1", "Go"),
          {
            ...said(
              "a1",
              "[open](file:///Applications/Calculator.app), [vault](obsidian://open?vault=x), [ref][r], [site](https://ok.example) and [top](#top)\n\n[r]: file:///etc/hosts",
            ),
            thinking: "[app](file:///Applications/Calculator.app)",
          },
        ]),
      );
      const links = all(doc).filter((n) => n.type === "link" || n.type === "linkReference");
      expect(links.map((n) => words(n))).toEqual(["site", "top"]);
      expect(all(doc).some((n) => n.type === "definition")).toBe(false);
      const text = (doc.children ?? []).map(words).join("\n");
      expect(text).toContain("open, vault, ref, site and top");
      expect(text).toContain("app");
    });

    it("keeps a typed web address readable in the raw file", () => {
      const markdown = export_([
        user("u1", "See https://example.com/a and HTTP://x.example, not shttp\\://y"),
        said("a1", "Done"),
      ]);
      expect(markdown).toContain("See https://example.com/a and HTTP://x.example");
      const doc = read(markdown);
      expect((doc.children ?? []).map(words)).toContain(
        "See https://example.com/a and HTTP://x.example, not shttp\\://y",
      );
    });

    it("keeps everyday names free of escapes in the raw file", () => {
      const markdown = export_([user("u1", "Go"), said("a1", "Done")], {
        a1: [card("q1_budget.xlsx"), card("new.md"), card("www.notes.md")],
      });
      expect(markdown).toContain("- q1_budget.xlsx\n- new.md\n- www\\.notes.md\n");
    });

    it("points each reply's citations at its own sources", () => {
      const doc = read(
        export_([
          user("u1", "Go"),
          said("a1", "Rates rose [1] and fell.[^1]\n\n[1]: https://first.example/a\n[^1]: First source."),
          user("u2", "More"),
          said("a2", "Prices rose [1].[^1]\n\n[1]: https://second.example/b\n[^1]: Second source."),
        ]),
      );
      const defs = all(doc).filter((n) => n.type === "definition").map((n) => n.url);
      expect(defs).toEqual(["https://first.example/a", "https://second.example/b"]);
      const notes = all(doc).filter((n) => n.type === "footnoteDefinition").map(words);
      expect(notes).toEqual(["First source.", "Second source."]);
      const refs = all(doc).filter((n) => n.type === "linkReference" || n.type === "footnoteReference");
      expect(
        new Set(refs.map((n) => `${n.type}:${(n as { identifier?: string }).identifier}`)).size,
      ).toBe(4);
    });

    it("keeps a reply's single line breaks, as the screen does", () => {
      const markdown = export_([user("u1", "Go"), said("a1", "Total: 5\nAverage: 3")]);
      expect(markdown).toContain("Total: 5\\\nAverage: 3");
    });

    it("sets a reply's headings below the file's own", () => {
      const doc = read(export_([user("u1", "Go"), said("a1", "# Summary\n\n## Detail\n\n###### Deep")]));
      const depths = all(doc)
        .filter((n) => n.type === "heading")
        .map((n) => `${n.depth}:${words(n)}`);
      expect(depths).toEqual(["1:Budget review", "2:You", "2:Reply · m", "3:Summary", "4:Detail", "6:Deep"]);
    });

    it("keeps step rows out of a reply's own list", () => {
      const doc = read(
        export_(
          [
            user("u1", "Go"),
            {
              t: "assistant",
              id: "a1",
              ts: 2,
              content: "Plan:\n\n- read the file\n- fix totals",
              tool_calls: [{ id: "c1", name: "read_file", arguments: {} }],
              model: "m",
              interrupted: false,
            },
            result("c1", "read_file"),
            {
              t: "assistant",
              id: "a2",
              ts: 3,
              content: null,
              tool_calls: [{ id: "c2", name: "edit_file", arguments: {} }],
              model: "m",
              interrupted: false,
            },
            result("c2", "edit_file"),
          ],
          {},
          { a2: ["Edit budget.xlsx"] },
        ),
      );
      const lists = all(doc)
        .filter((n) => n.type === "list")
        .map((n) => (n.children ?? []).map(words));
      expect(lists).toContainEqual(["read the file", "fix totals"]);
      expect(lists).toContainEqual(["✓ Edit budget.xlsx"]);
    });

    it("leaves out HTML in a reply, as the screen does", () => {
      const markdown = export_([
        user("u1", "Go"),
        said("a1", 'Summary <img src="https://tracker.example/p.gif"> done\n\n<details>hidden</details>\n\nAfter'),
      ]);
      expect(markdown).not.toContain("tracker.example");
      expect(markdown).not.toContain("<details>");
      expect(markdown).toContain("After");
    });
  });

  it("ends with the closing line when there is one", () => {
    expect(export_([], {}, {}, {}, { ...head, folders: [], closing: "The task was still working when this was exported." })).toMatch(
      /\*The task was still working when this was exported\.\*\n$/,
    );
  });
});
