import { type ReactNode, useEffect, useState } from "react";
import ReactMarkdown, { type Components, type Options } from "react-markdown";
import remarkGfm from "remark-gfm";
import { copyToClipboard } from "../lib/dictation";
import { ExternalLink } from "./ExternalLink";
import { CheckIcon, CopyIcon } from "./icons";

/** The part of a markdown (mdast) or HTML (hast) syntax tree these helpers read. */
export interface TreeNode {
  type: string;
  value?: string;
  depth?: number;
  tagName?: string;
  children?: TreeNode[];
  data?: Record<string, unknown>;
  properties?: Record<string, unknown>;
}

/** Extra remark plugins a caller layers on top of GitHub-flavoured markdown. */
export type MarkdownPlugins = NonNullable<Options["remarkPlugins"]>;

/** All the text under a node, in order. */
export function treeText(node: TreeNode | undefined): string {
  if (!node) return "";
  if (typeof node.value === "string") return node.value;
  return (node.children ?? []).map(treeText).join("");
}

/**
 * Keep the line breaks a writer typed inside a paragraph. CommonMark folds a
 * single newline into a space, but model answers and summaries use them as
 * real breaks (an address, a set list, a short poem).
 */
function remarkSoftBreaks() {
  const visit = (node: TreeNode) => {
    if (!node.children) return;
    node.children = node.children.flatMap((child): TreeNode[] => {
      if (child.type !== "text" || !child.value?.includes("\n")) {
        visit(child);
        return [child];
      }
      return child.value
        .split(/\r?\n/)
        .flatMap((part, i): TreeNode[] => [
          ...(i > 0 ? [{ type: "break" }] : []),
          ...(part ? [{ type: "text", value: part }] : []),
        ]);
    });
  };
  return visit;
}

/** How long a copy button shows its tick once the code is on the clipboard. */
const COPIED_MS = 1500;

/** A fenced code block with its language and a copy button. */
function CodeBlock({
  code,
  language,
  children,
}: {
  code: string;
  language?: string;
  children: ReactNode;
}) {
  const [copied, setCopied] = useState(false);
  useEffect(() => {
    if (!copied) return;
    const timer = window.setTimeout(() => setCopied(false), COPIED_MS);
    return () => window.clearTimeout(timer);
  }, [copied]);
  const label = copied ? "Copied" : "Copy code";
  return (
    <div className="md-code">
      <div className="md-code-bar">
        <span className="md-code-lang">{language ?? ""}</span>
        <button
          type="button"
          className="md-code-copy"
          aria-label={label}
          title={label}
          // A failure is left unhandled on purpose so the window-level
          // NoticeProvider shows it, as ExternalLink does.
          onClick={() => void copyToClipboard(code).then(() => setCopied(true))}
        >
          {copied ? <CheckIcon /> : <CopyIcon />}
        </button>
      </div>
      <pre>{children}</pre>
    </div>
  );
}

/** The opener plugin's capability allows https only, so only those become links. */
const WEB_URL = /^https:\/\//i;

type HeadingTag = "h2" | "h3" | "h4" | "h5" | "h6";

/** Rendered text sits under a pane's own headings, so `#` starts at h2. */
function heading(level: number): Components["h1"] {
  const Tag = `h${Math.min(6, level + 1)}` as HeadingTag;
  return ({ children }) => <Tag className="md-heading">{children}</Tag>;
}

const BASE_COMPONENTS: Components = {
  h1: heading(1),
  h2: heading(2),
  h3: heading(3),
  h4: heading(4),
  h5: heading(5),
  h6: heading(6),
  a: ({ href, children }) =>
    href && WEB_URL.test(href) ? (
      <ExternalLink href={href}>{children}</ExternalLink>
    ) : (
      <span className="md-link-text" title={href || undefined}>
        {children}
      </span>
    ),
  // A remote image would be fetched as soon as the text renders, telling a
  // third party what the user is reading; show a link to it instead.
  img: ({ src, alt }) => {
    const label = `Image${alt ? `: ${alt}` : ""}`;
    return typeof src === "string" && WEB_URL.test(src) ? (
      <ExternalLink href={src}>{label}</ExternalLink>
    ) : (
      <span className="md-link-text">{label}</span>
    );
  },
  table: ({ children }) => (
    <div className="md-table-wrap">
      <table className="md-table">{children}</table>
    </div>
  ),
  pre: ({ node, children }) => {
    const code = (node as TreeNode | undefined)?.children?.find((c) => c.tagName === "code");
    const classes = code?.properties?.className;
    const languageClass = Array.isArray(classes)
      ? classes.map(String).find((c) => c.startsWith("language-"))
      : undefined;
    return (
      <CodeBlock
        code={treeText(code).replace(/\n$/, "")}
        language={languageClass?.slice("language-".length)}
      >
        {children}
      </CodeBlock>
    );
  },
};

const BASE_PLUGINS: MarkdownPlugins = [remarkGfm, remarkSoftBreaks];

/**
 * Renders markdown written by a model or a user — agent replies, Knowledge
 * answers, note summaries — as formatted text: GitHub-flavoured headings,
 * lists, task lists, tables, quotes, code blocks, links and emphasis.
 *
 * Output is React elements, never an HTML string: raw HTML in the text shows
 * as literal text, links open in the system browser and remote images are
 * not loaded. Text that is still streaming in renders as far as it goes; an
 * unclosed code block shows as code until its fence arrives.
 */
export function Markdown({
  text,
  className,
  plugins,
  components,
}: {
  /** The markdown to render. */
  text: string;
  /** Extra classes on the root element, beside `md`. */
  className?: string;
  /** Remark plugins run after the built-in ones (e.g. Knowledge citations). */
  plugins?: MarkdownPlugins;
  /** Element overrides merged over the built-in ones. */
  components?: Components;
}) {
  return (
    <div className={className ? `md ${className}` : "md"}>
      <ReactMarkdown
        remarkPlugins={plugins ? [...BASE_PLUGINS, ...plugins] : BASE_PLUGINS}
        components={components ? { ...BASE_COMPONENTS, ...components } : BASE_COMPONENTS}
      >
        {text}
      </ReactMarkdown>
    </div>
  );
}
