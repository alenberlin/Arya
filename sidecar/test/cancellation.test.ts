import { existsSync, mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { expect, it } from "vitest";
import { ApprovalBroker } from "../src/approvals.js";
import { buildTools } from "../src/tools.js";

it("cancels a running command and its child before their delayed writes", async () => {
  const workspace = mkdtempSync(join(tmpdir(), "arya-cancel-"));
  const abort = new AbortController();
  const broker = new ApprovalBroker();
  const approval = broker.wait("approve", `run_command:${process.execPath}`);
  broker.resolve("approve", "session");
  await approval;
  try {
    const tools = buildTools({
      workspace,
      mode: "sandboxed",
      broker,
      signal: abort.signal,
      emit: () => {},
      nextCallId: () => "c",
      searchWorkspace: async () => "",
    });
    const run = tools.run_command.execute as (input: unknown, options: unknown) => Promise<unknown>;
    const child = "setTimeout(()=>require('fs').writeFileSync('child-write','bad'),800)";
    const script = `require('child_process').spawn(process.execPath,['-e',${JSON.stringify(child)}],{stdio:'inherit'}); console.log('ready'); setTimeout(()=>require('fs').writeFileSync('parent-write','bad'),800)`;
    const pending = run({ program: process.execPath, args: ["-e", script] }, {});
    await new Promise((resolve) => setTimeout(resolve, 250));
    abort.abort();
    await pending;
    await new Promise((resolve) => setTimeout(resolve, 900));
    expect(existsSync(join(workspace, "parent-write"))).toBe(false);
    expect(existsSync(join(workspace, "child-write"))).toBe(false);
  } finally {
    rmSync(workspace, { recursive: true, force: true });
  }
});
