import { APICallError } from "ai";
import { expect, it, vi } from "vitest";
import type { AgentEvent } from "../src/protocol.js";

const { stream } = vi.hoisted(() => ({ stream: vi.fn() }));
vi.mock("ai", async (original) => ({
  ...(await original<Record<string, unknown>>()),
  streamText: stream,
}));

import { Session } from "../src/session.js";

const MODEL = "ollama:hf.co/deepreinforce-ai/Ornith-1.0-35B-GGUF:Q4_K_M";

async function errorsFor(error: unknown): Promise<AgentEvent[]> {
  const events: AgentEvent[] = [];
  // As with a real failed request: the stream reports the error, then the
  // turn's final results reject too.
  const rejected = () => {
    const promise = Promise.reject(new Error("No output generated."));
    promise.catch(() => {});
    return promise;
  };
  stream.mockImplementation(() => ({
    fullStream: (async function* () {
      yield { type: "error", error };
    })(),
    finishReason: rejected(),
    totalUsage: rejected(),
    response: rejected(),
  }));
  const session = new Session(
    { sessionId: "s", workspace: "/tmp", model: MODEL, mode: "sandboxed" },
    (event) => events.push(event),
    async () => "",
  );
  await session.run("hi");
  return events.filter((e) => e.kind === "error");
}

const notFound = () =>
  new APICallError({
    message: "model 'hf.co/deepreinforce-ai/Ornith-1.0-35B-GGUF:Q4_K_M' not found",
    url: "http://127.0.0.1:11434/v1/chat/completions",
    requestBodyValues: {},
    statusCode: 404,
    responseBody: '{"error":{"type":"not_found_error"}}',
  });

it("names a chat model Ollama does not have instead of a generic failure", async () => {
  expect(await errorsFor(notFound())).toEqual([
    {
      kind: "error",
      message:
        "The model hf.co/deepreinforce-ai/Ornith-1.0-35B-GGUF:Q4_K_M isn't installed in Ollama. Pick another model under Chats and send again.",
    },
  ]);
});

it("keeps other provider failures generic, since their text may carry secrets", async () => {
  const other = new APICallError({
    message: "upstream said key sk-private-123 is invalid",
    url: "http://127.0.0.1:11434/v1/chat/completions",
    requestBodyValues: {},
    statusCode: 401,
  });
  expect(await errorsFor(other)).toEqual([
    {
      kind: "error",
      message: "Agent operation failed. Check the provider or tool configuration and retry.",
    },
  ]);
});
