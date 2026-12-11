import { render, screen, waitFor } from "@testing-library/react";
import { StrictMode, useCallback, useState } from "react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { KnowledgeBasePanel } from "../knowledge/KnowledgeBasePanel";

vi.mock("@tauri-apps/api/event", () => ({
  listen: vi.fn(async () => () => {}),
}));
vi.mock("../knowledge/KbChat", () => ({
  KbChat: ({ openSessionId }: { openSessionId?: string | null }) => (
    <div data-testid="kb-chat">{openSessionId ?? ""}</div>
  ),
}));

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
        return args?.collectionId === "c2" ? [{ id: "chat-7", title: "Pasta" }] : [];
      case "kb_get_messages":
        return [];
      default:
        return null;
    }
  }),
}));

/** Holds an open request the way App does: consuming it clears the prop. */
function Shell({
  documentId = null,
  chatId = null,
  onOpenConsumed,
}: {
  documentId?: string | null;
  chatId?: string | null;
  onOpenConsumed?: () => void;
}) {
  const [request, setRequest] = useState({ documentId, chatId });
  const consume = useCallback(() => {
    onOpenConsumed?.();
    setRequest({ documentId: null, chatId: null });
  }, [onOpenConsumed]);
  return (
    <StrictMode>
      <KnowledgeBasePanel
        openDocumentId={request.documentId}
        openChatId={request.chatId}
        onOpenConsumed={consume}
      />
    </StrictMode>
  );
}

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
    render(<Shell documentId="doc-9" onOpenConsumed={onOpenConsumed} />);
    expect(await screen.findByRole("heading", { level: 2, name: "Cooking" })).toBeInTheDocument();
    await waitFor(() =>
      expect(document.getElementById("kb-docs-panel")).not.toHaveClass("collapsed"),
    );
    expect(onOpenConsumed).toHaveBeenCalled();
  });

  it("opens a chat from Galaxy in the collection it belongs to", async () => {
    const onOpenConsumed = vi.fn();
    render(<Shell chatId="chat-7" onOpenConsumed={onOpenConsumed} />);
    expect(await screen.findByRole("heading", { level: 2, name: "Cooking" })).toBeInTheDocument();
    expect(await screen.findByTestId("kb-chat")).toHaveTextContent("chat-7");
    expect(onOpenConsumed).toHaveBeenCalled();
  });

  it("says so when the requested chat is gone", async () => {
    render(<Shell chatId="chat-missing" />);
    expect(
      await screen.findByText("That chat is no longer in your knowledge base."),
    ).toBeInTheDocument();
  });

  it("says so when the requested document is gone", async () => {
    render(<Shell documentId="doc-missing" />);
    expect(
      await screen.findByText("That document is no longer in your knowledge base."),
    ).toBeInTheDocument();
  });
});
