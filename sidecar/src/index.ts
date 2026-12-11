/**
 * Arya agent sidecar: reads JSON-RPC requests from stdin (one per line),
 * writes responses and event notifications to stdout. Spawned and sandboxed
 * by the Rust shell; one process per write-mode.
 */
import { createInterface } from "node:readline";
import { McpManager, type McpServerSpec } from "./mcp.js";
import {
  type AgentEvent,
  type ApprovalDecision,
  parseAttachments,
  type RpcRequest,
  type SessionConfig,
} from "./protocol.js";
import { configureProviders, listCloudModels, listOllamaModels } from "./providers.js";
import { Session } from "./session.js";

const sessions = new Map<string, Session>();
const mcp = new McpManager();

// Reverse RPC: sidecar -> shell for workspace context search.
let reverseId = 0;
const reverseCalls = new Map<string, (result: unknown, error?: string) => void>();

/** How long to wait for the shell to answer a reverse-RPC before giving up. A
 * lost or never-sent response would otherwise hang the agent turn forever and
 * leak the pending entry; this mirrors the ApprovalBroker's TTL. */
const REVERSE_RPC_TIMEOUT_MS = 30_000;

function searchWorkspace(query: string, limit: number): Promise<string> {
  return new Promise((resolvePromise) => {
    const id = `rev-${++reverseId}`;
    const timer = setTimeout(() => {
      reverseCalls.delete(id);
      resolvePromise("workspace search timed out");
    }, REVERSE_RPC_TIMEOUT_MS);
    timer.unref?.();
    reverseCalls.set(id, (result, error) => {
      clearTimeout(timer);
      if (error) {
        resolvePromise(`workspace search failed: ${error}`);
        return;
      }
      const hits = (result as { hits?: Array<Record<string, unknown>> })?.hits ?? [];
      if (hits.length === 0) {
        resolvePromise("No matching passages found in the workspace.");
        return;
      }
      const rendered = hits
        .map(
          (h) => `[${h.sourceKind}:${h.title}] (score ${Number(h.score).toFixed(2)})\n${h.content}`,
        )
        .join("\n\n");
      resolvePromise(rendered);
    });
    send({ jsonrpc: "2.0", id, method: "context.search", params: { query, limit } });
  });
}

function send(payload: unknown): void {
  process.stdout.write(`${JSON.stringify(payload)}\n`);
}

function notifyEvent(sessionId: string, event: AgentEvent): void {
  send({ jsonrpc: "2.0", method: "event", params: { sessionId, event } });
}

function ok(id: number | string, result: unknown): void {
  send({ jsonrpc: "2.0", id, result });
}

function fail(id: number | string, message: string): void {
  send({ jsonrpc: "2.0", id, error: { code: -32000, message } });
}

