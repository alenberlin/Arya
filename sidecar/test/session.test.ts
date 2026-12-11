import { expect, it, vi } from "vitest";
import type { AgentEvent } from "../src/protocol.js";

const { stream } = vi.hoisted(() => ({ stream: vi.fn() }));
vi.mock("ai", async (original) => ({
  ...(await original<Record<string, unknown>>()),
  streamText: stream,
}));

import { Session } from "../src/session.js";

const config = {
  sessionId: "s",
  workspace: "/tmp",
  model: "ollama:test",
  mode: "sandboxed" as const,
};
it("redacts split streamed credentials and retains partial output on an error", async () => {
  const events: AgentEvent[] = [];
  stream.mockImplementation(() => ({
    fullStream: (async function* () {
      yield {
        type: "tool-call",
        toolCallId: "c",
        toolName: "mcp_lookup",
        input: { nested: { secret: "synthetic-confidential" } },
      };
      yield { type: "text-delta", text: "Result: synthetic-" };
      yield { type: "text-delta", text: "confidential" };
      throw new Error("synthetic-confidential");
    })(),
  }));
  const session = new Session(
    config,
    (event) => events.push(event),
    async () => "",
  );
  await session.run("test");
  expect(JSON.stringify(events)).not.toContain("synthetic-confidential");
  expect(events).toContainEqual({ kind: "text-delta", delta: "Result: [redacted]" });
  expect(events.at(-1)).toMatchObject({ kind: "turn-finished", finishReason: "error" });
  expect(session.running).toBe(false);
});

it("does not emit terminal completion until an in-flight tool has settled", async () => {
  const events: AgentEvent[] = [];
  let release!: () => void;
  let completed = false;
  const operation = new Promise<string>((resolve) => {
    release = () => {
      completed = true;
      resolve("done");
    };
  });
  stream.mockImplementation((options) => {
    void options.tools.search_workspace.execute({ query: "q", limit: 1 }, {});
    return {
      fullStream: (async function* () {
        yield { type: "text-delta", text: "partial" };
        if (!options.abortSignal.aborted)
          await new Promise((resolve) =>
            options.abortSignal.addEventListener("abort", resolve, { once: true }),
          );
      })(),
      finishReason: Promise.resolve("stop"),
      totalUsage: Promise.resolve({}),
      response: Promise.resolve({ messages: [] }),
    };
  });
  const session = new Session(
    config,
    (event) => {
      if (event.kind === "turn-finished") expect(completed).toBe(true);
      events.push(event);
    },
    () => operation,
  );
  const run = session.run("test");
  session.cancel();
  await new Promise((resolve) => setTimeout(resolve, 10));
  expect(events.some((event) => event.kind === "turn-finished")).toBe(false);
  release();
  await run;
  expect(events.at(-1)).toMatchObject({ kind: "turn-finished", finishReason: "aborted" });
});

it("sends a message's pictures and documents to the model with its text", async () => {
  let sent: unknown;
  stream.mockImplementation((options) => {
    sent = structuredClone(options.messages);
    return {
      fullStream: (async function* () {})(),
      finishReason: Promise.resolve("stop"),
      totalUsage: Promise.resolve({}),
      response: Promise.resolve({ messages: [] }),
    };
  });
  const session = new Session(
    config,
    () => {},
    async () => "",
  );
  await session.run("What is in these?", [
    { kind: "document", name: "plan.pdf", text: 'Attached document "plan.pdf": Step one.' },
    { kind: "image", name: "screen.png", mediaType: "image/png", data: "UE5H" },
  ]);
  expect(sent).toEqual([
    {
      role: "user",
      content: [
        { type: "text", text: "What is in these?" },
        { type: "text", text: 'Attached document "plan.pdf": Step one.' },
        { type: "image", image: "UE5H", mediaType: "image/png" },
      ],
    },
  ]);
});
