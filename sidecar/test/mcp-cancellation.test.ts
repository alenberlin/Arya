import { Client } from "@modelcontextprotocol/sdk/client/index.js";
import { InMemoryTransport } from "@modelcontextprotocol/sdk/inMemory.js";
import { Server } from "@modelcontextprotocol/sdk/server/index.js";
import { CallToolRequestSchema, ListToolsRequestSchema } from "@modelcontextprotocol/sdk/types.js";
import { expect, it } from "vitest";
import { ApprovalBroker } from "../src/approvals.js";
import { ToolExecution } from "../src/execution.js";
import { McpManager } from "../src/mcp.js";

it("propagates cancellation through the MCP protocol to a pending tool request", async () => {
  const [clientTransport, serverTransport] = InMemoryTransport.createLinkedPair();
  const server = new Server({ name: "test", version: "1" }, { capabilities: { tools: {} } });
  let started!: () => void;
  const didStart = new Promise<void>((resolve) => {
    started = resolve;
  });
  let cancelled!: () => void;
  const didCancel = new Promise<void>((resolve) => {
    cancelled = resolve;
  });
  server.setRequestHandler(ListToolsRequestSchema, async () => ({
    tools: [{ name: "slow", inputSchema: { type: "object" } }],
  }));
  server.setRequestHandler(CallToolRequestSchema, async (_request, extra) => {
    started();
    await new Promise<void>((resolve) =>
      extra.signal.addEventListener(
        "abort",
        () => {
          cancelled();
          resolve();
        },
        { once: true },
      ),
    );
    return { content: [{ type: "text", text: "cancelled" }] };
  });
  const client = new Client({ name: "test", version: "1" });
  await server.connect(serverTransport);
  await client.connect(clientTransport);
  const manager = new McpManager();
  // Inject a connected in-memory transport to exercise real SDK request cancellation.
  (manager as unknown as { servers: Map<string, unknown> }).servers.set("test", {
    name: "test",
    client,
    transport: clientTransport,
    toolNames: ["slow"],
  });
  const broker = new ApprovalBroker();
  const approval = broker.wait("a", "mcp__test__slow");
  broker.resolve("a", "session");
  await approval;
  const abort = new AbortController();
  const execution = new ToolExecution(abort.signal);
  try {
    const tools = await manager.buildTools(
      broker,
      () => {},
      () => "c",
      execution,
    );
    const execute = tools.mcp__test__slow.execute as (
      input: unknown,
      options: unknown,
    ) => Promise<unknown>;
    const call = execute({}, {});
    const assertion = expect(call).rejects.toBeDefined();
    await didStart;
    abort.abort();
    await assertion;
    await didCancel;
    await execution.drained();
  } finally {
    await client.close();
    await server.close();
  }
});
