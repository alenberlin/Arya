import type { ReactNode } from "react";

/**
 * Renders a Knowledge answer's markdown as React elements: headings, lists,
 * tables, paragraphs, bold/italic/code, and `[D#]` citations as buttons that
 * open the cited passage. Only this subset — what the answer prompts ask the
 * model for — is recognised; everything else stays literal text. Building
 * elements (never HTML strings) means document or model text cannot inject
 * markup.
 *
 * An Apply answer's sections ("From your books", "Applied by Arya", "Not
 * covered by your books") are wrapped so each can be styled distinctly.
 */

/** Which kind of answer section a heading opens, if any. */
export type SectionKind = "books" | "applied" | "gaps";

/** The section a heading's text names (case-insensitive), matching the backend's headings. */
export function sectionKind(heading: string): SectionKind | null {
  const t = heading.replace(/[*_]/g, "").trim().toLowerCase();
  if (t.startsWith("from your books")) return "books";
  if (t.startsWith("applied by arya")) return "applied";
  if (t.startsWith("not covered by your books")) return "gaps";
  return null;
}

type Block =
  | { kind: "heading"; level: number; text: string }
  | { kind: "list"; ordered: boolean; items: string[] }
  | { kind: "table"; header: string[]; rows: string[][] }
  | { kind: "paragraph"; lines: string[] };

const HEADING = /^(#{1,6})\s+(.*)$/;
const LIST_ITEM = /^\s*([-*•]|\d+[.)])\s+(.*)$/;
const TABLE_ROW = /^\s*\|.*\|\s*$/;
const TABLE_RULE = /^\s*\|[\s:|-]*-[\s:|-]*\|\s*$/;

function cells(row: string): string[] {
  return row
    .trim()
    .replace(/^\|/, "")
    .replace(/\|$/, "")
    .split("|")
    .map((c) => c.trim());
}

/** Splits markdown into blocks. Exported for tests. */
export function parseBlocks(text: string): Block[] {
  const lines = text.split("\n");
  const blocks: Block[] = [];
  let i = 0;
  while (i < lines.length) {
    const line = lines[i] ?? "";
    if (!line.trim()) {
      i += 1;
      continue;
    }
    const heading = HEADING.exec(line.trim());
    if (heading) {
      blocks.push({ kind: "heading", level: heading[1]?.length ?? 1, text: heading[2] ?? "" });
      i += 1;
      continue;
    }
    if (TABLE_ROW.test(line) && TABLE_RULE.test(lines[i + 1] ?? "")) {
      const header = cells(line);
      const rows: string[][] = [];
      i += 2;
      while (i < lines.length && TABLE_ROW.test(lines[i] ?? "")) {
        rows.push(cells(lines[i] ?? ""));
        i += 1;
      }
      blocks.push({ kind: "table", header, rows });
      continue;
    }
    const item = LIST_ITEM.exec(line);
    if (item) {
      const ordered = /\d/.test(item[1] ?? "");
      const items: string[] = [];
      while (i < lines.length) {
        const next = LIST_ITEM.exec(lines[i] ?? "");
        if (!next) break;
        items.push(next[2] ?? "");
        i += 1;
      }
      blocks.push({ kind: "list", ordered, items });
      continue;
    }
    const paragraph: string[] = [];
    while (i < lines.length) {
      const next = lines[i] ?? "";
      if (
        !next.trim() ||
        HEADING.test(next.trim()) ||
        LIST_ITEM.test(next) ||
        (TABLE_ROW.test(next) && TABLE_RULE.test(lines[i + 1] ?? ""))
      )
        break;
      paragraph.push(next.trim());
      i += 1;
    }
    blocks.push({ kind: "paragraph", lines: paragraph });
  }
  return blocks;
}

