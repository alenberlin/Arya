import { act, render, screen } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { useState } from "react";
import { afterEach, describe, expect, it } from "vitest";
import { SIDE_PANEL_WIDE_PX, SidePanel, SidePanelToggle, useWideLayout } from "../ui/SidePanel";

function setWindowWidth(width: number) {
  act(() => {
    Object.defineProperty(window, "innerWidth", { configurable: true, value: width });
    window.dispatchEvent(new Event("resize"));
  });
}

function Harness() {
  const wide = useWideLayout();
  const [open, setOpen] = useState(false);
  return (
    <div className="screen">
      <SidePanel
        id="things"
        label="Things"
        width={300}
        wide={wide}
        open={open}
        onClose={() => setOpen(false)}
      >
        <button type="button" onClick={() => setOpen(false)}>
          Pick a thing
        </button>
      </SidePanel>
      <main>
        <SidePanelToggle
          controls="things"
          label="Things"
          wide={wide}
          open={open}
          onToggle={() => setOpen((o) => !o)}
        />
        <p>Main column</p>
      </main>
    </div>
  );
}

const panel = () => document.getElementById("things") as HTMLElement;

describe("SidePanel", () => {
  afterEach(() => {
    setWindowWidth(1024);
    localStorage.clear();
  });

  it("sits beside the main column from the wide layout", () => {
    setWindowWidth(SIDE_PANEL_WIDE_PX);
    render(<Harness />);
    expect(panel()).not.toHaveClass("side-drawer");
    expect(panel().style.flex).toBe("0 0 300px");
    expect(panel()).toBeVisible();
  });

  it("hides and shows again from its toggle in the wide layout, keeping its contents", async () => {
    const user = userEvent.setup();
    setWindowWidth(SIDE_PANEL_WIDE_PX);
    render(<Harness />);
    const hide = screen.getByRole("button", { name: "Hide things" });
    expect(hide).toHaveAttribute("aria-expanded", "true");
    expect(hide).toHaveAttribute("aria-controls", "things");

    await user.click(hide);
    expect(panel()).not.toBeVisible();
    expect(panel()).toContainElement(screen.getByText("Pick a thing", { selector: "button" }));
    const show = screen.getByRole("button", { name: "Show things" });
    expect(show).toHaveAttribute("aria-expanded", "false");

    await user.click(show);
    expect(panel()).toBeVisible();
  });

  it("remembers a hidden panel across visits", async () => {
    const user = userEvent.setup();
    setWindowWidth(SIDE_PANEL_WIDE_PX);
    const first = render(<Harness />);
    await user.click(screen.getByRole("button", { name: "Hide things" }));
    first.unmount();

    render(<Harness />);
    expect(panel()).not.toBeVisible();
    expect(screen.getByRole("button", { name: "Show things" })).toBeInTheDocument();
  });

  it("is a drawer again below the wide layout even when hidden beside the main column", async () => {
    const user = userEvent.setup();
    setWindowWidth(SIDE_PANEL_WIDE_PX);
    render(<Harness />);
    await user.click(screen.getByRole("button", { name: "Hide things" }));

    setWindowWidth(SIDE_PANEL_WIDE_PX - 1);
    expect(panel()).toHaveClass("side-drawer", "collapsed");
    expect(panel()).not.toHaveAttribute("hidden");
    await user.click(screen.getByRole("button", { name: "Things", expanded: false }));
    expect(panel()).not.toHaveClass("collapsed");
  });

  it("is a closed drawer below the wide layout, opened by its toggle", async () => {
    const user = userEvent.setup();
    setWindowWidth(SIDE_PANEL_WIDE_PX - 1);
    render(<Harness />);
    const toggle = screen.getByRole("button", { name: "Things" });
    expect(toggle).toHaveAttribute("aria-expanded", "false");
    expect(toggle).toHaveAttribute("aria-controls", "things");
    expect(panel()).toHaveClass("side-drawer", "collapsed");

    await user.click(toggle);
    expect(toggle).toHaveAttribute("aria-expanded", "true");
    expect(panel()).not.toHaveClass("collapsed");
    // Focus moves into the drawer so the keyboard lands on its contents.
    expect(panel()).toContainElement(document.activeElement as HTMLElement);
  });

  it("closes on Escape and on the backdrop, returning focus to the toggle", async () => {
    const user = userEvent.setup();
    setWindowWidth(800);
    render(<Harness />);
    const toggle = screen.getByRole("button", { name: "Things" });
    await user.click(toggle);
    await user.keyboard("{Escape}");
    expect(panel()).toHaveClass("collapsed");
    expect(toggle).toHaveFocus();

    await user.click(toggle);
    await user.click(screen.getByLabelText("Close Things"));
    expect(panel()).toHaveClass("collapsed");
    expect(toggle).toHaveFocus();
  });

  it("returns focus to the toggle when a choice inside closes it", async () => {
    const user = userEvent.setup();
    setWindowWidth(800);
    render(<Harness />);
    const toggle = screen.getByRole("button", { name: "Things" });
    await user.click(toggle);
    await user.click(screen.getByRole("button", { name: "Pick a thing" }));
    expect(panel()).toHaveClass("collapsed");
    expect(toggle).toHaveFocus();
  });

  // WebKit does not focus a button on mouse click, so a drawer opened with the
  // mouse has no focused opener; focus must still land on the toggle.
  it("returns focus to its toggle when opened without focusing it", async () => {
    const user = userEvent.setup();
    setWindowWidth(800);
    render(<Harness />);
    const toggle = screen.getByRole("button", { name: "Things" });
    act(() => toggle.click());
    expect(toggle).not.toHaveFocus();
    expect(panel()).toHaveFocus();
    await user.keyboard("{Escape}");
    expect(panel()).toHaveClass("collapsed");
    expect(toggle).toHaveFocus();
  });

  it("follows window resizes without remounting its contents", async () => {
    const user = userEvent.setup();
    setWindowWidth(800);
    render(<Harness />);
    const inside = screen.getByRole("button", { name: "Pick a thing" });
    setWindowWidth(1300);
    expect(panel()).not.toHaveClass("side-drawer");
    expect(screen.getByRole("button", { name: "Pick a thing" })).toBe(inside);
    setWindowWidth(800);
    expect(panel()).toHaveClass("side-drawer", "collapsed");
    await user.click(screen.getByRole("button", { name: "Things" }));
    expect(screen.getByRole("button", { name: "Pick a thing" })).toBe(inside);
  });
});
