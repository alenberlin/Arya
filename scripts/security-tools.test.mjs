import assert from "node:assert/strict";
import test from "node:test";
import { secretLocations } from "./scan-keys.mjs";

test("secret detection returns locations without retaining values", () => {
  const token = `ghp_${"A".repeat(36)}`;
  const result = secretLocations(`ordinary\n${token}\n`);
  assert.deepEqual(result, [2]);
  assert.ok(!JSON.stringify(result).includes(token));
});
test("nearby placeholder text never suppresses a real token", () => {
  assert.deepEqual(secretLocations(`// example dummy redacted sk-${"A".repeat(40)}`), [1]);
});
test("literal redactions and pattern definitions are not secrets", () => {
  assert.deepEqual(secretLocations(`sk-${"x".repeat(40)}\n/sk-ant-[A-Za-z0-9-]{20,}/g`), []);
});
