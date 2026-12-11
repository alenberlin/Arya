import { render, waitFor } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";
import { GalaxyPanel } from "../galaxy/GalaxyPanel";
import { galaxyGraph } from "../lib/galaxy";

// The canvas renderer needs a real 2D context; these tests cover data loading.
vi.mock("react-force-graph-2d", () => ({ default: () => null }));
vi.mock("../lib/galaxy", () => ({
  galaxyGraph: vi.fn(async () => ({ nodes: [], edges: [] })),
}));

describe("GalaxyPanel", () => {
  // B14: the graph loaded once per app run, so notes made since never appeared.
  it("reloads the graph each time the tab is shown again", async () => {
    const { rerender } = render(<GalaxyPanel active />);
    await waitFor(() => expect(galaxyGraph).toHaveBeenCalledTimes(1));
    rerender(<GalaxyPanel active={false} />);
    rerender(<GalaxyPanel active />);
    await waitFor(() => expect(galaxyGraph).toHaveBeenCalledTimes(2));
    // Staying on screen does not reload on every render.
    rerender(<GalaxyPanel active />);
    expect(galaxyGraph).toHaveBeenCalledTimes(2);
  });
});
