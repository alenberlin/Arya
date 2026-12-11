import { invoke } from "@tauri-apps/api/core";
import { render, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { AccountPanel } from "../account/AccountPanel";

type Progress = { id: string; received: number; total: number; done: boolean };

const progress: { emit: ((p: Progress) => void) | null } = { emit: null };

vi.mock("@tauri-apps/api/event", () => ({
  listen: vi.fn(async (_event: string, handler: (e: { payload: Progress }) => void) => {
    progress.emit = (p) => handler({ payload: p });
    return () => {};
  }),
}));

const backend = {
  keys: { openai: false, anthropic: false },
  ollama: { reachable: false, modelCount: 0, url: "http://127.0.0.1:11434" } as {
    reachable: boolean;
    modelCount: number;
    url: string;
  },
  ollamaFails: false,
  speechStatusFails: false,
  speech: [] as { id: string; fileName: string; approxBytes: number; downloaded: boolean }[],
  download: null as null | { resolve: () => void; reject: (e: unknown) => void },
};

vi.mock("@tauri-apps/api/core", () => ({
  invoke: vi.fn(async (cmd: string, args?: Record<string, unknown>) => {
    switch (cmd) {
      case "keys_status":
        return { ...backend.keys };
      case "keys_set":
        backend.keys = { ...backend.keys, [String(args?.provider)]: true };
        return { ...backend.keys };
      case "keys_clear":
        backend.keys = { ...backend.keys, [String(args?.provider)]: false };
        return { ...backend.keys };
      case "ollama_status":
        if (backend.ollamaFails) throw "ollama_status failed";
        return { ...backend.ollama };
      case "speech_models_status":
        if (backend.speechStatusFails) throw "speech_models_status failed";
        return backend.speech.map((m) => ({ ...m }));
      case "download_speech_model":
        return new Promise<void>((resolve, reject) => {
          backend.download = {
            resolve: () => {
              const model = backend.speech.find((m) => m.id === args?.id);
              if (model) model.downloaded = true;
              resolve();
            },
            reject,
          };
        });
      case "cancel_speech_download":
        backend.download?.reject("Download cancelled");
        return null;
      case "delete_speech_model": {
        const model = backend.speech.find((m) => m.id === args?.id);
        if (model) model.downloaded = false;
        return null;
      }
      default:
        return null;
    }
  }),
}));

const invokeMock = vi.mocked(invoke);

beforeEach(() => {
  invokeMock.mockClear();
  progress.emit = null;
  backend.keys = { openai: false, anthropic: false };
  backend.ollama = { reachable: false, modelCount: 0, url: "http://127.0.0.1:11434" };
  backend.ollamaFails = false;
  backend.speechStatusFails = false;
  backend.speech = [
    {
      id: "whisper-base.en",
      fileName: "ggml-base.en.bin",
      approxBytes: 148_000_000,
      downloaded: false,
    },
  ];
  backend.download = null;
});

function card(title: string): HTMLElement {
  const heading = screen.getByText(title);
  const el = heading.closest(".card");
  if (!(el instanceof HTMLElement)) throw new Error(`no card for ${title}`);
  return el;
}

describe("Account", () => {
  it("saves a key, clears the field and offers to remove it", async () => {
    const user = userEvent.setup();
    render(<AccountPanel />);
    const input = await screen.findByLabelText("OpenAI (GPT) API key");

    await user.type(input, "  sk-test-value  {Enter}");

    await waitFor(() => {
      expect(invokeMock).toHaveBeenCalledWith(
        "keys_set",
        expect.objectContaining({ provider: "openai", key: "sk-test-value" }),
      );
    });
    expect(input).toHaveValue("");
    expect(input).toHaveAttribute("placeholder", "Enter a new key to replace");
    expect(screen.getByText("Key saved")).toBeInTheDocument();

    await user.click(screen.getByRole("button", { name: "Remove" }));
    await waitFor(() => {
      expect(invokeMock).toHaveBeenCalledWith(
        "keys_clear",
        expect.objectContaining({ provider: "openai" }),
      );
    });
    expect(screen.queryByText("Key saved")).not.toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Remove" })).not.toBeInTheDocument();
  });

  it("does not save a blank key", async () => {
    const user = userEvent.setup();
    render(<AccountPanel />);
    const input = await screen.findByLabelText("Anthropic (Claude) API key");
    await user.type(input, "   ");
    const row = input.closest("div.hstack") as HTMLElement;
    expect(within(row).getByRole("button", { name: "Save" })).toBeDisabled();
    await user.type(input, "{Enter}");
    expect(invokeMock).not.toHaveBeenCalledWith("keys_set", expect.anything());
  });

  it("walks through installing Ollama when it is not detected", async () => {
    render(<AccountPanel />);
    const ollama = card("Local models (Ollama)");
    expect(await within(ollama).findByText("Not detected")).toBeInTheDocument();
    expect(within(ollama).getByText(/Install Ollama from/)).toBeInTheDocument();
    expect(within(ollama).getByText(/Configured on this Mac/)).toBeInTheDocument();
  });

  it("counts Ollama's models and says when it has none", async () => {
    const user = userEvent.setup();
    backend.ollama = { reachable: true, modelCount: 0, url: "http://127.0.0.1:11434" };
    render(<AccountPanel />);
    const ollama = card("Local models (Ollama)");
    expect(await within(ollama).findByText("Connected · 0 models")).toBeInTheDocument();
    expect(within(ollama).getByText(/no chat models yet/)).toBeInTheDocument();

    backend.ollama = { reachable: true, modelCount: 1, url: "http://127.0.0.1:11434" };
    await user.click(within(ollama).getByRole("button", { name: "Check again" }));
    expect(await within(ollama).findByText("Connected · 1 model")).toBeInTheDocument();
    expect(within(ollama).queryByText(/no chat models yet/)).not.toBeInTheDocument();
  });

  it("warns that a remote Ollama endpoint receives prompts", async () => {
    backend.ollama = { reachable: true, modelCount: 2, url: "http://192.168.1.2:11434" };
    render(<AccountPanel />);
    const ollama = card("Local models (Ollama)");
    expect(
      await within(ollama).findByText(/Configured endpoint may be remote/),
    ).toBeInTheDocument();
    expect(within(ollama).getByText("http://192.168.1.2:11434")).toBeInTheDocument();
  });

  // §4: no unhandled rejection from any user action. Check again had no catch.
  it("says why Ollama could not be checked", async () => {
    const user = userEvent.setup();
    render(<AccountPanel />);
    const ollama = card("Local models (Ollama)");
    await within(ollama).findByText("Not detected");

    backend.ollamaFails = true;
    await user.click(within(ollama).getByRole("button", { name: "Check again" }));
    expect(await within(ollama).findByRole("alert")).toHaveTextContent("ollama_status failed");
    expect(within(ollama).getByRole("button", { name: "Check again" })).toBeEnabled();
  });

  it("downloads a speech model with progress, then offers to remove it", async () => {
    const user = userEvent.setup();
    render(<AccountPanel />);
    const speech = card("Speech models (Whisper)");
    await user.click(await within(speech).findByRole("button", { name: "Download" }));

    expect(await within(speech).findByText("Downloading… 0%")).toBeInTheDocument();
    progress.emit?.({ id: "whisper-base.en", received: 37, total: 100, done: false });
    expect(await within(speech).findByText("Downloading… 37%")).toBeInTheDocument();

    backend.download?.resolve();
    expect(await within(speech).findByText("Downloaded")).toBeInTheDocument();

    await user.click(within(speech).getByRole("button", { name: "Remove" }));
    expect(await within(speech).findByRole("button", { name: "Download" })).toBeInTheDocument();
    expect(invokeMock).toHaveBeenCalledWith(
      "delete_speech_model",
      expect.objectContaining({ id: "whisper-base.en" }),
    );
  });

  it("can cancel a speech model download and try again", async () => {
    const user = userEvent.setup();
    render(<AccountPanel />);
    const speech = card("Speech models (Whisper)");
    await user.click(await within(speech).findByRole("button", { name: "Download" }));

    await user.click(await within(speech).findByRole("button", { name: "Cancel download" }));
    expect(await within(speech).findByRole("button", { name: "Download" })).toBeEnabled();
    expect(within(speech).queryByText("Downloaded")).not.toBeInTheDocument();
  });

  it("says why the model list could not refresh after a download finishes", async () => {
    render(<AccountPanel />);
    const speech = card("Speech models (Whisper)");
    await within(speech).findByRole("button", { name: "Download" });

    backend.speechStatusFails = true;
    progress.emit?.({ id: "whisper-base.en", received: 100, total: 100, done: true });
    expect(await within(speech).findByRole("alert")).toHaveTextContent(
      "speech_models_status failed",
    );
  });
});
