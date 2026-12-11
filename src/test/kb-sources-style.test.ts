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
