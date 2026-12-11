import { render, screen, waitFor } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";
import { MindMapPanel } from "../mindmap/MindMapPanel";

const maps = [
  { id: "map-a", title: "Alpha", createdAt: "", updatedAt: "" },
  { id: "map-b", title: "Beta", createdAt: "", updatedAt: "" },
];

// The canvas loads its document through getMindmap; leaving that pending keeps
// these tests on the list and selection logic rather than xyflow rendering.
vi.mock("../lib/mindmap", () => ({
  listMindmaps: vi.fn(async () => maps),
  getMindmap: vi.fn(() => new Promise(() => {})),
  createMindmap: vi.fn(),
  deleteMindmap: vi.fn(),
  updateMindmap: vi.fn(),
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
});
