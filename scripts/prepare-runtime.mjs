#!/usr/bin/env node
import { execFileSync } from "node:child_process";
// Prepare only verified runtime resources; nothing is installed on the host.
import { createHash } from "node:crypto";
import { chmod, copyFile, mkdir, readFile, rename, writeFile } from "node:fs/promises";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const root = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const manifest = JSON.parse(await readFile(resolve(root, "scripts/node-runtime.json"), "utf8"));
const architecture = process.arch === "arm64" ? "arm64" : process.arch === "x64" ? "x64" : null;
if (process.platform !== "darwin" || !architecture)
  throw new Error("The macOS package requires an arm64 or x64 macOS builder.");
const expectedTarget = architecture === "arm64" ? "aarch64-apple-darwin" : "x86_64-apple-darwin";
if (process.env.CARGO_BUILD_TARGET && process.env.CARGO_BUILD_TARGET !== expectedTarget) {
  throw new Error(
    "Build target must match the pinned native runtime architecture; use a matching macOS builder.",
  );
}
const artifact = manifest.artifacts[architecture];
const cache = resolve(root, ".buildtmp/runtime");
const resources = resolve(root, ".buildtmp/bundle-resources");
await mkdir(cache, { recursive: true });
await mkdir(resources, { recursive: true });
const archive = resolve(cache, artifact.filename);
const digest = (bytes) => createHash("sha256").update(bytes).digest("hex");
let bytes;
try {
  bytes = await readFile(archive);
} catch {
  /* cache miss */
}
if (!bytes || digest(bytes) !== artifact.sha256) {
  const response = await fetch(new URL(artifact.filename, manifest.source), {
    signal: AbortSignal.timeout(180_000),
  });
  if (!response.ok) throw new Error(`Node runtime download failed (${response.status})`);
  bytes = Buffer.from(await response.arrayBuffer());
  if (digest(bytes) !== artifact.sha256)
    throw new Error("Node runtime checksum mismatch; archive was not used.");
  await writeFile(`${archive}.partial`, bytes);
  await rename(`${archive}.partial`, archive);
}
const member = `node-${manifest.version}-darwin-${architecture}`;
// Extract only the two pinned members, never arbitrary archive paths.
execFileSync("/usr/bin/tar", [
  "-xzf",
  archive,
  "-C",
  cache,
  `${member}/bin/node`,
  `${member}/LICENSE`,
]);
await copyFile(resolve(cache, member, "bin/node"), resolve(resources, "node"));
await chmod(resolve(resources, "node"), 0o755);
await copyFile(resolve(cache, member, "LICENSE"), resolve(resources, "LICENSE-node"));
await copyFile(resolve(root, "sidecar/dist/index.mjs"), resolve(resources, "index.mjs"));
const revision = execFileSync("git", ["rev-parse", "HEAD"], { cwd: root, encoding: "utf8" }).trim();
const dirty =
  execFileSync("git", ["status", "--porcelain"], { cwd: root, encoding: "utf8" }).trim().length > 0;
const pkg = JSON.parse(await readFile(resolve(root, "package.json"), "utf8"));
const build = {
  version: pkg.version,
  revision,
  dirty,
  nodeVersion: manifest.version,
  architecture,
  sidecarSha256: digest(await readFile(resolve(resources, "index.mjs"))),
};
await writeFile(resolve(resources, "build.json"), `${JSON.stringify(build, null, 2)}\n`);
const rc = process.argv.includes("--rc")
  ? JSON.parse(await readFile(resolve(root, "src-tauri/tauri.rc.conf.json"), "utf8"))
  : {};
const config = {
  ...rc,
  bundle: {
    targets: ["app"],
    resources: {
      [resolve(resources, "node")]: "runtime/node",
      [resolve(resources, "index.mjs")]: "agent/index.mjs",
      [resolve(resources, "LICENSE-node")]: "licenses/LICENSE-node",
      [resolve(resources, "build.json")]: "build.json",
    },
  },
};
await writeFile(
  resolve(root, ".buildtmp/package.conf.json"),
  `${JSON.stringify(config, null, 2)}\n`,
);
console.log(`Prepared pinned ${manifest.version} runtime and agent resources for ${architecture}.`);
