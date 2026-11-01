#!/usr/bin/env node
/** Produce a CycloneDX dependency inventory for the production macOS build. */
import { execFileSync } from "node:child_process";
import { readFileSync, writeFileSync } from "node:fs";
import { resolve } from "node:path";
import { fileURLToPath } from "node:url";

const root = fileURLToPath(new URL("..", import.meta.url));
const output = resolve(
  process.argv[2] ?? resolve(root, ".buildtmp/bundle-resources/sbom.cdx.json"),
);
const run = (command, args) =>
  execFileSync(command, args, { cwd: root, encoding: "utf8", maxBuffer: 32 * 1024 * 1024 });
const components = new Map();
function add(name, version, ecosystem) {
  const purl = `pkg:${ecosystem}/${name.replace("@", "%40")}@${version}`;
  components.set(purl, { type: "library", "bom-ref": purl, name, version, purl });
}
function visit(dependencies) {
  for (const [name, dependency] of Object.entries(dependencies ?? {})) {
    add(name, dependency.version, "npm");
    visit(dependency.dependencies);
    visit(dependency.optionalDependencies);
  }
}
for (const project of JSON.parse(
  run("pnpm", ["list", "-r", "--prod", "--depth", "Infinity", "--json"]),
)) {
  visit(project.dependencies);
  visit(project.optionalDependencies);
}
const target = process.arch === "arm64" ? "aarch64-apple-darwin" : "x86_64-apple-darwin";
const tree = run("cargo", [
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
  "normal",
]);
for (const line of tree.split("\n")) {
  const match = /^(\S+) v(\S+)/.exec(line);
  if (match && match[1] !== "arya") add(match[1], match[2], "cargo");
}
const runtime = JSON.parse(readFileSync(resolve(root, "scripts/node-runtime.json"), "utf8"));
add("node", runtime.version.replace(/^v/, ""), "generic");
const pkg = JSON.parse(readFileSync(resolve(root, "package.json"), "utf8"));
writeFileSync(
  output,
  `${JSON.stringify(
    {
      bomFormat: "CycloneDX",
      specVersion: "1.6",
      version: 1,
      metadata: {
        component: { type: "application", name: "Arya", version: pkg.version },
        properties: [
          {
            name: "arya:inventory-scope",
            value:
              "Production dependency inputs before bundler tree-shaking; native dylib hashes are added during bundle finalization.",
          },
        ],
      },
      components: [...components.values()].sort((a, b) => a.purl.localeCompare(b.purl)),
    },
    null,
    2,
  )}\n`,
);
console.log(`Wrote ${components.size} production dependency components.`);
