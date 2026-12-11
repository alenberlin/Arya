import { existsSync, mkdtempSync, realpathSync, rmSync } from "node:fs";
import { homedir, tmpdir } from "node:os";
import { join } from "node:path";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { ApprovalBroker } from "../src/approvals.js";
import { classifyReadable, resolveInWorkspace } from "../src/paths.js";

const { stream } = vi.hoisted(() => ({ stream: vi.fn() }));
vi.mock("ai", async (original) => ({
  ...(await original<Record<string, unknown>>()),
  streamText: stream,
}));

import { Session } from "../src/session.js";
import { buildTools } from "../src/tools.js";

let ws: string;

beforeEach(() => {
  ws = realpathSync(mkdtempSync(join(tmpdir(), "arya-ws-")));
});

afterEach(() => {
  rmSync(ws, { recursive: true, force: true });
});

type Execute = (input: unknown, options: unknown) => Promise<string>;

function tool(name: "write_file" | "read_file" | "list_dir"): Execute {
  const tools = buildTools({
    workspace: ws,
    mode: "sandboxed",
    broker: new ApprovalBroker(),
    emit: () => {},
    nextCallId: () => "c1",
    searchWorkspace: async () => "",
  });
  return tools[name].execute as unknown as Execute;
}

it("reads ~ as the user's home folder, not a folder named ~ in the workspace", () => {
  const desktop = classifyReadable(ws, "~/Desktop/launch-checklist.md");
  expect(desktop).toEqual({
    target: join(homedir(), "Desktop/launch-checklist.md"),
    inside: false,
  });
  expect(classifyReadable(ws, "~").target).toBe(homedir());
  expect(() => resolveInWorkspace(ws, "~/Desktop/launch-checklist.md")).toThrow(/escapes/);
  // Only a leading ~ means home; elsewhere it is an ordinary character.
  expect(resolveInWorkspace(ws, "drafts/~notes.md")).toBe(join(ws, "drafts/~notes.md"));
});

it("refuses a write outside the workspace with a reason the model can pass on", async () => {
  const result = await tool("write_file")(
    { path: "~/Desktop/launch-checklist.md", content: "- [ ] DNS" },
    {},
  );

  expect(existsSync(join(ws, "~"))).toBe(false);
  expect(result).toContain("Not saved");
  expect(result).toContain(join(homedir(), "Desktop/launch-checklist.md"));
  expect(result).toContain(ws);
});

it("reports where a written file is, in full", async () => {
  const result = await tool("write_file")({ path: "plans/launch.md", content: "hello" }, {});

  expect(existsSync(join(ws, "plans/launch.md"))).toBe(true);
  expect(result).toBe(`Saved 5 characters to ${join(ws, "plans/launch.md")}`);
});

it("tells the model where its workspace is and that it cannot save anywhere else", async () => {
  let system = "";
  stream.mockImplementation((options: { system: string }) => {
    system = options.system;
    return {
      fullStream: (async function* () {})(),
      finishReason: Promise.resolve("stop"),
      totalUsage: Promise.resolve({ inputTokens: 0, outputTokens: 0 }),
      response: Promise.resolve({ messages: [] }),
    };
  });
  const session = new Session(
    { sessionId: "s", workspace: ws, model: "ollama:test", mode: "sandboxed" },
    () => {},
    async () => "",
  );

  await session.run("Create a file on my Desktop");

  expect(system).toContain(ws);
  expect(system).toMatch(/only (create|save)[^.]*in (this|the) workspace/i);
  expect(system).toMatch(/Desktop/);
});
