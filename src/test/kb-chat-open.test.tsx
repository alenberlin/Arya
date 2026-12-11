import { render, screen, waitFor } from "@testing-library/react";
import { StrictMode } from "react";
import { describe, expect, it, vi } from "vitest";
import { KbChat } from "../knowledge/KbChat";

HTMLElement.prototype.scrollTo = vi.fn();

vi.mock("@tauri-apps/api/event", () => ({ listen: vi.fn(async () => () => {}) }));
vi.mock("../lib/agent", () => ({ agentListModels: async () => [] }));
vi.mock("../lib/kb", () => ({
  kbListSessions: async () => [
    { id: "s1", title: "Newest chat" },
    { id: "s2", title: "Training frequency" },
  ],
  kbGetMessages: async () => [],
  kbAsk: vi.fn(),
  kbCreateSession: vi.fn(),
  kbDeleteSession: vi.fn(),
  kbStatus: async () => ({ embedderAvailable: true, memoryNotice: null }),
}));

const renderChat = (openSessionId: string | null, onSessionOpened = vi.fn()) =>
  // StrictMode as in main.tsx: effects mount twice in development.
  render(
    <StrictMode>
      <KbChat
        collectionId="c"
        embedderAvailable
        hasReadyDocs
        openSessionId={openSessionId}
        onSessionOpened={onSessionOpened}
      />
    </StrictMode>,
  );

describe("opening a Knowledge chat from elsewhere", () => {
  it("shows the requested chat instead of the newest one", async () => {
    const onSessionOpened = vi.fn();
    renderChat("s2", onSessionOpened);
    await waitFor(() => expect(screen.getByLabelText("Chat session")).toHaveValue("s2"));
    expect(onSessionOpened).toHaveBeenCalledTimes(1);
  });

  it("opens the newest chat when nothing is requested", async () => {
    renderChat(null);
    await waitFor(() => expect(screen.getByLabelText("Chat session")).toHaveValue("s1"));
  });
});
