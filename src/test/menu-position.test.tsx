import { render } from "@testing-library/react";
import { useRef } from "react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { clampToViewport, menuAnchor, useKeepInViewport } from "../ui/menuPosition";

const rect = (left: number, top: number, width: number, height: number) =>
  ({
    left,
    top,
    width,
    height,
    right: left + width,
    bottom: top + height,
    x: left,
    y: top,
  }) as DOMRect;

afterEach(() => vi.restoreAllMocks());

const OPEN_AT = { x: 780, y: 580 };

/** A fixed menu asked to open near the bottom-right corner. */
function Menu() {
  const ref = useRef<HTMLDivElement>(null);
  useKeepInViewport(ref, OPEN_AT);
  return <div ref={ref} data-testid="menu" style={{ left: OPEN_AT.x, top: OPEN_AT.y }} />;
}

describe("menu positioning", () => {
  it("opens at the pointer for a mouse event", () => {
    const button = document.createElement("button");
    expect(menuAnchor({ clientX: 120, clientY: 80, currentTarget: button })).toEqual({
      x: 120,
      y: 80,
    });
  });

  // B16: keyboard-opened menus report (0, 0) and used to open in the corner.
  it("opens under the trigger when opened from the keyboard", () => {
    const button = document.createElement("button");
    vi.spyOn(button, "getBoundingClientRect").mockReturnValue(rect(300, 200, 24, 24));
    expect(menuAnchor({ clientX: 0, clientY: 0, currentTarget: button })).toEqual({
      x: 300,
      y: 228,
    });
  });

  it("keeps a menu inside the window", () => {
    window.innerWidth = 800;
    window.innerHeight = 600;
    expect(clampToViewport({ x: 790, y: 590 }, { width: 210, height: 300 })).toEqual({
      x: 582,
      y: 292,
    });
    expect(clampToViewport({ x: -20, y: 10 }, { width: 210, height: 300 })).toEqual({
      x: 8,
      y: 10,
    });
  });

  // B16: menus near the window edge overflowed it.
  it("moves a rendered menu back inside the window by its measured size", () => {
    window.innerWidth = 800;
    window.innerHeight = 600;
    vi.spyOn(HTMLElement.prototype, "getBoundingClientRect").mockReturnValue(
      rect(780, 580, 220, 160),
    );
    const { getByTestId } = render(<Menu />);
    expect(getByTestId("menu").style.left).toBe("572px");
    expect(getByTestId("menu").style.top).toBe("432px");
  });
});
