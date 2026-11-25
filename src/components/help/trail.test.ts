import { describe, expect, it } from "vitest";
import { linkKind, startTrail, step, visit } from "./trail";

describe("help history", () => {
  it("goes back one doc at a time, to where the reader was in each", () => {
    let t = startTrail();
    t = visit(t, 1, 420);
    t = visit(t, 5, 130);
    t = step(t, -1, 60);
    expect(t.visits[t.at]).toEqual({ doc: 1, top: 130 });
    t = step(t, -1, 0);
    expect(t.visits[t.at]).toEqual({ doc: 0, top: 420 });
  });

  it("goes forward along the same trail, to where the reader left each", () => {
    let t = visit(visit(startTrail(), 1, 0), 5, 0);
    t = step(step(t, -1, 300), -1, 0);
    t = step(t, 1, 0);
    expect(t.visits[t.at].doc).toBe(1);
    t = step(t, 1, 0);
    expect(t.visits[t.at]).toEqual({ doc: 5, top: 300 });
  });

  it("drops what was ahead when a new doc is opened after going back", () => {
    let t = visit(visit(startTrail(), 1, 0), 5, 0);
    t = step(t, -1, 0);
    t = visit(t, 6, 0);
    expect(t.visits.map((v) => v.doc)).toEqual([0, 1, 6]);
    expect(step(t, 1, 0)).toBe(t);
  });

  it("stays put at either end", () => {
    const t = startTrail();
    expect(step(t, -1, 0)).toBe(t);
    expect(step(t, 1, 0)).toBe(t);
  });

  it("does not add a visit for the doc already open", () => {
    const t = startTrail();
    expect(visit(t, 0, 200)).toBe(t);
  });
});

describe("links in the docs", () => {
  const files = ["a.md", "b.md"];

  it("opens another doc here", () => {
    expect(linkKind("b.md", "B", files)).toEqual({ doc: 1 });
  });

  it("opens a web page in the browser", () => {
    expect(linkKind("https://example.com/terms", "the terms", files)).toBe("web");
  });

  it("leaves an address written out as an example as text", () => {
    expect(linkKind("http://127.0.0.1:8080/v1", "http://127.0.0.1:8080/v1", files)).toBe(
      "plain",
    );
  });

  it("leaves any other link as text", () => {
    expect(linkKind("file:///etc/hosts", "hosts", files)).toBe("plain");
    expect(linkKind("missing.md", "gone", files)).toBe("plain");
  });
});
