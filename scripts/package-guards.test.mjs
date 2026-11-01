import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";

const script = fileURLToPath(new URL("./finalize-macos-bundle.py", import.meta.url));

/**
 * A stub `security` on PATH so the trust gate is exercised without the real
 * keychain.
 *
 * `format` covers both shapes `security find-identity -v` produces: current
 * macOS lists only valid identities, older output also carries a "Matching
 * identities" section that includes untrusted certificates.
 */
function stubSecurity(
  t,
  { valid = true, identity = "Arya Local Signing", format = "current" } = {},
) {
  const bin = mkdtempSync(join(tmpdir(), "arya-security-stub-"));
  t.after(() => rmSync(bin, { recursive: true, force: true }));
  const line = `    1) 0123456789ABCDEF "${identity}"`;
  const listing =
    format === "legacy"
      ? valid
        ? `Policy: Code Signing\n  Matching identities\n${line}\n\n  Valid identities only\n${line}\n\n     1 valid identities found\n`
        : `Policy: Code Signing\n  Matching identities\n${line} (CSSMERR_TP_NOT_TRUSTED)\n\n  Valid identities only\n     0 valid identities found\n`
      : valid
        ? `${line}\n     1 valid identities found\n`
        : `     0 valid identities found\n`;
  writeFileSync(join(bin, "security"), `#!/bin/sh\ncat <<'EOF'\n${listing}EOF\n`, { mode: 0o755 });
  return bin;
}

function fixture(t, securityOptions = {}) {
  const root = mkdtempSync(join(tmpdir(), "arya-package-test-"));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const app = join(root, "Arya.app");
  const release = join(root, "release");
  for (const directory of ["MacOS", "Resources/agent"])
    mkdirSync(join(app, "Contents", directory), { recursive: true });
  mkdirSync(release);
  writeFileSync(join(release, "arya"), "current executable");
  writeFileSync(join(app, "Contents/MacOS/arya"), "current executable");
  writeFileSync(join(app, "Contents/Resources/agent/index.mjs"), "current sidecar");
  writeFileSync(
    join(app, "Contents/Info.plist"),
    '<?xml version="1.0"?><plist version="1.0"><dict><key>CFBundleShortVersionString</key><string>1.2.3</string></dict></plist>',
  );
  const build = {
    version: "1.2.3",
    sidecarSha256: createHash("sha256").update("current sidecar").digest("hex"),
  };
  writeFileSync(join(app, "Contents/Resources/build.json"), JSON.stringify(build));
  const securityBin = stubSecurity(t, securityOptions);
  return {
    app,
    release,
    build,
    run: (env = {}) =>
      spawnSync("python3", [script, app, release, join(root, "entitlements.plist")], {
        encoding: "utf8",
        env: {
          ...process.env,
          PATH: `${securityBin}:${process.env.PATH ?? ""}`,
          ARYA_SIGNING_IDENTITY: "-",
          ARYA_DISTRIBUTION: "0",
          ...env,
        },
      }),
  };
}
test("packaging refuses an old executable before relocation/signing", (t) => {
  const f = fixture(t);
  writeFileSync(join(f.app, "Contents/MacOS/arya"), "stale executable");
  const result = f.run();
  assert.equal(result.status, 1);
  assert.match(result.stderr, /refusing stale packaging/);
});
test("packaging refuses stale bundle metadata", (t) => {
  const f = fixture(t);
  writeFileSync(
    join(f.app, "Contents/Resources/build.json"),
    JSON.stringify({ ...f.build, version: "9.9.9" }),
  );
  const result = f.run();
  assert.equal(result.status, 1);
  assert.match(result.stderr, /version does not match/);
});
test("packaging refuses a sidecar that differs from its manifest", (t) => {
  const f = fixture(t);
  writeFileSync(join(f.app, "Contents/Resources/agent/index.mjs"), "old sidecar");
  const result = f.run();
  assert.equal(result.status, 1);
  assert.match(result.stderr, /sidecar hash mismatch/);
});
test("packaging accepts the local signing certificate", (t) => {
  const f = fixture(t);
  const result = f.run({ ARYA_SIGNING_IDENTITY: "Arya Local Signing" });
  assert.doesNotMatch(result.stderr, /requires a Developer ID Application identity/);
  assert.doesNotMatch(result.stderr, /requires a Developer ID Application identity or the local/);
  assert.doesNotMatch(result.stderr, /is not trusted by macOS/);
});
test("packaging refuses a signing identity macOS does not trust", (t) => {
  // An untrusted certificate signs fine but can never hold an Accessibility or
  // Input Monitoring grant, so the app would look granted and still be unable
  // to insert text. Shipping it is worse than shipping ad-hoc.
  const f = fixture(t, { valid: false });
  const result = f.run({ ARYA_SIGNING_IDENTITY: "Arya Local Signing" });
  assert.equal(result.status, 1);
  assert.match(result.stderr, /is not trusted by macOS/);
});
test("packaging refuses an untrusted identity in the legacy two-section listing", (t) => {
  // Older `security` output lists untrusted certificates under "Matching
  // identities" as well; only the valid section may be used.
  const f = fixture(t, { valid: false, format: "legacy" });
  const result = f.run({ ARYA_SIGNING_IDENTITY: "Arya Local Signing" });
  assert.equal(result.status, 1);
  assert.match(result.stderr, /is not trusted by macOS/);
});
test("packaging accepts a trusted identity in the legacy two-section listing", (t) => {
  const f = fixture(t, { valid: true, format: "legacy" });
  const result = f.run({ ARYA_SIGNING_IDENTITY: "Arya Local Signing" });
  assert.doesNotMatch(result.stderr, /is not trusted by macOS/);
});
test("packaging accepts a trusted Apple Development identity", (t) => {
  const f = fixture(t, { identity: "Apple Development: alenmikic.ai@gmail.com (3VK8ZBS8X4)" });
  const result = f.run({
    ARYA_SIGNING_IDENTITY: "Apple Development: alenmikic.ai@gmail.com (3VK8ZBS8X4)",
  });
  assert.doesNotMatch(result.stderr, /is not trusted by macOS/);
});
test("packaging refuses an unknown signing identity", (t) => {
  const f = fixture(t);
  const result = f.run({ ARYA_SIGNING_IDENTITY: "Some Other Certificate" });
  assert.equal(result.status, 1);
  assert.match(
    result.stderr,
    /requires a Developer ID Application identity or the local signing certificate/,
  );
});
test("distribution refuses the local signing certificate", (t) => {
  const f = fixture(t);
  const result = f.run({
    ARYA_SIGNING_IDENTITY: "Arya Local Signing",
    ARYA_DISTRIBUTION: "1",
  });
  assert.equal(result.status, 1);
  assert.match(
    result.stderr,
    /Distribution requires an explicit Developer ID Application identity/,
  );
});
test("distribution refuses ad-hoc signing", (t) => {
  const f = fixture(t);
  const result = f.run({ ARYA_DISTRIBUTION: "1" });
  assert.equal(result.status, 1);
  assert.match(
    result.stderr,
    /Distribution requires an explicit Developer ID Application identity/,
  );
});
