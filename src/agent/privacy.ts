import { isLoopbackEndpoint } from "../lib/modelDestination";

/** Where a chat prompt goes, worded for the line under the composer. */
export interface PromptPrivacyNote {
  text: string;
  /** True only when the prompt provably stays on this Mac (loopback Ollama). */
  onThisMac: boolean;
}

/**
 * The one statement of where an agent prompt is sent, true for each kind of
 * model: Ollama on this Mac, an Ollama endpoint on another machine, and cloud
 * providers. An `ollama:` model is only "on this Mac" when the configured
 * endpoint resolves to loopback; an unknown endpoint is never assumed local.
 *
 * @param model The chat's model id, e.g. `ollama:llama3.2` or `openai:gpt-5`.
 * @param ollamaUrl The configured Ollama endpoint, or `null` when unknown.
 */
export function promptPrivacyNote(model: string, ollamaUrl: string | null): PromptPrivacyNote {
  if (!model.startsWith("ollama:")) {
    return { text: "Cloud model — your prompt is sent to the provider via Arya", onThisMac: false };
  }
  if (ollamaUrl === null) {
    return {
      text: "Ollama — your prompt is sent to the configured Ollama server",
      onThisMac: false,
    };
  }
  if (isLoopbackEndpoint(ollamaUrl)) {
    return { text: "Ollama on this Mac — your prompt stays on this Mac", onThisMac: true };
  }
  return {
    text: `Ollama at ${endpointHost(ollamaUrl)} — your prompt is sent to that server`,
    onThisMac: false,
  };
}

function endpointHost(url: string): string {
  try {
    return new URL(url).hostname || url;
  } catch {
    return url;
  }
}
