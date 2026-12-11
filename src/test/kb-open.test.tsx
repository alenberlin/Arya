import { render, screen, waitFor } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { KnowledgeBasePanel } from "../knowledge/KnowledgeBasePanel";

vi.mock("@tauri-apps/api/event", () => ({
  listen: vi.fn(async () => () => {}),
}));
vi.mock("../knowledge/KbChat", () => ({ KbChat: () => null }));

const collection = (id: string, name: string) => ({
  id,
  name,
  description: "",
  createdAt: "2026-12-11T00:00:00Z",
  updatedAt: "2026-12-11T00:00:00Z",
  documentCount: 1,
  readyCount: 1,
});

vi.mock("@tauri-apps/api/core", () => ({
  invoke: vi.fn(async (cmd: string, args?: Record<string, unknown>) => {
    switch (cmd) {
      case "kb_status":
        return { embedderAvailable: true };
      case "kb_list_collections":
        return [collection("c1", "Fitness"), collection("c2", "Cooking")];
      case "kb_list_documents":
        return args?.collectionId === "c2" ? [{ id: "doc-9", collectionId: "c2" }] : [];
      case "kb_list_sessions":
      case "kb_get_messages":
        return [];
      default:
        return null;
    }
  }),
}));

describe("KnowledgeBasePanel open requests", () => {
  beforeEach(() => {
    localStorage.clear();
    // A narrow window, where the documents panel starts closed.
    window.innerWidth = 900;
  });

  // B7: a document result from Search used to land on whichever collection was
  // first, with the documents hidden.
  it("selects the collection holding the requested document and shows its documents", async () => {
    const onOpenConsumed = vi.fn();
    render(<KnowledgeBasePanel openDocumentId="doc-9" onOpenConsumed={onOpenConsumed} />);
    expect(await screen.findByRole("heading", { level: 2, name: "Cooking" })).toBeInTheDocument();
    await waitFor(() =>
      expect(document.getElementById("kb-docs-panel")).not.toHaveClass("collapsed"),
    );
    expect(onOpenConsumed).toHaveBeenCalled();
  });

  it("says so when the requested document is gone", async () => {
    render(<KnowledgeBasePanel openDocumentId="doc-missing" onOpenConsumed={vi.fn()} />);
    expect(
      await screen.findByText("That document is no longer in your knowledge base."),
    ).toBeInTheDocument();
  });
});
