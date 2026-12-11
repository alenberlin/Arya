import { fireEvent, render, screen, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterAll, beforeAll, describe, expect, it, vi } from "vitest";
import { getMindmap } from "../lib/mindmap";
import { MindMapPanel } from "../mindmap/MindMapPanel";

// xyflow shows a node only once it has measured it, and jsdom lays nothing
// out. These are the stubs from xyflow's testing guide: a ResizeObserver that
// reports on observe, element sizes that aren't zero, and DOMMatrixReadOnly.
const original = {
  ResizeObserver: window.ResizeObserver,
  offsetWidth: Object.getOwnPropertyDescriptor(HTMLElement.prototype, "offsetWidth"),
  offsetHeight: Object.getOwnPropertyDescriptor(HTMLElement.prototype, "offsetHeight"),
};
beforeAll(() => {
  window.ResizeObserver = class {
    constructor(private readonly callback: ResizeObserverCallback) {}
    observe(target: Element) {
      const contentRect = { width: 800, height: 600 } as DOMRectReadOnly;
      this.callback([{ target, contentRect } as ResizeObserverEntry], this);
    }
    unobserve() {}
    disconnect() {}
  };
  Object.defineProperty(HTMLElement.prototype, "offsetWidth", {
    configurable: true,
    get() {
      return Number.parseFloat(this.style.width) || 140;
    },
  });
  Object.defineProperty(HTMLElement.prototype, "offsetHeight", {
    configurable: true,
    get() {
      return Number.parseFloat(this.style.height) || 44;
    },
  });
  if (!("DOMMatrixReadOnly" in window)) {
    Object.defineProperty(window, "DOMMatrixReadOnly", {
      configurable: true,
      value: class {
        m22 = 1;
      },
    });
  }
});
afterAll(() => {
  window.ResizeObserver = original.ResizeObserver;
  if (original.offsetWidth)
    Object.defineProperty(HTMLElement.prototype, "offsetWidth", original.offsetWidth);
  if (original.offsetHeight)
    Object.defineProperty(HTMLElement.prototype, "offsetHeight", original.offsetHeight);
});

const doc = (nodes: unknown[]) => JSON.stringify({ nodes, edges: [] });

vi.mock("../lib/mindmap", () => ({
  listMindmaps: vi.fn(async () => [{ id: "m", title: "Plan", createdAt: "", updatedAt: "" }]),
  getMindmap: vi.fn(),
  createMindmap: vi.fn(),
  deleteMindmap: vi.fn(),
  updateMindmap: vi.fn(async (_id: string, _fields: unknown, revision: number) => revision + 1),
}));

const openMap = (docJson: string) => {
  vi.mocked(getMindmap).mockResolvedValue({
    id: "m",
    title: "Plan",
    docJson,
    revision: 1,
    createdAt: "",
    updatedAt: "",
  });
  render(<MindMapPanel />);
};

describe("building a mind map", () => {
  // A new map was a blank grid; the only way to a first node was a right-click.
  it("offers a first idea on an empty map and opens it for typing", async () => {
    const user = userEvent.setup();
    openMap("");
    await user.click(await screen.findByRole("button", { name: "Add your first idea" }));
    const field = await screen.findByRole("textbox", { name: "Node label" });
    expect(field).toHaveFocus();
    // The placeholder text is selected, so typing replaces it.
    expect((field as HTMLInputElement).selectionStart).toBe(0);
    expect((field as HTMLInputElement).selectionEnd).toBe("New node".length);
    await user.keyboard("Get stronger{Enter}");
    expect(await screen.findByRole("button", { name: "Get stronger" })).toHaveFocus();
    expect(screen.queryByRole("button", { name: "Add your first idea" })).toBeNull();
  });

  it("keeps an Add node button on the canvas once the map has nodes", async () => {
    const user = userEvent.setup();
    openMap(doc([{ id: "a", type: "mind", position: { x: 0, y: 0 }, data: { label: "Goal" } }]));
    await screen.findByRole("button", { name: "Goal" });
    await user.click(screen.getByRole("button", { name: "Add node" }));
    expect(await screen.findByRole("textbox", { name: "Node label" })).toHaveFocus();
  });

  // Every node used to arrive as "New node" and needed a double-click to name.
  it("adds a child with Tab and lets you name it straight away", async () => {
    const user = userEvent.setup();
    openMap(doc([{ id: "a", type: "mind", position: { x: 0, y: 0 }, data: { label: "Goal" } }]));
    const goal = await screen.findByRole("button", { name: "Goal" });
    goal.focus();
    await user.keyboard("{Tab}");
    const field = await screen.findByRole("textbox", { name: "Node label" });
    expect(field).toHaveFocus();
    await user.keyboard("Squats{Enter}");
    const squats = await screen.findByRole("button", { name: "Squats" });
    expect(squats).toHaveFocus();
    // Tab again goes one level deeper from the node just named.
    await user.keyboard("{Tab}");
    await user.keyboard("5 x 5{Enter}");
    expect(await screen.findByRole("button", { name: "5 x 5" })).toBeInTheDocument();
    const canvas = document.querySelector(".react-flow") as HTMLElement;
    expect(within(canvas).getAllByRole("button", { name: /Goal|Squats|5 x 5/ })).toHaveLength(3);
  });

  it("names a child added with the + button straight away", async () => {
    const user = userEvent.setup();
    openMap(doc([{ id: "a", type: "mind", position: { x: 0, y: 0 }, data: { label: "Goal" } }]));
    // A plain click selects; user-event's mousedown has no `view`, which d3-drag
    // (xyflow's node dragging) needs.
    fireEvent.click(await screen.findByRole("button", { name: "Goal" }));
    await user.click(await screen.findByRole("button", { name: "Add node right" }));
    expect(await screen.findByRole("textbox", { name: "Node label" })).toHaveFocus();
  });
});
