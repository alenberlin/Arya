import { invoke } from "@tauri-apps/api/core";
import { act, render, screen } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { HudApp } from "../hud/HudApp";

type Handler = (event: { payload: unknown }) => void;
const handlers = new Map<string, Handler>();

vi.mock("@tauri-apps/api/event", () => ({
  listen: vi.fn(async (name: string, handler: Handler) => {
    handlers.set(name, handler);
    return () => handlers.delete(name);
  }),
}));

const invoked: Array<{ cmd: string; args?: Record<string, unknown> }> = [];
vi.mock("@tauri-apps/api/core", () => ({
  invoke: vi.fn(async (cmd: string, args?: Record<string, unknown>) => {
    invoked.push({ cmd, args });
    return undefined;
  }),
}));

const targetPayload = (over: Record<string, unknown> = {}) => ({
  name: "Mail",
  bundleId: "com.apple.mail",
  polish: "clean",
  style: "standard",
  pinned: false,
  ...over,
});

describe("dictation HUD", () => {
  beforeEach(() => {
    invoked.length = 0;
    vi.clearAllMocks();
  });

  it("offers Open Settings and Copy when Accessibility permission is missing", async () => {
    render(<HudApp />);
    await act(async () => {});
    act(() =>
      handlers.get("dictation:state")?.({
        payload: {
          state: "error",
          message:
            "Arya needs Accessibility permission to insert text. Enable Arya in System Settings, then dictate again.",
          text: "Saved words.",
        },
      }),
    );
    await act(async () => screen.getByRole("button", { name: "Open Settings" }).click());
    expect(invoked.some(({ cmd }) => cmd === "open_accessibility_settings")).toBe(true);
    expect(screen.getByRole("button", { name: "Copy transcript" })).toBeInTheDocument();
  });

  it("does not offer Open Settings for unrelated errors", async () => {
    render(<HudApp />);
    await act(async () => {});
    act(() =>
      handlers.get("dictation:state")?.({
        payload: { state: "error", message: "The text could not be delivered.", text: "x" },
      }),
    );
    expect(screen.queryByRole("button", { name: "Open Settings" })).toBeNull();
  });

  it("separates long recovery detail from the compact header and retains it after copying", async () => {
    render(<HudApp />);
    await act(async () => {});
    const detail =
      "Text saved. Insertion into Hermes could not be confirmed. Check the target before pasting again. ".repeat(
        8,
      );
    act(() =>
      handlers.get("dictation:state")?.({
        payload: { state: "error", message: detail, text: "These words must remain available." },
      }),
    );
    expect(screen.getByText("Dictation needs attention")).toHaveClass("hud-label");
    expect(screen.getByRole("alert")).toHaveTextContent(detail.trim());
    expect(screen.getByRole("region", { name: "Transcript to recover" })).toHaveTextContent(
      "These words must remain available.",
    );
    await act(async () => screen.getByRole("button", { name: "Copy transcript" }).click());
    expect(screen.getByRole("status")).toHaveTextContent("Transcript copied");
    expect(screen.getByRole("alert")).toHaveTextContent(detail.trim());
    expect(screen.getByRole("button", { name: "Dismiss" })).toBeInTheDocument();
    expect(invoked.some(({ cmd }) => cmd === "dictation_dismiss")).toBe(false);
  });

  it("keeps the original recovery detail and transcript when a recovery action fails", async () => {
    render(<HudApp />);
    await act(async () => {});
    act(() =>
      handlers.get("dictation:state")?.({
        payload: {
          state: "error",
          message: "Delivery unconfirmed; check Hermes",
          text: "Retained transcript",
        },
      }),
    );
    vi.mocked(invoke).mockRejectedValueOnce(new Error("Clipboard unavailable"));
    await act(async () => screen.getByRole("button", { name: "Copy transcript" }).click());
    expect(screen.getByRole("status")).toHaveTextContent(
      "Copy failed: Error: Clipboard unavailable",
    );
    expect(screen.getByRole("alert")).toHaveTextContent("Delivery unconfirmed; check Hermes");
    vi.mocked(invoke).mockRejectedValueOnce(new Error("Dismiss unavailable"));
    await act(async () => screen.getByRole("button", { name: "Dismiss" }).click());
    expect(screen.getByRole("status")).toHaveTextContent(
      "Dismiss failed: Error: Dismiss unavailable",
    );
    expect(screen.getByRole("region", { name: "Transcript to recover" })).toHaveTextContent(
      "Retained transcript",
    );
    expect(screen.queryByText("Done")).not.toBeInTheDocument();
  });
  it.each(["idle", "error"])(
    "clears a previous %s transcript when a new preflight error has no text",
    async (previousState) => {
      render(<HudApp />);
      await act(async () => {});
      act(() =>
        handlers.get("dictation:state")?.({
          payload: { state: previousState, message: null, text: "Words from the previous attempt" },
        }),
      );
      expect(screen.getByText("Words from the previous attempt")).toBeInTheDocument();
      act(() =>
        handlers.get("dictation:state")?.({
          payload: {
            state: "error",
            message: "Microphone unavailable before recording",
            text: null,
          },
        }),
      );
      expect(screen.getByRole("alert")).toHaveTextContent(
        "Microphone unavailable before recording",
      );
      expect(screen.queryByText("Words from the previous attempt")).not.toBeInTheDocument();
      expect(screen.queryByRole("button", { name: "Copy transcript" })).not.toBeInTheDocument();
      expect(screen.getByRole("button", { name: "Dismiss" })).toBeInTheDocument();
    },
  );

  it("retains failed delivery text and offers explicit copy and dismissal", async () => {
    render(<HudApp />);
    await act(async () => {});
    act(() =>
      handlers.get("dictation:state")?.({
        payload: { state: "error", message: "History unavailable", text: "recover my words" },
      }),
    );
    expect(screen.getByText("recover my words")).toBeInTheDocument();
    await act(async () => screen.getByRole("button", { name: "Copy transcript" }).click());
    expect(invoked.at(-1)).toMatchObject({
      cmd: "copy_to_clipboard",
      args: { text: "recover my words" },
    });
    await act(async () => screen.getByRole("button", { name: "Dismiss" }).click());
    expect(invoked.at(-1)).toMatchObject({ cmd: "dictation_dismiss" });
  });

  it("shows recording state, destination, and error label from events", async () => {
    render(<HudApp />);
    // Wait for listeners to attach.
    await act(async () => {});
    expect(screen.getByText("Done")).toBeInTheDocument();

    act(() => {
      handlers.get("dictation:state")?.({
        payload: { state: "recording", message: null, text: null },
      });
    });
    expect(screen.getByText("Listening")).toBeInTheDocument();

    // The destination chip shows where the text will land.
    act(() => {
      handlers.get("dictation:target")?.({ payload: targetPayload() });
    });
    expect(screen.getByText("Mail")).toBeInTheDocument();

    act(() => {
      handlers.get("dictation:state")?.({
        payload: { state: "error", message: "no microphone", text: null },
      });
    });
    expect(screen.getByText("no microphone")).toBeInTheDocument();
  });

  it("cycles AI polish as a one-off session override and reveals the levels", async () => {
    invoked.length = 0;
    render(<HudApp />);
    await act(async () => {});

    act(() => {
      handlers.get("dictation:state")?.({
        payload: { state: "recording", message: null, text: null },
      });
    });
    const chip = screen.getByLabelText("AI polish: Clean");

    // One tap cycles to the next level and reveals the whole set.
    act(() => {
      chip.click();
    });
    expect(screen.getByRole("group", { name: "AI polish level" })).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Polished" })).toBeInTheDocument();
    expect(invoked.at(-1)).toMatchObject({
      cmd: "dictation_set_session_polish",
      args: { polish: "polished" },
    });

    // Picking a segment jumps straight to it and collapses the panel.
    act(() => {
      screen.getByRole("button", { name: "Raw" }).click();
    });
    expect(invoked.at(-1)).toMatchObject({
      cmd: "dictation_set_session_polish",
      args: { polish: "raw" },
    });
    expect(screen.queryByRole("group", { name: "AI polish level" })).not.toBeInTheDocument();
  });

  it("pins the current polish as the app default", async () => {
    invoked.length = 0;
    render(<HudApp />);
    await act(async () => {});

    act(() => {
      handlers.get("dictation:state")?.({
        payload: { state: "recording", message: null, text: null },
      });
      handlers.get("dictation:target")?.({
        payload: targetPayload({ name: "Slack", bundleId: "com.tinyspeck.slackmacgap" }),
      });
    });

    // Open the panel (cycles once), then pin.
    act(() => {
      screen.getByLabelText("AI polish: Clean").click();
    });
    act(() => {
      screen.getByRole("button", { name: /Pin for Slack/ }).click();
    });
    expect(invoked.some((i) => i.cmd === "dictation_pin_app")).toBe(true);
  });
});
