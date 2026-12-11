import { render, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { GalaxyPanel } from "../galaxy/GalaxyPanel";
import { galaxyGraph } from "../lib/galaxy";

// The canvas renderer needs a real 2D context; these tests cover data loading.
vi.mock("react-force-graph-2d", () => ({ default: () => null }));
vi.mock("../lib/galaxy", () => ({
  galaxyGraph: vi.fn(async () => ({ nodes: [], edges: [] })),
}));

describe("GalaxyPanel", () => {
  beforeEach(() => {
    vi.mocked(galaxyGraph).mockClear();
  });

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

  // U3: stars existed only on the canvas, so the keyboard could not reach them.
  it("lists the stars so the keyboard can select and open one", async () => {
    const user = userEvent.setup();
    vi.mocked(galaxyGraph).mockResolvedValue({
      nodes: [
        { id: "note:n1", kind: "note", label: "Roadmap" },
        { id: "note:n2", kind: "note", label: "Budget" },
        { id: "dictation:d1", kind: "dictation", label: "Standup" },
      ],
      edges: [{ source: "note:n1", target: "note:n2", relation: "mention" }],
    });
    const opened = vi.fn();
    window.addEventListener("arya:open-node", opened);
    render(<GalaxyPanel active />);

    const stars = await screen.findByRole("list", { name: "Stars" });
    expect(
      within(stars)
        .getAllByRole("button")
        .map((b) => b.textContent),
    ).toEqual(["Budget", "Roadmap", "Standup"]);

    // The list follows the search box and the kind filters.
    await user.type(screen.getByLabelText("Search the galaxy"), "road");
    expect(
      within(stars)
        .getAllByRole("button")
        .map((b) => b.textContent),
    ).toEqual(["Roadmap"]);
    await user.clear(screen.getByLabelText("Search the galaxy"));
    await user.click(screen.getByRole("button", { name: /Dictation/ }));
    expect(within(stars).queryByRole("button", { name: "Standup" })).not.toBeInTheDocument();

    const roadmap = within(stars).getByRole("button", { name: "Roadmap" });
    roadmap.focus();
    await user.keyboard("{Enter}");
    expect(roadmap).toHaveAttribute("aria-current", "true");
    expect(screen.getByText("1 connection")).toBeInTheDocument();
    await user.click(screen.getByRole("button", { name: "Open" }));
    expect(opened).toHaveBeenCalledWith(
      expect.objectContaining({ detail: { kind: "note", id: "n1" } }),
    );
    window.removeEventListener("arya:open-node", opened);
  });
});
