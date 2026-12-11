import { render, screen } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { useState } from "react";
import { describe, expect, it } from "vitest";
import { axe } from "vitest-axe";
import { useTabList } from "../ui/useTabList";

const VIEWS = ["one", "two", "three"] as const;

function TabsHarness() {
  const [view, setView] = useState<(typeof VIEWS)[number]>("one");
  const tabs = useTabList(VIEWS, view, setView);
  return (
    <>
      <div role="tablist" aria-label="views">
        {VIEWS.map((id) => (
          <button key={id} type="button" {...tabs.tabProps(id)} onClick={() => setView(id)}>
            {id}
          </button>
        ))}
      </div>
      <div {...tabs.panelProps}>Showing {view}</div>
    </>
  );
}

describe("useTabList", () => {
  it("links each tab to the panel, which is named by the selected tab", async () => {
    const { container } = render(<TabsHarness />);
    const panel = screen.getByRole("tabpanel", { name: "one" });
    for (const tab of screen.getAllByRole("tab")) {
      expect(tab).toHaveAttribute("aria-controls", panel.id);
    }
    expect(await axe(container)).toHaveNoViolations();
  });

  it("keeps only the selected tab in the Tab order", () => {
    render(<TabsHarness />);
    expect(screen.getByRole("tab", { name: "one" })).toHaveAttribute("tabindex", "0");
    expect(screen.getByRole("tab", { name: "two" })).toHaveAttribute("tabindex", "-1");
    expect(screen.getByRole("tab", { name: "three" })).toHaveAttribute("tabindex", "-1");
  });

  it("selects and focuses neighbours with the arrow keys, wrapping, and Home/End", async () => {
    const user = userEvent.setup();
    render(<TabsHarness />);
    screen.getByRole("tab", { name: "one" }).focus();
    await user.keyboard("{ArrowRight}");
    expect(screen.getByRole("tab", { name: "two" })).toHaveFocus();
    expect(screen.getByRole("tab", { name: "two" })).toHaveAttribute("aria-selected", "true");
    expect(screen.getByRole("tabpanel", { name: "two" })).toHaveTextContent("Showing two");
    await user.keyboard("{ArrowRight}{ArrowRight}");
    expect(screen.getByRole("tab", { name: "one" })).toHaveFocus();
    await user.keyboard("{ArrowLeft}");
    expect(screen.getByRole("tab", { name: "three" })).toHaveFocus();
    await user.keyboard("{Home}");
    expect(screen.getByRole("tab", { name: "one" })).toHaveFocus();
    await user.keyboard("{End}");
    expect(screen.getByRole("tab", { name: "three" })).toHaveAttribute("aria-selected", "true");
  });
});
