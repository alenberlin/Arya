import { render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import type React from "react";
import { useState } from "react";
import { describe, expect, it } from "vitest";
import { ConfirmDialog, Modal } from "../ui/dialogs";

function ConfirmHarness() {
  const [open, setOpen] = useState(false);
  return (
    <>
      <button type="button" onClick={() => setOpen(true)}>
        Open dialog
      </button>
      <ConfirmDialog
        open={open}
        title="Delete note?"
        message="This cannot be undone."
        confirmLabel="Delete"
        danger
        onConfirm={() => setOpen(false)}
        onCancel={() => setOpen(false)}
      />
    </>
  );
}

describe("dialogs", () => {
  it("traps Tab inside the modal and restores focus to the trigger", async () => {
    const user = userEvent.setup();
    render(<ConfirmHarness />);

    const trigger = screen.getByRole("button", { name: "Open dialog" });
    await user.click(trigger);

    const dialog = await screen.findByRole("dialog", { name: "Delete note?" });
    expect(dialog).toBeInTheDocument();

    const cancel = screen.getByRole("button", { name: "Cancel" });
    const confirm = screen.getByRole("button", { name: "Delete" });
    confirm.focus();

    await user.tab();
    expect(cancel).toHaveFocus();

    await user.tab({ shift: true });
    expect(confirm).toHaveFocus();

    await user.keyboard("{Escape}");
    await waitFor(() => {
      expect(screen.queryByRole("dialog", { name: "Delete note?" })).not.toBeInTheDocument();
    });
    expect(trigger).toHaveFocus();
  });
});

function ModalHarness({
  children,
  dismissOnBackdrop,
}: {
  children: React.ReactNode;
  dismissOnBackdrop?: boolean;
}) {
  const [open, setOpen] = useState(false);
  return (
    <>
      <button type="button" onClick={() => setOpen(true)}>
        Open modal
      </button>
      <button type="button">Behind the modal</button>
      <Modal
        open={open}
        onClose={() => setOpen(false)}
        labelledBy="harness-title"
        dismissOnBackdrop={dismissOnBackdrop}
      >
        <h3 id="harness-title">Harness</h3>
        {children}
      </Modal>
    </>
  );
}

describe("Modal keyboard containment", () => {
  it("keeps focus inside a dialog that has nothing focusable", async () => {
    const user = userEvent.setup();
    render(
      <ModalHarness>
        <p>Read-only content</p>
      </ModalHarness>,
    );
    await user.click(screen.getByRole("button", { name: "Open modal" }));
    const dialog = await screen.findByRole("dialog", { name: "Harness" });
    expect(dialog).toHaveFocus();

    await user.tab();
    expect(dialog).toHaveFocus();
    await user.tab({ shift: true });
    expect(dialog).toHaveFocus();

    await user.keyboard("{Escape}");
    expect(screen.queryByRole("dialog")).not.toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Open modal" })).toHaveFocus();
  });

  it("moves focus in on open and cycles Tab when no control autofocuses", async () => {
    const user = userEvent.setup();
    render(
      <ModalHarness>
        <button type="button">First</button>
        <button type="button">Last</button>
      </ModalHarness>,
    );
    await user.click(screen.getByRole("button", { name: "Open modal" }));
    const dialog = await screen.findByRole("dialog", { name: "Harness" });
    expect(dialog).toHaveFocus();

    await user.tab();
    expect(screen.getByRole("button", { name: "First" })).toHaveFocus();
    await user.tab();
    expect(screen.getByRole("button", { name: "Last" })).toHaveFocus();
    await user.tab();
    expect(screen.getByRole("button", { name: "First" })).toHaveFocus();
    await user.tab({ shift: true });
    expect(screen.getByRole("button", { name: "Last" })).toHaveFocus();
  });

  it("can keep a click outside from discarding the dialog", async () => {
    const user = userEvent.setup();
    const { container } = render(
      <ModalHarness dismissOnBackdrop={false}>
        <button type="button">Inside</button>
      </ModalHarness>,
    );
    await user.click(screen.getByRole("button", { name: "Open modal" }));
    await screen.findByRole("dialog", { name: "Harness" });
    expect(screen.queryByRole("button", { name: "Close dialog" })).not.toBeInTheDocument();
    const backdrop = container.ownerDocument.querySelector(".modal-backdrop");
    expect(backdrop).not.toBeNull();
    await user.click(backdrop as Element);
    expect(screen.getByRole("dialog", { name: "Harness" })).toBeInTheDocument();
  });
});
