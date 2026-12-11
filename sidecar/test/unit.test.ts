import { mkdirSync, mkdtempSync, rmSync, symlinkSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { describe, expect, it, vi } from "vitest";
import { ApprovalBroker } from "../src/approvals.js";
import { safeMcpEnv } from "../src/mcp.js";
import { classifyReadable, resolveInWorkspace } from "../src/paths.js";
import { MAX_ATTACHMENTS, parseAttachments } from "../src/protocol.js";
import { isChatModel, resolveModel } from "../src/providers.js";
import { userContent } from "../src/session.js";
import { buildTools, sanitizeArgsForDisplay } from "../src/tools.js";

describe("workspace path jail", () => {
  const ws = "/tmp/arya-ws";

  it("resolves relative paths inside the workspace", () => {
    expect(resolveInWorkspace(ws, "notes/a.md").endsWith("/arya-ws/notes/a.md")).toBe(true);
    expect(resolveInWorkspace(ws, ".").endsWith("/arya-ws")).toBe(true);
  });

  it("rejects traversal escapes", () => {
    expect(() => resolveInWorkspace(ws, "../outside.txt")).toThrow(/escapes/);
    expect(() => resolveInWorkspace(ws, "a/../../etc/passwd")).toThrow(/escapes/);
  });

  it("rejects absolute paths outside the workspace", () => {
    expect(() => resolveInWorkspace(ws, "/etc/passwd")).toThrow(/escapes/);
    // Sibling directory sharing the prefix must not pass.
    expect(() => resolveInWorkspace(ws, "/tmp/arya-ws-evil/x")).toThrow(/escapes/);
  });

  it("accepts absolute paths inside the workspace", () => {
    expect(resolveInWorkspace(ws, "/tmp/arya-ws/sub/file").endsWith("/arya-ws/sub/file")).toBe(
      true,
    );
  });

  it("rejects writes through an in-workspace symlink that points outside", () => {
    const realWs = mkdtempSync(join(tmpdir(), "arya-ws-"));
    const outside = mkdtempSync(join(tmpdir(), "arya-out-"));
    // A symlink inside the workspace pointing at an external dir.
    symlinkSync(outside, join(realWs, "link"));
    try {
      // Lexically "inside", but resolves out via the link — must be rejected.
      expect(() => resolveInWorkspace(realWs, "link/evil.txt")).toThrow(/link|escapes/);
    } finally {
      rmSync(realWs, { recursive: true, force: true });
      rmSync(outside, { recursive: true, force: true });
    }
  });

  it("allows a new file whose parent exists inside the workspace", () => {
    const realWs = mkdtempSync(join(tmpdir(), "arya-ws-"));
    mkdirSync(join(realWs, "notes"));
    try {
      const resolved = resolveInWorkspace(realWs, "notes/new.md");
      expect(resolved.endsWith("/notes/new.md")).toBe(true);
    } finally {
      rmSync(realWs, { recursive: true, force: true });
    }
  });
});

describe("readable path classification (read confinement)", () => {
  it("marks in-workspace paths as inside", () => {
    const realWs = mkdtempSync(join(tmpdir(), "arya-ws-"));
    try {
      expect(classifyReadable(realWs, "notes/a.md").inside).toBe(true);
      expect(classifyReadable(realWs, ".").inside).toBe(true);
    } finally {
      rmSync(realWs, { recursive: true, force: true });
    }
  });

  it("marks out-of-workspace paths as outside so reads get gated", () => {
    const realWs = mkdtempSync(join(tmpdir(), "arya-ws-"));
    try {
      expect(classifyReadable(realWs, "/etc/passwd").inside).toBe(false);
      expect(classifyReadable(realWs, "../../etc/passwd").inside).toBe(false);
    } finally {
      rmSync(realWs, { recursive: true, force: true });
    }
  });

  it("treats an in-workspace symlink pointing outside as outside", () => {
    const realWs = mkdtempSync(join(tmpdir(), "arya-ws-"));
    const outside = mkdtempSync(join(tmpdir(), "arya-out-"));
    symlinkSync(outside, join(realWs, "link"));
    try {
      expect(classifyReadable(realWs, "link/secret").inside).toBe(false);
    } finally {
      rmSync(realWs, { recursive: true, force: true });
      rmSync(outside, { recursive: true, force: true });
    }
  });
});

describe("MCP env scrubbing", () => {
  it("strips ambient secrets but keeps essentials and declared env", () => {
    const saved = {
      ARYA_API_TOKEN: process.env.ARYA_API_TOKEN,
      ANTHROPIC_API_KEY: process.env.ANTHROPIC_API_KEY,
      PATH: process.env.PATH,
    };
    process.env.ARYA_API_TOKEN = "super-secret";
    process.env.ANTHROPIC_API_KEY = "sk-ant-secret-value";
    process.env.PATH = "/usr/bin";
    try {
      const env = safeMcpEnv({
        ARYA_API_TOKEN: "declared-arya-secret",
        ANTHROPIC_API_KEY: "declared-provider-secret",
        MY_SERVER_TOKEN: "declared",
      });
      expect(env.ARYA_API_TOKEN).toBeUndefined();
      expect(env.ANTHROPIC_API_KEY).toBeUndefined();
      expect(env.PATH).toBe("/usr/bin");
      expect(env.MY_SERVER_TOKEN).toBe("declared");
    } finally {
      for (const [key, value] of Object.entries(saved)) {
        if (value === undefined) delete process.env[key];
        else process.env[key] = value;
      }
    }
  });
});

describe("tool arg sanitization for display (C5)", () => {
  it("redacts secret-looking keys recursively", () => {
    const out = sanitizeArgsForDisplay({
      query: "hello",
      apiKey: "sk-123",
      nested: { access_token: "tok", ok: "fine" },
      list: [{ password: "pw", name: "x" }],
    }) as Record<string, unknown>;
    expect(out.query).toBe("hello");
    expect(out.apiKey).toBe("[redacted]");
    expect((out.nested as Record<string, unknown>).access_token).toBe("[redacted]");
    expect((out.nested as Record<string, unknown>).ok).toBe("fine");
    expect((out.list as unknown[])[0]).toEqual({ password: "[redacted]", name: "x" });
  });

  it("strips control and bidi characters from string values", () => {
    const out = sanitizeArgsForDisplay({ text: "safe\u202e\u0007text" }) as Record<string, unknown>;
    expect(out.text).toBe("safetext");
  });
});

describe("approval broker", () => {
  it("once approves a single call only", async () => {
    const broker = new ApprovalBroker();
    const decision = broker.wait("c1", "run_command");
    expect(broker.resolve("c1", "once")).toBe(true);
    await expect(decision).resolves.toBe(true);
    expect(broker.isPreApproved("run_command")).toBe(false);
  });

  it("session approval pre-approves subsequent calls", async () => {
    const broker = new ApprovalBroker();
    const decision = broker.wait("c1", "run_command");
    broker.resolve("c1", "session");
    await expect(decision).resolves.toBe(true);
    expect(broker.isPreApproved("run_command")).toBe(true);
  });

  it("deny resolves false and unknown ids are reported", async () => {
    const broker = new ApprovalBroker();
    const decision = broker.wait("c1", "write_file");
    expect(broker.resolve("nope", "once")).toBe(false);
    broker.resolve("c1", "deny");
    await expect(decision).resolves.toBe(false);
  });

  it("denies legacy or invalid approval decisions without pre-approving", async () => {
    const broker = new ApprovalBroker();
    const decision = broker.wait("c1", "run_command");
    expect(broker.resolve("c1", "always")).toBe(true);
    await expect(decision).resolves.toBe(false);
    expect(broker.isPreApproved("run_command")).toBe(false);
  });

  it("denyAll flushes pending approvals", async () => {
    const broker = new ApprovalBroker();
    const a = broker.wait("a", "run_command");
    const b = broker.wait("b", "write_file");
    broker.denyAll();
    await expect(a).resolves.toBe(false);
    await expect(b).resolves.toBe(false);
  });

  it("auto-denies a parked approval after its TTL so a turn can't wedge", async () => {
    vi.useFakeTimers();
    try {
      const broker = new ApprovalBroker();
      const decision = broker.wait("c1", "run_command", 1000);
      vi.advanceTimersByTime(1001);
      await expect(decision).resolves.toBe(false);
      expect(broker.isPreApproved("run_command")).toBe(false);
    } finally {
      vi.useRealTimers();
    }
  });
});

describe("model resolution", () => {
  it("requires provider-qualified ids", () => {
    expect(() => resolveModel("claude-sonnet-5")).toThrow(/provider-qualified/);
    expect(() => resolveModel("nope:model")).toThrow(/unknown provider/);
  });

  it("builds models for each provider", () => {
    expect(resolveModel("ollama:llama3.2")).toBeTruthy();
    expect(resolveModel("anthropic:claude-sonnet-5")).toBeTruthy();
    expect(resolveModel("openai:gpt-5-mini")).toBeTruthy();
  });
});

describe("Ollama chat-model filtering", () => {
  it("excludes embedding-only models by capability (the AI_NoOutput bug)", () => {
    // nomic-embed-text reports ['embedding'] and errors on chat.
    expect(isChatModel("nomic-embed-text:latest", "nomic-bert", ["embedding"])).toBe(false);
    expect(isChatModel("dolphin3:latest", "llama", ["completion"])).toBe(true);
    expect(isChatModel("ornith:35b", "qwen35moe", ["tools", "thinking", "completion"])).toBe(true);
  });

  it("falls back to a name/family heuristic when capabilities are absent", () => {
    // Older Ollama with no `capabilities` field.
    expect(isChatModel("nomic-embed-text:latest", "nomic-bert", undefined)).toBe(false);
    expect(isChatModel("mxbai-embed-large:latest", undefined, undefined)).toBe(false);
    expect(isChatModel("llama3.2:latest", "llama", undefined)).toBe(true);
    expect(isChatModel("mystery-model", undefined, undefined)).toBe(true);
  });

  it("trusts capabilities over the heuristic when both are present", () => {
    // A chat model whose name happens to contain 'embed' is still kept.
    expect(isChatModel("embed-chat-tuned", "llama", ["completion"])).toBe(true);
  });
});

describe("run_command environment scrubbing (C2)", () => {
  it("does not leak ARYA_API_TOKEN to the spawned child", async () => {
    const saved = process.env.ARYA_API_TOKEN;
    process.env.ARYA_API_TOKEN = "leaktest-SECRET-98765";
    const ws = mkdtempSync(join(tmpdir(), "arya-run-"));
    try {
      const tools = buildTools({
        workspace: ws,
        mode: "sandboxed",
        // Pre-approve so gate() short-circuits without a UI round-trip.
        broker: { isPreApproved: () => true } as unknown as ApprovalBroker,
        emit: () => {},
        nextCallId: () => "c1",
        searchWorkspace: async () => "",
      });
      const run = tools.run_command as unknown as {
        execute: (input: { program: string; args: string[] }, opts: unknown) => Promise<string>;
      };
      const result = await run.execute(
        {
          program: "node",
          args: ["-e", "process.stdout.write(process.env.ARYA_API_TOKEN ?? 'UNSET')"],
        },
        {},
      );
      expect(result).toBe("UNSET");
      expect(result).not.toContain("leaktest-SECRET");
    } finally {
      rmSync(ws, { recursive: true, force: true });
      if (saved === undefined) delete process.env.ARYA_API_TOKEN;
      else process.env.ARYA_API_TOKEN = saved;
    }
  });
});

describe("message attachments", () => {
  it("accepts well-formed pictures and documents and nothing when absent", () => {
    expect(parseAttachments(undefined)).toEqual([]);
    expect(
      parseAttachments([
        { kind: "image", name: "a.png", mediaType: "image/png", data: "UE5H", extra: 1 },
        { kind: "document", name: "b.pdf", text: "Step one." },
      ]),
    ).toEqual([
      { kind: "image", name: "a.png", mediaType: "image/png", data: "UE5H" },
      { kind: "document", name: "b.pdf", text: "Step one." },
    ]);
  });

  it("refuses malformed attachments, naming the file", () => {
    expect(() => parseAttachments("a.png")).toThrow();
    expect(() =>
      parseAttachments(
        Array.from({ length: MAX_ATTACHMENTS + 1 }, () => ({
          kind: "document",
          name: "x.txt",
          text: "x",
        })),
      ),
    ).toThrow();
    expect(() =>
      parseAttachments([{ kind: "image", name: "a.gif", mediaType: "image/gif", data: "R0lG" }]),
    ).toThrow(/a\.gif/);
    expect(() =>
      parseAttachments([{ kind: "image", name: "a.png", mediaType: "image/png", data: "" }]),
    ).toThrow(/a\.png/);
    expect(() => parseAttachments([{ kind: "document", name: "b.pdf", text: "" }])).toThrow(
      /b\.pdf/,
    );
    expect(() => parseAttachments([{ kind: "video", name: "c.mov" }])).toThrow(/c\.mov/);
    expect(() => parseAttachments([{ kind: "document", text: "x" }])).toThrow(/no name/);
  });

  it("keeps a plain message plain and drops empty text beside attachments", () => {
    expect(userContent("hi", [])).toBe("hi");
    expect(
      userContent("  ", [{ kind: "image", name: "a.png", mediaType: "image/jpeg", data: "AA" }]),
    ).toEqual([{ type: "image", image: "AA", mediaType: "image/jpeg" }]);
  });
});
