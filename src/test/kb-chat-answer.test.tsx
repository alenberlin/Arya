import { act, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { KbChat } from "../knowledge/KbChat";
import type { KbAnswer, KbCitation, KbMessage } from "../lib/kb";

HTMLElement.prototype.scrollTo = vi.fn();

// Captures the kb:answer-delta listener so a test can stream into it.
const events = vi.hoisted(() => ({
  handlers: new Map<string, (event: { payload: unknown }) => void>(),
}));
vi.mock("@tauri-apps/api/event", () => ({
  listen: vi.fn(async (name: string, handler: (event: { payload: unknown }) => void) => {
    events.handlers.set(name, handler);
    return () => events.handlers.delete(name);
  }),
}));

const mocks = vi.hoisted(() => ({
  ask: vi.fn(),
  get: vi.fn(),
  status: vi.fn(),
  models: vi.fn(async (): Promise<string[]> => []),
}));
vi.mock("../lib/agent", () => ({ agentListModels: mocks.models }));
vi.mock("../lib/kb", () => ({
  kbListSessions: async () => [{ id: "s", title: "Chat" }],
  kbGetMessages: mocks.get,
  kbAsk: mocks.ask,
  kbCreateSession: async () => ({ id: "s", title: "Chat" }),
  kbDeleteSession: async () => {},
  kbStatus: mocks.status,
}));

const citation: KbCitation = {
  key: "D1",
  documentId: "doc",
  filename: "Satvic Food Book.pdf",
  page: 12,
  pageEnd: 13,
  quote: "Soak almonds overnight…",
  headingPath: "BREAKFAST › SOAKED ALMONDS",
  passage: "Soak almonds overnight in water, then peel them in the morning before eating.",
};

const assistant = (content: string, citations: KbCitation[] = [citation]): KbMessage => ({
  id: "answer",
  sessionId: "s",
  role: "assistant",
  content,
  citations,
  createdAt: "",
});

const deferred = <T,>() => {
  let resolve!: (v: T) => void;
  const promise = new Promise<T>((r) => {
    resolve = r;
  });
  return { promise, resolve };
};

async function ask(question: string) {
  await waitFor(() => expect(screen.getByLabelText("Chat session")).toHaveValue("s"));
  fireEvent.change(screen.getByRole("textbox"), { target: { value: question } });
  fireEvent.keyDown(screen.getByRole("textbox"), { key: "Enter" });
  await waitFor(() => expect(mocks.ask).toHaveBeenCalled());
}

describe("knowledge answers", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    events.handlers.clear();
    mocks.get.mockResolvedValue([]);
    mocks.status.mockResolvedValue({ embedderAvailable: true, memoryNotice: null });
    mocks.models.mockResolvedValue([]);
  });

  it("warns when the chosen model may not fit in memory, for the model chosen", async () => {
    mocks.models.mockResolvedValue(["ollama:small:4b", "ollama:huge:70b"]);
    mocks.status.mockImplementation(async (model?: string) => ({
      embedderAvailable: true,
      memoryNotice: model === "huge:70b" ? "huge:70b needs about 48 GB" : null,
    }));
    render(<KbChat collectionId="c" embedderAvailable hasReadyDocs />);
    await waitFor(() => expect(mocks.status).toHaveBeenCalledWith("small:4b"));
    expect(screen.queryByRole("status")).not.toBeInTheDocument();
    fireEvent.change(screen.getByLabelText("Model"), { target: { value: "ollama:huge:70b" } });
    expect(await screen.findByRole("status")).toHaveTextContent("huge:70b needs about 48 GB");
  });

  it("streams the draft as it is written and replaces it with the checked answer", async () => {
    const answer = deferred<KbAnswer>();
    mocks.ask.mockReturnValue(answer.promise);
    render(<KbChat collectionId="c" embedderAvailable hasReadyDocs />);
    await ask("How do I soak almonds?");
    expect(screen.getByText("Searching your documents…")).toBeInTheDocument();
    const stream = events.handlers.get("kb:answer-delta");
    expect(stream).toBeDefined();
    act(() => {
      stream?.({ payload: { sessionId: "s", delta: "Soak them " } });
      stream?.({ payload: { sessionId: "s", delta: "overnight [D1]." } });
      // Another chat's stream never lands here.
      stream?.({ payload: { sessionId: "other", delta: "WRONG" } });
    });
    expect(screen.getByText(/Soak them overnight/)).toBeInTheDocument();
    expect(screen.queryByText(/WRONG/)).not.toBeInTheDocument();
    expect(screen.getByText(/sources are checked when it finishes/)).toBeInTheDocument();
    await act(async () =>
      answer.resolve({
        userMessage: { ...assistant("How do I soak almonds?", []), id: "q", role: "user" },
        assistantMessage: assistant("Soak them overnight in water [D1]."),
      }),
    );
    expect(await screen.findByText(/Soak them overnight in water/)).toBeInTheDocument();
    expect(screen.queryByText(/sources are checked when it finishes/)).not.toBeInTheDocument();
  });

  it("opens the cited passage with its pages and heading from an inline citation", async () => {
    mocks.get.mockResolvedValue([assistant("Soak them overnight [D1].")]);
    render(<KbChat collectionId="c" embedderAvailable hasReadyDocs />);
    fireEvent.click(await screen.findByRole("button", { name: "Open source D1" }));
    const pane = screen.getByRole("complementary", { name: "Source D1" });
    expect(within(pane).getByText("Satvic Food Book.pdf · pp. 12–13")).toBeInTheDocument();
    expect(within(pane).getByText("BREAKFAST › SOAKED ALMONDS")).toBeInTheDocument();
    expect(within(pane).getByText(/peel them in the morning/)).toBeInTheDocument();
    fireEvent.click(within(pane).getByRole("button", { name: "Close source" }));
    expect(screen.queryByRole("complementary", { name: "Source D1" })).not.toBeInTheDocument();
  });

  it("falls back to the short quote for answers saved before passages were kept", async () => {
    mocks.get.mockResolvedValue([
      assistant("Fact [D1].", [{ ...citation, passage: "", headingPath: "", pageEnd: null }]),
    ]);
    render(<KbChat collectionId="c" embedderAvailable hasReadyDocs />);
    fireEvent.click(await screen.findByRole("button", { name: /Satvic Food Book.pdf · p. 12/ }));
    const pane = screen.getByRole("complementary", { name: "Source D1" });
    expect(within(pane).getByText("Soak almonds overnight…")).toBeInTheDocument();
  });

  it("sends the chosen mode, and none on Auto", async () => {
    mocks.ask.mockResolvedValue({
      userMessage: { ...assistant("q", []), id: "q", role: "user" },
      assistantMessage: assistant("A [D1]."),
    });
    render(<KbChat collectionId="c" embedderAvailable hasReadyDocs />);
    await ask("Plan a menu");
    expect(mocks.ask).toHaveBeenLastCalledWith("s", "Plan a menu", undefined, undefined, []);
    fireEvent.change(screen.getByLabelText("Answer mode"), { target: { value: "apply" } });
    mocks.ask.mockClear();
    await ask("Plan a menu");
    expect(mocks.ask).toHaveBeenLastCalledWith("s", "Plan a menu", undefined, "apply", []);
  });

  it("styles Arya's own work apart from what the books say", async () => {
    mocks.get.mockResolvedValue([
      assistant(
        "## From your books\nSoak almonds overnight [D1].\n\n## Applied by Arya (not from your books)\n| Day | Lunch |\n|---|---|\n| 1 | Khichdi |\n\n## Not covered by your books\nWeight training.",
      ),
    ]);
    render(<KbChat collectionId="c" embedderAvailable hasReadyDocs />);
    const books = await screen.findByRole("region", { name: "From your books" });
    expect(within(books).getByText(/Soak almonds overnight/)).toBeInTheDocument();
    const applied = screen.getByRole("region", { name: /Applied by Arya — not from your books/ });
    expect(within(applied).getByRole("table")).toBeInTheDocument();
    expect(within(applied).getByRole("cell", { name: "Khichdi" })).toBeInTheDocument();
    const gaps = screen.getByRole("region", { name: "Not covered by your books" });
    expect(within(gaps).getByText("Weight training.")).toBeInTheDocument();
  });
});
