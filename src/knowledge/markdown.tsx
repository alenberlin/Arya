import { useMemo } from "react";
import type { Components } from "react-markdown";
import { Markdown, type MarkdownPlugins, type TreeNode, treeText } from "../ui/Markdown";

/**
 * Renders a Knowledge answer through the shared {@link Markdown} renderer,
 * adding what only answers have: `[D#]` citations as buttons that open the
 * cited passage, and an Apply answer's sections ("From your books", "Applied
 * by Arya", "Not covered by your books") wrapped so each can be styled
 * distinctly.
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

const SECTION_LABEL: Record<SectionKind, string> = {
  books: "From your books",
  applied: "Applied by Arya — not from your books",
  gaps: "Not covered by your books",
};

const CITATION = /\[(D\d+)\]/g;

/**
 * Turns each `[D#]` in prose into a citation node rendered as a `<button>`.
 * Raw HTML in an answer is shown as text, so every button in the output is
 * one of these.
 */
function remarkCitations() {
  const visit = (node: TreeNode) => {
    if (!node.children) return;
    node.children = node.children.flatMap((child): TreeNode[] => {
      if (child.type !== "text" || !child.value) {
        visit(child);
        return [child];
      }
      const out: TreeNode[] = [];
      let last = 0;
      for (const match of child.value.matchAll(CITATION)) {
        const at = match.index ?? 0;
        if (at > last) out.push({ type: "text", value: child.value.slice(last, at) });
        const key = match[1] ?? "";
        out.push({
          type: "citation",
          data: {
            hName: "button",
            hProperties: { type: "button", dataCite: key },
            hChildren: [{ type: "text", value: key }],
          },
        });
        last = at + match[0].length;
      }
      if (last === 0) return [child];
      if (last < child.value.length) out.push({ type: "text", value: child.value.slice(last) });
      return out;
    });
  };
  return visit;
}

/**
 * Wraps each named answer section — its heading and everything up to the
 * next heading of the same or a higher level — in a labelled `<section>`.
 */
function remarkAnswerSections() {
  return (root: TreeNode) => {
    const out: TreeNode[] = [];
    let section: (TreeNode & { children: TreeNode[]; depth: number }) | null = null;
    for (const child of root.children ?? []) {
      if (child.type === "heading") {
        const depth = child.depth ?? 1;
        if (section && depth <= section.depth) section = null;
        const kind = sectionKind(treeText(child));
        if (kind) {
          section = {
            type: "answerSection",
            depth,
            children: [],
            data: {
              hName: "section",
              hProperties: {
                className: ["kb-answer-section", kind],
                ariaLabel: SECTION_LABEL[kind],
              },
            },
          };
          out.push(section);
        }
      }
      if (section) section.children.push(child);
      else out.push(child);
    }
    root.children = out;
  };
}

const PLUGINS: MarkdownPlugins = [remarkCitations, remarkAnswerSections];

/** Renders an answer; `onCite` receives the key ("D2") of a clicked citation. */
export function AnswerMarkdown({ text, onCite }: { text: string; onCite: (key: string) => void }) {
  const components = useMemo<Components>(
    () => ({
      button: ({ node }) => {
        const key = String(node?.properties?.dataCite ?? "");
        return (
          <button
            type="button"
            className="kb-cite"
            aria-label={`Open source ${key}`}
            onClick={() => onCite(key)}
          >
            {key}
          </button>
        );
      },
    }),
    [onCite],
  );
  return <Markdown text={text} className="kb-md" plugins={PLUGINS} components={components} />;
}
