#!/usr/bin/env node
// Launch from outside the checkout with no inherited provider/dev environment.
import { execFile } from "node:child_process";
import { mkdtemp, readFile, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { resolve } from "node:path";
import { promisify } from "node:util";

const run = promisify(execFile);
const app = resolve(process.argv[2] ?? "");
if (!app.endsWith(".app")) throw new Error("Pass the path to a freshly built .app");
const directory = await mkdtemp(resolve(tmpdir(), "arya-bundle-smoke-"));
try {
  const { stdout } = await run(resolve(app, "Contents/MacOS/arya"), ["--arya-bundle-smoke"], {
    cwd: directory,
    env: { PATH: "/usr/bin:/bin" },
    timeout: 20_000,
    killSignal: "SIGKILL",
    maxBuffer: 64 * 1024,
  });
  if (!stdout.includes("arya-bundle-smoke: ok"))
    throw new Error("Packaged runtime did not acknowledge the smoke probe");
  const build = JSON.parse(await readFile(resolve(app, "Contents/Resources/build.json"), "utf8"));
  console.log(
    `Bundle smoke passed: ${build.version}, ${build.revision}${build.dirty ? " (working tree)" : ""}, ${build.nodeVersion}.`,
  );
} finally {
  await rm(directory, { recursive: true, force: true });
}
