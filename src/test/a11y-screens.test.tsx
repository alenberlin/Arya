// U3 success criterion: axe finds no violations on each top-level screen.
//
// Each screen is rendered on its own against a backend stub that returns
// populated data (a note, a dictation, a chat, a collection, stars, a map), so
// axe sees the rows, menus and states a user meets rather than empty panes.
// jsdom has no layout, so the geometry rules stay off as in a11y.test.tsx.

import { act, render, screen, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import type { ReactElement } from "react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { axe } from "vitest-axe";
import { AccountPanel } from "../account/AccountPanel";
import { AgentActivityProvider } from "../agent/AgentActivity";
import { AgentSection } from "../agent/AgentSection";
import { DictationPanel } from "../dictation/DictationPanel";
import { GalaxyPanel } from "../galaxy/GalaxyPanel";
import { KnowledgeBasePanel } from "../knowledge/KnowledgeBasePanel";
import { MindMapPanel } from "../mindmap/MindMapPanel";
import { NotesWorkspace } from "../notes/NotesWorkspace";
import { SearchPanel } from "../search/SearchPanel";

vi.mock("@tauri-apps/api/event", () => ({ listen: vi.fn(async () => () => {}) }));
vi.mock("@tauri-apps/api/webview", () => ({
  getCurrentWebview: () => ({ onDragDropEvent: vi.fn(async () => () => {}) }),
}));
vi.mock("../notes/BlockEditor", () => ({ BlockEditor: () => null }));
vi.mock("react-force-graph-2d", () => ({ default: () => null }));
// The Knowledge chat scrolls its thread with Element.scrollTo, which jsdom lacks.
HTMLElement.prototype.scrollTo = vi.fn();

const AT = "2026-12-11T09:00:00Z";
const NOTE = {
  id: "note-1",
  title: "Planning",
  processingStatus: "ready",
  processingError: null,
  folderId: null,
  createdAt: AT,
};

const FIXTURES: Record<string, unknown> = {
  // Notes
  list_notes: [NOTE],
  list_folders: [{ id: "f1", name: "Work", createdAt: AT }],
  scan_recoverable_recordings: [],
  get_note_turns: [],
  recording_status: { state: "idle", elapsedMs: 0, level: 0, sessionId: null, noteId: null },
  get_note: { ...NOTE, bodyMd: "Ship U3.", documentJson: "", manualNotes: "" },
  // Dictation
  get_dictation_settings: {
    shortcut: "right shift",
    loadWarning: null,
    mode: "push-to-talk",
    style: "standard",
    polish: "clean",
    language: "en",
    microphone: null,
    speechModel: "whisper-large-v3-turbo-q5_0",
    tone: "neutral",
    streaming: false,
    cleanupModel: null,
    ollamaUrl: "http://127.0.0.1:11434",
    translate: null,
    translateProvider: "local",
    translateModel: null,
    lowPower: false,
  },
  dictation_status: {
    accessibilityTrusted: true,
    inputMonitoringGranted: true,
    inputMonitoringState: "authorized",
    signatureTrusted: true,
    trigger: { tapCreated: true, eventsSeen: 3, lastEventAgeMs: 120 },
    recording: false,
    inputDevices: ["MacBook Pro Microphone"],
  },
  list_dictation_history: {
    items: [
      {
        id: "h1",
        rawText: "um hello there",
        cleanText: "Hello there.",
        appBundleId: "com.apple.TextEdit",
        durationMs: 1800,
        asrMs: 120,
        createdAt: AT,
        hasAudio: true,
      },
    ],
    recoveryWarning: null,
  },
  list_dictionary_entries: [{ id: "d1", pattern: "k8s", replacement: "Kubernetes" }],
  list_speaker_profiles: [{ id: "p1", name: "Sam", createdAt: AT }],
  // Agent
  agent_list_models: ["ollama:llama3.2"],
  agent_list_sessions: [
    {
      id: "s1",
      title: "Release plan",
      model: "ollama:llama3.2",
      mode: "default",
      createdAt: AT,
      updatedAt: AT,
    },
  ],
  routine_list: [
    {
      id: "r1",
      title: "Morning summary",
      prompt: "Summarise yesterday.",
      model: "ollama:llama3.2",
      mode: "default",
      intervalMinutes: 1440,
      enabled: 1,
      lastRunAt: null,
      nextRunAt: AT,
      createdAt: AT,
    },
  ],
  routine_runs: [],
  mcp_list_servers: [
    {
      id: "m1",
      name: "files",
      command: "npx",
      argsJson: "[]",
      envJson: "{}",
      enabled: 1,
      createdAt: AT,
    },
  ],
  // Search
  rag_status: { embedderAvailable: true, indexedChunks: 12 },
  // Knowledge
  kb_status: { embedderAvailable: true },
  kb_get_messages: [],
  kb_list_collections: [
    {
      id: "c1",
      name: "Handbook",
      description: "",
      createdAt: AT,
      updatedAt: AT,
      documentCount: 0,
      readyCount: 0,
    },
  ],
  // Galaxy
  galaxy_graph: {
    nodes: [
      { id: "note:n1", kind: "note", label: "Roadmap" },
      { id: "dictation:d1", kind: "dictation", label: "Standup" },
    ],
    edges: [{ source: "note:n1", target: "dictation:d1", relation: "mention" }],
  },
  // Mind Map
  list_mindmaps: [{ id: "map-a", title: "Launch", createdAt: AT, updatedAt: AT }],
  // Account
  keys_status: { anthropic: true, openai: false },
  ollama_status: { reachable: true, modelCount: 1, url: "http://127.0.0.1:11434" },
  speech_models_status: [
    {
      id: "whisper-base.en",
      fileName: "ggml-base.en.bin",
      approxBytes: 148_000_000,
      downloaded: true,
    },
  ],
};

vi.mock("@tauri-apps/api/core", () => ({
  invoke: vi.fn(async (cmd: string) => {
    if (cmd in FIXTURES) return structuredClone(FIXTURES[cmd]);
    // Anything else a screen lists starts out empty.
    if (cmd.startsWith("list_") || cmd.includes("_list_")) return [];
    return null;
  }),
}));

const AXE_OPTIONS = {
  rules: Object.fromEntries(
    ["region", "scrollable-region-focusable", "color-contrast"].map((id) => [
      id,
      { enabled: false },
    ]),
  ),
};

afterEach(() => {
  localStorage.clear();
});

/** Mounts a screen and lets its mount-time loads settle. */
async function mount(ui: ReactElement) {
  const view = await act(async () => render(ui));
  await act(async () => {
    await new Promise((resolve) => setTimeout(resolve, 0));
  });
  return view.container;
}

async function expectNoViolations(container: Element) {
  expect(await axe(container, AXE_OPTIONS)).toHaveNoViolations();
}

describe("a11y: every top-level screen", () => {
  it("Notes, with a note open", async () => {
    const user = userEvent.setup();
    const container = await mount(<NotesWorkspace />);
    const list = await screen.findByRole("list", { name: "notes" });
    await user.click(within(list).getAllByRole("button", { name: /Planning/ })[0]);
    await screen.findByRole("tabpanel", { name: "Planning" });
    await expectNoViolations(container);
  });

  it("Dictation, with a history entry", async () => {
    const container = await mount(<DictationPanel />);
    await screen.findByText("Hello there.");
    await expectNoViolations(container);
  });

  it("Agent, on the chat list and on each sub-view", async () => {
    const user = userEvent.setup();
    const container = await mount(
      <AgentActivityProvider>
        <AgentSection />
      </AgentActivityProvider>,
    );
    await screen.findByText("Release plan");
    await expectNoViolations(container);
    for (const name of ["Routines", "MCP servers", "Security"]) {
      await user.click(screen.getByRole("tab", { name }));
      await screen.findByRole("tabpanel", { name });
      await expectNoViolations(container);
    }
  });

  it("Search", async () => {
    await expectNoViolations(await mount(<SearchPanel />));
  });

  it("Knowledge, on a collection", async () => {
    const container = await mount(<KnowledgeBasePanel />);
    await screen.findAllByText("Handbook");
    await expectNoViolations(container);
  });

  it("Galaxy, with stars", async () => {
    const container = await mount(<GalaxyPanel />);
    await screen.findByRole("list", { name: "Stars" });
    await expectNoViolations(container);
  });

  it("Mind Map, with a map", async () => {
    const container = await mount(<MindMapPanel />);
    await screen.findAllByText("Launch");
    await expectNoViolations(container);
  });

  it("Account", async () => {
    const container = await mount(<AccountPanel />);
    await screen.findByLabelText("Anthropic (Claude) API key");
    await expectNoViolations(container);
  });
});
