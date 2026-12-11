import { render, screen } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { StrictMode, useRef, useState } from "react";
import { describe, expect, it } from "vitest";
import { useConfirm } from "../ui/dialogs";
import { useMenuKeyboard } from "../ui/useMenuKeyboard";

function MenuHarness({ initiallyOpen = false }: { initiallyOpen?: boolean }) {
  const [open, setOpen] = useState(initiallyOpen);
  const [confirm, dialog] = useConfirm();
  const ref = useRef<HTMLDivElement>(null);
  useMenuKeyboard(ref, open, () => setOpen(false));
  return (
    <>
      <button type="button" aria-haspopup="menu" onClick={() => setOpen(true)}>
        Options
      </button>
      <button type="button">After</button>
      {open ? (
        <div ref={ref} role="menu" aria-label="options">
          <button type="button" role="menuitem" onClick={() => setOpen(false)}>
            Rename
          </button>
          <button type="button" role="menuitem" disabled>
            Unavailable
          </button>
          <button type="button" role="menuitem" onClick={() => setOpen(false)}>
            Duplicate
          </button>
          <button
            type="button"
            role="menuitem"
            onClick={() => {
              setOpen(false);
              void confirm({ title: "Delete it?", confirmLabel: "Delete" });
            }}
          >
            Delete
          </button>
        </div>
      ) : null}
      {dialog}
    </>
  );
}

const item = (name: string) => screen.getByRole("menuitem", { name });

async function openFromKeyboard() {
  const user = userEvent.setup();
  render(<MenuHarness />);
  const trigger = screen.getByRole("button", { name: "Options" });
  trigger.focus();
  await user.keyboard("{Enter}");
  return { user, trigger };
}

describe("useMenuKeyboard", () => {
  it("moves focus to the first item when the menu opens", async () => {
    await openFromKeyboard();
    expect(item("Rename")).toHaveFocus();
  });

  it("walks enabled items with the arrow keys, wrapping, and jumps with Home/End", async () => {
    const { user } = await openFromKeyboard();
    await user.keyboard("{ArrowDown}");
    expect(item("Duplicate")).toHaveFocus();
    await user.keyboard("{ArrowDown}");
    expect(item("Delete")).toHaveFocus();
    await user.keyboard("{ArrowDown}");
    expect(item("Rename")).toHaveFocus();
    await user.keyboard("{ArrowUp}");
    expect(item("Delete")).toHaveFocus();
    await user.keyboard("{Home}");
    expect(item("Rename")).toHaveFocus();
    await user.keyboard("{End}");
    expect(item("Delete")).toHaveFocus();
  });

  it("closes on Escape and returns focus to the trigger", async () => {
    const { user, trigger } = await openFromKeyboard();
    await user.keyboard("{ArrowDown}{Escape}");
    expect(screen.queryByRole("menu")).not.toBeInTheDocument();
    expect(trigger).toHaveFocus();
  });

  it("closes on Tab and moves on from the trigger", async () => {
    const { user } = await openFromKeyboard();
    await user.tab();
    expect(screen.queryByRole("menu")).not.toBeInTheDocument();
    expect(screen.getByRole("button", { name: "After" })).toHaveFocus();
  });

  it("returns focus to the trigger after choosing an item", async () => {
    const { user, trigger } = await openFromKeyboard();
    await user.keyboard("{ArrowDown}{Enter}");
    expect(screen.queryByRole("menu")).not.toBeInTheDocument();
    expect(trigger).toHaveFocus();
  });

  // main.tsx renders in StrictMode, which runs a mounting component's effects
  // twice; a menu that is already open on mount must keep its opener.
  it("keeps the opener of a menu that mounts open under StrictMode", async () => {
    const user = userEvent.setup();
    const opener = document.createElement("button");
    opener.textContent = "Opener";
    document.body.append(opener);
    opener.focus();
    render(
      <StrictMode>
        <MenuHarness initiallyOpen />
      </StrictMode>,
    );
    expect(item("Rename")).toHaveFocus();
    await user.keyboard("{Escape}");
    expect(opener).toHaveFocus();
    opener.remove();
  });

  it("returns focus to the trigger when an item's confirmation is cancelled", async () => {
    const { user, trigger } = await openFromKeyboard();
    await user.keyboard("{End}{Enter}");
    expect(await screen.findByRole("dialog", { name: "Delete it?" })).toBeInTheDocument();
    await user.keyboard("{Escape}");
    expect(screen.queryByRole("dialog")).not.toBeInTheDocument();
    expect(trigger).toHaveFocus();
  });
});
