import { type KeyboardEvent, useId } from "react";

/**
 * Wiring for one tab list after the WAI-ARIA tabs pattern (automatic
 * activation): every tab controls the single panel, which is named by the
 * selected tab; only the selected tab is in the Tab order; Arrow Left/Right
 * select and focus the neighbouring tab (wrapping), Home/End the ends.
 *
 * @param ids The tabs, in display order.
 * @param selected The selected tab; when it is not in `ids` (nothing open
 * yet), the first tab takes the Tab stop so the list stays reachable.
 * @param onSelect Selects a tab.
 * @returns Props to spread on each tab (`tabProps(id)`) and on the panel.
 */
export function useTabList<T extends string>(
  ids: readonly T[],
  selected: T | null,
  onSelect: (id: T) => void,
) {
  const base = useId();
  const tabId = (id: T) => `${base}tab-${id}`;
  const panelId = `${base}panel`;
  const tabStop = selected !== null && ids.includes(selected) ? selected : ids[0];

  const onKeyDown = (e: KeyboardEvent<HTMLElement>) => {
    const at = ids.indexOf(e.currentTarget.dataset.tabId as T);
    if (at < 0) return;
    let next: T | undefined;
    if (e.key === "ArrowRight") next = ids[(at + 1) % ids.length];
    else if (e.key === "ArrowLeft") next = ids[(at - 1 + ids.length) % ids.length];
    else if (e.key === "Home") next = ids[0];
    else if (e.key === "End") next = ids[ids.length - 1];
    if (next === undefined) return;
    e.preventDefault();
    onSelect(next);
    document.getElementById(tabId(next))?.focus();
  };

  return {
    tabProps: (id: T) => ({
      id: tabId(id),
      role: "tab" as const,
      "aria-selected": id === selected,
      "aria-controls": panelId,
      tabIndex: id === tabStop ? 0 : -1,
      "data-tab-id": id,
      onKeyDown,
    }),
    panelProps: {
      id: panelId,
      role: "tabpanel" as const,
      "aria-labelledby": selected !== null && ids.includes(selected) ? tabId(selected) : undefined,
    },
  };
}
