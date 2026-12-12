import {
  type ReactNode,
  type RefObject,
  useCallback,
  useEffect,
  useRef,
  useState,
  useSyncExternalStore,
} from "react";
import { PanelLeftIcon } from "./icons";

/**
 * From this window width a screen's side panel (notes list, chats, dictation
 * history, Galaxy rail, mind maps) sits beside its main column. Below it the
 * panel is a drawer over the main column, which keeps at least 480 px at the
 * 800 px minimum window. The tightest case, Notes (236 px app sidebar + 314 px
 * list + gaps), still leaves the editor 522 px at this width.
 */
export const SIDE_PANEL_WIDE_PX = 1100;

/** Whether the window is at least `minWidth` wide, following resizes. */
export function useWideLayout(minWidth: number = SIDE_PANEL_WIDE_PX): boolean {
  const [wide, setWide] = useState(() => window.innerWidth >= minWidth);
  useEffect(() => {
    const onResize = () => setWide(window.innerWidth >= minWidth);
    onResize();
    window.addEventListener("resize", onResize);
    return () => window.removeEventListener("resize", onResize);
  }, [minWidth]);
  return wide;
}

const hiddenKey = (id: string) => `arya-side-panel-hidden:${id}`;
const hiddenListeners = new Set<() => void>();
function subscribeHidden(listener: () => void) {
  hiddenListeners.add(listener);
  return () => {
    hiddenListeners.delete(listener);
  };
}

/**
 * Whether the user hid the side panel `id` from beside its main column, and
 * a setter. The choice is remembered across visits and restarts, and the
 * panel and its toggle (rendered apart) stay in step through one store.
 */
export function useSidePanelHidden(id: string): [boolean, (hidden: boolean) => void] {
  const hidden = useSyncExternalStore(
    subscribeHidden,
    () => localStorage.getItem(hiddenKey(id)) === "true",
  );
  const setHidden = useCallback(
    (next: boolean) => {
      localStorage.setItem(hiddenKey(id), String(next));
      for (const listener of hiddenListeners) listener();
    },
    [id],
  );
  return [hidden, setHidden];
}

/**
 * A screen's side panel: a fixed-width column in the wide layout, which the
 * user can hide to give the main column the room, and a drawer over the main
 * column below it. The contents stay mounted in both layouts, while hidden
 * and while the drawer is closed, so their state and listeners survive.
 *
 * Opening the drawer moves focus into it; Escape inside it, a click on the
 * backdrop, or the owner closing it (e.g. after a pick) returns focus to
 * whatever opened it, normally its {@link SidePanelToggle}.
 *
 * @param id Element id, referenced by the toggle's `aria-controls`.
 * @param label What the panel holds, e.g. "Notes"; names the drawer.
 * @param side Which edge the drawer slides from (its column's side).
 * @param width Column width in the wide layout; the drawer's maximum width.
 * @param wide From {@link useWideLayout}, shared with the toggle.
 * @param open Whether the drawer is showing (ignored in the wide layout).
 * @param onClose Closes the drawer.
 * @param as The element to render; `aside` keeps a complementary landmark.
 */
export function SidePanel({
  id,
  label,
  side = "left",
  width,
  wide,
  open,
  onClose,
  className,
  as: Element = "div",
  children,
}: {
  id: string;
  label: string;
  side?: "left" | "right";
  width: number;
  wide: boolean;
  open: boolean;
  onClose: () => void;
  className?: string;
  as?: "div" | "aside";
  children: ReactNode;
}) {
  const panelRef = useRef<HTMLElement>(null);
  const opener = useRef<HTMLElement | null>(null);
  const [hidden] = useSidePanelHidden(id);
  // Hiding is a wide-layout choice; below it the drawer is already out of the way.
  const hiddenBeside = wide && hidden;
  const showing = !wide && open;
  // Read the opener while rendering the open drawer, before focus moves in.
  // WebKit does not focus a button on mouse click, so a mouse-opened drawer
  // finds the body focused; its toggle is then the place to return to.
  if (!showing) {
    opener.current = null;
  } else if (opener.current === null) {
    const active = document.activeElement;
    opener.current =
      active instanceof HTMLElement && active !== document.body
        ? active
        : document.querySelector<HTMLElement>(`[aria-controls="${CSS.escape(id)}"]`);
  }

  useEffect(() => {
    if (!showing) return;
    const panel = panelRef.current;
    const returnTo = opener.current;
    if (panel && !panel.contains(document.activeElement)) panel.focus();
    return () => {
      // A hidden drawer drops focus to the body; put it back on the opener
      // unless something else (a dialog opened from the drawer) has it.
      const active = document.activeElement;
      const lost = !active || active === document.body || panel?.contains(active);
      if (lost && returnTo?.isConnected) returnTo.focus();
    };
  }, [showing]);

  const classes = [
    "panel",
    className,
    wide ? null : `side-drawer ${side}`,
    showing ? null : wide ? null : "collapsed",
  ]
    .filter(Boolean)
    .join(" ");

  return (
    <>
      {showing ? (
        <button
          type="button"
          className="side-drawer-backdrop bare"
          aria-label={`Close ${label}`}
          tabIndex={-1}
          onClick={onClose}
        />
      ) : null}
      <Element
        // Both elements are plain HTMLElements to everything this ref does.
        ref={panelRef as RefObject<HTMLDivElement>}
        id={id}
        className={classes}
        hidden={hiddenBeside}
        style={wide ? { width, flex: `0 0 ${width}px` } : { width: `min(${width}px, 88%)` }}
        role={wide ? undefined : "region"}
        aria-label={wide ? undefined : label}
        tabIndex={wide ? undefined : -1}
        onKeyDown={
          showing
            ? (e) => {
                if (e.key !== "Escape" || e.defaultPrevented) return;
                e.preventDefault();
                onClose();
              }
            : undefined
        }
      >
        {children}
      </Element>
    </>
  );
}

/**
 * The button for a {@link SidePanel}: below the wide layout it opens and
 * closes the drawer; in the wide layout it hides and shows the column, as
 * an icon button named for what it will do.
 */
export function SidePanelToggle({
  controls,
  label,
  wide,
  open,
  onToggle,
  className = "btn-ghost",
}: {
  controls: string;
  label: string;
  wide: boolean;
  open: boolean;
  onToggle: () => void;
  /** Look of the button; the default suits a panel header. */
  className?: string;
}) {
  const [hidden, setHidden] = useSidePanelHidden(controls);
  if (wide) {
    const name = `${hidden ? "Show" : "Hide"} ${label.toLowerCase()}`;
    return (
      <button
        type="button"
        className={`btn-icon side-panel-hide ${className}`}
        aria-expanded={!hidden}
        aria-controls={controls}
        aria-label={name}
        title={name}
        onClick={() => setHidden(!hidden)}
      >
        <PanelLeftIcon />
      </button>
    );
  }
  return (
    <button
      type="button"
      className={`btn-sm side-drawer-toggle ${className}`}
      aria-expanded={open}
      aria-controls={controls}
      onClick={onToggle}
    >
      <PanelLeftIcon />
      {label}
    </button>
  );
}
