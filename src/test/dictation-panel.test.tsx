import { act, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { DictationPanel } from "../dictation/DictationPanel";
import type { DictationSettings, DictationStatus } from "../lib/dictation";

// `listen` is called by the panel to refresh the history on `dictation:state`,
// but the test environment has no Tauri runtime — mock it as a no-op so the
// effect runs without throwing on `window.__TAURI_INTERNALS__`.
type Listener = (event: { payload: unknown }) => void;
const eventListeners = new Map<string, Set<Listener>>();

vi.mock("@tauri-apps/api/event", () => ({
  listen: vi.fn(async (name: string, callback: Listener) => {
    const set = eventListeners.get(name) ?? new Set<Listener>();
    set.add(callback);
    eventListeners.set(name, set);
    return () => set.delete(callback);
  }),
}));

const state = {
  // `satisfies` pins this to the real shape, so a future field added to
  // DictationSettings fails the build here instead of testing against undefined.
  settings: {
    shortcut: "ctrl+alt+d",
    loadWarning: null as string | null,
    mode: "push-to-talk",
    style: "standard",
    polish: "clean",
    language: "en" as string | null,
    microphone: null,
    speechModel: "whisper-large-v3-turbo-q5_0",
    tone: "neutral",
    streaming: false,
    cleanupModel: null,
    ollamaUrl: "http://127.0.0.1:11434",
    translate: null as string | null,
    translateProvider: "local",
    translateModel: null,
    lowPower: false,
  } satisfies DictationSettings,
  recoveryWarning: null as string | null,
  saved: [] as unknown[],
  recovery: [] as boolean[],
  failProfiles: false,
  failSettings: false,
  hasAudio: true,
  retranscribe: null as null | (() => Promise<string>),
  retranscribed: [] as string[],
  deletedIds: [] as string[],
  rejectSave: null as string | null,
  history: null as null | ((offset: number) => Promise<unknown[]>),
  status: {
    accessibilityTrusted: false,
    inputMonitoringGranted: true,
    inputMonitoringState: "authorized",
    signatureTrusted: true,
    trigger: { tapCreated: true, eventsSeen: 3, lastEventAgeMs: 120 },
    recording: false,
    inputDevices: ["MacBook Pro Microphone"],
  } as DictationStatus,
};

vi.mock("@tauri-apps/api/core", () => ({
  invoke: vi.fn(async (cmd: string, args?: Record<string, unknown>) => {
    switch (cmd) {
      case "get_dictation_settings":
        if (state.failSettings) throw new Error("settings unavailable");
        return state.settings;
      case "set_dictation_settings":
        if (state.rejectSave) throw new Error(state.rejectSave);
        state.saved.push(args?.settings);
        state.recovery.push(args?.replaceCorrupt === true);
        if (args?.replaceCorrupt) state.settings.loadWarning = null;
        return undefined;
      case "dictation_status":
        return state.status;
      case "list_dictation_history":
        if (state.history)
          return {
            items: await state.history(Number(args?.offset ?? 0)),
            recoveryWarning: state.recoveryWarning,
          };
        return {
          items: [
            {
              id: "h1",
              rawText: "um hello there",
              cleanText: "Hello there.",
              appBundleId: "com.apple.TextEdit",
              durationMs: 1800,
              asrMs: 120,
              createdAt: "2026-07-03T00:00:00Z",
              hasAudio: state.hasAudio,
            },
          ],
          recoveryWarning: state.recoveryWarning,
        };
      case "delete_dictation_history_item":
        state.deletedIds.push(String(args?.id));
        return undefined;
      case "retranscribe_dictation":
        state.retranscribed.push(String(args?.id));
        if (state.retranscribe) return state.retranscribe();
        return "Hello there, again.";
      case "list_dictionary_entries":
        return [{ id: "d1", pattern: "k8s", replacement: "Kubernetes" }];
      case "list_speaker_profiles":
        if (state.failProfiles) throw new Error("profiles unavailable");
        return [{ id: "p1", name: "Alen", createdAt: "2026-07-03T00:00:00Z" }];
      case "list_all_dictation_translations":
        return [];
      default:
        throw new Error(`unexpected command ${cmd}`);
    }
  }),
}));

function setWindowWidth(width: number) {
  act(() => {
    Object.defineProperty(window, "innerWidth", { configurable: true, value: width });
    window.dispatchEvent(new Event("resize"));
  });
}

/** Press `button` in the confirmation dialog whose name matches `title`. */
async function confirmIn(title: RegExp, button: string) {
  const dialog = await screen.findByRole("dialog", { name: title });
  await userEvent.click(within(dialog).getByRole("button", { name: button }));
}

describe("dictation panel", () => {
  beforeEach(() => {
    setWindowWidth(1024);
    state.saved = [];
    state.recovery = [];
    state.settings.loadWarning = null;
    state.failProfiles = false;
    state.failSettings = false;
    state.hasAudio = true;
    state.retranscribe = null;
    state.retranscribed = [];
    state.deletedIds = [];
    state.rejectSave = null;
    state.history = null;
    state.settings.translate = null;
    state.settings.language = "en";
    state.settings.shortcut = "ctrl+alt+d";
    state.settings.mode = "push-to-talk";
    state.recoveryWarning = null;
    state.status = {
      accessibilityTrusted: false,
      inputMonitoringGranted: true,
      inputMonitoringState: "authorized",
      signatureTrusted: true,
      trigger: { tapCreated: true, eventsSeen: 3, lastEventAgeMs: 120 },
      recording: false,
      inputDevices: ["MacBook Pro Microphone"],
    };
  });

  it("keeps saved history visible alongside a recovery warning", async () => {
    state.recoveryWarning =
      "One recovery file could not be restored; saved history is still available.";
    render(<DictationPanel />);
    expect(await screen.findByText("Hello there.")).toBeVisible();
    expect(await screen.findByText(state.recoveryWarning)).toBeVisible();
  });

  it("re-transcribes a row that still has its audio and says it is working", async () => {
    let finish: (text: string) => void = () => undefined;
    state.retranscribe = () => new Promise<string>((resolve) => (finish = resolve));
    render(<DictationPanel />);
    await userEvent.click(await screen.findByRole("button", { name: "Re-transcribe" }));
    await confirmIn(/Replace this dictation/, "Re-transcribe");
    expect(await screen.findByRole("button", { name: "Transcribing…" })).toBeDisabled();
    expect(state.retranscribed).toEqual(["h1"]);
    await act(async () => finish("Hello there, again."));
    expect(await screen.findByRole("button", { name: "Re-transcribe" })).toBeEnabled();
    expect(screen.getByText(/history text was replaced/)).toBeVisible();
  });

  it("shows why a re-transcription failed and lets the user retry", async () => {
    state.retranscribe = async () => {
      throw new Error("No speech was recognized in this recording.");
    };
    render(<DictationPanel />);
    await userEvent.click(await screen.findByRole("button", { name: "Re-transcribe" }));
    await confirmIn(/Replace this dictation/, "Re-transcribe");
    expect(await screen.findByText(/No speech was recognized/)).toBeVisible();
    expect(screen.getByRole("button", { name: "Re-transcribe" })).toBeEnabled();
  });

  it("offers no re-transcribe button once the audio is gone", async () => {
    state.hasAudio = false;
    render(<DictationPanel />);
    await screen.findByText("Hello there.");
    expect(screen.queryByRole("button", { name: "Re-transcribe" })).toBeNull();
  });

  it("renders settings, history, dictionary, and the accessibility warning", async () => {
    render(<DictationPanel />);
    expect(await screen.findByLabelText("dictation hotkey")).toHaveValue("ctrl+alt+d");
    expect(screen.getByText("Hello there.")).toBeInTheDocument();
    expect(screen.getByText(/k8s → Kubernetes/)).toBeInTheDocument();
    expect(screen.getByText(/Accessibility permission is required/)).toBeInTheDocument();
  });

  it("says so when the build's signature is untrusted", async () => {
    // A build macOS does not trust can never hold a privacy grant, so sending
    // the user to System Settings again would be a dead end.
    state.status.signatureTrusted = false;
    render(<DictationPanel />);
    expect(
      await screen.findByText(/signed with a certificate macOS does not trust/),
    ).toBeInTheDocument();
  });

  it("tells the user to remove and re-add the app when accessibility is missing", async () => {
    render(<DictationPanel />);
    expect(await screen.findByText(/remove Arya and add it again/)).toBeInTheDocument();
  });

  it("distinguishes a denied input-monitoring grant from an undetermined one", async () => {
    state.settings.shortcut = "right shift";
    state.status.inputMonitoringGranted = false;
    state.status.inputMonitoringState = "denied";
    const { unmount } = render(<DictationPanel />);
    expect(await screen.findByText(/Input Monitoring is not granted/)).toBeInTheDocument();
    unmount();

    state.status.inputMonitoringState = "not-determined";
    render(<DictationPanel />);
    expect(await screen.findByText(/Input Monitoring permission is required/)).toBeInTheDocument();
  });

  it("reports whether the Right-Shift trigger is installed", async () => {
    state.settings.shortcut = "right shift";
    state.status.inputMonitoringGranted = false;
    state.status.inputMonitoringState = "not-determined";
    state.status.trigger = { tapCreated: false, eventsSeen: 0, lastEventAgeMs: null };
    render(<DictationPanel />);
    expect(await screen.findByText(/The trigger is not installed yet/)).toBeInTheDocument();
  });

  it("keeps successful history visible when an auxiliary request fails", async () => {
    state.failProfiles = true;
    render(<DictationPanel />);
    expect(await screen.findByText("Hello there.")).toBeInTheDocument();
    expect(await screen.findByText(/profiles unavailable/)).toBeInTheDocument();
  });

  it("shows history even when settings cannot load", async () => {
    state.failSettings = true;
    render(<DictationPanel />);
    expect(await screen.findByText("Hello there.")).toBeInTheDocument();
    expect(await screen.findByText(/Settings unavailable/)).toBeInTheDocument();
  });

  it("rejects an old history response after a newer refresh completes", async () => {
    let finishOld!: (rows: unknown[]) => void;
    const old = new Promise<unknown[]>((resolve) => {
      finishOld = resolve;
    });
    state.history = vi
      .fn()
      .mockReturnValueOnce(old)
      .mockResolvedValue([{ id: "new", cleanText: "Newest", durationMs: 100, asrMs: 0 }]);
    render(<DictationPanel />);
    await screen.findByLabelText("dictation hotkey");
    fireEvent.focus(window);
    await screen.findByText("Newest");
    await act(async () =>
      finishOld([{ id: "old", cleanText: "Stale", durationMs: 100, asrMs: 0 }]),
    );
    expect(screen.queryByText("Stale")).not.toBeInTheDocument();
  });

  it("loads older history beyond the first 200 rows", async () => {
    state.history = vi.fn(async (offset) =>
      Array.from({ length: offset === 0 ? 200 : 1 }, (_, i) => ({
        id: `${offset + i}`,
        cleanText: `History ${offset + i}`,
        durationMs: 100,
        asrMs: 0,
      })),
    );
    render(<DictationPanel />);
    await screen.findByText("History 199");
    fireEvent.click(screen.getByText("Load older dictations", { selector: "button" }));
    expect(await screen.findByText("History 200")).toBeInTheDocument();
    expect(state.history).toHaveBeenLastCalledWith(200);
    expect(
      screen.queryByText("Load older dictations", { selector: "button" }),
    ).not.toBeInTheDocument();
  });

  it("persists a mode change", async () => {
    const user = userEvent.setup();
    render(<DictationPanel />);
    await screen.findByLabelText("dictation hotkey");
    await user.selectOptions(screen.getByRole("combobox", { name: /^mode$/i }), "toggle");
    await waitFor(() => {
      expect(state.saved).toHaveLength(1);
      expect((state.saved[0] as { mode: string }).mode).toBe("toggle");
    });
  });

  it("persists a recognition model change", async () => {
    const user = userEvent.setup();
    render(<DictationPanel />);
    await screen.findByLabelText("dictation hotkey");

    await user.selectOptions(
      screen.getByRole("combobox", { name: /recognition model/i }),
      "whisper-base.en",
    );

    await waitFor(() => {
      expect(state.saved).toHaveLength(1);
      expect((state.saved[0] as { speechModel: string }).speechModel).toBe("whisper-base.en");
    });
  });
  it("requires an explicit recovery action to replace corrupt settings", async () => {
    state.settings.loadWarning = "Original settings are unreadable and preserved.";
    render(<DictationPanel />);
    expect(
      await screen.findByText("Original settings are unreadable and preserved."),
    ).toBeInTheDocument();
    expect(state.saved).toHaveLength(0);
    await userEvent.click(screen.getByRole("button", { name: "Restore default settings" }));
    await waitFor(() => expect(state.recovery).toEqual([true]));
    await waitFor(() =>
      expect(
        screen.queryByRole("button", { name: "Restore default settings" }),
      ).not.toBeInTheDocument(),
    );
  });

  // B7: a dictation result from Search or Galaxy used to switch tabs only. The
  // entry is revealed even when it sits on an older history page.
  it("reveals the dictation a Search or Galaxy result asks for", async () => {
    state.history = vi.fn(async (offset) =>
      Array.from({ length: offset === 0 ? 200 : 1 }, (_, i) => ({
        id: `${offset + i}`,
        cleanText: `History ${offset + i}`,
        durationMs: 100,
        asrMs: 0,
      })),
    );
    const onOpenConsumed = vi.fn();
    render(<DictationPanel openId="200" onOpenConsumed={onOpenConsumed} />);
    const row = (await screen.findByText("History 200")).closest("li");
    expect(row).toHaveAttribute("aria-current", "true");
    expect(screen.getByText("History 0").closest("li")).not.toHaveAttribute("aria-current");
    expect(onOpenConsumed).toHaveBeenCalled();
  });

  // U4: at the 800 px minimum window the 300 px history left the settings
  // 236 px.
  it("puts the history in a drawer below the wide layout", async () => {
    const user = userEvent.setup();
    setWindowWidth(800);
    render(<DictationPanel />);
    await screen.findByRole("heading", { name: "Dictation" });
    const toggle = screen.getByRole("button", {
      name: "Recent dictations",
      expanded: false,
    });
    const drawer = document.getElementById("dictation-history-panel") as HTMLElement;
    expect(drawer).toHaveClass("side-drawer", "right", "collapsed");
    expect(drawer).toContainElement(await screen.findByRole("list", { name: "dictation history" }));
    await user.click(toggle);
    expect(drawer).not.toHaveClass("collapsed");
  });

  it("opens the history drawer to reveal a requested dictation", async () => {
    setWindowWidth(800);
    render(<DictationPanel openId="h1" onOpenConsumed={vi.fn()} />);
    const row = (await screen.findByText("Hello there.")).closest("li");
    await waitFor(() => expect(row).toHaveAttribute("aria-current", "true"));
    expect(document.getElementById("dictation-history-panel")).not.toHaveClass("collapsed");
  });

  it("keeps the history beside the settings in the wide layout", async () => {
    setWindowWidth(1280);
    render(<DictationPanel />);
    await screen.findByRole("list", { name: "dictation history" });
    expect(screen.queryByRole("button", { name: "Recent dictations" })).not.toBeInTheDocument();
    expect(document.getElementById("dictation-history-panel")).not.toHaveClass("side-drawer");
  });

  // B19: the copy named Right Shift and English whatever the settings said.
  it("names the configured hotkey when there are no dictations yet", async () => {
    state.history = async () => [];
    render(<DictationPanel />);
    expect(await screen.findByText(/Hold Ctrl\+Alt\+D anywhere and speak/)).toBeInTheDocument();
    expect(screen.queryByText(/Right Shift/)).not.toBeInTheDocument();
  });

  it("describes translation from the configured speech language", async () => {
    state.settings.translate = "German";
    state.settings.language = "fr";
    const { unmount } = render(<DictationPanel />);
    expect(
      await screen.findByText(/You dictate in French; the text lands in German\./),
    ).toBeInTheDocument();
    unmount();
    state.settings.language = null;
    render(<DictationPanel />);
    expect(
      await screen.findByText(/Dictate in any language; the text lands in German\./),
    ).toBeInTheDocument();
  });

  it("says so when the requested dictation is gone", async () => {
    render(<DictationPanel openId="deleted" onOpenConsumed={vi.fn()} />);
    expect(
      await screen.findByText("That dictation is no longer in your history."),
    ).toBeInTheDocument();
  });

  // B10: re-transcribing replaced the saved text on the first click.
  it("asks before re-transcribing over the saved text", async () => {
    render(<DictationPanel />);
    await userEvent.click(await screen.findByRole("button", { name: "Re-transcribe" }));
    await confirmIn(/Replace this dictation/, "Cancel");
    expect(state.retranscribed).toEqual([]);
  });

  // B10: deleting a single dictation happened on the first click.
  it("asks before deleting a dictation", async () => {
    render(<DictationPanel />);
    await userEvent.click(await screen.findByRole("button", { name: "dictation actions" }));
    await userEvent.click(screen.getByRole("menuitem", { name: "Delete" }));
    await confirmIn(/Delete this dictation/, "Cancel");
    expect(state.deletedIds).toEqual([]);

    await userEvent.click(screen.getByRole("button", { name: "dictation actions" }));
    await userEvent.click(screen.getByRole("menuitem", { name: "Delete" }));
    await confirmIn(/Delete this dictation/, "Delete");
    await waitFor(() => expect(state.deletedIds).toEqual(["h1"]));
  });

  // B12: the hotkey field wrote straight into the settings, so a rejected save
  // "rolled back" to the rejected hotkey and kept showing it.
  it("restores the last saved hotkey when a save is rejected", async () => {
    const user = userEvent.setup();
    render(<DictationPanel />);
    const field = await screen.findByLabelText<HTMLInputElement>("dictation hotkey");
    const saved = field.value;
    state.rejectSave = "Unknown key: Hyper+Q";
    await user.clear(field);
    await user.type(field, "Hyper+Q");
    await user.tab();
    expect(await screen.findByText(/Unknown key: Hyper\+Q/)).toBeInTheDocument();
    expect(field).toHaveValue(saved);
  });

  // B18: recovered dictations arrive with dictation:history-changed, which
  // nothing listened to, so they stayed hidden until something else refreshed.
  it("refreshes the history when the backend reports a change", async () => {
    render(<DictationPanel />);
    await screen.findByText("Hello there.");
    state.history = async () => [
      { id: "h2", cleanText: "Recovered words.", durationMs: 100, asrMs: 0 },
    ];
    act(() => {
      for (const listener of eventListeners.get("dictation:history-changed") ?? []) {
        listener({ payload: null });
      }
    });
    expect(await screen.findByText("Recovered words.")).toBeInTheDocument();
  });

  // B16: opening the actions menu from the keyboard put it in the window corner.
  it("opens the actions menu under its button when opened from the keyboard", async () => {
    render(<DictationPanel />);
    const trigger = await screen.findByRole("button", { name: "dictation actions" });
    vi.spyOn(trigger, "getBoundingClientRect").mockReturnValue({
      left: 400,
      top: 200,
      right: 424,
      bottom: 224,
      width: 24,
      height: 24,
      x: 400,
      y: 200,
    } as DOMRect);
    trigger.focus();
    await userEvent.keyboard("{Enter}");
    const menu = await screen.findByRole("menu");
    expect(menu.style.left).toBe("400px");
    expect(menu.style.top).toBe("228px");
  });

  // U3: menus opened from the keyboard left focus on the trigger, so arrow
  // keys did nothing and screen readers never entered the menu.
  it("moves focus through the actions menu from the keyboard and back", async () => {
    const user = userEvent.setup();
    render(<DictationPanel />);
    const trigger = await screen.findByRole("button", { name: "dictation actions" });
    trigger.focus();
    await user.keyboard("{Enter}");
    expect(await screen.findByRole("menuitem", { name: "Convert to note" })).toHaveFocus();
    await user.keyboard("{ArrowDown}");
    expect(screen.getByRole("menuitem", { name: "Convert to meeting minutes" })).toHaveFocus();
    await user.keyboard("{Escape}");
    expect(screen.queryByRole("menu")).not.toBeInTheDocument();
    expect(trigger).toHaveFocus();
  });
});
