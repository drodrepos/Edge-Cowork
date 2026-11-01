import { describe, expect, it } from "vitest";
import {
  confinementLine,
  defaultFocus,
  describeTrashItem,
  pauseLine,
  reasonLine,
  shouldTakeFocus,
} from "./approvalCard";
import type { TrashItem } from "@/ipc/types";

describe("defaultFocus", () => {
  it("puts Enter on Allow for an ordinary card", () => {
    expect(defaultFocus({ destructive: false })).toBe("allow");
  });

  it("puts Enter on Don't allow for destructive, escalation and backup-error cards", () => {
    expect(defaultFocus({ destructive: true })).toBe("deny");
    expect(
      defaultFocus({ destructive: false, escalation: "needs network" }),
    ).toBe("deny");
    expect(defaultFocus({ destructive: false, backupError: "disk full" })).toBe(
      "deny",
    );
  });

  it("treats the blast-radius pause as an ordinary card", () => {
    // The pause card asks "keep approving?" — Allow is its natural default,
    // exactly as before; only the three refuse-by-default shapes move it.
    expect(
      defaultFocus({
        destructive: false,
        escalation: undefined,
        backupError: undefined,
      }),
    ).toBe("allow");
  });
});

describe("shouldTakeFocus", () => {
  // Duck-typed: the rule reads tagName/value/isContentEditable, so it can
  // be tested without a DOM and applied to whatever the browser hands back.
  const el = (over: {
    tagName: string;
    value?: string;
    isContentEditable?: boolean;
  }) => over as unknown as Element;

  it("takes focus when nothing, or a non-text control, holds it", () => {
    expect(shouldTakeFocus(null)).toBe(true);
    expect(shouldTakeFocus(el({ tagName: "BODY" }))).toBe(true);
    expect(shouldTakeFocus(el({ tagName: "BUTTON" }))).toBe(true);
  });

  it("takes focus from an empty text field — the send-then-card path", () => {
    expect(shouldTakeFocus(el({ tagName: "TEXTAREA", value: "" }))).toBe(true);
    expect(shouldTakeFocus(el({ tagName: "INPUT", value: "" }))).toBe(true);
  });

  it("leaves a text field someone is writing in alone", () => {
    expect(shouldTakeFocus(el({ tagName: "TEXTAREA", value: "draft" }))).toBe(
      false,
    );
    expect(shouldTakeFocus(el({ tagName: "INPUT", value: "q" }))).toBe(false);
    expect(
      shouldTakeFocus(el({ tagName: "DIV", isContentEditable: true })),
    ).toBe(false);
  });
});

describe("describeTrashItem", () => {
  const item = (over: Partial<TrashItem>): TrashItem => ({
    path: "/g/x",
    kind: "file",
    ...over,
  });

  it("sizes a file", () => {
    expect(describeTrashItem(item({ bytes: 10 }))).toBe("file · 10 B");
    expect(describeTrashItem(item({ bytes: 12_288 }))).toBe("file · 12 KB");
    expect(describeTrashItem(item({ bytes: undefined }))).toBe("file");
  });

  it("counts a folder and sizes its files", () => {
    expect(
      describeTrashItem(item({ kind: "folder", items: 38, bytes: 1_258_291 })),
    ).toBe("folder · 38 items · 1.2 MB");
    expect(
      describeTrashItem(item({ kind: "folder", items: 1, bytes: 5 })),
    ).toBe("folder · 1 item · 5 B");
    expect(
      describeTrashItem(item({ kind: "folder", items: 0, bytes: 0 })),
    ).toBe("folder · empty");
    expect(describeTrashItem(item({ kind: "folder", items: 4 }))).toBe(
      "folder · 4 items",
    );
  });

  it("says a folder it could not list is unknown, not empty", () => {
    expect(describeTrashItem(item({ kind: "folder" }))).toBe(
      "folder · contents couldn't be read",
    );
  });

  it("reads a capped walk as a floor and drops the byte figure", () => {
    expect(
      describeTrashItem(
        item({ kind: "folder", items: 1000, bytes: 99_999_999, capped: true }),
      ),
    ).toBe("folder · 1,000+ items");
  });

  it("labels a path that goes with another row, so rows match the title", () => {
    expect(describeTrashItem(item({ kind: "repeat" }))).toBe(
      "same entry as one above",
    );
    expect(describeTrashItem(item({ kind: "nested" }))).toBe(
      "inside a folder above · moves with it",
    );
  });

  it("names links, missing and outside entries plainly", () => {
    expect(describeTrashItem(item({ kind: "link" }))).toBe(
      "link · target stays",
    );
    expect(describeTrashItem(item({ kind: "missing" }))).toBe("not found");
    expect(describeTrashItem(item({ kind: "outside" }))).toBe(
      "outside the working folders",
    );
  });
});

describe("confinementLine", () => {
  // The line is printed only because Seatbelt makes it true; the copy
  // clause names the shell's real safety net — a command's removals are
  // not trashed, the folder copy taken before it is what restores them.
  it("names the folders and the copy taken before the command", () => {
    expect(confinementLine(["/Users/me/Reports"], true)).toBe(
      "Runs offline, reading and changing files only in Reports. A copy of Reports was saved first; it can be restored from Show file backups.",
    );
    expect(confinementLine(["/a/Reports", "/b/Drafts"], true)).toBe(
      "Runs offline, reading and changing files only in Reports, Drafts. A copy of each was saved first; they can be restored from Show file backups.",
    );
  });

  it("drops the copy clause when the clone failed, and the folder clause with no folders", () => {
    // A failed clone shows the proceed-without-backup override instead;
    // the line must not claim a copy that does not exist.
    expect(confinementLine(["/a/Reports"], false)).toBe(
      "Runs offline, reading and changing files only in Reports.",
    );
    expect(confinementLine([], true)).toBe("Runs offline.");
  });
});

describe("the model's sentence on a card", () => {
  it("is read from the call's arguments", () => {
    expect(
      reasonLine({ command: "wc -w a.md", reason: "Checking the word count" }),
    ).toBe("Checking the word count");
  });

  it("is absent when the model gave none, or an empty one", () => {
    for (const args of [
      {},
      null,
      undefined,
      "text",
      { reason: "" },
      { reason: "   " },
      { reason: 7 },
    ]) {
      expect(reasonLine(args)).toBeNull();
    }
  });

  it("stays one line however it was written", () => {
    expect(reasonLine({ reason: "  Two\n\nlines\there " })).toBe(
      "Two lines here",
    );
  });

  it("is kept to a length, so it cannot crowd out the rest of the card", () => {
    const line = reasonLine({ reason: "x".repeat(500) });
    expect(line).toBe(`${"x".repeat(160)}…`);
  });
});

describe("what a pause card says", () => {
  it("names web actions on the web check-in", () => {
    expect(pauseLine(20, "network")).toBe(
      "This turn has already made 20 web searches and page reads automatically. Allowing continues without asking for the rest of this turn.",
    );
  });

  it("names changes on the pause for file changes", () => {
    expect(pauseLine(20, "write")).toBe(
      "This turn has already made 20 changes automatically. Allowing continues without asking for the rest of this turn.",
    );
  });
});
