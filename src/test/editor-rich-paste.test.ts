import { BlockNoteEditor } from "@blocknote/core";
import { describe, expect, it } from "vitest";

describe("updated rich editor HTML input", () => {
  it("preserves ordinary rich paste while removing executable HTML", () => {
    const editor = BlockNoteEditor.create();
    const blocks = editor.tryParseHTMLToBlocks(
      '<h2>Title</h2><p>Hello <strong>world</strong><script>alert(1)</script><img src="x" onerror="alert(2)"><a href="javascript:alert(3)">unsafe</a></p>',
    );
    const html = editor.blocksToHTMLLossy(blocks);
    expect(html).toContain("Title");
    expect(html).toContain("<strong>world</strong>");
    expect(html).not.toMatch(/<script|onerror=|javascript:/i);
  });
  it("round-trips pasted nested lists and international text", () => {
    const editor = BlockNoteEditor.create();
    const blocks = editor.tryParseHTMLToBlocks(
      "<ul><li>Café 日本語<ul><li>Nested <em>text</em></li></ul></li></ul>",
    );
    const html = editor.blocksToHTMLLossy(blocks);
    expect(html).toContain("Café 日本語");
    expect(html).toContain("Nested");
    expect(html).toContain("<em>text</em>");
    expect(blocks[0].children).toHaveLength(1);
  });
});
