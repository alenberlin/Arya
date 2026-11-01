import { describe, expect, it } from "vitest";
import { isLoopbackEndpoint } from "../lib/modelDestination";

describe("model endpoint privacy labels", () => {
  it("distinguishes configured loopback from remote and deceptive hosts", () => {
    for (const local of [
      "http://localhost:11434",
      "http://127.0.0.1:11434",
      "http://[::1]:11434",
    ]) {
      expect(isLoopbackEndpoint(local)).toBe(true);
    }
    for (const remote of [
      "https://models.example.com",
      "http://192.168.1.2:11434",
      "https://localhost.example.com",
      "https://localhost@remote.example",
      "file://localhost",
      "invalid",
    ]) {
      expect(isLoopbackEndpoint(remote)).toBe(false);
    }
  });
});
