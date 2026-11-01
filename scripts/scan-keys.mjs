#!/usr/bin/env node
/** Scan tracked and new shippable files, reporting locations without secret values. */
import { execFileSync } from "node:child_process";
import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";

const patterns = [
  /sk-ant-[A-Za-z0-9-]{20,}/g,
  /sk-(?:proj-)?[A-Za-z0-9]{32,}/g,
  /AKIA[0-9A-Z]{16}/g,
  /AIza[0-9A-Za-z_-]{35}/g,
  /ghp_[A-Za-z0-9]{36}/g,
  /sk_(?:live|test)_[A-Za-z0-9]{20,}/g,
  /xox[baprs]-[A-Za-z0-9-]{10,}/g,
  /-----BEGIN [A-Z ]*PRIVATE KEY-----/g,
];

/** Return only line numbers; nearby placeholder words cannot mask a real match. */
export function secretLocations(text) {
  return text.split("\n").flatMap((line, index) => {
    const found = patterns.some((pattern) => {
      pattern.lastIndex = 0;
      return [...line.matchAll(pattern)].some(
        (match) => !/^(?:sk-(?:ant-|proj-)?|ghp_|sk_(?:live|test)_)[xX]+$/.test(match[0]),
      );
    });
    return found ? [index + 1] : [];
  });
}

if (process.argv[1] === fileURLToPath(import.meta.url)) {
  const paths = execFileSync(
    "git",
    ["ls-files", "-z", "--cached", "--others", "--exclude-standard"],
    { encoding: "utf8" },
  )
    .split("\0")
    .filter(Boolean);
  let count = 0;
  for (const path of new Set(paths)) {
    let bytes;
    try {
      bytes = readFileSync(path);
    } catch (error) {
      // Git lists a nested repository as one opaque directory entry. It is not
      // a shippable file of this project, so skip it instead of failing the
      // scan on a directory.
      if (error.code === "ENOENT" || error.code === "EISDIR") continue;
      throw error;
    }
    if (bytes.includes(0)) continue;
    for (const line of secretLocations(bytes.toString("utf8"))) {
      console.error(`Possible embedded secret: ${path}:${line} (value redacted)`);
      count++;
    }
  }
  if (count) {
    console.error(`scan-keys: ${count} locations require review`);
    process.exitCode = 1;
  } else console.log("scan-keys: no embedded secrets in tracked or new shippable files");
}
