import { render, screen } from "@testing-library/react";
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
});
