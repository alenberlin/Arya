import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { KbChat } from "../knowledge/KbChat";
import type { KbMessage } from "../lib/kb";

HTMLElement.prototype.scrollTo = vi.fn();

vi.mock("@tauri-apps/api/event", () => ({ listen: vi.fn(async () => () => {}) }));

const mocks = vi.hoisted(() => ({
  copy: vi.fn(async (_text: string) => {}),
  get: vi.fn(),
}));
vi.mock("../lib/dictation", () => ({ copyToClipboard: mocks.copy }));
vi.mock("../lib/agent", () => ({ agentListModels: async () => [] }));
vi.mock("../lib/kb", () => ({
  kbListSessions: async () => [{ id: "s", title: "Chat" }],
  kbGetMessages: mocks.get,
  kbAsk: vi.fn(),
  kbCreateSession: async () => ({ id: "s", title: "Chat" }),
  kbDeleteSession: async () => {},
  kbStatus: async () => ({ embedderAvailable: true, memoryNotice: null }),
}));

const message = (id: string, role: KbMessage["role"], content: string): KbMessage => ({
  id,
  sessionId: "s",
  role,
  content,
  citations: [],
  createdAt: "",
});

const QUESTION = "How often should I train each muscle?";
const ANSWER = "## Frequency\n- Train each muscle **2–4 times** a week [D1].";

function renderChat() {
  render(
    <KbChat
      collectionId="c"
      chatModel={null}
      embedderAvailable={true}
      hasReadyDocs={true}
      onAnswered={() => {}}
    />,
  );
}

describe("knowledge chat actions", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    mocks.get.mockResolvedValue([
      message("q", "user", QUESTION),
      message("a", "assistant", ANSWER),
    ]);
  });

  it("names the new-chat button in words, not just a plus", async () => {
    renderChat();
    const button = await screen.findByRole("button", { name: "New chat" });
    expect(button).toHaveTextContent("New chat");
  });

  it("copies a question and an answer from their bubbles", async () => {
    renderChat();
    fireEvent.click(await screen.findByRole("button", { name: "Copy question" }));
    await waitFor(() => expect(mocks.copy).toHaveBeenCalledWith(QUESTION));
    fireEvent.click(screen.getByRole("button", { name: "Copy answer" }));
    // The answer is copied as written (markdown), so lists and headings
    // survive a paste into a note or document.
    await waitFor(() => expect(mocks.copy).toHaveBeenLastCalledWith(ANSWER));
    // Each bubble shows its own tick.
    expect(await screen.findAllByRole("button", { name: "Copied" })).toHaveLength(2);
  });

  it("says so when copying fails", async () => {
    mocks.copy.mockRejectedValueOnce(new Error("pasteboard unavailable"));
    renderChat();
    fireEvent.click(await screen.findByRole("button", { name: "Copy answer" }));
    expect(await screen.findByRole("alert")).toHaveTextContent(/couldn't copy/i);
  });
});
