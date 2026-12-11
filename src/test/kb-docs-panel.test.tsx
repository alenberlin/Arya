import { invoke } from "@tauri-apps/api/core";
import { act, render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { KnowledgeBasePanel } from "../knowledge/KnowledgeBasePanel";

// The Rust side has its own tests; the mock stands in for the shell so these
// prove UI wiring. Layout is not covered here — jsdom performs none.
vi.mock("@tauri-apps/api/event", () => ({
  listen: vi.fn(async () => () => {}),
}));

// The chat pane is not under test, and its thread scroller calls
// Element.scrollTo, which jsdom does not implement.
vi.mock("../knowledge/KbChat", () => ({ KbChat: () => null }));

vi.mock("@tauri-apps/api/core", () => ({
  invoke: vi.fn(async (cmd: string) => {
    switch (cmd) {
      case "kb_status":
        return { embedderAvailable: true };
      case "kb_list_collections":
        return [
          {
            id: "c1",
            name: "Fitness",
            description: "",
            createdAt: "2026-08-18T06:31:08.419Z",
            updatedAt: "2026-08-18T06:31:08.419Z",
            documentCount: 1,
            readyCount: 1,
          },
        ];
      case "kb_list_documents":
      case "kb_list_sessions":
      case "kb_get_messages":
        return [];
      default:
        return null;
    }
  }),
}));

/** jsdom has no DataTransfer, so a file drag is synthesized by hand. */
function fileDrop(files: File[]): Event {
  const event = new Event("drop", { bubbles: true, cancelable: true });
  Object.defineProperty(event, "dataTransfer", { value: { types: ["Files"], files } });
  return event;
}

/** Renders the surface; the first collection opens on its own. */
async function openCollection() {
  const { unmount } = render(<KnowledgeBasePanel />);
  const toggle = await screen.findByRole("button", {
    name: /(Hide|Show) documents|Back to chat/,
  });
  return { toggle, unmount };
}

const docsPanel = () => document.getElementById("kb-docs-panel");

describe("documents panel collapse", () => {
  beforeEach(() => {
    localStorage.clear();
    // A wide window, where the documents sit beside the chat and start open.
    window.innerWidth = 1440;
  });

  it("collapses and restores the documents panel", async () => {
    const { toggle } = await openCollection();
    expect(toggle).toHaveAttribute("aria-expanded", "true");
    expect(docsPanel()).not.toHaveClass("collapsed");

    await userEvent.click(toggle);
    expect(toggle).toHaveAttribute("aria-expanded", "false");
    expect(docsPanel()).toHaveClass("collapsed");
    expect(toggle).toHaveTextContent("Show documents");

    await userEvent.click(toggle);
    expect(toggle).toHaveAttribute("aria-expanded", "true");
    expect(docsPanel()).not.toHaveClass("collapsed");
  });

  it("remembers the collapsed state across mounts", async () => {
    const { toggle, unmount } = await openCollection();
    await userEvent.click(toggle);
    expect(localStorage.getItem("arya-kb-docs-collapsed")).toBe("true");

    // A fresh mount reads the stored preference rather than defaulting open.
    unmount();
    const { toggle: remounted } = await openCollection();
    expect(remounted).toHaveAttribute("aria-expanded", "false");
  });

  it("keeps ingesting dropped files while collapsed, and reveals the panel", async () => {
    // The panel is hidden with CSS rather than unmounted precisely so the
    // window-wide drop listener survives; a drop must still land and show.
    const { toggle } = await openCollection();
    await userEvent.click(toggle);
    expect(docsPanel()).toHaveClass("collapsed");

    await act(async () => {
      window.dispatchEvent(fileDrop([new File(["%PDF-1.7"], "paper.pdf")]));
    });

    await waitFor(() => expect(docsPanel()).not.toHaveClass("collapsed"));
  });
});

describe("documents drawer at the minimum window width", () => {
  beforeEach(() => {
    localStorage.clear();
    window.innerWidth = 800;
  });

  it("starts closed so the chat has the full width, and opens over it", async () => {
    const { toggle } = await openCollection();
    expect(toggle).toHaveAttribute("aria-expanded", "false");
    expect(docsPanel()).toHaveClass("collapsed");
    expect(toggle).toHaveTextContent("1");
    await userEvent.click(toggle);
    expect(docsPanel()).not.toHaveClass("collapsed");
    // Escape or a click beside the drawer closes it again.
    await userEvent.keyboard("{Escape}");
    expect(docsPanel()).toHaveClass("collapsed");
    await userEvent.click(toggle);
    await userEvent.click(screen.getByRole("button", { name: "Close documents" }));
    expect(docsPanel()).toHaveClass("collapsed");
  });

  it("keeps the drawer an overlay in the stylesheet below the wide layout", async () => {
    const css = await import("node:fs").then((fs) =>
      fs.readFileSync(`${process.cwd()}/src/styles/app.css`, "utf8"),
    );
    // The drawer is positioned over the chat column, not a flex sibling that
    // would squeeze it; only the wide layout puts it back in the flow.
    const drawer = /\.kb-docs-col \{[^}]*position: absolute;[^}]*\}/.exec(css);
    expect(drawer).not.toBeNull();
    expect(css).toMatch(
      /@media \(min-width: 1280px\) \{[^@]*\.kb-docs-col \{[^}]*position: static;/,
    );
  });
});

