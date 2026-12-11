import { invoke } from "@tauri-apps/api/core";
import { act, render, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { StrictMode } from "react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { AgentActivityProvider } from "../agent/AgentActivity";
import { AgentSection } from "../agent/AgentSection";
import type { AgentEvent } from "../lib/agent";

type Listener = (event: { payload: unknown }) => void;
const listeners = new Map<string, Set<Listener>>();

vi.mock("@tauri-apps/api/event", () => ({
  listen: vi.fn(async (name: string, callback: Listener) => {
    const set = listeners.get(name) ?? new Set<Listener>();
    set.add(callback);
    listeners.set(name, set);
    return () => set.delete(callback);
  }),
}));

function emitAgent(sessionId: string, event: AgentEvent) {
  act(() => {
    for (const listener of listeners.get("agent:event") ?? []) {
      listener({ payload: { sessionId, event } });
    }
  });
}

// The sub-panels each fetch on mount; return empty/benign data so the hub can
// render any view without a live shell.
vi.mock("@tauri-apps/api/core", () => ({
  invoke: vi.fn(async (cmd: string) => {
    switch (cmd) {
      case "agent_list_models":
        return ["ollama:llama3.2"];
      case "agent_list_sessions":
        return [
          {
            id: "chat-1",
            title: "Morning chat",
            model: "ollama:llama3.2",
            mode: "default",
            createdAt: "2026-12-11T00:00:00Z",
            updatedAt: "2026-12-11T00:00:00Z",
          },
        ];
      case "agent_get_messages":
        return [];
      case "agent_create_session":
        return {
          id: "chat-new",
          title: "New session",
          model: "ollama:llama3.2",
          mode: "default",
          createdAt: "2026-12-11T00:00:00Z",
          updatedAt: "2026-12-11T00:00:00Z",
        };
      case "routine_list":
        return [];
      case "mcp_list_servers":
        return [];
      default:
        return null;
    }
  }),
}));

const renderSection = () =>
  render(
    <AgentActivityProvider>
      <AgentSection />
    </AgentActivityProvider>,
  );

describe("AgentSection", () => {
  it("folds chat, routines, MCP, and security under one Agent hub", async () => {
    const user = userEvent.setup();
    renderSection();

    // Chat is the default sub-view: the composer's New chat control is present.
    expect(await screen.findByRole("button", { name: "New chat" })).toBeInTheDocument();

    // Security surfaces the posture in plain language, without reading code.
    await user.click(screen.getByRole("tab", { name: /Security/ }));
    expect(await screen.findByText(/Sandboxed by default/)).toBeInTheDocument();
    expect(screen.getByText(/asks first/i)).toBeInTheDocument();
    expect(screen.getByText(/On-device by default/)).toBeInTheDocument();
    // B19: the claim must stay true when Ollama runs on another computer.
    expect(
      screen.getByText(/If Ollama runs on another computer, your prompts go to that server/),
    ).toBeInTheDocument();
    expect(screen.getByText(/MCP servers are opt-in/)).toBeInTheDocument();

    // Routines and MCP are reachable as sub-views, not top-level pillars.
    await user.click(screen.getByRole("tab", { name: /Routines/ }));
    expect(await screen.findByRole("button", { name: /Add routine/ })).toBeInTheDocument();

    await user.click(screen.getByRole("tab", { name: /MCP servers/ }));
    expect(await screen.findByText(/Connect external tools/)).toBeInTheDocument();

    // Back to chat.
    await user.click(screen.getByRole("tab", { name: /Chat/ }));
    expect(await screen.findByRole("button", { name: "New chat" })).toBeInTheDocument();
  });

  beforeEach(() => {
    vi.mocked(invoke).mockClear();
  });

  // B2: approvals used to live inside the chat view. Switching sub-tab unmounted
  // the listener, no card showed without an open chat, and opening a chat wiped
  // the list, so the tool auto-denied after 5 minutes.
  // U3: the sub-tabs controlled no tabpanel and ignored the arrow keys.
  it("follows the ARIA tabs pattern for the Agent sub-views", async () => {
    const user = userEvent.setup();
    renderSection();
    const chat = screen.getByRole("tab", { name: "Chat" });
    const panel = screen.getByRole("tabpanel", { name: "Chat" });
    expect(chat).toHaveAttribute("aria-controls", panel.id);
    expect(screen.getByRole("tab", { name: "Routines" })).toHaveAttribute("tabindex", "-1");
    chat.focus();
    await user.keyboard("{ArrowRight}");
    const routines = screen.getByRole("tab", { name: "Routines" });
    expect(routines).toHaveFocus();
    expect(routines).toHaveAttribute("aria-selected", "true");
    expect(screen.getByRole("tabpanel", { name: "Routines" })).toBeInTheDocument();
    await user.keyboard("{End}");
    expect(screen.getByRole("tab", { name: "Security" })).toHaveFocus();
  });

  it("keeps a routine's tool approval visible across sub-tabs and chats", async () => {
    const user = userEvent.setup();
    renderSection();
    await screen.findByRole("button", { name: "New chat" });
    await user.click(screen.getByRole("tab", { name: /Routines/ }));
    await screen.findByRole("button", { name: /Add routine/ });

    emitAgent("routine-7", {
      kind: "tool-approval-required",
      callId: "call-1",
      name: "write_file",
      args: {},
      description: "Write notes.md",
    });
    expect(await screen.findByRole("alertdialog", { name: "approve write_file" })).toBeVisible();

    await user.click(screen.getByRole("tab", { name: /Chat/ }));
    await user.click(await screen.findByRole("button", { name: "Morning chat" }));
    await screen.findByLabelText("agent composer");
    const card = screen.getByRole("alertdialog", { name: "approve write_file" });
    await user.click(within(card).getByRole("button", { name: "Allow once" }));

    await waitFor(() =>
      expect(invoke).toHaveBeenCalledWith("agent_resolve_approval", {
        sessionId: "routine-7",
        callId: "call-1",
        decision: "once",
      }),
    );
    expect(
      screen.queryByRole("alertdialog", { name: "approve write_file" }),
    ).not.toBeInTheDocument();
  });

  it("clears a session's approvals when its turn finishes", async () => {
    renderSection();
    await screen.findByRole("button", { name: "New chat" });
    emitAgent("routine-7", {
      kind: "tool-approval-required",
      callId: "call-2",
      name: "shell",
      args: {},
      description: "Run ls",
    });
    expect(await screen.findByRole("alertdialog", { name: "approve shell" })).toBeVisible();
    emitAgent("routine-7", {
      kind: "turn-finished",
      inputTokens: 0,
      outputTokens: 0,
      finishReason: "stop",
    });
    expect(screen.queryByRole("alertdialog", { name: "approve shell" })).not.toBeInTheDocument();
  });

  // B7: a chat result from Search or Galaxy must open that chat, from any sub-view.
  it("opens the chat a Search or Galaxy result asks for", async () => {
    const onOpenConsumed = vi.fn();
    const user = userEvent.setup();
    const { rerender } = renderSection();
    await screen.findByRole("button", { name: "New chat" });
    await user.click(screen.getByRole("tab", { name: /Security/ }));
    rerender(
      <AgentActivityProvider>
        <AgentSection openSessionId="chat-1" onOpenConsumed={onOpenConsumed} />
      </AgentActivityProvider>,
    );
    await waitFor(() =>
      expect(screen.getByRole("button", { name: "Morning chat" })).toHaveAttribute(
        "aria-current",
        "true",
      ),
    );
    expect(screen.getByLabelText("agent composer")).toBeInTheDocument();
    expect(onOpenConsumed).toHaveBeenCalled();
  });

  // B8: the tray's "New agent session" only switched to the Agent tab. It now
  // opens a blank chat, stored with its first message. It used to store a chat
  // at once, and under React's StrictMode one request stored two.
  it("opens a blank chat when asked to start a new one, stored when first sent", async () => {
    const user = userEvent.setup();
    const onNewChatConsumed = vi.fn();
    const view = (newChatRequested: boolean) => (
      <StrictMode>
        <AgentActivityProvider>
          <AgentSection newChatRequested={newChatRequested} onNewChatConsumed={onNewChatConsumed} />
        </AgentActivityProvider>
      </StrictMode>
    );
    const { rerender } = render(view(false));
    await user.click(await screen.findByRole("button", { name: "Morning chat" }));
    await user.click(screen.getByRole("tab", { name: /Routines/ }));

    rerender(view(true));

    const composer = await screen.findByLabelText("agent composer");
    await waitFor(() => expect(onNewChatConsumed).toHaveBeenCalled());
    rerender(view(false));
    expect(screen.getByRole("button", { name: "Morning chat" })).not.toHaveAttribute(
      "aria-current",
    );
    const created = () =>
      vi.mocked(invoke).mock.calls.filter(([cmd]) => cmd === "agent_create_session");
    expect(created()).toHaveLength(0);

    await user.type(composer, "plan my week{Enter}");

    await waitFor(() =>
      expect(invoke).toHaveBeenCalledWith("agent_send", {
        sessionId: "chat-new",
        text: "plan my week",
        attachments: null,
      }),
    );
    expect(created()).toEqual([["agent_create_session", { model: "ollama:llama3.2", mode: null }]]);
  });

  it("sends an attached document with no text and shows it on the message", async () => {
    const user = userEvent.setup();
    renderSection();
    await user.click(await screen.findByRole("button", { name: "Morning chat" }));
    await screen.findByLabelText("agent composer");
    const send = screen.getByRole("button", { name: "send" });
    expect(send).toBeDisabled();

    await user.upload(
      screen.getByTestId("attachment-input"),
      new File(["hello"], "notes.txt", { type: "text/plain" }),
    );
    await screen.findByRole("button", { name: "Remove notes.txt" });
    await waitFor(() => expect(send).toBeEnabled());
    await user.click(send);

    await waitFor(() =>
      expect(invoke).toHaveBeenCalledWith("agent_send", {
        sessionId: "chat-1",
        text: "",
        attachments: [
          {
            name: "notes.txt",
            kind: "document",
            mediaType: "text/plain",
            data: btoa("hello"),
            thumbnail: null,
          },
        ],
      }),
    );
    const conversation = screen.getByLabelText("agent conversation");
    expect(await within(conversation).findByText("notes.txt")).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Remove notes.txt" })).toBeNull();
  });

  // B15: with no chat model, "New chat" was disabled with no explanation.
  it("explains why a chat cannot be started without a model", async () => {
    const shell = vi.mocked(invoke).getMockImplementation();
    vi.mocked(invoke).mockImplementation(async (cmd: string) =>
      cmd === "agent_list_models" ? [] : cmd === "agent_list_sessions" ? [] : null,
    );
    try {
      renderSection();
      expect(await screen.findByText(/No chat model is available/)).toBeInTheDocument();
      expect(screen.getByRole("button", { name: "New chat" })).toBeDisabled();
    } finally {
      if (shell) vi.mocked(invoke).mockImplementation(shell);
    }
  });
});
