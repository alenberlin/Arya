import { act, render, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, describe, expect, it, vi } from "vitest";
import { createMindmap, deleteMindmap, updateMindmap } from "../lib/mindmap";
import { MindMapPanel } from "../mindmap/MindMapPanel";

const maps = [
  { id: "map-a", title: "Alpha", createdAt: "", updatedAt: "" },
  { id: "map-b", title: "Beta", createdAt: "", updatedAt: "" },
];
let pendingCanvas = true;

// The canvas loads its document through getMindmap; leaving that pending keeps
// these tests on the list and selection logic rather than xyflow rendering.
vi.mock("../lib/mindmap", () => ({
  listMindmaps: vi.fn(async () => maps),
  getMindmap: vi.fn((id: string) =>
    pendingCanvas
      ? new Promise(() => {})
      : Promise.resolve({ id, revision: 7, title: "", docJson: "", createdAt: "", updatedAt: "" }),
  ),
  createMindmap: vi.fn(),
  deleteMindmap: vi.fn(async () => undefined),
  updateMindmap: vi.fn(async (_id: string, _fields: unknown, revision: number) => revision + 1),
  renameMindmap: vi.fn(),
}));

function setWindowWidth(width: number) {
  act(() => {
    Object.defineProperty(window, "innerWidth", { configurable: true, value: width });
    window.dispatchEvent(new Event("resize"));
  });
}

describe("MindMapPanel", () => {
  afterEach(() => setWindowWidth(1024));

  // B7: opening a mind map from Search or Galaxy must select that map, not
  // just switch to the tab showing whichever map was open before.
  it("selects the map a Search or Galaxy result asks for", async () => {
    const onOpenConsumed = vi.fn();
    render(<MindMapPanel openId="map-b" onOpenConsumed={onOpenConsumed} />);
    await waitFor(() =>
      expect(screen.getByRole("button", { name: "Beta" })).toHaveAttribute("aria-current", "true"),
    );
    expect(screen.getByRole("button", { name: "Alpha" })).not.toHaveAttribute("aria-current");
    expect(onOpenConsumed).toHaveBeenCalled();
  });

  // U6: creating a map from the list had no panel test.
  it("creates a map and opens it", async () => {
    const user = userEvent.setup();
    const created = { id: "map-c", title: "New mind map", createdAt: "", updatedAt: "" };
    vi.mocked(createMindmap).mockImplementationOnce(async () => {
      maps.push(created);
      return { ...created, revision: 1, docJson: "" };
    });
    try {
      render(<MindMapPanel />);
      const list = await screen.findByRole("list", { name: "mind maps" });
      await within(list).findByRole("button", { name: "Alpha" });

      await user.click(screen.getByRole("button", { name: "new mind map" }));

      expect(await within(list).findByRole("button", { name: "New mind map" })).toHaveAttribute(
        "aria-current",
        "true",
      );
      expect(within(list).getByRole("button", { name: "Alpha" })).not.toHaveAttribute(
        "aria-current",
      );
    } finally {
      maps.splice(maps.indexOf(created), 1);
    }
  });

  it("says why a map could not be created", async () => {
    const user = userEvent.setup();
    vi.mocked(createMindmap).mockRejectedValueOnce("disk full");
    render(<MindMapPanel />);
    const list = await screen.findByRole("list", { name: "mind maps" });
    await within(list).findByRole("button", { name: "Alpha" });

    await user.click(screen.getByRole("button", { name: "new mind map" }));

    expect(await screen.findByRole("alert")).toHaveTextContent("disk full");
    expect(within(list).getAllByRole("button", { name: /^(Alpha|Beta)$/ })).toHaveLength(2);
  });

  // B9: maps could not be renamed, so every row read "New mind map".
  it("renames a map from its row", async () => {
    const user = userEvent.setup();
    render(<MindMapPanel />);
    const list = await screen.findByRole("list", { name: "mind maps" });
    await within(list).findByRole("button", { name: "Beta" });
    pendingCanvas = false;
    await user.click(within(list).getByRole("button", { name: "rename Beta" }));
    const field = screen.getByRole("textbox");
    expect(field).toHaveValue("Beta");
    await user.clear(field);
    await user.type(field, "Quarterly plan{Enter}");
    await waitFor(() =>
      expect(updateMindmap).toHaveBeenCalledWith("map-b", { title: "Quarterly plan" }, 7),
    );
  });

  // B10: deleting a map used to happen on the first click.
  it("asks before deleting a map", async () => {
    const user = userEvent.setup();
    render(<MindMapPanel />);
    const list = await screen.findByRole("list", { name: "mind maps" });
    await user.click(await within(list).findByRole("button", { name: "delete Beta" }));
    const dialog = await screen.findByRole("dialog", { name: /Delete “Beta”/ });
    await user.click(within(dialog).getByRole("button", { name: "Cancel" }));
    expect(deleteMindmap).not.toHaveBeenCalled();

    await user.click(within(list).getByRole("button", { name: "delete Beta" }));
    await user.click(
      within(await screen.findByRole("dialog", { name: /Delete “Beta”/ })).getByRole("button", {
        name: "Delete",
      }),
    );
    await waitFor(() => expect(deleteMindmap).toHaveBeenCalledWith("map-b"));
  });

  // U4: at the 800 px minimum window the 240 px list left the canvas 296 px.
  it("puts the map list in a drawer below the wide layout", async () => {
    const user = userEvent.setup();
    setWindowWidth(800);
    render(<MindMapPanel />);
    const list = await screen.findByRole("list", { name: "mind maps" });
    const drawer = document.getElementById("mindmap-list-panel") as HTMLElement;
    expect(drawer).toContainElement(list);
    expect(drawer).toHaveClass("side-drawer", "collapsed");
    await user.click(screen.getByRole("button", { name: "Mind maps", expanded: false }));
    expect(drawer).not.toHaveClass("collapsed");
    await user.click(within(list).getByRole("button", { name: "Beta" }));
    expect(drawer).toHaveClass("collapsed");
    expect(within(list).getByRole("button", { name: "Beta" })).toHaveAttribute(
      "aria-current",
      "true",
    );
  });

  it("keeps the map list beside the canvas in the wide layout", async () => {
    setWindowWidth(1280);
    render(<MindMapPanel />);
    await screen.findByRole("list", { name: "mind maps" });
    expect(screen.queryByRole("button", { name: "Mind maps" })).not.toBeInTheDocument();
    expect(document.getElementById("mindmap-list-panel")).not.toHaveClass("side-drawer");
  });
});