describe("documents drawer over a narrow window", () => {
  beforeEach(() => {
    localStorage.clear();
    window.innerWidth = 1000;
  });

  // The drawer covers the chat below the wide layout; a remembered "open"
  // used to reopen it on every visit, so the chat never showed.
  it("opens on the chat even after the documents were left open", async () => {
    localStorage.setItem("arya-kb-docs-collapsed", "false");
    const { toggle } = await openCollection();
    expect(toggle).toHaveAttribute("aria-expanded", "false");
    expect(docsPanel()).toHaveClass("collapsed");
  });

  it("names the way back to the chat while the drawer is open", async () => {
    const { toggle } = await openCollection();
    expect(toggle).toHaveTextContent("Show documents");
    await userEvent.click(toggle);
    expect(toggle).toHaveTextContent("Back to chat");
    // Opening the overlay is not a layout preference to carry over.
    expect(localStorage.getItem("arya-kb-docs-collapsed")).toBeNull();
    await userEvent.click(toggle);
    expect(docsPanel()).toHaveClass("collapsed");
  });
});

// Each collection decides for itself whether it opens on its documents: the
// state used to be computed once, so a new (empty) collection inherited the
// previous collection's hidden documents and offered no way to add any.
describe("switching to an empty collection", () => {
  const twoCollections = (cmd: string) =>
    cmd === "kb_list_collections"
      ? [
          {
            id: "c1",
            name: "Fitness",
            description: "",
            createdAt: "",
            updatedAt: "",
            documentCount: 1,
            readyCount: 1,
          },
          {
            id: "c2",
            name: "Bodybuilding",
            description: "",
            createdAt: "",
            updatedAt: "",
            documentCount: 0,
            readyCount: 0,
          },
        ]
      : undefined;

  async function withTwoCollections(run: () => Promise<void>) {
    const shell = vi.mocked(invoke).getMockImplementation();
    vi.mocked(invoke).mockImplementation(
      async (cmd, ...rest) => twoCollections(cmd) ?? shell?.(cmd, ...rest),
    );
    try {
      await run();
    } finally {
      if (shell) vi.mocked(invoke).mockImplementation(shell);
    }
  }

  beforeEach(() => localStorage.clear());

  it("opens its documents in a narrow window, and the next collection on the chat", async () => {
    window.innerWidth = 1000;
    await withTwoCollections(async () => {
      await openCollection();
      expect(docsPanel()).toHaveClass("collapsed");
      await userEvent.click(screen.getByRole("button", { name: /^Bodybuilding/ }));
      expect(docsPanel()).not.toHaveClass("collapsed");
      expect(screen.getByRole("button", { name: "Add documents" })).toBeVisible();
      await userEvent.click(screen.getByRole("button", { name: /^Fitness/ }));
      expect(docsPanel()).toHaveClass("collapsed");
    });
  });

  it("opens its documents beside the chat even when they were hidden before", async () => {
    window.innerWidth = 1440;
    localStorage.setItem("arya-kb-docs-collapsed", "true");
    await withTwoCollections(async () => {
      await openCollection();
      expect(docsPanel()).toHaveClass("collapsed");
      await userEvent.click(screen.getByRole("button", { name: /^Bodybuilding/ }));
      expect(docsPanel()).not.toHaveClass("collapsed");
    });
  });
});

// Backdrops are <button>s. Without the `bare` opt-out the app-wide button
// style made each one a 34px strip at the top of the window, so a click
// anywhere else could not close a menu, the drawer or a dialog.
describe("click-outside layers", () => {
  beforeEach(() => {
    localStorage.clear();
    window.innerWidth = 1000;
  });

  it("opt out of the button look so they cover the window", async () => {
    const { toggle } = await openCollection();
    await userEvent.click(toggle);
    expect(screen.getByRole("button", { name: "Close documents" })).toHaveClass("bare");

    await userEvent.click(screen.getByRole("button", { name: "Options for Fitness" }));
    const closeMenu = screen.getByRole("button", { name: "Close menu" });
    expect(closeMenu).toHaveClass("bare");
    await userEvent.click(closeMenu);
    expect(screen.queryByRole("button", { name: "Rename" })).not.toBeInTheDocument();

    await userEvent.click(screen.getByRole("button", { name: "Options for Fitness" }));
    await userEvent.click(screen.getByRole("button", { name: "Delete" }));
    const closeDialog = screen.getByRole("button", { name: "Close dialog" });
    expect(closeDialog).toHaveClass("bare");
    await userEvent.click(closeDialog);
    expect(screen.queryByRole("button", { name: "Close dialog" })).not.toBeInTheDocument();
  });
});