async function dispatch(request: RpcRequest): Promise<void> {
  const id = request.id ?? null;
  const params = (request.params ?? {}) as Record<string, unknown>;
  try {
    switch (request.method) {
      case "providers.configure": {
        configureProviders({ ollamaUrl: String(params.ollamaUrl) });
        if (id !== null) ok(id, { configured: true });
        return;
      }
      case "runtime.ping": {
        if (id !== null) ok(id, { pid: process.pid, version: "0.1.0" });
        return;
      }
      case "models.list": {
        const [local, cloud] = await Promise.all([listOllamaModels(), listCloudModels()]);
        if (id !== null) ok(id, { models: [...local, ...cloud] });
        return;
      }
      case "session.start": {
        const config = params as unknown as SessionConfig;
        if (!config.sessionId || !config.model || !config.workspace) {
          throw new Error("sessionId, model, workspace are required");
        }
        // Replacing an existing session id: cancel the old one first so its
        // streamText, MCP connections, and parked approvals don't live on
        // untracked.
        await sessions.get(config.sessionId)?.stop();
        sessions.set(
          config.sessionId,
          new Session(
            config,
            (event) => notifyEvent(config.sessionId, event),
            searchWorkspace,
            mcp,
          ),
        );
        if (id !== null) ok(id, { started: true });
        return;
      }
      case "session.message": {
        const session = sessions.get(String(params.sessionId));
        if (!session) throw new Error("unknown session");
        if (session.running) throw new Error("session is already running");
        const attachments = parseAttachments(params.attachments);
        if (id !== null) ok(id, { accepted: true });
        // Fire and stream; completion arrives as turn-finished. Guard the
        // dropped promise so a rejection before run()'s try/catch (e.g. MCP
        // buildTools) surfaces as an error event instead of an unhandled
        // rejection that could take down the whole sidecar.
        void session.run(String(params.text ?? ""), attachments).catch(() => {
          notifyEvent(String(params.sessionId), {
            kind: "error",
            message: "Agent turn could not start",
          });
        });
        return;
      }
      case "session.end": {
        const session = sessions.get(String(params.sessionId));
        await session?.stop();
        sessions.delete(String(params.sessionId));
        if (id !== null) ok(id, { ended: true });
        return;
      }
      case "session.steer": {
        const session = sessions.get(String(params.sessionId));
        if (!session) throw new Error("unknown session");
        session.steer(String(params.text));
        if (id !== null) ok(id, { steered: session.running });
        return;
      }
      case "session.cancel": {
        const session = sessions.get(String(params.sessionId));
        session?.cancel();
        if (id !== null) ok(id, { cancellationRequested: true });
        return;
      }
      case "approval.resolve": {
        const session = sessions.get(String(params.sessionId));
        if (!session) throw new Error("unknown session");
        const resolved = session.broker.resolve(
          String(params.callId),
          String(params.decision) as ApprovalDecision,
        );
        if (id !== null) ok(id, { resolved });
        return;
      }
      case "mcp.connect": {
        const spec = params as unknown as McpServerSpec;
        const toolNames = await mcp.connect(spec);
        if (id !== null) ok(id, { tools: toolNames });
        return;
      }
      case "mcp.disconnect": {
        await mcp.disconnect(String(params.name));
        if (id !== null) ok(id, { disconnected: true });
        return;
      }
      case "runtime.shutdown": {
        await Promise.all([...sessions.values()].map((session) => session.stop()));
        await mcp.closeAll();
        if (id !== null) ok(id, { bye: true });
        process.exit(0);
        return;
      }
      default:
        if (id !== null) fail(id, `unknown method ${request.method}`);
    }
  } catch (error) {
    if (id !== null) {
      const message = error instanceof Error ? error.message : "";
      fail(
        id,
        ["unknown session", "session is already running"].includes(message)
          ? message
          : "Agent request failed; check configuration and retry",
      );
    }
  }
}

// A single failing session must not take down the sidecar for every other
// session and mode. Log and keep running; the Rust shell respawns the process
// on demand if it does die.
process.on("unhandledRejection", () => {
  process.stderr.write("sidecar unhandled rejection\n");
});
process.on("uncaughtException", () => {
  process.stderr.write("sidecar uncaught exception\n");
});

const reader = createInterface({ input: process.stdin });
reader.on("line", (line) => {
  const trimmed = line.trim();
  if (!trimmed) return;
  let parsed: RpcRequest & { result?: unknown; error?: { message: string } };
  try {
    parsed = JSON.parse(trimmed);
  } catch {
    return;
  }
  // Reverse-RPC response from the shell.
  if (typeof parsed.id === "string" && parsed.id.startsWith("rev-")) {
    const handler = reverseCalls.get(parsed.id);
    if (handler) {
      reverseCalls.delete(parsed.id);
      handler(parsed.result, parsed.error?.message);
    }
    return;
  }
  void dispatch(parsed as RpcRequest);
});
reader.on("close", () => process.exit(0));

send({ jsonrpc: "2.0", method: "ready", params: { pid: process.pid } });
