import { describe, expect, it } from "vitest";
import { parseMindmapDocument } from "../mindmap/document";

describe("mind map document boundary", () => {
  it("recognizes a new empty map without treating corrupt JSON as empty", () => {
    expect(parseMindmapDocument("")).toEqual({ nodes: [], edges: [] });
    expect(() => parseMindmapDocument("{broken")).toThrow();
    expect(() => parseMindmapDocument('{"nodes": null}')).toThrow();
    expect(() => parseMindmapDocument('{"nodes":[{}],"edges":[]}')).toThrow();
  });
  it("rejects dangling edges rather than rewriting an unreadable map", () => {
    expect(() =>
      parseMindmapDocument(
        JSON.stringify({ nodes: [], edges: [{ id: "e", source: "a", target: "b" }] }),
      ),
    ).toThrow();
  });
});
