import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { act, render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { App } from "../App";

// The Rust side has its own tests; the mock stands in for the shell so these
// tests prove UI wiring: commands out, state update, render.
interface MockNote {
  id: string;
  title: string;
  processingStatus: string;
  processingError: string | null;
  folderId: string | null;
  createdAt: string;
}

const backend: {
  notes: MockNote[];
  recorder: { state: string; elapsedMs: number };
  recovered: string[];
} = {
  notes: [],
  recorder: { state: "idle", elapsedMs: 0 },
  recovered: [],
};

vi.mock("@tauri-apps/api/event", () => ({
  listen: vi.fn(async () => () => {}),
}));

// Stub the heavy block editor (its own logic is covered separately); these
// tests exercise app-shell wiring, not the editor.
vi.mock("../notes/BlockEditor", () => ({ BlockEditor: () => null }));

// The Labs panes pull in d3-force + xyflow; the shell tests never visit them,
// but the import graph does — stub them so vitest doesn't try to load the real
// heavy modules through the lazy() boundary.
vi.mock("../galaxy/GalaxyPanel", () => ({ GalaxyPanel: () => <div data-testid="galaxy-pane" /> }));
// Shows which item the shell asked Knowledge to open.
vi.mock("../knowledge/KnowledgeBasePanel", () => ({
  KnowledgeBasePanel: ({
    openDocumentId,
    openChatId,
  }: {
    openDocumentId?: string | null;
    openChatId?: string | null;
  }) => (
    <div data-testid="knowledge-pane">
      {openDocumentId ? `document:${openDocumentId}` : ""}
      {openChatId ? `chat:${openChatId}` : ""}
    </div>
  ),
}));
vi.mock("../mindmap/MindMapPanel", () => ({
  MindMapPanel: ({ openId }: { openId?: string | null }) => (
    <div data-testid="mindmap-pane">{openId ?? ""}</div>
  ),
}));

vi.mock("@tauri-apps/api/core", () => ({
  invoke: vi.fn(async (cmd: string, args?: Record<string, unknown>) => {
    switch (cmd) {
      case "list_notes":
        return backend.notes;
      case "list_folders":
        return [];
      case "recording_status":
        return { ...backend.recorder, level: 0, sessionId: null, noteId: null };
      case "scan_recoverable_recordings":
        return [
          {
            sessionId: "s1",
            noteId: "n1",
            noteTitle: "Crashed meeting",
            partialPath: "/tmp/x.partial.wav",
            sizeBytes: 250_000,
            startedAt: "2026-07-03T00:00:00Z",
          },
        ];
      case "start_recording": {
        backend.recorder = { state: "recording", elapsedMs: 0 };
        const note: MockNote = {
          id: "rec-note",
          title: "New recording",
          processingStatus: "recording",
          processingError: null,
          folderId: null,
          createdAt: "2026-07-03T00:00:00Z",
        };
        backend.notes = [note, ...backend.notes];
        return note.id;
      }
      case "get_note":
        return {
          id: String(args?.id),
          title: "New recording",
          bodyMd: "",
          documentJson: "",
          manualNotes: "",
          processingStatus: "recording",
          processingError: null,
          folderId: null,
          createdAt: "2026-07-03T00:00:00Z",
        };
      case "get_note_turns":
        return [];
      case "list_attachments":
        return [];
      case "list_links_to":
        return [];
      case "agent_list_models":
        return ["ollama:llama3.2"];
      case "agent_list_sessions":
        return [];
      case "agent_create_session":
        return {
          id: "tray-chat",
          title: "New session",
          model: "ollama:llama3.2",
          mode: "default",
          createdAt: "2026-12-11T00:00:00Z",
          updatedAt: "2026-12-11T00:00:00Z",
        };
      case "agent_get_messages":
        return [];
      case "recover_recording":
        backend.recovered.push(String(args?.sessionId));
        return "n1";
      default:
        return null;
    }
  }),
}));

vi.mock("@tauri-apps/api/webview", () => ({
  getCurrentWebview: () => ({
    onDragDropEvent: vi.fn(async () => () => {}),
  }),
}));

/** The label of the sidebar item marked as the current page. */
function currentSurface(): string | null {
  return document.querySelector('.nav-item[aria-current="page"] .nav-label')?.textContent ?? null;
}

describe("app shell", () => {
  beforeEach(() => {
    backend.notes = [];
    backend.recorder = { state: "idle", elapsedMs: 0 };
    backend.recovered = [];
    // Skip first-run onboarding for the shell tests.
    localStorage.setItem("arya-onboarded", "true");
  });

  it("shows the brand name and the notes workspace", async () => {
    render(<App />);
    // Brand appears in the sidebar; the Notes pillar is the active nav item.
    expect(await screen.findByRole("button", { name: "record" })).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Notes" })).toBeInTheDocument();
  });

  it("marks the current view's nav item as the active page (the highlight hook)", async () => {
    // The CSS highlight is `.nav-item[aria-current="page"]`; the active pillar
    // must carry exactly that attribute and inactive pillars must not.
    render(<App />);
    const notes = await screen.findByRole("button", { name: "Notes" });
    expect(notes).toHaveAttribute("aria-current", "page");
    expect(screen.getByRole("button", { name: "Agent" })).not.toHaveAttribute("aria-current");
  });

  // U3: the account menu kept focus on its button and ignored Escape.
  it("moves focus into the account menu and closes it with Escape", async () => {
    const user = userEvent.setup();
    render(<App />);
    const account = await screen.findByRole("button", { name: /^Account/ });
    account.focus();
    await user.keyboard("{Enter}");
    expect(screen.getByRole("button", { name: /Account & models/ })).toHaveFocus();
    await user.keyboard("{ArrowDown}");
    expect(screen.getByLabelText("theme")).toHaveFocus();
    await user.keyboard("{Escape}");
    expect(screen.queryByRole("button", { name: "Close menu" })).not.toBeInTheDocument();
    expect(account).toHaveFocus();
  });

  it("closes the account menu from a click anywhere outside it", async () => {
    const user = userEvent.setup();
    render(<App />);
    await user.click(await screen.findByRole("button", { name: /^Account/ }));
    // Without `bare` the global button style shrinks the layer to a 34px strip.
    const outside = screen.getByRole("button", { name: "Close menu" });
    expect(outside).toHaveClass("bare");
    await user.click(outside);
    expect(screen.queryByRole("button", { name: "Close menu" })).not.toBeInTheDocument();
  });

  it("starts a recording and opens its note", async () => {
    const user = userEvent.setup();
    render(<App />);
    await user.click(await screen.findByRole("button", { name: "record" }));
    await waitFor(() => {
      expect(screen.getByLabelText("note title")).toHaveValue("New recording");
    });
    // U3: the Stop button used to be announced as "record".
    expect(await screen.findByRole("button", { name: "Stop recording" })).toHaveTextContent("Stop");
    expect(screen.queryByRole("button", { name: "record" })).not.toBeInTheDocument();
  });

  it("offers recovery for interrupted recordings and recovers on click", async () => {
    const user = userEvent.setup();
    render(<App />);
    expect(await screen.findByText(/Interrupted recording found/)).toBeInTheDocument();
    await user.click(screen.getByRole("button", { name: "Recover" }));
    await waitFor(() => {
      expect(backend.recovered).toEqual(["s1"]);
    });
  });

  // B1: every visited tab stays mounted (hidden), so a hidden Notes tab must not
  // attach a file dropped while another tab is on screen.
  it("attaches dropped files to the open note only while Notes is on screen", async () => {
    const user = userEvent.setup();
    render(<App />);
    await user.click(await screen.findByRole("button", { name: "record" }));
    await waitFor(() => {
      expect(screen.getByLabelText("note title")).toHaveValue("New recording");
    });
    const dropFile = () => {
      const event = new Event("drop", { bubbles: true, cancelable: true });
      Object.defineProperty(event, "dataTransfer", {
        // jsdom's File has no arrayBuffer(), which attachDroppedFile reads.
        value: {
          types: ["Files"],
          files: [{ name: "a.txt", size: 1, arrayBuffer: async () => new ArrayBuffer(1) }],
        },
      });
      act(() => {
        window.dispatchEvent(event);
      });
    };
    const attachCalls = () =>
      vi.mocked(invoke).mock.calls.filter(([cmd]) => cmd === "attach_dropped_file").length;

    // Positive control: proves the drop reaches Notes when it is the visible tab.
    dropFile();
    await waitFor(() => expect(attachCalls()).toBe(1));

    await user.click(screen.getByRole("button", { name: "Search" }));
    dropFile();
    // Let any async attach chain settle before asserting it never ran.
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 20));
    });
    expect(attachCalls()).toBe(1);
  });

  // B2: a routine's approval must be noticed from any tab, not only inside Agent.
  it("badges the Agent nav item while tool approvals are pending", async () => {
    render(<App />);
    const agentNav = await screen.findByRole("button", { name: /^Agent/ });
    expect(agentNav).toHaveAccessibleName("Agent");
    const agentListener = () =>
      // Mock calls accumulate across tests; the newest is this render's listener.
      vi
        .mocked(listen)
        .mock.calls.filter(([name]) => name === "agent:event")
        .at(-1)?.[1];
    await waitFor(() => expect(agentListener()).toBeDefined());
    act(() => {
      agentListener()?.({
        event: "agent:event",
        id: 1,
        payload: {
          sessionId: "routine-1",
          event: {
            kind: "tool-approval-required",
            callId: "c1",
            name: "shell",
            args: {},
            description: "Run ls",
          },
        },
      });
    });
    expect(agentNav).toHaveAccessibleName("Agent 1 pending approval");
  });

  // B5: the second `g` used to restart the prefix, so `g g` never reached Galaxy.
  it("jumps to Galaxy on g g", async () => {
    const user = userEvent.setup();
    render(<App />);
    await screen.findByRole("button", { name: "record" });
    await user.keyboard("gg");
    expect(await screen.findByTestId("galaxy-pane")).toBeVisible();
    // Other g-prefixed jumps still work after it.
    await user.keyboard("gn");
    expect(screen.getByRole("button", { name: "Notes" })).toHaveAttribute("aria-current", "page");
  });

  // U6: the sheet and the key handler are two lists; every jump the sheet
  // promises must land on the surface it names.
  it("lands on every surface the shortcut sheet lists", async () => {
    localStorage.setItem("arya-labs-open", "true");
    const user = userEvent.setup();
    render(<App />);
    await screen.findByRole("button", { name: "record" });

    await user.keyboard("?");
    const sheet = await screen.findByRole("dialog", { name: "Keyboard shortcuts" });
    const jumps = Array.from(sheet.querySelectorAll(".cheat-row"))
      .map((row) => ({
        keys: row.querySelector(".cheat-keys")?.textContent ?? "",
        label: row.querySelector(".cheat-label")?.textContent ?? "",
      }))
      .filter(({ keys }) => /^g [a-z]$/.test(keys));
    await user.keyboard("{Escape}");
    expect(jumps.map((j) => j.label)).toEqual([
      "Notes",
      "Dictation",
      "Agent",
      "Search",
      "Knowledge",
      "Galaxy",
      "Mind Map",
    ]);

    // Leave Notes first; the jumps are all different surfaces, so each one in
    // turn must change the screen.
    await user.keyboard("gd");
    expect(currentSurface()).toBe("Dictation");
    for (const { keys, label } of jumps) {
      await user.keyboard(keys.replace(" ", ""));
      await waitFor(() => {
        expect(currentSurface()).toBe(label);
      });
    }
    localStorage.removeItem("arya-labs-open");
  });

  it("leaves shortcut letters alone while typing or with a modifier held", async () => {
    const user = userEvent.setup();
    render(<App />);
    await screen.findByRole("button", { name: "record" });
    await user.keyboard("gs");
    expect(currentSurface()).toBe("Search");

    const query = await screen.findByLabelText("search query");
    await user.click(query);
    await user.keyboard("gn");
    expect(query).toHaveValue("gn");
    expect(currentSurface()).toBe("Search");

    query.blur();
    await user.keyboard("{Meta>}g{/Meta}n");
    await user.keyboard("{Control>}g{/Control}n");
    await user.keyboard("{Alt>}g{/Alt}n");
    expect(currentSurface()).toBe("Search");
  });

  it("forgets a g prefix that is not followed quickly", async () => {
    const user = userEvent.setup();
    render(<App />);
    await screen.findByRole("button", { name: "record" });
    await user.keyboard("gs");
    expect(currentSurface()).toBe("Search");

    await user.keyboard("g");
    // The prefix lasts 800 ms (App.tsx); real time keeps the app's own async
    // work running normally.
    await act(() => new Promise((resolve) => setTimeout(resolve, 850)));
    await user.keyboard("n");
    expect(currentSurface()).toBe("Search");
  });

  it("toggles the shortcut sheet with ?", async () => {
    const user = userEvent.setup();
    render(<App />);
    await screen.findByRole("button", { name: "record" });
    await user.keyboard("?");
    expect(await screen.findByRole("dialog", { name: "Keyboard shortcuts" })).toBeInTheDocument();
    await user.keyboard("?");
    expect(screen.queryByRole("dialog", { name: "Keyboard shortcuts" })).not.toBeInTheDocument();
  });

  // U3: the sheet has no controls, so Tab used to walk out into the app behind it.
  it("keeps keyboard focus inside the shortcut sheet", async () => {
    const user = userEvent.setup();
    render(<App />);
    await screen.findByRole("button", { name: "record" });
    await user.keyboard("?");
    const sheet = await screen.findByRole("dialog", { name: "Keyboard shortcuts" });
    expect(sheet).toHaveFocus();
    await user.tab();
    expect(sheet).toHaveFocus();
    await user.keyboard("{Escape}");
    expect(screen.queryByRole("dialog", { name: "Keyboard shortcuts" })).not.toBeInTheDocument();
  });

  // B7: a Search or Galaxy result used to switch tabs without opening the item.
  it("hands an opened result to its owning surface", async () => {
    render(<App />);
    await screen.findByRole("button", { name: "record" });
    act(() => {
      window.dispatchEvent(
        new CustomEvent("arya:open-node", { detail: { kind: "mindmap", id: "map-42" } }),
      );
    });
    const pane = await screen.findByTestId("mindmap-pane");
    expect(pane).toBeVisible();
    expect(pane).toHaveTextContent("map-42");
  });

  it("opens a Knowledge chat that Galaxy asks for in Knowledge", async () => {
    render(<App />);
    await screen.findByRole("button", { name: "record" });
    act(() => {
      window.dispatchEvent(
        new CustomEvent("arya:open-node", { detail: { kind: "kbchat", id: "chat-7" } }),
      );
    });
    const pane = await screen.findByTestId("knowledge-pane");
    expect(pane).toBeVisible();
    expect(pane).toHaveTextContent("chat:chat-7");
  });

  // B8: the tray's "New agent session" used to switch tabs without a new chat.
  it("starts a new chat from the tray", async () => {
    render(<App />);
    await screen.findByRole("button", { name: "record" });
    const trayListener = () =>
      vi
        .mocked(listen)
        .mock.calls.filter(([name]) => name === "tray:new-session")
        .at(-1)?.[1];
    await waitFor(() => expect(trayListener()).toBeDefined());
    act(() => {
      trayListener()?.({ event: "tray:new-session", id: 1, payload: null });
    });
    expect(screen.getByRole("button", { name: /^Agent/ })).toHaveAttribute("aria-current", "page");
    // A blank chat is ready to type into; it is stored with its first message.
    const composer = await screen.findByLabelText("agent composer");
    await waitFor(() => expect(composer).toHaveFocus());
    expect(invoke).not.toHaveBeenCalledWith("agent_create_session", expect.anything());
    await userEvent.setup().type(composer, "hello{Enter}");
    await waitFor(() =>
      expect(invoke).toHaveBeenCalledWith("agent_create_session", {
        model: "ollama:llama3.2",
        mode: null,
      }),
    );
  });
  it("collapses the sidebar to icons, remembers it, and expands again", async () => {
    localStorage.removeItem("arya-sidebar-collapsed");
    const user = userEvent.setup();
    const { unmount } = render(<App />);
    await screen.findByRole("button", { name: "record" });
    const app = document.querySelector(".app");
    expect(app).not.toHaveClass("sidebar-collapsed");

    const collapse = screen.getByRole("button", { name: "Collapse sidebar" });
    expect(collapse).toHaveAttribute("aria-expanded", "true");
    await user.click(collapse);
    expect(app).toHaveClass("sidebar-collapsed");
    // Labels are hidden visually when collapsed, so every item keeps its name
    // for assistive technology and shows it as a tooltip.
    const notes = screen.getByRole("button", { name: "Notes" });
    expect(notes).toHaveAttribute("title", "Notes");
    expect(notes).toHaveAttribute("aria-label", "Notes");

    unmount();
    render(<App />);
    await screen.findByRole("button", { name: "record" });
    expect(document.querySelector(".app")).toHaveClass("sidebar-collapsed");
    const expand = screen.getByRole("button", { name: "Expand sidebar" });
    expect(expand).toHaveAttribute("aria-expanded", "false");
    await user.click(expand);
    expect(document.querySelector(".app")).not.toHaveClass("sidebar-collapsed");
    expect(localStorage.getItem("arya-sidebar-collapsed")).toBe("false");
  });
});
