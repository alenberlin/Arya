import { Client } from "@modelcontextprotocol/sdk/client/index.js";
import { StdioClientTransport } from "@modelcontextprotocol/sdk/client/stdio.js";
import { jsonSchema, type Tool, tool } from "ai";
import type { ApprovalBroker } from "./approvals.js";
import type { ToolExecution } from "./execution.js";
import type { EventPrivacy } from "./privacy.js";
import type { AgentEvent } from "./protocol.js";
import { sanitizeArgsForDisplay } from "./tools.js";

export interface McpServerSpec {
  name: string;
  command: string;
  args?: string[];
  env?: Record<string, string>;
}

interface ConnectedServer {
  name: string;
  client: Client;
  transport: StdioClientTransport;
  toolNames: string[];
}

/** How long a server may take to complete the MCP handshake before failing. */
const CONNECT_TIMEOUT_MS = 15_000;

/**
 * Minimal environment for a spawned MCP server. The sidecar's own environment
 * carries the user's provider keys. An MCP binary — which the user, or a
 * prompt-injected
 * agent that convinces them to add one, controls — must never inherit those.
 * Pass only locale/PATH/HOME essentials plus the server's own non-reserved
 * declared env.
 */
export function safeMcpEnv(specEnv?: Record<string, string>): Record<string, string> {
  const passthrough = [
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "TERM",
    "TZ",
    "TMPDIR",
  ];
  const env: Record<string, string> = {};
  for (const key of passthrough) {
    const value = process.env[key];
    if (value !== undefined) env[key] = value;
  }
  for (const [key, value] of Object.entries(specEnv ?? {})) {
    if (!isReservedSecretEnvKey(key)) env[key] = value;
  }
  return env;
}

function isReservedSecretEnvKey(key: string): boolean {
  const normalized = key.toUpperCase();
  if (normalized.startsWith("ARYA_")) return true;
  return /^(ANTHROPIC|OPENAI|CLAUDE|STRIPE|CLERK)_.+(KEY|TOKEN|SECRET|PASSWORD)$/.test(normalized);
}

/**
 * Manages external MCP servers and exposes their tools to the agent.
 * MCP tool calls are gated through the same approval broker as built-ins:
 * an external process acting on the user's behalf always asks first (unless
 * pre-approved for the session).
 */
export class McpManager {
  private servers = new Map<string, ConnectedServer>();

  async connect(spec: McpServerSpec): Promise<string[]> {
    await this.disconnect(spec.name);
    const transport = new StdioClientTransport({
      command: spec.command,
      args: spec.args ?? [],
      env: safeMcpEnv(spec.env),
    });
    const client = new Client({ name: "arya", version: "0.1.0" });
    try {
      // A server that never completes the MCP handshake (e.g. npx prompting, a
      // binary that doesn't speak MCP) must not hang the sidecar's dispatch
      // loop forever; fail it after a bounded window.
      await Promise.race([
        client.connect(transport),
        new Promise<never>((_, reject) => {
          const timer = setTimeout(
            () => reject(new Error(`MCP server "${spec.name}" timed out during connect`)),
            CONNECT_TIMEOUT_MS,
          );
          timer.unref?.();
        }),
      ]);
    } catch (error) {
      // Close the transport so a half-open child process doesn't outlive this
      // failed connect.
      await transport.close().catch(() => {});
      throw error;
    }
    const { tools } = await client.listTools();
    const toolNames = tools.map((t) => t.name);
    this.servers.set(spec.name, { name: spec.name, client, transport, toolNames });
    return toolNames;
  }

  async disconnect(name: string): Promise<void> {
    const server = this.servers.get(name);
    if (!server) return;
    this.servers.delete(name);
    try {
      await server.client.close();
    } catch {
      // best effort
    }
  }

  async closeAll(): Promise<void> {
    for (const name of [...this.servers.keys()]) {
      await this.disconnect(name);
    }
  }

  /**
   * AI-SDK tools for every connected server's tools, namespaced as
   * `mcp__<server>__<tool>`, each gated for approval.
   */
  async buildTools(
    broker: ApprovalBroker,
    emit: (event: AgentEvent) => void,
    nextCallId: () => string,
    execution?: ToolExecution,
    privacy?: EventPrivacy,
  ): Promise<Record<string, Tool>> {
    const result: Record<string, Tool> = {};
    for (const server of this.servers.values()) {
      const { tools } = await server.client.listTools({}, { signal: execution?.signal });
      for (const definition of tools) {
        const toolName = `mcp__${server.name}__${definition.name}`;
        result[toolName] = tool({
          description: definition.description ?? `MCP tool ${definition.name}`,
          inputSchema: jsonSchema(definition.inputSchema as Record<string, unknown>),
          execute: async (args: unknown) => {
            execution?.signal.throwIfAborted();
            privacy?.observe(args);
            const perform = async () => {
              if (!broker.isPreApproved(toolName)) {
                const callId = nextCallId();
                const safeArgs = sanitizeArgsForDisplay(args);
                emit({
                  kind: "tool-approval-required",
                  callId,
                  name: toolName,
                  args: safeArgs,
                  description: `MCP ${server.name}: ${definition.name}(${JSON.stringify(safeArgs)})`,
                });
                const approved = await broker.wait(callId, toolName);
                if (!approved) return "denied by user";
              }
              execution?.signal.throwIfAborted();
              if (execution) execution.externalStarted = true;
              const response = await server.client.callTool(
                {
                  name: definition.name,
                  arguments: args as Record<string, unknown>,
                },
                undefined,
                { signal: execution?.signal },
              );
              privacy?.observe(response);
              return summarizeMcpResult(response);
            };
            try {
              return await (execution ? execution.run(perform) : perform());
            } catch {
              execution?.signal.throwIfAborted();
              throw new Error("External tool failed; check its configuration and permissions");
            }
          },
        });
      }
    }
    return result;
  }
}

function summarizeMcpResult(response: unknown): string {
  const content = (response as { content?: Array<{ type: string; text?: string }> }).content;
  if (!Array.isArray(content)) return JSON.stringify(response).slice(0, 8000);
  return content
    .map((part) => (part.type === "text" ? (part.text ?? "") : `[${part.type}]`))
    .join("\n")
    .slice(0, 8000);
}
