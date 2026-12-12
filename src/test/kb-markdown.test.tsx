import { fireEvent, render, screen } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";
import { AnswerMarkdown, sectionKind } from "../knowledge/markdown";

describe("answer markdown", () => {
  it("renders headings, lists, tables and paragraphs", () => {
    const { container } = render(
      <AnswerMarkdown
        text={
          "## Plan\n- one [D1]\n- two\n\n1. first\n2) second\n\n| A | B |\n|---|:-:|\n| x | y |\n\nLine one\nline two"
        }
        onCite={() => {}}
      />,
    );
    expect(screen.getByRole("heading", { name: "Plan" }).tagName).toBe("H3");
    expect(container.querySelectorAll("ul > li")).toHaveLength(2);
    expect([...container.querySelectorAll("ol li")].map((li) => li.textContent)).toEqual([
      "first",
      "second",
    ]);
    expect(screen.getByRole("columnheader", { name: "B" })).toBeInTheDocument();
    expect(screen.getByRole("cell", { name: "y" })).toBeInTheDocument();
    expect(container.querySelector("p br")).not.toBeNull();
  });

  it("recognises the answer sections by their headings", () => {
    expect(sectionKind("From your books")).toBe("books");
    expect(sectionKind("**Applied by Arya (not from your books)**")).toBe("applied");
    expect(sectionKind("Not covered by your books")).toBe("gaps");
    expect(sectionKind("Day 1")).toBeNull();
  });

  it("renders emphasis and code, and citations as buttons", () => {
    const onCite = vi.fn();
    render(<AnswerMarkdown text="**Soak** the *almonds* in `water` [D2][D3]." onCite={onCite} />);
    expect(screen.getByText("Soak").tagName).toBe("STRONG");
    expect(screen.getByText("almonds").tagName).toBe("EM");
    expect(screen.getByText("water").tagName).toBe("CODE");
    fireEvent.click(screen.getByRole("button", { name: "Open source D3" }));
    expect(onCite).toHaveBeenCalledWith("D3");
  });

  it("never turns text into markup", () => {
    const { container } = render(
      <AnswerMarkdown text={'<img src=x onerror="alert(1)"> [see D1]'} onCite={() => {}} />,
    );
    expect(container.querySelector("img")).toBeNull();
    expect(screen.getByText(/<img src=x/)).toBeInTheDocument();
    expect(screen.queryByRole("button")).toBeNull();
  });

  it("keeps sub-headings inside their section and ends it at the next peer heading", () => {
    render(
      <AnswerMarkdown
        text={"## Applied by Arya\n### Day 1\nOats.\n## Summary\nDone."}
        onCite={() => {}}
      />,
    );
    const applied = screen.getByRole("region", { name: /Applied by Arya/ });
    expect(applied).toHaveTextContent("Day 1");
    expect(applied).not.toHaveTextContent("Done.");
  });
});
