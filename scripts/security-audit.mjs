#!/usr/bin/env node
/** Audit locked dependencies against the packages compiled for each shipped target. */
import { spawnSync } from "node:child_process";
import { mkdirSync, writeFileSync } from "node:fs";
import { resolve } from "node:path";
import { fileURLToPath } from "node:url";

const root = fileURLToPath(new URL("..", import.meta.url));
const output = resolve(root, "src-tauri/target/security-audit");
mkdirSync(output, { recursive: true });
function capture(command, args, allowed = [0]) {
  const result = spawnSync(command, args, {
    cwd: root,
    encoding: "utf8",
    maxBuffer: 32 * 1024 * 1024,
  });
  if (result.error || !allowed.includes(result.status)) {
    throw new Error(`${command} audit command failed: ${result.error?.message ?? result.stderr}`);
  }
  return result.stdout;
}
const npmRaw = capture("pnpm", ["audit", "--json"], [0, 1]);
writeFileSync(resolve(output, "pnpm.json"), npmRaw);
const npm = JSON.parse(npmRaw);
if (!npm.metadata?.vulnerabilities)
  throw new Error("pnpm audit did not return a vulnerability report");
const npmCount = Object.values(npm.metadata.vulnerabilities).reduce((sum, count) => sum + count, 0);
const cargoRaw = capture("cargo", ["audit", "--json", "--file", "src-tauri/Cargo.lock"], [0, 1]);
writeFileSync(resolve(output, "cargo.json"), cargoRaw);
const cargo = JSON.parse(cargoRaw);
if (!cargo.vulnerabilities || !cargo.warnings)
  throw new Error("cargo audit did not return an advisory report");
// Cargo.lock includes optional SQLx backends that Cargo never compiles. Cargo
// metadata also resolves these optional packages, so use Cargo's actual tree.
const targets = ["aarch64-apple-darwin", "x86_64-apple-darwin"];
const active = new Set();
for (const target of targets) {
  const tree = capture("cargo", [
    "tree",
    "--locked",
    "--manifest-path",
    "src-tauri/Cargo.toml",
    "--target",
    target,
    "--prefix",
    "none",
    "--format",
    "{p}",
    "--edges",
    "normal,build,dev",
  ]);
  writeFileSync(resolve(output, `${target}.txt`), tree);
  for (const line of tree.split("\n")) {
    const match = /^(\S+) v(\S+)/.exec(line);
    if (match) active.add(`${match[1]}@${match[2]}`);
  }
}
const entries = [...cargo.vulnerabilities.list, ...(cargo.warnings.unsound ?? [])];
const reachable = entries.filter((entry) =>
  active.has(`${entry.package.name}@${entry.package.version}`),
);
for (const entry of entries) {
  const present = active.has(`${entry.package.name}@${entry.package.version}`);
  console.log(
    `${present ? "FAIL: compiled advisory" : "Inactive lockfile advisory"}: ${entry.advisory.id} ${entry.package.name}@${entry.package.version}`,
  );
}
for (const entry of cargo.warnings.unmaintained ?? []) {
  if (active.has(`${entry.package.name}@${entry.package.version}`)) {
    console.warn(
      `Maintenance warning: ${entry.advisory.id} ${entry.package.name}@${entry.package.version}`,
    );
  }
}
console.log(
  `JavaScript advisories (including development): ${npmCount}. Compiled macOS Rust vulnerabilities/unsoundness: ${reachable.length}. Raw reports: ${output}`,
);
if (npmCount || reachable.length) process.exitCode = 1;
