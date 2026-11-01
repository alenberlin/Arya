import { spawn } from "node:child_process";

/** Tracks tool work so a terminal event cannot outrun its cancellation. */
export class ToolExecution {
  externalStarted = false;
  private pending = new Set<Promise<unknown>>();
  constructor(readonly signal: AbortSignal) {}

  /** Starts an operation only while the turn is active and tracks settlement. */
  async run<T>(operation: () => Promise<T>): Promise<T> {
    this.signal.throwIfAborted();
    const pending = operation();
    this.pending.add(pending);
    try {
      return await pending;
    } finally {
      this.pending.delete(pending);
    }
  }

  /** Waits for all started local operations to settle before reporting stopped. */
  async drained(): Promise<void> {
    while (this.pending.size) await Promise.allSettled([...this.pending]);
  }
}

/** Runs an approved command in an owned process group; abort kills descendants. */
export function runCommand(
  program: string,
  args: string[],
  cwd: string,
  env: Record<string, string>,
  signal?: AbortSignal,
  processState?: (pid: number, active: boolean) => void,
): Promise<string> {
  signal?.throwIfAborted();
  return new Promise((resolve, reject) => {
    const child = spawn(program, args, {
      cwd,
      env,
      detached: process.platform !== "win32",
      stdio: ["ignore", "pipe", "pipe"],
    });
    if (child.pid) processState?.(child.pid, true);
    let stdout = "";
    let stderr = "";
    let stopped = false;
    let stopError: Error | undefined;
    const kill = () => {
      stopped = true;
      try {
        if (process.platform !== "win32" && child.pid) process.kill(-child.pid, "SIGKILL");
        else child.kill("SIGKILL");
      } catch (error) {
        if ((error as NodeJS.ErrnoException).code !== "ESRCH")
          stopError = new Error("Unable to stop command process group");
      }
    };
    const timeout = setTimeout(kill, 120_000);
    signal?.addEventListener("abort", kill, { once: true });
    const cleanup = () => {
      if (child.pid) processState?.(child.pid, false);
      clearTimeout(timeout);
      signal?.removeEventListener("abort", kill);
    };
    child.stdout.on("data", (data: Buffer) => {
      stdout += data.toString();
      if (stdout.length + stderr.length > 4 * 1024 * 1024) kill();
    });
    child.stderr.on("data", (data: Buffer) => {
      stderr += data.toString();
      if (stdout.length + stderr.length > 4 * 1024 * 1024) kill();
    });
    child.on("error", () => {
      cleanup();
      reject(new Error("Command could not be started"));
    });
    child.on("exit", () => {
      // An approved command must not leave background writers behind after its parent exits.
      if (process.platform !== "win32" && child.pid) {
        try {
          process.kill(-child.pid, "SIGKILL");
        } catch {
          /* group already exited */
        }
      }
    });
    child.on("close", (code) => {
      cleanup();
      if (stopError) {
        reject(stopError);
        return;
      }
      if (stopped)
        resolve(signal?.aborted ? "command cancelled" : "command exceeded execution limits");
      else if (code !== 0) resolve(`command exited with status ${code ?? "unknown"}`);
      else resolve(`${stdout}${stderr ? `\nstderr:\n${stderr}` : ""}` || "(no output)");
    });
    if (signal?.aborted) kill();
  });
}
