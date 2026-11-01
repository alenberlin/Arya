#!/usr/bin/env node
import { pathToFileURL } from "node:url";

/** Validate explicit distribution inputs without reading keys or invoking native tools. */
export function validateRelease(env) {
  const distribution = env.ARYA_DISTRIBUTION === "1";
  if (env.ARYA_DISTRIBUTION && !["0", "1"].includes(env.ARYA_DISTRIBUTION))
    throw new Error("ARYA_DISTRIBUTION must be 0 or 1");
  const identity = env.ARYA_SIGNING_IDENTITY || "-";
  if (identity !== "-" && !identity.startsWith("Developer ID Application: "))
    throw new Error("Signing requires an explicit Developer ID Application identity");
  if (distribution) {
    if (identity === "-") throw new Error("Distribution cannot use ad-hoc signing");
    for (const key of ["ARYA_NOTARY_PROFILE", "ARYA_SIGNING_KEYCHAIN"])
      if (!env[key]) throw new Error(`Distribution requires ${key}`);
  }
  return { distribution, identity };
}
if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  try {
    validateRelease(process.env);
  } catch (error) {
    console.error(error.message);
    process.exitCode = 1;
  }
}
