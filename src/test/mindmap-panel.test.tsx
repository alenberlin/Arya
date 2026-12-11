import { render, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { describe, expect, it, vi } from "vitest";
import { deleteMindmap, updateMindmap } from "../lib/mindmap";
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

describe("MindMapPanel", () => {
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
});
