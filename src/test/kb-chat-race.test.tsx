import { act, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { KbChat } from "../knowledge/KbChat";
import type { KbAnswer, KbMessage } from "../lib/kb";

HTMLElement.prototype.scrollTo = vi.fn();
vi.mock("@tauri-apps/api/event", () => ({ listen: vi.fn(async () => () => {}) }));

const mocks = vi.hoisted(() => ({ get: vi.fn(), ask: vi.fn(), models: vi.fn() }));
vi.mock("../lib/agent", () => ({ agentListModels: mocks.models }));
vi.mock("../lib/kb", () => ({
  kbListSessions: async (collectionId: string) =>
    collectionId === "other"
      ? [{ id: "z", title: "Other collection" }]
      : [
          { id: "a", title: "Chat A" },
          { id: "b", title: "Chat B" },
        ],
  kbGetMessages: mocks.get,
  kbAsk: mocks.ask,
  kbCreateSession: async () => ({ id: "c", title: "Chat C" }),
  kbDeleteSession: async () => {},
  kbStatus: async () => ({ embedderAvailable: true, memoryNotice: null }),
}));
const message = (id: string, content: string): KbMessage => ({
  id,
  sessionId: id,
  role: "assistant",
  content,
  citations: [],
  createdAt: "",
});
const deferred = <T,>() => {
  let resolve!: (v: T) => void;
  const promise = new Promise<T>((r) => {
    resolve = r;
  });
  return { promise, resolve };
};

describe("knowledge session isolation", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    mocks.models.mockResolvedValue([]);
  });
  it("keeps a settled answer when returning to its collection races an older history snapshot", async () => {
    const answer = deferred<KbAnswer>();
    const history = deferred<KbMessage[]>();
    let aLoads = 0;
    mocks.get.mockImplementation((id: string) =>
      id === "a" && ++aLoads > 1 ? history.promise : Promise.resolve([]),
    );
    mocks.ask.mockReturnValue(answer.promise);
    const view = render(<KbChat collectionId="collection" embedderAvailable hasReadyDocs />);
    await waitFor(() => expect(screen.getByLabelText("Chat session")).toHaveValue("a"));
    fireEvent.change(screen.getByRole("textbox"), { target: { value: "Question A" } });
    fireEvent.keyDown(screen.getByRole("textbox"), { key: "Enter" });
    await waitFor(() => expect(mocks.ask).toHaveBeenCalled());
    view.rerender(<KbChat collectionId="other" embedderAvailable hasReadyDocs />);
    await waitFor(() => expect(screen.getByLabelText("Chat session")).toHaveValue("z"));
    view.rerender(<KbChat collectionId="collection" embedderAvailable hasReadyDocs />);
    await waitFor(() => expect(aLoads).toBe(2));
    await act(async () =>
      answer.resolve({
        userMessage: { ...message("a-user", "Question A"), role: "user" },
        assistantMessage: message("a-answer", "Answer A"),
      }),
    );
    expect(await screen.findByText("Answer A")).toBeInTheDocument();
    await act(async () => history.resolve([]));
    expect(screen.getByText("Answer A")).toBeInTheDocument();
  });
  it("offers only the Ollama models accepted by the knowledge backend", async () => {
    mocks.get.mockResolvedValue([]);
    mocks.models.mockResolvedValue(["openai:gpt-model", "ollama:local-a", "ollama:local-b"]);
    render(<KbChat collectionId="collection" embedderAvailable hasReadyDocs />);
    const picker = await screen.findByLabelText("Model");
    expect(picker).toHaveValue("ollama:local-a");
    expect(screen.queryByRole("option", { name: "openai:gpt-model" })).not.toBeInTheDocument();
  });
  it("preselects the collection's remembered model when it is still installed", async () => {
    mocks.get.mockResolvedValue([]);
    mocks.models.mockResolvedValue(["ollama:local-a", "ollama:local-b"]);
    render(<KbChat collectionId="collection" chatModel="local-b" embedderAvailable hasReadyDocs />);
    const picker = await screen.findByLabelText("Model");
    await waitFor(() => expect(picker).toHaveValue("ollama:local-b"));
  });
  it("falls back to an installed model when the remembered one is gone", async () => {
    mocks.get.mockResolvedValue([]);
    mocks.models.mockResolvedValue(["ollama:local-a", "ollama:local-b"]);
    render(<KbChat collectionId="collection" chatModel="removed" embedderAvailable hasReadyDocs />);
    const picker = await screen.findByLabelText("Model");
    await waitFor(() => expect(picker).toHaveValue("ollama:local-a"));
  });
  it("tells the panel after an answer so the remembered model is refreshed", async () => {
    mocks.get.mockResolvedValue([]);
    mocks.ask.mockResolvedValue({
      userMessage: { ...message("u", "Q"), role: "user" },
      assistantMessage: message("r", "Answer"),
    });
    const onAnswered = vi.fn();
    render(
      <KbChat collectionId="collection" embedderAvailable hasReadyDocs onAnswered={onAnswered} />,
    );
    await waitFor(() => expect(screen.getByLabelText("Chat session")).toHaveValue("a"));
    fireEvent.change(screen.getByRole("textbox"), { target: { value: "Q" } });
    fireEvent.keyDown(screen.getByRole("textbox"), { key: "Enter" });
    expect(await screen.findByText("Answer")).toBeInTheDocument();
    expect(onAnswered).toHaveBeenCalledTimes(1);
  });
  it("ignores a late A load after selecting B", async () => {
    const late = deferred<KbMessage[]>();
    mocks.get.mockImplementation((id: string) =>
      id === "a" ? late.promise : Promise.resolve([message("b", "Only B")]),
    );
    render(<KbChat collectionId="collection" embedderAvailable hasReadyDocs />);
    await waitFor(() => expect(mocks.get).toHaveBeenCalledWith("a"));
    fireEvent.change(screen.getByLabelText("Chat session"), { target: { value: "b" } });
    await screen.findByText("Only B");
    await act(async () => late.resolve([message("a", "Only A")]));
    expect(screen.queryByText("Only A")).not.toBeInTheDocument();
    expect(screen.getByText("Only B")).toBeInTheDocument();
  });

  it("keeps a background answer in A while B is selected", async () => {
    const answer = deferred<KbAnswer>();
    mocks.get.mockResolvedValue([]);
    mocks.ask.mockReturnValue(answer.promise);
    render(<KbChat collectionId="collection" embedderAvailable hasReadyDocs />);
    await waitFor(() => expect(screen.getByLabelText("Chat session")).toHaveValue("a"));
    fireEvent.change(screen.getByRole("textbox"), { target: { value: "Question A" } });
    fireEvent.keyDown(screen.getByRole("textbox"), { key: "Enter" });
    await waitFor(() => expect(mocks.ask).toHaveBeenCalled());
    fireEvent.change(screen.getByLabelText("Chat session"), { target: { value: "b" } });
    await act(async () =>
      answer.resolve({
        userMessage: { ...message("a-user", "Question A"), role: "user" },
        assistantMessage: message("a-answer", "Answer A"),
      }),
    );
    expect(screen.queryByText("Answer A")).not.toBeInTheDocument();
    fireEvent.change(screen.getByLabelText("Chat session"), { target: { value: "a" } });
    expect(await screen.findByText("Answer A")).toBeInTheDocument();
  });
});
