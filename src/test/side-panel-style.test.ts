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

// U4: below the wide layout a screen's side panel is a drawer over its main
// column, so the main column keeps the screen's full width.
describe("side panel drawers", () => {
  it("anchor to the screen, out of the flex flow", () => {
    expect(rule(".screen")).toMatch(/position: relative;/);
    const drawer = rule(".side-drawer");
    expect(drawer).toMatch(/position: absolute;/);
    expect(drawer).toMatch(/top: 0;/);
    expect(drawer).toMatch(/bottom: 0;/);
    expect(rule(".side-drawer.left")).toMatch(/left: 0;/);
    expect(rule(".side-drawer.right")).toMatch(/right: 0;/);
  });

  it("hide while closed and sit above a backdrop that covers the screen", () => {
    expect(rule(".side-drawer.collapsed")).toMatch(/display: none;/);
    const backdrop = rule(".side-drawer-backdrop");
    expect(backdrop).toMatch(/position: absolute;/);
    expect(backdrop).toMatch(/inset: 0;/);
    const z = (block: string) => Number(/z-index: (\d+);/.exec(block)?.[1]);
    expect(z(rule(".side-drawer"))).toBeGreaterThan(z(backdrop));
  });
});
