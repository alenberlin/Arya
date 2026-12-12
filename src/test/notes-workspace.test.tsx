import { invoke } from "@tauri-apps/api/core";
import { act, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { axe } from "vitest-axe";
import { NotesWorkspace } from "../notes/NotesWorkspace";

const noteDetail = {
  id: "note-1",
  revision: 0,
  title: "Saved note",
  bodyMd: "Persisted body",
  documentJson: "",
  manualNotes: "Persisted manual notes",
  processingStatus: "ready",
  processingError: null,
  folderId: null,
  calendarContext: null,
  createdAt: "2026-07-03T00:00:00Z",
};

const state = {
  fail: true,
  extra: false,
  summaries: false,
  writes: [] as Record<string, unknown>[],
  pendingDetail: null as Promise<typeof noteDetail> | null,
  folders: [] as { id: string; name: string; createdAt: string }[],
};

vi.mock("@tauri-apps/api/event", () => ({
  listen: vi.fn(async () => () => {}),
}));

vi.mock("@tauri-apps/api/webview", () => ({
  getCurrentWebview: () => ({
    onDragDropEvent: vi.fn(async () => () => {}),
  }),
}));

// The block editor is a heavy third-party component with its own coverage
// (BlockEditor's parseInitialContent test + build). These tests exercise the
// workspace's list/open/save logic, so stub it out to keep them focused.
vi.mock("../notes/BlockEditor", () => ({ BlockEditor: () => null }));

vi.mock("@tauri-apps/api/core", () => ({
  invoke: vi.fn(async (cmd: string, args?: Record<string, unknown>) => {
    switch (cmd) {
      case "list_notes":
        return [
          {
            id: noteDetail.id,
            title: noteDetail.title,
            processingStatus: noteDetail.processingStatus,
            processingError: null,
            folderId: null,
            createdAt: noteDetail.createdAt,
          },
          ...(state.extra ? [{ ...noteDetail, id: "note-b", title: "Second note" }] : []),
        ];
      case "list_recording_results":
        return state.summaries
          ? [
              {
                sessionId: "session-2",
                title: "Second recording",
                bodyMd: "## Highlights\n\nPreserved generation",
                applied: false,
                summaryNoteId: null,
                createdAt: "2026-10-24T12:00:00Z",
              },
            ]
          : [];
      case "create_note":
        return { id: "recovered-note", title: args?.title, createdAt: "" };
      case "create_recording_summary_note":
        return "summary-note";
      case "list_folders":
        return state.folders;
      case "get_note_turns":
      case "list_attachments":
      case "list_links_to":
      case "scan_recoverable_recordings":
        return [];
      case "recording_status":
        return { state: "idle", elapsedMs: 0, level: 0, sessionId: null, noteId: null };
      case "get_note":
        if (state.pendingDetail) return state.pendingDetail;
        if (args?.id === "recovered-note")
          return { ...noteDetail, id: "recovered-note", documentJson: "" };
        return args?.id === "note-b"
          ? { ...noteDetail, id: "note-b", title: "Second note" }
          : { ...noteDetail };
      case "ai_transform":
        return "## Work\n\n- **Ship** it";
      case "update_note":
        state.writes.push(args ?? {});
        if (state.fail) throw new Error("disk full");
        return Number(args?.expectedRevision ?? 0) + 1;
      default:
        return null;
    }
  }),
}));

function setWindowWidth(width: number) {
  act(() => {
    Object.defineProperty(window, "innerWidth", { configurable: true, value: width });
    window.dispatchEvent(new Event("resize"));
  });
}

describe("NotesWorkspace", () => {
  beforeEach(() => {
    noteDetail.id = "note-1";
    noteDetail.documentJson = "";
    state.fail = true;
    state.extra = false;
    state.summaries = false;
    state.writes = [];
    state.pendingDetail = null;
    state.folders = [];
    localStorage.clear();
    setWindowWidth(1024);
  });

  it("blocks corrupt canonical blocks and recovers Markdown only into a new note", async () => {
    noteDetail.id = "corrupt-note";
    noteDetail.documentJson = "{broken canonical document";
    state.fail = false;
    render(<NotesWorkspace />);
    const list = await screen.findByRole("list", { name: "notes" });
    fireEvent.click(within(list).getAllByRole("button", { name: /Saved note/ })[0]);
    expect(await screen.findByRole("alert")).toHaveTextContent("original");
    expect(screen.queryByLabelText("note title")).not.toBeInTheDocument();
    expect(screen.getByLabelText("Preserved note data")).toHaveValue(noteDetail.documentJson);
    expect(state.writes).toHaveLength(0);
    fireEvent.click(screen.getByRole("button", { name: "Recover Markdown as new note" }));
    await waitFor(() =>
      expect(state.writes).toEqual([
        expect.objectContaining({
          id: "recovered-note",
          bodyMd: "Persisted body",
          documentJson: "",
        }),
      ]),
    );
  });

  it("does not reopen an editor after its pending tab is closed", async () => {
    noteDetail.id = "closing-note";
    let resolve!: (detail: typeof noteDetail) => void;
    state.pendingDetail = new Promise((done) => {
      resolve = done;
    });
    render(<NotesWorkspace />);
    const list = await screen.findByRole("list", { name: "notes" });
    fireEvent.click(within(list).getAllByRole("button", { name: /Saved note/ })[0]);
    // The × is hidden from assistive tech (U3), so it is found by its label.
    fireEvent.click(await screen.findByLabelText("close Saved note"));
    await act(async () => resolve({ ...noteDetail }));
    expect(screen.queryByLabelText("note title")).not.toBeInTheDocument();
  });

  it("shows preserved recording generation beside an authored note and creates a separate summary", async () => {
    state.summaries = true;
    state.fail = false;
    render(<NotesWorkspace />);
    const list = await screen.findByRole("list", { name: "notes" });
    fireEvent.click(within(list).getAllByRole("button", { name: /Saved note/ })[0]);
    expect(await screen.findByText("Preserved generation")).toBeInTheDocument();
    // The summary is markdown: it renders formatted, not as raw `##` text.
    expect(screen.getByRole("heading", { name: "Highlights" })).toBeInTheDocument();
    expect(screen.getByLabelText("note title")).toHaveValue("Saved note");
    fireEvent.click(screen.getByText(/Second recording ·/));
    fireEvent.click(screen.getByRole("button", { name: "Create summary note" }));
    await waitFor(() =>
      expect(invoke).toHaveBeenCalledWith("create_recording_summary_note", {
        sessionId: "session-2",
      }),
    );
    expect(state.writes).toHaveLength(0);
  });

  it("saves A and B independently across a switch and flushes pending B on unmount", async () => {
    noteDetail.id = "switch-a";
    state.fail = false;
    state.extra = true;
    const view = render(<NotesWorkspace />);
    const list = await screen.findByRole("list", { name: "notes" });
    fireEvent.click(within(list).getAllByRole("button", { name: /Saved note/ })[0]);
    fireEvent.change(await screen.findByLabelText("note title"), { target: { value: "Edited A" } });
    fireEvent.click(within(list).getAllByRole("button", { name: /Second note/ })[0]);
    await waitFor(() => expect(screen.getByLabelText("note title")).toHaveValue("Second note"));
    fireEvent.change(screen.getByLabelText("note title"), { target: { value: "Edited B" } });
    await act(async () => {
      view.unmount();
    });
    await waitFor(() =>
      expect(state.writes).toEqual(
        expect.arrayContaining([
          expect.objectContaining({ id: "switch-a", title: "Edited A", expectedRevision: 0 }),
          expect.objectContaining({ id: "note-b", title: "Edited B", expectedRevision: 0 }),
        ]),
      ),
    );
  });

  it("retains a failed draft and provides retry/recovery instead of rolling back", async () => {
    noteDetail.id = "note-1";
    const user = userEvent.setup();
    render(<NotesWorkspace />);

    const notesList = await screen.findByRole("list", { name: "notes" });
    await user.click(within(notesList).getAllByRole("button", { name: /Saved note/ })[0]);
    // The title exercises the same queue used by body and manual-note edits.
    const title = await screen.findByLabelText("note title");
    expect(title).toHaveValue("Saved note");

    await user.clear(title);
    await user.type(title, "Unsaved title");
    expect(title).toHaveValue("Unsaved title");

    await waitFor(() => expect(screen.getByRole("alert")).toHaveTextContent("disk full"));
    expect(title).toHaveValue("Unsaved title");
    expect(screen.getByRole("button", { name: "Retry save" })).toBeInTheDocument();
    expect(localStorage.getItem("arya:draft:v1:note:note-1")).toContain("Unsaved title");
  });
  // U3: the note options menu could not be used from the keyboard.
  it("moves focus into the note options menu from the keyboard and back", async () => {
    const user = userEvent.setup();
    render(<NotesWorkspace />);
    const list = await screen.findByRole("list", { name: "notes" });
    await user.click(within(list).getAllByRole("button", { name: /Saved note/ })[0]);
    const trigger = await screen.findByRole("button", { name: "Note options" });
    trigger.focus();
    await user.keyboard("{Enter}");
    expect(await screen.findByRole("menuitem", { name: "Add sub-page" })).toHaveFocus();
    await user.keyboard("{End}");
    expect(screen.getByRole("menuitem", { name: "Delete note" })).toHaveFocus();
    await user.keyboard("{Escape}");
    expect(screen.queryByRole("menu")).not.toBeInTheDocument();
    expect(trigger).toHaveFocus();
  });

  it("moves focus into the overflow folder menu, keeping its filter first", async () => {
    const user = userEvent.setup();
    const folder = (n: number) => ({ id: `f${n}`, name: `Folder ${n}`, createdAt: "" });
    state.folders = Array.from({ length: 5 }, (_, i) => folder(i + 1));
    const { unmount } = render(<NotesWorkspace />);
    const more = await screen.findByRole("button", { name: /More/ });
    more.focus();
    await user.keyboard("{Enter}");
    expect(await screen.findByRole("menuitem", { name: "Folder 4" })).toHaveFocus();
    await user.keyboard("{Escape}");
    expect(more).toHaveFocus();
    unmount();

    // With many folders the filter field opens focused, and Arrow Down enters the list.
    state.folders = Array.from({ length: 10 }, (_, i) => folder(i + 1));
    render(<NotesWorkspace />);
    await user.click(await screen.findByRole("button", { name: /More/ }));
    expect(screen.getByLabelText("Filter folders")).toHaveFocus();
    await user.keyboard("{ArrowDown}");
    expect(screen.getByRole("menuitem", { name: "Folder 4" })).toHaveFocus();
  });

  // U3: each open-note tab was a focusable span wrapping two buttons, with no
  // tabpanel, so screen readers met nested controls and arrows did nothing.
  it("follows the ARIA tabs pattern for open notes", async () => {
    const user = userEvent.setup();
    state.fail = false;
    state.extra = true;
    render(<NotesWorkspace />);
    const list = await screen.findByRole("list", { name: "notes" });
    await user.click(within(list).getAllByRole("button", { name: /Saved note/ })[0]);
    await screen.findByRole("tab", { name: "Saved note" });
    await user.click(within(list).getAllByRole("button", { name: /Second note/ })[0]);
    const second = await screen.findByRole("tab", { name: "Second note" });
    await waitFor(() => expect(second).toHaveAttribute("aria-selected", "true"));
    const tablist = screen.getByRole("tablist");
    for (const tab of within(tablist).getAllByRole("tab")) {
      expect(within(tab).queryByRole("button")).not.toBeInTheDocument();
    }
    expect(screen.getByRole("tabpanel", { name: "Second note" })).toContainElement(
      screen.getByLabelText("note title"),
    );
    expect(await axe(tablist)).toHaveNoViolations();

    second.focus();
    await user.keyboard("{ArrowLeft}");
    const first = screen.getByRole("tab", { name: "Saved note" });
    expect(first).toHaveFocus();
    await waitFor(() => expect(screen.getByLabelText("note title")).toHaveValue("Saved note"));

    // Delete closes the focused tab, as the × button does.
    await user.keyboard("{Delete}");
    expect(screen.queryByRole("tab", { name: "Saved note" })).not.toBeInTheDocument();
    expect(screen.getByRole("tab", { name: "Second note" })).toBeInTheDocument();
  });

  // U4: at the 800 px minimum window the 314 px list left the editor 222 px.
  it("puts the notes list in a drawer below the wide layout", async () => {
    const user = userEvent.setup();
    setWindowWidth(800);
    render(<NotesWorkspace />);
    const toggle = await screen.findByRole("button", { name: "Note list", expanded: false });
    const list = await screen.findByRole("list", { name: "notes" });
    const drawer = document.getElementById("notes-list-panel") as HTMLElement;
    expect(drawer).toContainElement(list);
    expect(drawer).toHaveClass("side-drawer", "collapsed");

    await user.click(toggle);
    expect(drawer).not.toHaveClass("collapsed");
    // Opening a note is the pick: the drawer gives the editor back.
    await user.click(within(list).getAllByRole("button", { name: /Saved note/ })[0]);
    expect(drawer).toHaveClass("collapsed");
    expect(await screen.findByLabelText("note title")).toHaveValue("Saved note");
    expect(toggle).toHaveFocus();
  });

  it("keeps the notes list beside the editor in the wide layout", async () => {
    setWindowWidth(1280);
    render(<NotesWorkspace />);
    await screen.findByRole("list", { name: "notes" });
    expect(
      screen.queryByRole("button", { name: "Note list", expanded: false }),
    ).not.toBeInTheDocument();
    expect(document.getElementById("notes-list-panel")).not.toHaveClass("side-drawer");
  });

  it("hides the notes list in the wide layout to give the editor the room", async () => {
    const user = userEvent.setup();
    setWindowWidth(1280);
    render(<NotesWorkspace />);
    await screen.findByRole("list", { name: "notes" });
    const listPanel = document.getElementById("notes-list-panel") as HTMLElement;
    await user.click(screen.getByRole("button", { name: "Hide note list" }));
    expect(listPanel).not.toBeVisible();
    await user.click(screen.getByRole("button", { name: "Show note list" }));
    expect(listPanel).toBeVisible();
    localStorage.clear();
  });

  it("shows the Sort preview as a modal dialog that Escape discards", async () => {
    const user = userEvent.setup();
    render(<NotesWorkspace />);
    const list = await screen.findByRole("list", { name: "notes" });
    await user.click(within(list).getAllByRole("button", { name: /Saved note/ })[0]);
    const sort = await screen.findByRole("button", { name: "Sort" });
    await user.click(sort);
    const dialog = await screen.findByRole("dialog", { name: "Sorted note" });
    expect(dialog).toHaveAttribute("aria-modal", "true");
    // The sorted note is markdown: it previews formatted, not as raw text.
    expect(within(dialog).getByRole("heading", { name: "Work" })).toBeInTheDocument();
    expect(within(dialog).getByText("Ship").tagName).toBe("STRONG");
    expect(dialog).toContainElement(document.activeElement as HTMLElement);
    await user.keyboard("{Escape}");
    expect(screen.queryByRole("dialog", { name: "Sorted note" })).not.toBeInTheDocument();
    expect(sort).toHaveFocus();
  });

  it("shows Split into notes as a modal dialog that Escape closes", async () => {
    const user = userEvent.setup();
    render(<NotesWorkspace />);
    const list = await screen.findByRole("list", { name: "notes" });
    await user.click(within(list).getAllByRole("button", { name: /Saved note/ })[0]);
    const split = await screen.findByRole("button", { name: "Split into notes" });
    await user.click(split);
    const dialog = await screen.findByRole("dialog", { name: "Organize into notes" });
    expect(dialog).toHaveAttribute("aria-modal", "true");
    expect(screen.getByLabelText("Brain dump")).toHaveFocus();
    await user.keyboard("{Escape}");
    expect(screen.queryByRole("dialog", { name: "Organize into notes" })).not.toBeInTheDocument();
    expect(split).toHaveFocus();
  });
});
