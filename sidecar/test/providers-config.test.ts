import { afterEach, expect, it, vi } from "vitest";
import { configureProviders, listOllamaModels } from "../src/providers.js";

afterEach(() => vi.unstubAllGlobals());
it("uses a changed Ollama endpoint on subsequent operations without restarting", async () => {
  const urls: string[] = [];
  vi.stubGlobal("fetch", async (url: string) => {
    urls.push(url);
    return { ok: true, json: async () => ({ models: [] }) };
  });
  configureProviders({ ollamaUrl: "http://127.0.0.1:11435/" });
  await listOllamaModels();
  configureProviders({ ollamaUrl: "http://127.0.0.1:11436" });
  await listOllamaModels();
  expect(urls).toEqual(["http://127.0.0.1:11435/api/tags", "http://127.0.0.1:11436/api/tags"]);
  expect(() => configureProviders({ ollamaUrl: "file:///tmp/a" })).toThrow();
  expect(() => configureProviders({ ollamaUrl: "https://user:secret@example.test" })).toThrow();
});
