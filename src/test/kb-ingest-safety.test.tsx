import { invoke } from "@tauri-apps/api/core";
import { render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { beforeEach, expect, it, vi } from "vitest";
import { KbDocuments } from "../knowledge/KbDocuments";
import { kbAddDroppedDocument } from "../lib/kb";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));
vi.mock("@tauri-apps/api/event", () => ({ listen: vi.fn(async () => () => {}) }));
vi.mock("@tauri-apps/plugin-dialog", () => ({ open: vi.fn() }));

beforeEach(() => vi.clearAllMocks());

it("cancels indexing, retains the file and offers retry", async () => {
  let status = "processing";
  vi.mocked(invoke).mockImplementation(async (command) => {
    if (command === "kb_cancel_document") {
      status = "cancelled";
      return undefined;
    }
    if (command === "kb_reindex_document") {
      status = "pending";
      return undefined;
    }
    if (command === "kb_list_documents")
      return [
        {
          id: "doc",
          collectionId: "c",
          filename: "report.pdf",
          status,
          byteSize: 100,
          error: status === "cancelled" ? "Cancelled; original file retained" : null,
        },
      ];
    return undefined;
  });
  render(<KbDocuments collectionId="c" embedderAvailable onChanged={() => {}} />);
  await userEvent.click(await screen.findByRole("button", { name: "Cancel indexing report.pdf" }));
  expect(await screen.findByText("Cancelled · file retained")).toBeVisible();
  expect(screen.getByText("report.pdf")).toBeVisible();
  await userEvent.click(screen.getByRole("button", { name: "Reindex" }));
  await waitFor(() => expect(invoke).toHaveBeenCalledWith("kb_reindex_document", { id: "doc" }));
  expect(await screen.findByRole("button", { name: "Cancel indexing report.pdf" })).toBeVisible();
});

it("rejects oversized drops before allocating or invoking IPC", async () => {
  const file = new File(["small fixture"], "huge.pdf");
  Object.defineProperty(file, "size", { value: 64 * 1024 * 1024 + 1 });
  const read = vi.fn();
  Object.defineProperty(file, "arrayBuffer", { value: read });
  await expect(kbAddDroppedDocument("c", file)).rejects.toThrow("64 MiB");
  expect(read).not.toHaveBeenCalled();
  expect(invoke).not.toHaveBeenCalled();
});
