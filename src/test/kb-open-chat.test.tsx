import { render, screen, waitFor } from "@testing-library/react";
import { StrictMode, useCallback, useState } from "react";
import { describe, expect, it, vi } from "vitest";
import { KnowledgeBasePanel } from "../knowledge/KnowledgeBasePanel";

HTMLElement.prototype.scrollTo = vi.fn();

vi.mock("@tauri-apps/api/event", () => ({ listen: vi.fn(async () => () => {}) }));
vi.mock("../lib/agent", () => ({ agentListModels: async () => [] }));

const collection = (id: string, name: string) => ({
  id,
  name,
  description: "",
  createdAt: "",
  updatedAt: "",
  documentCount: 1,
  readyCount: 1,
});
const session = (id: string, collectionId: string, title: string) => ({
  id,
  collectionId,
  title,
  createdAt: "",
  updatedAt: "",
});

vi.mock("@tauri-apps/api/core", () => ({
  invoke: vi.fn(async (cmd: string, args?: Record<string, unknown>) => {
    switch (cmd) {
      case "kb_status":
        return { embedderAvailable: true, memoryNotice: null };
      case "kb_list_collections":
        return [collection("c1", "Health"), collection("c2", "Bodybuilding")];
      case "kb_list_sessions":
        return args?.collectionId === "c2"
          ? [session("newest", "c2", "Newest"), session("wanted", "c2", "Training frequency")]
          : [session("other", "c1", "Sleep")];
      case "kb_list_documents":
      case "kb_get_messages":
        return [];
      default:
        return null;
    }
  }),
}));

/** Holds the request the way App does: consuming it clears the prop. */
function Shell({ chatId }: { chatId: string }) {
  const [request, setRequest] = useState<string | null>(chatId);
  const consume = useCallback(() => setRequest(null), []);
  return (
    <StrictMode>
      <KnowledgeBasePanel openChatId={request} onOpenConsumed={consume} />
    </StrictMode>
  );
}

describe("opening a Knowledge chat from Galaxy", () => {
  it("shows that chat in its own collection, not the collection's newest chat", async () => {
    render(<Shell chatId="wanted" />);
    expect(
      await screen.findByRole("heading", { level: 2, name: "Bodybuilding" }),
    ).toBeInTheDocument();
    await waitFor(() => expect(screen.getByLabelText("Chat session")).toHaveValue("wanted"));
    // It stays there once everything has settled.
    await new Promise((resolve) => setTimeout(resolve, 50));
    expect(screen.getByLabelText("Chat session")).toHaveValue("wanted");
  });
});
