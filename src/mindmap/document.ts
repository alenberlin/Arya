import type { Edge, Node } from "@xyflow/react";

/** Parse persisted graph data without converting unreadable content into an empty map. */
export function parseMindmapDocument(raw: string): { nodes: Node[]; edges: Edge[] } {
  if (raw === "") return { nodes: [], edges: [] };
  const doc = JSON.parse(raw);
  if (!doc || !Array.isArray(doc.nodes) || !Array.isArray(doc.edges)) {
    throw new Error("Invalid mind map document. The original data has been preserved.");
  }
  const ids = new Set<string>();
  for (const node of doc.nodes) {
    if (
      !node ||
      typeof node.id !== "string" ||
      ids.has(node.id) ||
      !Number.isFinite(node.position?.x) ||
      !Number.isFinite(node.position?.y) ||
      !node.data ||
      typeof node.data !== "object"
    ) {
      throw new Error("Invalid mind map node. The original data has been preserved.");
    }
    ids.add(node.id);
  }
  const edgeIds = new Set<string>();
  for (const edge of doc.edges) {
    if (
      !edge ||
      typeof edge.id !== "string" ||
      edgeIds.has(edge.id) ||
      !ids.has(edge.source) ||
      !ids.has(edge.target)
    ) {
      throw new Error("Invalid mind map edge. The original data has been preserved.");
    }
    edgeIds.add(edge.id);
  }
  return { nodes: doc.nodes, edges: doc.edges };
}
