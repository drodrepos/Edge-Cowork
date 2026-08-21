import { describe, expect, it } from "vitest";
import { defaultFocus, describeTrashItem, formatBytes } from "./approvalCard";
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

describe("formatBytes", () => {
  it("reads as a person would", () => {
    expect(formatBytes(0)).toBe("0 B");
    expect(formatBytes(1023)).toBe("1023 B");
    expect(formatBytes(1024)).toBe("1.0 KB");
    expect(formatBytes(1536)).toBe("1.5 KB");
    expect(formatBytes(12 * 1024)).toBe("12 KB");
    expect(formatBytes(1.2 * 1024 * 1024)).toBe("1.2 MB");
    expect(formatBytes(3 * 1024 ** 3)).toBe("3.0 GB");
    expect(formatBytes(2 * 1024 ** 4)).toBe("2.0 TB");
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

  it("reads a capped walk as a floor and drops the byte figure", () => {
    expect(
      describeTrashItem(
        item({ kind: "folder", items: 1000, bytes: 99_999_999, capped: true }),
      ),
    ).toBe("folder · 1,000+ items");
  });

  it("names links, missing and outside entries plainly", () => {
    expect(describeTrashItem(item({ kind: "link" }))).toBe(
      "link · the link moves, what it points to stays",
    );
    expect(describeTrashItem(item({ kind: "missing" }))).toBe("not found");
    expect(describeTrashItem(item({ kind: "outside" }))).toBe(
      "outside the working folders",
    );
  });
});
