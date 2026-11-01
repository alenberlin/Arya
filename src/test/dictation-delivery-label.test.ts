import { describe, expect, it } from "vitest";
import { deliveryLabel } from "../dictation/RecentDictations";
import type { HistoryItem } from "../lib/dictation";

function item(overrides: Partial<HistoryItem>): HistoryItem {
  return {
    id: "d1",
    rawText: "hello",
    cleanText: "hello",
    translatedText: null,
    targetLang: null,
    appBundleId: null,
    durationMs: 1000,
    asrMs: 500,
    createdAt: "2026-10-25T00:00:00.000Z",
    ...overrides,
  };
}

describe("deliveryLabel", () => {
  it("reports a proven insertion plainly", () => {
    expect(deliveryLabel(item({ deliveryVerdict: "inserted" }))).toBe("Saved · inserted");
  });

  it("distinguishes a landed-but-unanchored insertion from a proven one", () => {
    const label = deliveryLabel(item({ deliveryVerdict: "anchor_mismatch" }));
    expect(label).toContain("inserted");
    expect(label).toContain("unconfirmed");
    expect(label).not.toBe("Saved · inserted");
  });

  it("offers the transcript whenever the text may not have landed", () => {
    for (const verdict of ["transcript_region_removed", "blocked", "failed"]) {
      expect(deliveryLabel(item({ deliveryVerdict: verdict }))).toContain("copy to recover");
    }
  });

  it("tells the user the text is on the clipboard when a held key blocked the paste", () => {
    expect(deliveryLabel(item({ deliveryVerdict: "on_clipboard" }))).toContain("⌘V");
  });

  it("asks the user to check the target when delivery is unverified", () => {
    expect(deliveryLabel(item({ deliveryVerdict: "unverified" }))).toContain("copy if needed");
  });

  it("falls back to the coarse status when no verdict was recorded", () => {
    expect(deliveryLabel(item({ deliveryStatus: "confirmed" }))).toBe("Saved · delivery confirmed");
    expect(deliveryLabel(item({ deliveryStatus: "unconfirmed" }))).toContain("copy if needed");
    expect(deliveryLabel(item({ deliveryStatus: "failed" }))).toContain("copy to recover");
    expect(deliveryLabel(item({}))).toBe("Saved");
  });

  it("prefers the precise verdict over the coarse status", () => {
    // An anchored-but-unproven insertion is still an insertion.
    expect(
      deliveryLabel(item({ deliveryStatus: "unconfirmed", deliveryVerdict: "anchor_mismatch" })),
    ).toContain("inserted");
  });
});
