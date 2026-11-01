import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it } from "vitest";
import { RunError } from "./RunError";

describe("why a run stopped", () => {
  it("shows the sentence and keeps the raw detail beneath it", () => {
    const html = renderToStaticMarkup(
      <RunError message={"Couldn't reach the model server.\nraw: refused\nmore"} />,
    );
    expect(html).toContain("<p class=\"selectable\">Couldn&#x27;t reach the model server.</p>");
    expect(html).toContain("<summary>Details</summary>");
    expect(html).toContain("raw: refused\nmore");
  });

  it("shows no disclosure when there is only a sentence", () => {
    const html = renderToStaticMarkup(<RunError message="The task stopped." />);
    expect(html).toContain("The task stopped.");
    expect(html).not.toContain("<details>");
  });
});
