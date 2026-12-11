import { readFileSync } from "node:fs";
import { join } from "node:path";
import { describe, expect, it } from "vitest";

const css = readFileSync(join(process.cwd(), "src/styles/app.css"), "utf8");

/** The declarations of the first `selector { … }` block. */
function rule(selector: string): string {
  const start = css.indexOf(`\n${selector} {`);
  expect(start, `${selector} rule exists`).toBeGreaterThan(-1);
  return css.slice(start, css.indexOf("}", start));
}

describe("Knowledge source cards", () => {
  // Source cards are <button>s, so they inherit the app-wide button look:
  // a fixed 34px height, no wrapping and centred content. A long quote then
  // became one huge line, centring pushed the D# label and the start of the
  // quote off the left edge, and the card rendered as an empty strip.
  it("undo the button sizing that broke them", () => {
    const card = rule(".kb-source");
    expect(card).toMatch(/height: auto;/);
    expect(card).toMatch(/white-space: normal;/);
    expect(card).toMatch(/justify-content: stretch;/);
    expect(card).toMatch(/grid-template-columns: auto minmax\(0, 1fr\);/);
  });

  it("wrap long quotes inside the card", () => {
    const quote = rule(".kb-source-quote");
    expect(quote).toMatch(/overflow-wrap: anywhere;/);
    expect(quote).toMatch(/min-width: 0;/);
  });
});

describe("Knowledge documents panel", () => {
  // Flex items default to `min-width: auto`, i.e. as wide as their content's
  // unwrapped width. A long filename then stretched the documents column past
  // its 320px (wide window) and the panel inside the 360px drawer (narrow
  // window), so cards, delete buttons and the drop hint spilled onto the chat.
  it("let the column and the panel shrink to the space they are given", () => {
    expect(rule(".kb-docs-col")).toMatch(/min-width: 0;/);
    expect(rule(".kb-docs")).toMatch(/min-width: 0;/);
  });

  // Beside two buttons in a ~330px panel the hint was squeezed into a narrow
  // column of one or two words per line; it gets its own line instead.
  it("put the drop hint on its own line under the buttons", () => {
    expect(rule(".kb-docs-toolbar")).toMatch(/flex-wrap: wrap;/);
    expect(rule(".kb-docs-hint")).toMatch(/flex: 1 1 100%;/);
  });
});

describe("Knowledge documents drawer", () => {
  // The screen is mounted through a `display: contents` wrapper, so `.kb` is a
  // flex item of `.content`; without `flex: 1` it was only as wide as its
  // content and stopped short of the window edge when the chat was short.
  it("fill the space beside the sidebar", () => {
    const kb = rule(".kb");
    expect(kb).toMatch(/flex: 1;/);
    expect(kb).toMatch(/min-width: 0;/);
  });

  // In a ~1000px window the detail pane is under 500px; a 360px drawer left a
  // sliver of clipped chat beside it. Below 720px (360px drawer + 360px of
  // readable chat) the drawer covers the pane; "Hide documents" goes back.
  it("cover the whole pane when there is no room for the chat beside it", () => {
    expect(rule(".kb-detail-body.kb-split")).toMatch(/container-type: inline-size;/);
    const block = css.slice(css.indexOf("@container (max-width: 719px)"));
    expect(block.length, "@container block exists").toBeLessThan(css.length);
    expect(block).toMatch(
      /^@container \(max-width: 719px\) \{\s+\.kb-docs-col \{[^}]*width: 100%;/,
    );
  });

  // The "chunks · pages · size" line inherited the 14px body size, larger than
  // the 13px filename it describes.
  it("keep the status line smaller than the filename", () => {
    expect(rule(".kb-doc-meta")).toMatch(/font-size: var\(--fs-sm\);/);
  });
});
