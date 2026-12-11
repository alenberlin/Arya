import { act, render, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { GalaxyPanel } from "../galaxy/GalaxyPanel";
import { galaxyGraph } from "../lib/galaxy";

// The canvas renderer needs a real 2D context; these tests cover data loading.
vi.mock("react-force-graph-2d", () => ({ default: () => null }));
vi.mock("../lib/galaxy", () => ({
  galaxyGraph: vi.fn(async () => ({ nodes: [], edges: [] })),
}));

function setWindowWidth(width: number) {
  act(() => {
    Object.defineProperty(window, "innerWidth", { configurable: true, value: width });
    window.dispatchEvent(new Event("resize"));
  });
}

describe("GalaxyPanel", () => {
  beforeEach(() => {
    vi.mocked(galaxyGraph).mockClear();
    setWindowWidth(1024);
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
        { id: "agent:a1", kind: "agent", label: "Standup" },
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
    await user.click(screen.getByRole("button", { name: /Agent chats/ }));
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

  it("shows Knowledge chats as their own layer and opens one in Knowledge", async () => {
    const user = userEvent.setup();
    vi.mocked(galaxyGraph).mockResolvedValue({
      nodes: [
        { id: "note:n1", kind: "note", label: "Training log" },
        { id: "kbchat:k1", kind: "kbchat", label: "How often should I train?" },
      ],
      edges: [],
    });
    const opened = vi.fn();
    window.addEventListener("arya:open-node", opened);
    try {
      render(<GalaxyPanel active />);
      const layer = await screen.findByRole("button", { name: /Knowledge chats/ });
      expect(layer).toHaveAttribute("aria-pressed", "true");
      const stars = screen.getByRole("list", { name: "Stars" });
      await user.click(within(stars).getByRole("button", { name: "How often should I train?" }));
      expect(screen.getByText("Knowledge chat")).toBeInTheDocument();
      await user.click(screen.getByRole("button", { name: "Open" }));
      expect(opened).toHaveBeenCalledWith(
        expect.objectContaining({ detail: { kind: "kbchat", id: "k1" } }),
      );
    } finally {
      window.removeEventListener("arya:open-node", opened);
    }
  });

  it("explains an empty galaxy without promising dictations", async () => {
    vi.mocked(galaxyGraph).mockResolvedValue({ nodes: [], edges: [] });
    render(<GalaxyPanel active />);
    const empty = await screen.findByText("No stars yet");
    expect(empty.parentElement).not.toHaveTextContent(/dictation/i);
    expect(empty.parentElement).toHaveTextContent(/Knowledge/);
  });

  // U4: at the 800 px minimum window the 236 px rail left the canvas 300 px.
  it("puts the rail in a drawer below the wide layout; picking a star closes it", async () => {
    const user = userEvent.setup();
    setWindowWidth(800);
    vi.mocked(galaxyGraph).mockResolvedValue({
      nodes: [{ id: "note:n1", kind: "note", label: "Roadmap" }],
      edges: [],
    });
    render(<GalaxyPanel active />);
    const stars = await screen.findByRole("list", { name: "Stars" });
    const drawer = document.getElementById("galaxy-rail-panel") as HTMLElement;
    expect(drawer).toContainElement(stars);
    expect(drawer).toHaveClass("side-drawer", "collapsed");
    await user.click(screen.getByRole("button", { name: "Stars and filters", expanded: false }));
    expect(drawer).not.toHaveClass("collapsed");
    await user.click(within(stars).getByRole("button", { name: "Roadmap" }));
    expect(drawer).toHaveClass("collapsed");
    expect(screen.getByRole("button", { name: "Open" })).toBeInTheDocument();
  });

  it("keeps the rail beside the canvas in the wide layout", async () => {
    setWindowWidth(1280);
    render(<GalaxyPanel active />);
    await waitFor(() => expect(galaxyGraph).toHaveBeenCalled());
    expect(screen.queryByRole("button", { name: "Stars and filters" })).not.toBeInTheDocument();
    expect(document.getElementById("galaxy-rail-panel")).not.toHaveClass("side-drawer");
  });
});
