import { invoke } from "@tauri-apps/api/core";
import { fireEvent, render, screen } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { describe, expect, it, vi } from "vitest";
import { ModelSettings } from "../account/ModelSettings";

vi.mock("@tauri-apps/api/event", () => ({
  listen: vi.fn(async () => () => {}),
}));

vi.mock("@tauri-apps/api/core", () => ({
  invoke: vi.fn(async (cmd: string) => {
    switch (cmd) {
      case "keys_status":
        return { openai: false, anthropic: false };
      case "keys_set":
        throw "Keychain is locked";
      case "ollama_status":
        return { reachable: false, modelCount: 0, url: "http://127.0.0.1:11434" };
      case "speech_models_status":
        return [];
      default:
        return null;
    }
  }),
}));

describe("API keys", () => {
  // B11: a failed key save cleared nothing and said nothing.
  it("says why a key could not be saved and keeps what was typed", async () => {
    const user = userEvent.setup();
    render(<ModelSettings />);
    const field = await screen.findByPlaceholderText("sk-ant-…");
    await user.type(field, "sk-ant-test-value");
    await user.click(screen.getAllByRole("button", { name: "Save" })[0]);
    expect(await screen.findByRole("alert")).toHaveTextContent("Keychain is locked");
    expect(field).toHaveValue("sk-ant-test-value");
  });

  // U3: the key fields had no accessible name, only a placeholder.
  it("names each API key field after its provider", async () => {
    render(<ModelSettings />);
    expect(await screen.findByLabelText("Anthropic (Claude) API key")).toHaveAttribute(
      "type",
      "password",
    );
    expect(screen.getByLabelText("OpenAI (GPT) API key")).toHaveAttribute("type", "password");
  });

  // B17: `target="_blank"` links did nothing in the app's webview.
  it("opens external links in the browser through the opener plugin", async () => {
    render(<ModelSettings />);
    const link = (await screen.findAllByRole("link", { name: /Get a key/ }))[0];
    const click = new MouseEvent("click", { bubbles: true, cancelable: true });
    fireEvent(link, click);
    // The webview must not try to navigate itself to the page.
    expect(click.defaultPrevented).toBe(true);
    expect(invoke).toHaveBeenCalledWith("plugin:opener|open_url", {
      url: "https://console.anthropic.com/settings/keys",
    });

    const ollama = await screen.findByRole("link", { name: /ollama/i });
    fireEvent.click(ollama);
    expect(invoke).toHaveBeenCalledWith("plugin:opener|open_url", {
      url: "https://ollama.com/download",
    });
  });
});
