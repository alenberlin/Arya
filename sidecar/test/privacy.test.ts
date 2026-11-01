import { expect, it } from "vitest";
import { EventPrivacy } from "../src/privacy.js";

it("keeps execution arguments separate from retained events and redacts echoed credentials", () => {
  const policy = new EventPrivacy();
  const args = { nested: { token: "synthetic-private-value" }, query: "hello" };
  policy.observe(args);
  expect(policy.event({ kind: "tool-call", callId: "c", name: "lookup", args })).toEqual({
    kind: "tool-call",
    callId: "c",
    name: "lookup",
    args: "[arguments omitted from history]",
  });
  expect(args.nested.token).toBe("synthetic-private-value");
  expect(policy.text("echo synthetic-private-value")).toBe("echo [redacted]");
  expect(
    policy.event({
      kind: "tool-result",
      callId: "c",
      name: "lookup",
      result: "unstructured-secret",
    }),
  ).not.toHaveProperty("result", "unstructured-secret");
  expect(policy.event({ kind: "error", message: "secret exception detail" })).not.toHaveProperty(
    "message",
    "secret exception detail",
  );
});

it("learns command flags and nested JSON output without token-prefix heuristics", () => {
  const policy = new EventPrivacy();
  policy.observe({ args: ["--password", "arbitrary-password", "--token=arbitrary-token"] });
  policy.observe('{"credentials":{"secret":"response-private"}}');
  expect(policy.text("arbitrary-password arbitrary-token response-private")).toBe(
    "[redacted] [redacted] [redacted]",
  );
});
