import { act, render, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { AgentActivityProvider } from "../agent/AgentActivity";
import { AgentPanel } from "../agent/AgentPanel";
import type { AgentEvent, AgentSession } from "../lib/agent";

const backend: {
  ollamaUrl: string;
  sessions: AgentSession[];
  sent: string[];
  /** The model each send asked the chat to switch to, if any. */
  switchedTo: (string | undefined)[];
  deleted: string[];
  failRead: boolean;
  /** Chats created through agent_create_session. */
  created: number;
  /** While set, agent_create_session waits for it. */
  createGate?: Promise<void>;
  /** Name a chat after its first message on send, as the shell does. */
  titleOnSend: boolean;
  event?: (event: { payload: { sessionId: string; event: AgentEvent } }) => void;
} = {
  ollamaUrl: "http://127.0.0.1:11434",
  sessions: [],
  sent: [],
  switchedTo: [],
  deleted: [],
  failRead: false,
  created: 0,
  titleOnSend: false,
};

vi.mock("@tauri-apps/api/event", () => ({
  listen: vi.fn(async (_name, callback) => {
    backend.event = callback;
    return () => {};
  }),
}));

vi.mock("@tauri-apps/api/core", () => ({
  invoke: vi.fn(async (cmd: string, args?: Record<string, unknown>) => {
    switch (cmd) {
      case "agent_list_models":
        return ["ollama:llama3.2", "openai:gpt-5-mini"];
      case "agent_list_sessions":
        return backend.sessions;
      case "agent_create_session": {
        backend.created += 1;
        await backend.createGate;
        const session: AgentSession = {
          id: `session-${backend.sessions.length + 1}`,
          title: `Chat ${backend.sessions.length + 1}`,
          model: String(args?.model),
          mode: "default",
          createdAt: "2026-07-06T00:00:00Z",
          updatedAt: "2026-07-06T00:00:00Z",
        };
        backend.sessions = [session, ...backend.sessions];
        return session;
      }
      case "agent_get_messages":
        if (backend.failRead) throw new Error("synthetic storage failure");
        return [];
      case "agent_send":
        backend.sent.push(String(args?.text));
        backend.switchedTo.push(args?.model as string | undefined);
        if (backend.titleOnSend) {
          backend.sessions = backend.sessions.map((s) =>
            s.id === args?.sessionId ? { ...s, title: String(args?.text) } : s,
          );
        }
        return null;
      case "agent_cancel":
        throw new Error("The agent did not answer the stop request.");
      case "agent_steer":
        throw new Error("The agent did not take the new direction.");
      case "agent_delete_session":
        backend.deleted.push(String(args?.sessionId));
        backend.sessions = backend.sessions.filter((s) => s.id !== args?.sessionId);
        return null;
      case "ollama_status":
        return { reachable: true, modelCount: 1, url: backend.ollamaUrl };
      default:
        throw new Error(`unexpected command ${cmd}`);
    }
  }),
}));

// The panel reads approvals and running state from the app-wide provider, which
// owns the one agent:event listener the mock captures.
function setWindowWidth(width: number) {
  act(() => {
    Object.defineProperty(window, "innerWidth", { configurable: true, value: width });
    window.dispatchEvent(new Event("resize"));
  });
}

const renderPanel = () =>
  render(
    <AgentActivityProvider>
      <AgentPanel />
    </AgentActivityProvider>,
  );

/** A stored chat, as agent_list_sessions returns it. */
const chat = (n: number, model = "ollama:llama3.2"): AgentSession => ({
  id: `session-${n}`,
  title: `Chat ${n}`,
  model,
  mode: "default",
  createdAt: "2026-07-06T00:00:00Z",
  updatedAt: "2026-07-06T00:00:00Z",
});

/** Opens a stored chat from the list and waits for its composer. */
async function openChat(user: ReturnType<typeof userEvent.setup>, name: string) {
  await user.click(await screen.findByRole("button", { name }));
  await screen.findByLabelText("agent composer");
}

describe("AgentPanel", () => {
  beforeEach(() => {
    setWindowWidth(1024);
    backend.ollamaUrl = "http://127.0.0.1:11434";
    backend.sessions = [];
    backend.sent = [];
    backend.switchedTo = [];
    backend.deleted = [];
    backend.failRead = false;
    backend.created = 0;
    backend.createGate = undefined;
    backend.titleOnSend = false;
  });

  it("shows local privacy copy only for local models", async () => {
    const user = userEvent.setup();
    renderPanel();

    await screen.findByLabelText("agent model");
    await user.click(screen.getByRole("button", { name: "New chat" }));

    // B19: the note now names where the prompt goes (loopback Ollama here) instead of "Running locally".
    expect(
      await screen.findByText(/Ollama on this Mac — your prompt stays on this Mac/),
    ).toBeInTheDocument();
    expect(screen.queryByText(/Cloud model/)).not.toBeInTheDocument();
    expect(document.body.textContent?.match(/Ollama · configured endpoint/g)).toHaveLength(1);
  });

  // B19: agent_send uses the model stored on the session, so the footer follows
  // the open chat. The model picker only applies to the next new chat; this test
  // used to pick a cloud model after creating a local chat and expect cloud copy.
  it("switches the footer to cloud privacy copy for cloud models", async () => {
    const user = userEvent.setup();
    renderPanel();

    await screen.findByLabelText("agent model");
    await user.selectOptions(screen.getByLabelText("agent model"), "openai:gpt-5-mini");
    await user.click(screen.getByRole("button", { name: "New chat" }));

    await waitFor(() => {
      expect(screen.getByText(/Cloud model/)).toBeInTheDocument();
    });
    expect(screen.queryByText(/Ollama on this Mac/)).not.toBeInTheDocument();
  });

  it("keeps describing the open chat's model when the new-chat picker changes", async () => {
    const user = userEvent.setup();
    backend.sessions = [chat(1)];
    renderPanel();

    await screen.findByLabelText("agent model");
    await openChat(user, "Chat 1");
    expect(await screen.findByText(/Ollama on this Mac/)).toBeInTheDocument();

    await user.selectOptions(screen.getByLabelText("agent model"), "openai:gpt-5-mini");
    expect(screen.getByText(/Ollama on this Mac/)).toBeInTheDocument();
    expect(screen.queryByText(/Cloud model/)).not.toBeInTheDocument();
  });

  it("has a multi-line composer: Shift+Enter adds a newline, Enter sends", async () => {
    const user = userEvent.setup();
    renderPanel();

    await screen.findByLabelText("agent model");
    await user.click(screen.getByRole("button", { name: "New chat" }));

    const composer = await screen.findByLabelText<HTMLTextAreaElement>("agent composer");
    // The field shows at least five lines so longer drafts are readable.
    expect(composer.rows).toBeGreaterThanOrEqual(5);

    // Shift+Enter inserts a newline without sending.
    await user.type(composer, "line one");
    await user.keyboard("{Shift>}{Enter}{/Shift}");
    await user.type(composer, "line two");
    expect(composer.value).toBe("line one\nline two");
    expect(backend.sent).toEqual([]);

    // A bare Enter submits the whole multi-line draft and clears the field.
    await user.keyboard("{Enter}");
    await waitFor(() => expect(backend.sent).toEqual(["line one\nline two"]));
    expect(composer.value).toBe("");
  });

  it("sends the draft on Cmd/Ctrl+Enter as well", async () => {
    const user = userEvent.setup();
    renderPanel();

    await screen.findByLabelText("agent model");
    await user.click(screen.getByRole("button", { name: "New chat" }));

    const composer = await screen.findByLabelText<HTMLTextAreaElement>("agent composer");
    await user.type(composer, "ship it");
    await user.keyboard("{Control>}{Enter}{/Control}");
    await waitFor(() => expect(backend.sent).toEqual(["ship it"]));
  });
  it("retains the response and offers retry when completion cannot be saved", async () => {
    const user = userEvent.setup();
    backend.sessions = [chat(1)];
    renderPanel();
    await screen.findByLabelText("agent model");
    await openChat(user, "Chat 1");
    backend.failRead = true;
    act(() =>
      backend.event?.({
        payload: {
          sessionId: "session-1",
          event: {
            kind: "persistence-failed",
            message: "Output was not saved",
            text: "recoverable response",
            finished: true,
          },
        },
      }),
    );
    expect(screen.getByText("recoverable response")).toBeInTheDocument();
    await user.click(screen.getByRole("button", { name: "Retry saving" }));
    expect(await screen.findByText("Error: synthetic storage failure")).toBeInTheDocument();
    expect(screen.getByText("recoverable response")).toBeInTheDocument();
    backend.failRead = false;
    await user.click(screen.getByRole("button", { name: "Retry saving" }));
    await waitFor(() =>
      expect(screen.queryByRole("button", { name: "Retry saving" })).not.toBeInTheDocument(),
    );
  });

  const emit = (sessionId: string, event: AgentEvent) =>
    act(() => backend.event?.({ payload: { sessionId, event } }));

  // B3: "running" belongs to one chat. Before, it was a single flag, so a new
  // chat showed the previous chat's Stop button and Stop cancelled the wrong chat.
  it("keeps the running state with its own chat", async () => {
    const user = userEvent.setup();
    backend.sessions = [chat(1)];
    renderPanel();
    await screen.findByLabelText("agent model");
    await openChat(user, "Chat 1");
    await screen.findByLabelText("agent composer");
    emit("session-1", { kind: "turn-started" });
    expect(screen.getByRole("button", { name: "Stop" })).toBeInTheDocument();

    await user.click(screen.getByRole("button", { name: "New chat" }));
    await waitFor(() =>
      expect(screen.queryByRole("button", { name: "Stop" })).not.toBeInTheDocument(),
    );
    const composer = screen.getByLabelText<HTMLTextAreaElement>("agent composer");
    await user.type(composer, "hello two{Enter}");
    await waitFor(() => expect(backend.sent).toEqual(["hello two"]));
    // The new chat is stored with its first message and is the open one.
    await waitFor(() =>
      expect(screen.getByRole("button", { name: "Chat 2" })).toHaveAttribute(
        "aria-current",
        "true",
      ),
    );
  });

  // B4: the Send button was disabled while running but Enter was not.
  it("does not send on Enter while the chat's turn is running", async () => {
    const user = userEvent.setup();
    backend.sessions = [chat(1)];
    renderPanel();
    await screen.findByLabelText("agent model");
    await openChat(user, "Chat 1");
    const composer = await screen.findByLabelText<HTMLTextAreaElement>("agent composer");
    emit("session-1", { kind: "turn-started" });
    await user.type(composer, "too soon{Enter}");
    expect(backend.sent).toEqual([]);
    expect(composer.value).toBe("too soon");

    emit("session-1", {
      kind: "turn-finished",
      inputTokens: 0,
      outputTokens: 0,
      finishReason: "stop",
    });
    await user.keyboard("{Enter}");
    await waitFor(() => expect(backend.sent).toEqual(["too soon"]));
  });

  // B4: a second Enter before the backend's turn-started arrives must not send twice.
  it("counts a just-sent message as running before the turn starts", async () => {
    const user = userEvent.setup();
    renderPanel();
    await screen.findByLabelText("agent model");
    await user.click(screen.getByRole("button", { name: "New chat" }));
    const composer = await screen.findByLabelText<HTMLTextAreaElement>("agent composer");
    await user.type(composer, "first{Enter}");
    await waitFor(() => expect(backend.sent).toEqual(["first"]));
    await user.type(composer, "second{Enter}");
    expect(backend.sent).toEqual(["first"]);
  });

  // B13: new output used to land below the fold with no scrolling at all.
  it("follows new output unless the reader has scrolled up", async () => {
    const user = userEvent.setup();
    backend.sessions = [chat(1)];
    renderPanel();
    await screen.findByLabelText("agent model");
    await openChat(user, "Chat 1");
    const log = await screen.findByRole("log", { name: "agent conversation" });
    // jsdom has no layout: give the log a fixed viewport and a growing content height.
    let contentHeight = 1000;
    Object.defineProperty(log, "clientHeight", { configurable: true, get: () => 300 });
    Object.defineProperty(log, "scrollHeight", { configurable: true, get: () => contentHeight });
    let top = 0;
    Object.defineProperty(log, "scrollTop", {
      configurable: true,
      get: () => top,
      set: (v: number) => {
        top = v;
      },
    });

    emit("session-1", { kind: "turn-started" });
    emit("session-1", { kind: "text-delta", delta: "hello" });
    expect(top).toBe(1000);

    // The reader scrolls up to re-read: new output must not yank them back down.
    top = 200;
    act(() => {
      log.dispatchEvent(new Event("scroll"));
    });
    contentHeight = 1400;
    emit("session-1", { kind: "text-delta", delta: " more" });
    expect(top).toBe(200);

    // Scrolling back to the bottom resumes following.
    top = 1100;
    act(() => {
      log.dispatchEvent(new Event("scroll"));
    });
    contentHeight = 1800;
    emit("session-1", { kind: "text-delta", delta: " again" });
    expect(top).toBe(1800);
  });

  it("formats a reply's markdown while it streams in", async () => {
    const user = userEvent.setup();
    backend.sessions = [chat(1)];
    renderPanel();
    await screen.findByLabelText("agent model");
    await openChat(user, "Chat 1");
    const log = await screen.findByRole("log", { name: "agent conversation" });
    emit("session-1", { kind: "turn-started" });
    emit("session-1", { kind: "text-delta", delta: "**Plan**\n\n- push" });
    expect(within(log).getByText("Plan").tagName).toBe("STRONG");
    expect(within(log).getByRole("listitem")).toHaveTextContent("push");
  });

  it("hides the chat list in the wide layout, even before a chat is open", async () => {
    const user = userEvent.setup();
    setWindowWidth(1280);
    renderPanel();
    await screen.findByLabelText("agent model");
    const chats = document.getElementById("agent-chats-panel") as HTMLElement;
    await user.click(screen.getByRole("button", { name: "Hide chats" }));
    expect(chats).not.toBeVisible();
    await user.click(screen.getByRole("button", { name: "Show chats" }));
    expect(chats).toBeVisible();
    localStorage.clear();
  });

  // U4: at the 800 px minimum window the 270 px chat list left the
  // conversation 266 px.
  it("puts the chat list in a drawer below the wide layout", async () => {
    const user = userEvent.setup();
    setWindowWidth(800);
    backend.sessions = [chat(1)];
    renderPanel();
    await screen.findByLabelText("agent model");
    const drawer = document.getElementById("agent-chats-panel") as HTMLElement;
    expect(drawer).toHaveClass("side-drawer", "collapsed");
    const toggle = screen.getByRole("button", { name: "Chats", expanded: false });

    await user.click(toggle);
    expect(drawer).not.toHaveClass("collapsed");
    await user.click(screen.getByRole("button", { name: "New chat" }));
    expect(drawer).toHaveClass("collapsed");

    // Picking a chat from the drawer also gives the conversation back.
    await user.click(toggle);
    await user.click(screen.getByRole("button", { name: /^Chat 1/ }));
    expect(drawer).toHaveClass("collapsed");
  });

  it("keeps the chat list beside the conversation in the wide layout", async () => {
    setWindowWidth(1280);
    renderPanel();
    await screen.findByLabelText("agent model");
    expect(screen.queryByRole("button", { name: "Chats" })).not.toBeInTheDocument();
    expect(document.getElementById("agent-chats-panel")).not.toHaveClass("side-drawer");
  });

  // B19: an Ollama endpoint on another machine was labelled "nothing leaves your Mac".
  it("says where the prompt goes for the configured Ollama endpoint", async () => {
    const user = userEvent.setup();
    backend.ollamaUrl = "http://192.168.1.2:11434";
    renderPanel();
    await screen.findByLabelText("agent model");
    await user.click(screen.getByRole("button", { name: "New chat" }));
    expect(
      await screen.findByText("Ollama at 192.168.1.2 — your prompt is sent to that server"),
    ).toBeInTheDocument();
    expect(screen.queryByText(/nothing leaves your Mac/)).not.toBeInTheDocument();
  });

  // U3: the chat actions menu could not be used from the keyboard.
  it("moves focus through the chat actions menu from the keyboard and back", async () => {
    const user = userEvent.setup();
    backend.sessions = [chat(1)];
    renderPanel();
    await screen.findByLabelText("agent model");
    const trigger = await screen.findByRole("button", { name: "actions for Chat 1" });
    trigger.focus();
    await user.keyboard("{Enter}");
    expect(await screen.findByRole("menuitem", { name: "Convert to note" })).toHaveFocus();
    await user.keyboard("{End}");
    expect(screen.getByRole("menuitem", { name: "Delete" })).toHaveFocus();
    await user.keyboard("{Escape}");
    expect(screen.queryByRole("menu")).not.toBeInTheDocument();
    expect(trigger).toHaveFocus();
  });

  // B10: deleting a chat used to happen on the first click, with no way back.
  it("asks before deleting a chat", async () => {
    const user = userEvent.setup();
    backend.sessions = [chat(1)];
    renderPanel();
    await screen.findByLabelText("agent model");
    await user.click(await screen.findByRole("button", { name: "actions for Chat 1" }));
    await user.click(screen.getByRole("menuitem", { name: "Delete" }));
    const dialog = await screen.findByRole("dialog", { name: /Delete this chat/ });
    await user.click(within(dialog).getByRole("button", { name: "Cancel" }));
    expect(backend.deleted).toEqual([]);

    await user.click(screen.getByRole("button", { name: "actions for Chat 1" }));
    await user.click(screen.getByRole("menuitem", { name: "Delete" }));
    await user.click(
      within(await screen.findByRole("dialog", { name: /Delete this chat/ })).getByRole("button", {
        name: "Delete",
      }),
    );
    await waitFor(() => expect(backend.deleted).toEqual(["session-1"]));
  });

  // B11: Steer and Stop dropped their failures, so a dead agent looked obedient.
  it("says when Stop or Steer fails", async () => {
    const user = userEvent.setup();
    backend.sessions = [chat(1)];
    renderPanel();
    await screen.findByLabelText("agent model");
    await openChat(user, "Chat 1");
    await screen.findByLabelText("agent composer");
    emit("session-1", { kind: "turn-started" });
    await user.click(screen.getByRole("button", { name: "Stop" }));
    expect(await screen.findByText(/did not answer the stop request/)).toBeInTheDocument();
    await user.type(screen.getByLabelText("steer"), "shorter");
    await user.click(screen.getByRole("button", { name: "Steer" }));
    expect(await screen.findByText(/did not take the new direction/)).toBeInTheDocument();
  });
  // Every "New chat" click used to create a stored chat at once, so chats that
  // were never used piled up as "New session" (and a doubled request made two).
  it("creates a chat only when its first message is sent", async () => {
    const user = userEvent.setup();
    renderPanel();
    await screen.findByLabelText("agent model");

    await user.click(screen.getByRole("button", { name: "New chat" }));
    const composer = await screen.findByLabelText<HTMLTextAreaElement>("agent composer");
    expect(backend.created).toBe(0);
    expect(backend.sessions).toEqual([]);

    await user.type(composer, "plan my week{Enter}");

    await waitFor(() => expect(backend.sent).toEqual(["plan my week"]));
    expect(backend.created).toBe(1);
    expect(backend.sessions.map((s) => s.model)).toEqual(["ollama:llama3.2"]);
    await waitFor(() =>
      expect(screen.getByRole("button", { name: "Chat 1" })).toHaveAttribute(
        "aria-current",
        "true",
      ),
    );
    expect(screen.getByText("plan my week")).toBeInTheDocument();
  });

  it("is ready to type into before any chat exists", async () => {
    const user = userEvent.setup();
    renderPanel();
    await screen.findByLabelText("agent model");

    const composer = await screen.findByLabelText<HTMLTextAreaElement>("agent composer");
    await user.type(composer, "hello{Enter}");

    await waitFor(() => expect(backend.sent).toEqual(["hello"]));
    expect(backend.created).toBe(1);
  });

  it("creates one chat when Enter is pressed again while it is being created", async () => {
    const user = userEvent.setup();
    let open!: () => void;
    backend.createGate = new Promise((resolve) => {
      open = resolve;
    });
    renderPanel();
    await screen.findByLabelText("agent model");
    const composer = await screen.findByLabelText<HTMLTextAreaElement>("agent composer");

    await user.type(composer, "first{Enter}");
    await user.type(composer, "second{Enter}");
    await act(async () => open());

    await waitFor(() => expect(backend.sent).toEqual(["first"]));
    expect(backend.created).toBe(1);
    expect(composer.value).toBe("second");
  });

  it("leaves the open chat for a blank one on New chat", async () => {
    const user = userEvent.setup();
    backend.sessions = [chat(1)];
    renderPanel();
    await openChat(user, "Chat 1");

    await user.click(screen.getByRole("button", { name: "New chat" }));

    expect(screen.getByRole("button", { name: "Chat 1" })).not.toHaveAttribute("aria-current");
    expect(screen.getByLabelText("agent composer")).toHaveFocus();
    expect(backend.created).toBe(0);
  });
  it("shows a new chat under the name its first message gave it", async () => {
    const user = userEvent.setup();
    backend.titleOnSend = true;
    renderPanel();
    await screen.findByLabelText("agent model");

    await user.type(await screen.findByLabelText("agent composer"), "Plan a deload week{Enter}");

    await waitFor(() =>
      expect(screen.getByRole("button", { name: "Plan a deload week" })).toHaveAttribute(
        "aria-current",
        "true",
      ),
    );
    expect(document.querySelector(".panel-title")?.textContent).toBe("Plan a deload week");
  });
  it("labels a running tool with what it works on, and keeps the label once done", async () => {
    const user = userEvent.setup();
    backend.sessions = [chat(1)];
    renderPanel();
    await openChat(user, "Chat 1");

    emit("session-1", { kind: "turn-started" });
    emit("session-1", {
      kind: "tool-call",
      callId: "c1",
      name: "search_workspace",
      args: "[arguments omitted from history]",
      label: "“deload week”",
    });
    expect(screen.getByText("“deload week”")).toBeInTheDocument();

    emit("session-1", {
      kind: "tool-result",
      callId: "c1",
      name: "search_workspace",
      result: "[output omitted from history]",
    });
    expect(screen.getByText("“deload week”")).toBeInTheDocument();
    expect(screen.queryByText(/omitted from history/)).toBeNull();
  });
  // A chat stays on the model it started with. When that model was removed
  // from Ollama, every send failed with a generic error and no way forward.
  it("continues a chat whose model is gone with the model picked under Chats", async () => {
    const user = userEvent.setup();
    backend.sessions = [chat(1, "ollama:ornith-1.0-35b")];
    renderPanel();
    await openChat(user, "Chat 1");

    const notice = await screen.findByRole("status", { name: "chat model unavailable" });
    expect(notice).toHaveTextContent(
      "This chat's model, ollama:ornith-1.0-35b, isn't available any more. Your next message continues it with ollama:llama3.2.",
    );
    await user.selectOptions(screen.getByLabelText("agent model"), "openai:gpt-5-mini");
    expect(notice).toHaveTextContent("continues it with openai:gpt-5-mini.");
    // The footer describes where the next message actually goes.
    expect(screen.getByText(/Cloud model/)).toBeInTheDocument();

    await user.type(screen.getByLabelText("agent composer"), "keep going{Enter}");

    await waitFor(() => expect(backend.sent).toEqual(["keep going"]));
    expect(backend.switchedTo).toEqual(["openai:gpt-5-mini"]);
    await waitFor(() =>
      expect(screen.queryByRole("status", { name: "chat model unavailable" })).toBeNull(),
    );
    expect(screen.getByText(/openai:gpt-5-mini · default/)).toBeInTheDocument();
  });

  it("leaves a chat on its own model while that model is available", async () => {
    const user = userEvent.setup();
    backend.sessions = [chat(1)];
    renderPanel();
    await openChat(user, "Chat 1");

    await user.type(screen.getByLabelText("agent composer"), "hello{Enter}");

    await waitFor(() => expect(backend.sent).toEqual(["hello"]));
    expect(backend.switchedTo).toEqual([undefined]);
    expect(screen.queryByRole("status", { name: "chat model unavailable" })).toBeNull();
  });
});
