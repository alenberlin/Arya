import { expect, it, vi } from "vitest";
import type { AgentEvent } from "../src/protocol.js";

const { stream } = vi.hoisted(() => ({ stream: vi.fn() }));
vi.mock("ai", async (original) => ({
  ...(await original<Record<string, unknown>>()),
  streamText: stream,
}));

import { EventPrivacy } from "../src/privacy.js";
import { Session } from "../src/session.js";
import { toolLabel } from "../src/tools.js";

it("names what each built-in tool works on", () => {
  expect(toolLabel("read_file", { path: "report.md" })).toBe("report.md");
  expect(toolLabel("write_file", { path: "plans/launch.md", content: "secret plan" })).toBe(
    "plans/launch.md",
  );
  expect(toolLabel("list_dir", { path: "." })).toBe(".");
  expect(toolLabel("search_workspace", { query: "deload week", limit: 6 })).toBe("“deload week”");
  expect(toolLabel("run_command", { program: "git", args: ["status", "--short"] })).toBe(
    "git status --short",
  );
});

it("gives no label to tools whose arguments it does not know", () => {
  expect(toolLabel("mcp__github__create_issue", { title: "x", body: "y" })).toBeUndefined();
  expect(toolLabel("read_file", { path: 42 })).toBeUndefined();
  expect(toolLabel("read_file", null)).toBeUndefined();
});

it("keeps a label short and free of control and direction characters", () => {
  const label = toolLabel("read_file", { path: `a‮b\n${"x".repeat(300)}` }) ?? "";
  expect(label.startsWith("ab")).toBe(true);
  expect(label.length).toBeLessThanOrEqual(120);
});

it("blanks a credential in a label while the arguments stay out of history", () => {
  const policy = new EventPrivacy();
  const args = { program: "curl", args: ["--token", "tok-123456", "https://example.test"] };
  const event = policy.event({
    kind: "tool-call",
    callId: "c",
    name: "run_command",
    args,
    label: toolLabel("run_command", args),
  });
  expect(event).toEqual({
    kind: "tool-call",
    callId: "c",
    name: "run_command",
    args: "[arguments omitted from history]",
    label: "curl --token [redacted] https://example.test",
  });
});

it("sends the label with the tool call", async () => {
  const events: AgentEvent[] = [];
  stream.mockImplementation(() => ({
    fullStream: (async function* () {
      yield {
        type: "tool-call",
        toolCallId: "c1",
        toolName: "write_file",
        input: { path: "launch.md", content: "body" },
      };
    })(),
    finishReason: Promise.resolve("stop"),
    totalUsage: Promise.resolve({ inputTokens: 0, outputTokens: 0 }),
    response: Promise.resolve({ messages: [] }),
  }));
  const session = new Session(
    { sessionId: "s", workspace: "/tmp", model: "ollama:test", mode: "sandboxed" },
    (event) => events.push(event),
    async () => "",
  );

  await session.run("save it");

  expect(events).toContainEqual({
    kind: "tool-call",
    callId: "c1",
    name: "write_file",
    args: "[arguments omitted from history]",
    label: "launch.md",
  });
});
