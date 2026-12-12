import { readFileSync } from "node:fs";
import { join } from "node:path";
import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";

const mocks = vi.hoisted(() => ({
  copy: vi.fn(async (_text: string) => {}),
  invoke: vi.fn(async (..._args: unknown[]) => {}),
}));
vi.mock("../lib/dictation", () => ({ copyToClipboard: mocks.copy }));
vi.mock("@tauri-apps/api/core", () => ({ invoke: mocks.invoke }));

import { Markdown } from "../ui/Markdown";

beforeEach(() => {
  mocks.copy.mockClear();
  mocks.invoke.mockClear();
});

describe("Markdown", () => {
  it("renders a GitHub table as a scrollable table", () => {
    const { container } = render(
      <Markdown text={"| Muscle | Sets/week |\n|---|---|\n| Chest | 18 |\n| **Back** | 15 |"} />,
    );
    const table = screen.getByRole("table");
    expect(table.closest(".md-table-wrap")).not.toBeNull();
    expect(screen.getByRole("columnheader", { name: "Sets/week" })).toBeInTheDocument();
    expect(screen.getByRole("cell", { name: "Chest" })).toBeInTheDocument();
    expect(screen.getByText("Back").tagName).toBe("STRONG");
    expect(container.textContent).not.toContain("|");
  });

  it("renders emphasis, strikethrough and inline code", () => {
    render(<Markdown text="**Weekly** totals, *roughly*, ~~old~~ and `sets`." />);
    expect(screen.getByText("Weekly").tagName).toBe("STRONG");
    expect(screen.getByText("roughly").tagName).toBe("EM");
    expect(screen.getByText("old").tagName).toBe("DEL");
    expect(screen.getByText("sets").tagName).toBe("CODE");
  });

  it("renders nested lists, task lists and quotes", () => {
    const { container } = render(
      <Markdown
        text={
          "- Push\n  - Bench\n  - Dips\n- Pull\n\n- [x] warm up\n- [ ] log it\n\n> keep one set below failure"
        }
      />,
    );
    expect(container.querySelector("ul ul li")?.textContent).toBe("Bench");
    const boxes = screen.getAllByRole("checkbox");
    expect(boxes.map((b) => (b as HTMLInputElement).checked)).toEqual([true, false]);
    expect(boxes.every((b) => (b as HTMLInputElement).disabled)).toBe(true);
    expect(container.querySelector("blockquote")).toHaveTextContent("keep one set below failure");
  });

  it("keeps a code block literal and copies it", async () => {
    const code = "# not a heading\n| a | b |\n- not a list";
    const { container } = render(<Markdown text={`Run:\n\n\`\`\`bash\n${code}\n\`\`\``} />);
    expect(screen.queryByRole("heading")).toBeNull();
    expect(screen.queryByRole("table")).toBeNull();
    expect(container.querySelector("pre code")?.textContent).toBe(`${code}\n`);
    fireEvent.click(screen.getByRole("button", { name: "Copy code" }));
    await waitFor(() => expect(mocks.copy).toHaveBeenCalledWith(code));
    expect(await screen.findByRole("button", { name: "Copied" })).toBeInTheDocument();
  });

  it("shows a code block that is still streaming as code", () => {
    const { container } = render(<Markdown text={"```\nlet x = 1;\n# still code"} />);
    expect(container.querySelector("pre code")?.textContent).toContain("# still code");
    expect(screen.queryByRole("heading")).toBeNull();
  });

  it("opens web links in the browser and leaves other schemes as text", () => {
    render(
      <Markdown text="See [the guide](https://example.com/a) or [this](javascript:alert(1))." />,
    );
    fireEvent.click(screen.getByRole("link", { name: "the guide" }));
    expect(mocks.invoke).toHaveBeenCalledWith("plugin:opener|open_url", {
      url: "https://example.com/a",
    });
    expect(screen.getAllByRole("link")).toHaveLength(1);
    expect(screen.getByText("this")).toBeInTheDocument();
  });

  it("never loads a remote image, offering a link to it instead", () => {
    const { container } = render(<Markdown text="![chart](https://tracker.example/p.png)" />);
    expect(container.querySelector("img")).toBeNull();
    fireEvent.click(screen.getByRole("link", { name: "Image: chart" }));
    expect(mocks.invoke).toHaveBeenCalledWith("plugin:opener|open_url", {
      url: "https://tracker.example/p.png",
    });
  });

  it("never turns text into markup", () => {
    const { container } = render(<Markdown text={'<img src=x onerror="alert(1)"> <b>hi</b>'} />);
    expect(container.querySelector("img")).toBeNull();
    expect(container.querySelector("b")).toBeNull();
    expect(container.textContent).toContain("<img src=x");
  });

  it("starts headings one level below the surrounding page", () => {
    render(<Markdown text={"# Plan\n## Day 1"} />);
    expect(screen.getByRole("heading", { name: "Plan" }).tagName).toBe("H2");
    expect(screen.getByRole("heading", { name: "Day 1" }).tagName).toBe("H3");
  });

  it("keeps a line break the writer typed inside a paragraph", () => {
    const { container } = render(<Markdown text={"Line one\nline two"} />);
    expect(container.querySelector("p br")).not.toBeNull();
  });
});

describe("Markdown styles", () => {
  const css = readFileSync(join(process.cwd(), "src/styles/app.css"), "utf8");
  const rule = (selector: string) => {
    const start = css.indexOf(`\n${selector} {`);
    expect(start, `${selector} rule exists`).toBeGreaterThan(-1);
    return css.slice(start, css.indexOf("}", start));
  };

  // Answers sit inside message bodies that use `white-space: pre-wrap` for
  // plain text; inherited, it turns the newlines between rendered blocks into
  // blank lines.
  it("resets inherited pre-wrap so blocks are not double-spaced", () => {
    expect(rule(".md")).toMatch(/white-space: normal;/);
  });

  it("lets wide tables and code scroll instead of widening the chat", () => {
    expect(rule(".md-table-wrap")).toMatch(/overflow-x: auto;/);
    expect(rule(".md pre")).toMatch(/overflow-x: auto;/);
  });
});
