import { type RefObject, useEffect, useRef } from "react";

/** The items of a `role="menu"` that can take focus. */
export const MENU_ITEMS = '[role="menuitem"]:not([disabled])';

/**
 * Keyboard behaviour shared by the app's menus, after the WAI-ARIA menu
 * pattern: opening moves focus to the first item (unless a control inside,
 * such as a filter field, took it with autoFocus); Arrow Up/Down walk the
 * items and wrap; Home/End jump to the ends; Escape and Tab close the menu.
 * Focus goes back to the element that had it when the menu opened, both on
 * close and before an item's action runs, so a confirmation opened by that
 * action also returns there.
 *
 * Outside clicks stay with each menu's owner, which already handles them.
 *
 * @param ref The menu element; mounted while `open` is true.
 * @param open Whether the menu is showing.
 * @param onClose Closes the menu (called for Escape and Tab).
 * @param itemSelector The controls the arrow keys move between. Defaults to
 * enabled `menuitem`s; popovers that hold other controls pass their own.
 */
export function useMenuKeyboard(
  ref: RefObject<HTMLElement | null>,
  open: boolean,
  onClose: () => void,
  itemSelector: string = MENU_ITEMS,
): void {
  const trigger = useRef<HTMLElement | null>(null);
  // Read the opener during the opening render: by the time effects run, an
  // autoFocused control inside the menu has already taken focus. It is reset
  // here rather than in the effect's cleanup, which StrictMode also runs
  // between its two mounts of an already-open menu.
  if (!open) {
    trigger.current = null;
  } else if (trigger.current === null) {
    const active = document.activeElement;
    trigger.current = active instanceof HTMLElement && active !== document.body ? active : null;
  }
  const closeRef = useRef(onClose);
  closeRef.current = onClose;

  useEffect(() => {
    if (!open) return;
    const menu = ref.current;
    if (!menu) return;
    const opener = trigger.current;
    const items = () => Array.from(menu.querySelectorAll<HTMLElement>(itemSelector));
    const returnFocus = () => {
      if (opener?.isConnected) opener.focus();
    };

    if (!menu.contains(document.activeElement)) items()[0]?.focus();

    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        e.preventDefault();
        returnFocus();
        closeRef.current();
        return;
      }
      if (e.key === "Tab") {
        // No preventDefault: with focus back on the opener, the browser's own
        // Tab moves on from there, as the pattern asks.
        returnFocus();
        closeRef.current();
        return;
      }
      // Selects keep their own arrow keys; text fields keep Home/End.
      const target = e.target as HTMLElement;
      if (target instanceof HTMLSelectElement) return;
      const list = items();
      if (list.length === 0) return;
      const at = list.indexOf(target);
      let next: HTMLElement | undefined;
      if (e.key === "ArrowDown") next = list[(at + 1) % list.length];
      else if (e.key === "ArrowUp") next = list[at <= 0 ? list.length - 1 : at - 1];
      else if (at >= 0 && e.key === "Home") next = list[0];
      else if (at >= 0 && e.key === "End") next = list[list.length - 1];
      if (!next) return;
      e.preventDefault();
      next.focus();
    };
    // Capture phase, so focus is back on the opener before the item's own
    // click handler runs and possibly opens a dialog that remembers focus.
    const onClickCapture = (e: MouseEvent) => {
      if (e.target instanceof Element && e.target.closest(itemSelector)) returnFocus();
    };

    menu.addEventListener("keydown", onKeyDown);
    menu.addEventListener("click", onClickCapture, true);
    return () => {
      menu.removeEventListener("keydown", onKeyDown);
      menu.removeEventListener("click", onClickCapture, true);
      // Closed by other means (outside click, a document-level Escape): put
      // focus back unless something else, like a dialog, has taken it.
      const active = document.activeElement;
      if (!active || active === document.body || menu.contains(active)) returnFocus();
    };
  }, [open, ref, itemSelector]);
}
