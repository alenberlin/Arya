import { describe, expect, it } from "vitest";
import { promptPrivacyNote } from "../agent/privacy";

// B19: the composer said "nothing leaves your Mac" for every Ollama model,
// including an Ollama endpoint on another machine.
describe("promptPrivacyNote", () => {
  it("keeps the prompt on this Mac only for an Ollama endpoint on loopback", () => {
    expect(promptPrivacyNote("ollama:llama3.2", "http://127.0.0.1:11434")).toEqual({
      text: "Ollama on this Mac — your prompt stays on this Mac",
      onThisMac: true,
    });
  });

  it("names the server for an Ollama endpoint elsewhere", () => {
    expect(promptPrivacyNote("ollama:llama3.2", "http://192.168.1.2:11434")).toEqual({
      text: "Ollama at 192.168.1.2 — your prompt is sent to that server",
      onThisMac: false,
    });
  });

  it("claims nothing about an Ollama endpoint it could not read", () => {
    expect(promptPrivacyNote("ollama:llama3.2", null)).toEqual({
      text: "Ollama — your prompt is sent to the configured Ollama server",
      onThisMac: false,
    });
  });

  it("marks cloud models", () => {
    expect(promptPrivacyNote("openai:gpt-5-mini", "http://127.0.0.1:11434")).toEqual({
      text: "Cloud model — your prompt is sent to the provider via Arya",
      onThisMac: false,
    });
  });
});
