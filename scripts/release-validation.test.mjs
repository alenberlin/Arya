import assert from "node:assert/strict";
import test from "node:test";
import { validateRelease } from "./validate-release.mjs";

test("local artifacts require no credentials and default to ad hoc", () => {
  assert.deepEqual(validateRelease({}), { distribution: false, identity: "-" });
});
test("distribution fails closed before any signing or key access", () => {
  assert.throws(() => validateRelease({ ARYA_DISTRIBUTION: "1" }), /ad-hoc/);
  assert.throws(() => validateRelease({ ARYA_DISTRIBUTION: "yes" }), /0 or 1/);
  assert.throws(
    () => validateRelease({ ARYA_SIGNING_IDENTITY: "untrusted-value" }),
    /Developer ID/,
  );
  const env = {
    ARYA_DISTRIBUTION: "1",
    ARYA_SIGNING_IDENTITY: "Developer ID Application: Fixture (TEST)",
  };
  assert.throws(() => validateRelease(env), /ARYA_NOTARY_PROFILE/);
  assert.throws(
    () => validateRelease({ ...env, ARYA_NOTARY_PROFILE: "fixture" }),
    /ARYA_SIGNING_KEYCHAIN/,
  );
  assert.equal(
    validateRelease({ ...env, ARYA_NOTARY_PROFILE: "fixture", ARYA_SIGNING_KEYCHAIN: "/fixture" })
      .distribution,
    true,
  );
});

test("notarization requires accepted result before stapling and assessment", async (t) => {
  const { mkdtempSync, writeFileSync, readFileSync, rmSync } = await import("node:fs");
  const { join } = await import("node:path");
  const { tmpdir } = await import("node:os");
  const { spawnSync } = await import("node:child_process");
  const { fileURLToPath } = await import("node:url");
  const root = mkdtempSync(join(tmpdir(), "arya-notary-dry-"));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const log = join(root, "calls");
  const shim =
    '#!/bin/sh\nprintf "%s %s\\n" "$(basename "$0")" "$*" >> "$DRY_LOG"\nif [ "$1" = notarytool ]; then printf \'{"status":"%s"}\\n\' "$DRY_STATUS"; fi\n';
  for (const tool of ["xcrun", "codesign", "spctl"])
    writeFileSync(join(root, tool), shim, { mode: 0o755 });
  const env = {
    ...process.env,
    PATH: `${root}:${process.env.PATH}`,
    DRY_LOG: log,
    ARYA_DISTRIBUTION: "1",
    ARYA_SIGNING_IDENTITY: "Developer ID Application: Fixture (TEST)",
    ARYA_SIGNING_KEYCHAIN: "/unused-fixture",
    ARYA_NOTARY_PROFILE: "unused-fixture",
  };
  const script = fileURLToPath(new URL("./notarize-artifact.sh", import.meta.url));
  const artifact = join(root, "fixture.dmg");
  const rejected = spawnSync("bash", [script, artifact], {
    env: { ...env, DRY_STATUS: "Invalid" },
    encoding: "utf8",
  });
  assert.notEqual(rejected.status, 0);
  assert.match(rejected.stderr, /not accepted/);
  assert.doesNotMatch(readFileSync(log, "utf8"), /stapler|codesign|spctl/);
  writeFileSync(log, "");
  const accepted = spawnSync("bash", [script, artifact], {
    env: { ...env, DRY_STATUS: "Accepted" },
    encoding: "utf8",
  });
  assert.equal(accepted.status, 0, accepted.stderr);
  const calls = readFileSync(log, "utf8").split("\n").filter(Boolean);
  assert.match(calls[0], /notarytool submit .*--wait --timeout 30m/);
  assert.match(calls[1], /stapler staple/);
  assert.match(calls[2], /stapler validate/);
  assert.match(calls[3], /codesign --verify/);
  assert.match(calls[4], /spctl --assess --type open/);
});
