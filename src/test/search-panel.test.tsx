import { invoke } from "@tauri-apps/api/core";
import { render, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { SearchPanel } from "../search/SearchPanel";

type TextHit = {
  sourceKind: string;
  sourceId: string;
  title: string;
  snippet: string;
  createdAt: string;
};
type SemanticHit = {
  sourceKind: string;
  sourceId: string;
  title: string;
  content: string;
  score: number;
};

const backend = {
  status: { embedderAvailable: true, indexedChunks: 12 },
  text: [] as TextHit[],
  semantic: [] as SemanticHit[],
  searchError: null as string | null,
};

vi.mock("@tauri-apps/api/core", () => ({
  invoke: vi.fn(async (cmd: string) => {
    switch (cmd) {
      case "rag_status":
        return { ...backend.status };
      case "search_all":
        if (backend.searchError) throw backend.searchError;
        return backend.text;
      case "rag_search":
        return backend.semantic;
      case "rag_reindex":
        backend.status = { ...backend.status, indexedChunks: 40 };
        return 40;
      default:
        return null;
    }
  }),
}));

const invokeMock = vi.mocked(invoke);

function text(kind: string, id: string, title: string, snippet = `${title} body`): TextHit {
  return { sourceKind: kind, sourceId: id, title, snippet, createdAt: "2026-12-01T00:00:00Z" };
}

function semantic(kind: string, id: string, title: string, score: number): SemanticHit {
  return { sourceKind: kind, sourceId: id, title, content: `${title} content`, score };
}

async function search(query: string) {
  const user = userEvent.setup();
  await user.type(screen.getByLabelText("search query"), `${query}{Enter}`);
  return user;
}

const opened: { kind: string; id: string }[] = [];
const onOpen = (e: Event) => opened.push((e as CustomEvent<{ kind: string; id: string }>).detail);

beforeEach(() => {
  invokeMock.mockClear();
  backend.status = { embedderAvailable: true, indexedChunks: 12 };
  backend.text = [];
  backend.semantic = [];
  backend.searchError = null;
  opened.length = 0;
  window.addEventListener("arya:open-node", onOpen);
});

afterEach(() => {
  window.removeEventListener("arya:open-node", onOpen);
});

function resultLabels(): string[] {
  const list = screen.getByRole("list", { name: "search results" });
  return within(list)
    .queryAllByRole("button")
    .map((b) => b.textContent ?? "");
}

describe("SearchPanel", () => {
  it("shows how much is indexed and which kind of search runs", async () => {
    render(<SearchPanel />);
    expect(await screen.findByText(/12 items indexed · semantic \+ text/)).toBeInTheDocument();
    expect(screen.getByText("Type a query to search")).toBeInTheDocument();
  });

  it("falls back to text search without asking the embedder when it is down", async () => {
    backend.status = { embedderAvailable: false, indexedChunks: 0 };
    backend.text = [text("note", "n1", "Groceries")];
    render(<SearchPanel />);
    expect(
      await screen.findByText(/text search \(start Ollama for semantic\)/),
    ).toBeInTheDocument();

    await search("groceries");

    expect(await screen.findByText(/note · Groceries/)).toBeInTheDocument();
    expect(invokeMock).toHaveBeenCalledWith("search_all", { query: "groceries", limit: 20 });
    expect(invokeMock).not.toHaveBeenCalledWith("rag_search", expect.anything());
  });

  it("ranks text matches first, then close semantic matches by score, once per item", async () => {
    backend.text = [text("note", "n1", "Exact title")];
    backend.semantic = [
      semantic("note", "n1", "Exact title", 0.99), // same item as the text hit
      semantic("dictation", "d1", "Weak", 0.5),
      semantic("mindmap", "m1", "Strong", 0.82),
      semantic("note", "n2", "Noise", 0.3), // below the relevance floor
    ];
    render(<SearchPanel />);
    await screen.findByText(/items indexed/);

    await search("  plan  ");

    await screen.findByText(/note · Exact title/);
    expect(invokeMock).toHaveBeenCalledWith("search_all", { query: "plan", limit: 20 });
    const rows = resultLabels();
    expect(rows).toHaveLength(3);
    expect(rows[0]).toMatch(/note · Exact title.*text match/);
    expect(rows[1]).toMatch(/mindmap · Strong.*82% match/);
    expect(rows[2]).toMatch(/dictation · Weak.*50% match/);
    expect(screen.queryByText(/Noise/)).not.toBeInTheDocument();
    expect(screen.getByText(/3 results ·/)).toBeInTheDocument();
  });

  it("opens each result on its owning surface", async () => {
    backend.text = [
      text("session", "s1", "Agent chat"),
      text("transcript", "t1", "Meeting"),
      text("kb_document", "k1", "Handbook"),
      text("dictation", "d1", "Memo"),
    ];
    render(<SearchPanel />);
    await screen.findByText(/items indexed/);
    const user = await search("x");

    await user.click(await screen.findByText(/session · Agent chat/));
    await user.click(screen.getByText(/transcript · Meeting/));
    await user.click(screen.getByText(/Knowledge · Handbook/));
    await user.click(screen.getByText(/dictation · Memo/));

    expect(opened).toEqual([
      { kind: "agent", id: "s1" },
      { kind: "note", id: "t1" },
      { kind: "knowledge", id: "k1" },
      { kind: "dictation", id: "d1" },
    ]);
  });

  it("says when nothing matched", async () => {
    render(<SearchPanel />);
    await screen.findByText(/items indexed/);
    await search("nothing");
    expect(await screen.findByText("No matches")).toBeInTheDocument();
    expect(screen.queryByText("Type a query to search")).not.toBeInTheDocument();
  });

  it("does not search for a blank query", async () => {
    render(<SearchPanel />);
    await screen.findByText(/items indexed/);
    await search("   ");
    expect(invokeMock).not.toHaveBeenCalledWith("search_all", expect.anything());
    expect(screen.getByText("Type a query to search")).toBeInTheDocument();
  });

  it("says why a search failed and lets you search again", async () => {
    backend.searchError = "index is locked";
    render(<SearchPanel />);
    await screen.findByText(/items indexed/);
    await search("plan");
    expect(await screen.findByRole("alert")).toHaveTextContent("index is locked");
    expect(screen.getByRole("button", { name: "Search" })).toBeEnabled();

    backend.searchError = null;
    backend.text = [text("note", "n1", "Plan")];
    await search("{Enter}");
    expect(await screen.findByText(/note · Plan/)).toBeInTheDocument();
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
  });

  it("reindexes and shows the new count", async () => {
    const user = userEvent.setup();
    render(<SearchPanel />);
    await screen.findByText(/12 items indexed/);
    await user.click(screen.getByRole("button", { name: "Reindex" }));
    await waitFor(() => {
      expect(screen.getByText(/40 items indexed/)).toBeInTheDocument();
    });
    expect(invokeMock).toHaveBeenCalledWith("rag_reindex");
  });
});