describe("pasted text", () => {
  beforeEach(() => {
    localStorage.clear();
    vi.mocked(invoke).mockClear();
  });

  const uploads = () =>
    vi.mocked(invoke).mock.calls.filter(([cmd]) => cmd === "kb_add_dropped_document");

  it("adds pasted text to the collection as a Markdown document", async () => {
    await openCollection();
    await userEvent.click(screen.getByRole("button", { name: "Paste text" }));
    const add = screen.getByRole("button", { name: "Add" });
    expect(add).toBeDisabled();

    await userEvent.type(screen.getByLabelText("Title"), "Breath / notes");
    await userEvent.type(screen.getByLabelText("Text"), "# Box breathing{enter}Inhale for four.");
    await userEvent.click(add);

    await waitFor(() => expect(uploads()).toHaveLength(1));
    const [, body, options] = uploads()[0] as [
      string,
      ArrayBuffer,
      { headers: Record<string, string> },
    ];
    expect(new TextDecoder().decode(body)).toBe("# Box breathing\nInhale for four.");
    expect(options.headers).toEqual({
      "x-collection-id": "c1",
      "x-filename": encodeURIComponent("Breath notes.md"),
    });
    await waitFor(() => expect(screen.queryByLabelText("Text")).not.toBeInTheDocument());
  });

  it("names untitled text — and keeps the dialog open when adding fails", async () => {
    const shell = vi.mocked(invoke).getMockImplementation();
    vi.mocked(invoke).mockImplementation(async (cmd, ...rest) => {
      if (cmd === "kb_add_dropped_document") throw "disk full";
      return shell?.(cmd, ...rest);
    });
    try {
      await openCollection();
      await userEvent.click(screen.getByRole("button", { name: "Paste text" }));
      await userEvent.type(screen.getByLabelText("Text"), "Just a thought.");
      await userEvent.click(screen.getByRole("button", { name: "Add" }));

      await waitFor(() => expect(uploads()).toHaveLength(1));
      const [, , options] = uploads()[0] as [
        string,
        ArrayBuffer,
        { headers: Record<string, string> },
      ];
      expect(options.headers["x-filename"]).toBe(encodeURIComponent("Pasted text.md"));
      expect(await screen.findByText(/disk full/)).toBeInTheDocument();
      expect(screen.getByLabelText("Text")).toHaveValue("Just a thought.");
    } finally {
      if (shell) vi.mocked(invoke).mockImplementation(shell);
    }
  });
});

describe("file drops while the Knowledge tab is hidden", () => {
  beforeEach(() => {
    // Start collapsed: a drop the panel accepts reveals the documents list.
    localStorage.setItem("arya-kb-docs-collapsed", "true");
  });

  async function dropInto(display: "none" | "contents") {
    render(
      <div style={{ display }}>
        <KnowledgeBasePanel />
      </div>,
    );
    await screen.findByRole("button", { name: /(Hide|Show) documents/, hidden: true });
    expect(docsPanel()).toHaveClass("collapsed");
    await act(async () => {
      window.dispatchEvent(fileDrop([new File(["%PDF-1.7"], "paper.pdf")]));
    });
  }

  it("ignores a drop meant for another tab", async () => {
    // The app keeps visited tabs mounted and hides them with display:none, so
    // a drop on Notes must not also be ingested into the open collection.
    await dropInto("none");
    expect(docsPanel()).toHaveClass("collapsed");
  });

  it("still takes a drop while the tab is shown", async () => {
    await dropInto("contents");
    await waitFor(() => expect(docsPanel()).not.toHaveClass("collapsed"));
  });
});

describe("collections pane collapse", () => {
  beforeEach(() => {
    localStorage.clear();
    window.innerWidth = 1440;
  });

  it("folds the collections pane away for the chat, remembers it, and brings it back", async () => {
    const user = userEvent.setup();
    const { unmount } = await openCollection();
    const fitness = () => screen.queryByRole("button", { name: /^Fitness/ });
    expect(fitness()).toBeInTheDocument();

    const collapse = screen.getByRole("button", { name: "Collapse collections" });
    expect(collapse).toHaveAttribute("aria-expanded", "true");
    await user.click(collapse);
    expect(fitness()).not.toBeInTheDocument();
    expect(document.querySelector(".kb-rail")).toHaveClass("collapsed");

    unmount();
    await openCollection();
    expect(fitness()).not.toBeInTheDocument();
    const expand = screen.getByRole("button", { name: "Expand collections" });
    expect(expand).toHaveAttribute("aria-expanded", "false");
    await user.click(expand);
    expect(fitness()).toBeInTheDocument();
    expect(localStorage.getItem("arya-kb-rail-collapsed")).toBe("false");
  });
});