const INLINE = /(`[^`]+`|\*\*[^*]+\*\*|\[D\d+\]|\*[^*\s][^*]*\*|_[^_\s][^_]*_)/g;

/** Inline markup within one block of text. */
function inline(text: string, onCite: (key: string) => void, keyPrefix: string): ReactNode[] {
  const out: ReactNode[] = [];
  let last = 0;
  let n = 0;
  for (const match of text.matchAll(INLINE)) {
    const token = match[0];
    const at = match.index ?? 0;
    if (at > last) out.push(text.slice(last, at));
    const key = `${keyPrefix}-${n++}`;
    if (token.startsWith("`")) {
      out.push(<code key={key}>{token.slice(1, -1)}</code>);
    } else if (token.startsWith("**")) {
      out.push(<strong key={key}>{inline(token.slice(2, -2), onCite, key)}</strong>);
    } else if (token.startsWith("[D")) {
      const ref = token.slice(1, -1);
      out.push(
        <button
          key={key}
          type="button"
          className="kb-cite"
          aria-label={`Open source ${ref}`}
          onClick={() => onCite(ref)}
        >
          {ref}
        </button>,
      );
    } else {
      out.push(<em key={key}>{inline(token.slice(1, -1), onCite, key)}</em>);
    }
    last = at + token.length;
  }
  if (last < text.length) out.push(text.slice(last));
  return out;
}

function renderBlock(block: Block, onCite: (key: string) => void, key: string): ReactNode {
  switch (block.kind) {
    case "heading": {
      // Answer headings sit below the message, so they start at h3.
      const level = Math.min(6, block.level + 1);
      const Tag = `h${level}` as "h3";
      return (
        <Tag key={key} className="kb-md-heading">
          {inline(block.text, onCite, key)}
        </Tag>
      );
    }
    case "list": {
      const Tag = block.ordered ? "ol" : "ul";
      return (
        <Tag key={key}>
          {block.items.map((item, i) => (
            // biome-ignore lint/suspicious/noArrayIndexKey: items are static text in a rendered answer
            <li key={i}>{inline(item, onCite, `${key}-${i}`)}</li>
          ))}
        </Tag>
      );
    }
    case "table":
      return (
        <div key={key} className="kb-md-table-wrap">
          <table className="kb-md-table">
            <thead>
              <tr>
                {block.header.map((cell, i) => (
                  // biome-ignore lint/suspicious/noArrayIndexKey: columns of a static table
                  <th key={i}>{inline(cell, onCite, `${key}-h${i}`)}</th>
                ))}
              </tr>
            </thead>
            <tbody>
              {block.rows.map((row, r) => (
                // biome-ignore lint/suspicious/noArrayIndexKey: rows of a static table
                <tr key={r}>
                  {row.map((cell, c) => (
                    // biome-ignore lint/suspicious/noArrayIndexKey: cells of a static table
                    <td key={c}>{inline(cell, onCite, `${key}-${r}-${c}`)}</td>
                  ))}
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      );
    case "paragraph":
      return (
        <p key={key}>
          {block.lines.flatMap((line, i) => [
            // biome-ignore lint/suspicious/noArrayIndexKey: line breaks of a static paragraph
            i > 0 ? <br key={`br${i}`} /> : null,
            ...inline(line, onCite, `${key}-${i}`),
          ])}
        </p>
      );
  }
}

const SECTION_LABEL: Record<SectionKind, string> = {
  books: "From your books",
  applied: "Applied by Arya — not from your books",
  gaps: "Not covered by your books",
};

/** Renders an answer; `onCite` receives the key ("D2") of a clicked citation. */
export function AnswerMarkdown({ text, onCite }: { text: string; onCite: (key: string) => void }) {
  const blocks = parseBlocks(text);
  const out: ReactNode[] = [];
  let section: { kind: SectionKind; level: number; children: ReactNode[] } | null = null;
  const close = () => {
    if (!section) return;
    out.push(
      <section
        key={`section-${out.length}`}
        className={`kb-answer-section ${section.kind}`}
        aria-label={SECTION_LABEL[section.kind]}
      >
        {section.children}
      </section>,
    );
    section = null;
  };
  blocks.forEach((block, i) => {
    const key = `b${i}`;
    if (block.kind === "heading") {
      if (section && block.level <= section.level) close();
      const kind = sectionKind(block.text);
      if (kind) {
        close();
        section = { kind, level: block.level, children: [] };
      }
    }
    const rendered = renderBlock(block, onCite, key);
    if (section) section.children.push(rendered);
    else out.push(rendered);
  });
  close();
  return <div className="kb-md">{out}</div>;
}
