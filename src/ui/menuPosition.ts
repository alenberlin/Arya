import { type RefObject, useLayoutEffect } from "react";

/** A point in window coordinates. */
export interface Point {
  x: number;
  y: number;
}

/** Gap kept between a menu and the window edge, and below a trigger. */
const MARGIN_PX = 8;
const BELOW_TRIGGER_PX = 4;

/**
 * Where a context menu should open for an event: at the pointer, or just below
 * the trigger element when opened from the keyboard. Keyboard-activated clicks
 * and the context-menu key report (0, 0), which used to open menus in the
 * window's corner.
 */
export function menuAnchor(event: {
  clientX: number;
  clientY: number;
  currentTarget: EventTarget | null;
}): Point {
  if (event.clientX !== 0 || event.clientY !== 0) return { x: event.clientX, y: event.clientY };
  if (event.currentTarget instanceof Element) {
    const r = event.currentTarget.getBoundingClientRect();
    return { x: r.left, y: r.bottom + BELOW_TRIGGER_PX };
  }
  return { x: MARGIN_PX, y: MARGIN_PX };
}

/** `point` moved just enough for a box of `size` to fit inside the window. */
export function clampToViewport(point: Point, size: { width: number; height: number }): Point {
  return {
    x: Math.max(MARGIN_PX, Math.min(point.x, window.innerWidth - size.width - MARGIN_PX)),
    y: Math.max(MARGIN_PX, Math.min(point.y, window.innerHeight - size.height - MARGIN_PX)),
  };
}

/**
 * Keep a fixed-position menu fully inside the window once its real size is
 * known. Runs before paint, so the menu never flashes at the overflowing spot.
 *
 * @param ref - The menu element (positioned with `left`/`top`).
 * @param point - Where it was asked to open; `null` while closed.
 */
export function useKeepInViewport(ref: RefObject<HTMLElement | null>, point: Point | null): void {
  useLayoutEffect(() => {
    const el = ref.current;
    if (!el || !point) return;
    const { width, height } = el.getBoundingClientRect();
    const fitted = clampToViewport(point, { width, height });
    el.style.left = `${fitted.x}px`;
    el.style.top = `${fitted.y}px`;
  }, [ref, point]);
}
