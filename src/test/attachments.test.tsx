import { act, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { KbChat } from "../knowledge/KbChat";
import type { ChatAttachment } from "../lib/bindings";
import type { KbMessage } from "../lib/kb";
import {
  AttachmentTray,
  attachmentKind,
  MAX_ATTACHMENTS,
  SentAttachments,
  useComposerAttachments,
} from "../ui/attachments";

HTMLElement.prototype.scrollTo = vi.fn();

vi.mock("@tauri-apps/api/event", () => ({ listen: vi.fn(async () => () => {}) }));

const mocks = vi.hoisted(() => ({ ask: vi.fn() }));
vi.mock("../lib/agent", () => ({ agentListModels: async () => [] }));
vi.mock("../lib/kb", () => ({
  kbListSessions: async () => [{ id: "s", title: "Chat" }],
  kbGetMessages: async () => [],
  kbAsk: mocks.ask,
  kbCreateSession: async () => ({ id: "s", title: "Chat" }),
  kbDeleteSession: async () => {},
  kbStatus: async () => ({ embedderAvailable: true, memoryNotice: null }),
}));

const textFile = (name: string, text = "hello") => new File([text], name, { type: "text/plain" });

/** A drag or drop event carrying OS files, as the webview delivers it. */
const fileTransfer = (files: File[]) => ({ dataTransfer: { files, types: ["Files"] } });

describe("what can be attached", () => {
  it("sorts files into pictures and documents by type or extension", () => {
    expect(attachmentKind({ name: "shot.png", type: "image/png" })).toBe("image");
    expect(attachmentKind({ name: "IMG_1.HEIC", type: "" })).toBe("image");
    expect(attachmentKind({ name: "", type: "image/png" })).toBe("image");
    expect(attachmentKind({ name: "Plan.PDF", type: "application/pdf" })).toBe("document");
    expect(attachmentKind({ name: "notes.md", type: "" })).toBe("document");
    expect(attachmentKind({ name: "tool.exe", type: "application/octet-stream" })).toBeNull();
  });
});

function Composer({ prepare }: { prepare: (file: File) => Promise<ChatAttachment> }) {
  const attachments = useComposerAttachments(prepare);
  return (
    <div data-testid="composer" {...attachments.dropTarget}>
      <AttachmentTray attachments={attachments} />
      {attachments.error ? <p role="alert">{attachments.error}</p> : null}
      <span data-testid="drag">{String(attachments.dragOver)}</span>
    </div>
  );
}

const picture = async (file: File): Promise<ChatAttachment> => ({
  name: file.name,
  kind: "image",
  mediaType: "image/png",
  data: "UE5H",
  thumbnail: "data:image/jpeg;base64,AAAA",
});

describe("the composer's attachments", () => {
  it("shows a picture with its preview and removes it on request", async () => {
    render(<Composer prepare={picture} />);
    fireEvent.drop(screen.getByTestId("composer"), fileTransfer([new File(["x"], "shot.png")]));
    const tray = await screen.findByRole("list", { name: "Attached files" });
    expect(within(tray).getByText("shot.png")).toBeInTheDocument();
    expect(tray.querySelector("img")).toHaveAttribute("src", "data:image/jpeg;base64,AAAA");
    fireEvent.click(screen.getByRole("button", { name: "Remove shot.png" }));
    expect(screen.queryByRole("list", { name: "Attached files" })).toBeNull();
  });

  it("keeps a file dropped on the composer from the window's own drop handling", async () => {
    const windowDrop = vi.fn();
    window.addEventListener("drop", windowDrop);
    try {
      render(<Composer prepare={picture} />);
      const composer = screen.getByTestId("composer");
      fireEvent.dragEnter(composer, fileTransfer([]));
      expect(screen.getByTestId("drag")).toHaveTextContent("true");
      fireEvent.drop(composer, fileTransfer([new File(["x"], "shot.png")]));
      expect(screen.getByTestId("drag")).toHaveTextContent("false");
      await screen.findByText("shot.png");
      expect(windowDrop).not.toHaveBeenCalled();
    } finally {
      window.removeEventListener("drop", windowDrop);
    }
  });

  it("lists files in the order they were dropped, however long each takes", async () => {
    let finishPicture: () => void = () => {};
    const prepare = (file: File) =>
      file.name === "slow.png"
        ? new Promise<ChatAttachment>((resolve) => {
            finishPicture = () => resolve(picture(file));
          })
        : picture(file);
    render(<Composer prepare={prepare} />);
    fireEvent.drop(
      screen.getByTestId("composer"),
      fileTransfer([new File(["x"], "slow.png"), new File(["x"], "quick.png")]),
    );
    await act(async () => finishPicture());
    await screen.findByText("slow.png");
    const names = screen.getAllByRole("listitem").map((item) => item.textContent);
    expect(names[0]).toContain("slow.png");
    expect(names[1]).toContain("quick.png");
  });

  it("attaches a pasted picture", async () => {
    render(<Composer prepare={picture} />);
    fireEvent.paste(screen.getByTestId("composer"), {
      clipboardData: { files: [new File(["x"], "Pasted image.png", { type: "image/png" })] },
    });
    expect(await screen.findByText("Pasted image.png")).toBeInTheDocument();
  });

  it("accepts at most six files and says so", async () => {
    render(<Composer prepare={picture} />);
    const files = Array.from(
      { length: MAX_ATTACHMENTS + 1 },
      (_, i) => new File(["x"], `shot${i}.png`),
    );
    fireEvent.drop(screen.getByTestId("composer"), fileTransfer(files));
    await waitFor(() => expect(screen.getAllByRole("listitem")).toHaveLength(MAX_ATTACHMENTS));
    expect(screen.getByRole("alert")).toHaveTextContent("at most 6 files");
  });

  it("names a file that could not be prepared and keeps the others", async () => {
    const prepare = async (file: File) => {
      if (file.name === "broken.png")
        throw new Error("broken.png could not be opened as a picture");
      return picture(file);
    };
    render(<Composer prepare={prepare} />);
    fireEvent.drop(
      screen.getByTestId("composer"),
      fileTransfer([new File(["x"], "broken.png"), new File(["x"], "fine.png")]),
    );
    expect(await screen.findByText("fine.png")).toBeInTheDocument();
    expect(screen.getByRole("alert")).toHaveTextContent("broken.png could not be opened");
  });

  it("shows a sent message's pictures and documents", () => {
    render(
      <SentAttachments
        attachments={[
          { name: "shot.png", kind: "image", thumbnail: "data:image/jpeg;base64,AAAA" },
          { name: "plan.pdf", kind: "document", thumbnail: null },
        ]}
      />,
    );
    expect(screen.getByText("shot.png")).toBeInTheDocument();
    expect(screen.getByText("plan.pdf")).toBeInTheDocument();
    expect(screen.queryByRole("button")).toBeNull();
  });
});

describe("attachments in a Knowledge question", () => {
  beforeEach(() => {
    mocks.ask.mockReset();
  });
  afterEach(() => {
    vi.restoreAllMocks();
  });

  const user = (content: string, attachments: KbMessage["attachments"] = []): KbMessage => ({
    id: "q",
    sessionId: "s",
    role: "user",
    content,
    citations: [],
    attachments,
    createdAt: "",
  });

  it("sends a picked document with the question and shows it on the question", async () => {
    mocks.ask.mockImplementation(async (_s: string, query: string) => ({
      userMessage: user(query, [{ name: "notes.txt", kind: "document", thumbnail: null }]),
      assistantMessage: { ...user("Answer [D1]."), id: "a", role: "assistant" },
    }));
    render(<KbChat collectionId="c" embedderAvailable hasReadyDocs />);
    await waitFor(() => expect(screen.getByLabelText("Chat session")).toHaveValue("s"));
    fireEvent.change(screen.getByTestId("attachment-input"), {
      target: { files: [textFile("notes.txt")] },
    });
    await screen.findByRole("button", { name: "Remove notes.txt" });
    fireEvent.change(screen.getByLabelText("Ask a question"), {
      target: { value: "What does this say?" },
    });
    fireEvent.click(screen.getByRole("button", { name: "Send" }));
    await waitFor(() => expect(mocks.ask).toHaveBeenCalled());
    expect(mocks.ask).toHaveBeenCalledWith("s", "What does this say?", undefined, undefined, [
      {
        name: "notes.txt",
        kind: "document",
        mediaType: "text/plain",
        data: btoa("hello"),
        thumbnail: null,
      },
    ]);
    // The composer is empty again and the question shows what it attached.
    await waitFor(() =>
      expect(screen.queryByRole("button", { name: "Remove notes.txt" })).toBeNull(),
    );
    expect(await screen.findByText("notes.txt")).toBeInTheDocument();
  });

  it("refuses a file it cannot attach, naming it", async () => {
    render(<KbChat collectionId="c" embedderAvailable hasReadyDocs />);
    await waitFor(() => expect(screen.getByLabelText("Chat session")).toHaveValue("s"));
    fireEvent.change(screen.getByTestId("attachment-input"), {
      target: { files: [new File(["MZ"], "tool.exe")] },
    });
    expect(await screen.findByRole("alert")).toHaveTextContent("tool.exe");
  });

  it("puts the question and its attachments back when sending fails", async () => {
    mocks.ask.mockRejectedValue("Ollama is not running");
    render(<KbChat collectionId="c" embedderAvailable hasReadyDocs />);
    await waitFor(() => expect(screen.getByLabelText("Chat session")).toHaveValue("s"));
    fireEvent.change(screen.getByTestId("attachment-input"), {
      target: { files: [textFile("notes.txt")] },
    });
    await screen.findByRole("button", { name: "Remove notes.txt" });
    fireEvent.change(screen.getByLabelText("Ask a question"), { target: { value: "Q?" } });
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Send" }));
    });
    await screen.findByText("Ollama is not running");
    expect(screen.getByLabelText("Ask a question")).toHaveValue("Q?");
    expect(screen.getByRole("button", { name: "Remove notes.txt" })).toBeInTheDocument();
  });
});
