import { type ClipboardEvent, type DragEvent, useCallback, useRef, useState } from "react";
import type { AttachmentKind, AttachmentSummary, ChatAttachment } from "../lib/bindings";
import { carriesFiles } from "../lib/fileDrop";
import { CloseIcon, FileIcon, PaperclipIcon } from "./icons";

/**
 * Files attached to a chat message (Knowledge and Agent): a picture the model
 * looks at, or a document whose text goes along with the message. The
 * composer prepares each file here, the backend checks it again, and the
 * saved message keeps only a {@link AttachmentSummary}.
 */

export type { AttachmentSummary, ChatAttachment };

/** Most files on one message; the backend enforces the same. */
export const MAX_ATTACHMENTS = 6;
/** Longest side a picture is sent at: sharp enough for a model to read a screenshot. */
const MAX_IMAGE_SIDE = 2048;
/** Longest side of the preview kept with a sent message. */
const THUMBNAIL_SIDE = 320;
/** Largest picture accepted before it is downsized. */
const MAX_SOURCE_IMAGE_BYTES = 40 * 1024 * 1024;
/** Largest document accepted; the backend enforces the same. */
const MAX_DOCUMENT_BYTES = 32 * 1024 * 1024;

/** Picture types the webview can decode; each is re-encoded to PNG or JPEG. */
const IMAGE_EXTENSIONS = [
  "png",
  "jpg",
  "jpeg",
  "gif",
  "webp",
  "heic",
  "heif",
  "bmp",
  "tif",
  "tiff",
];
/** Document types the backend can read (mirrors `kb::extract::is_text_ext`). */
const DOCUMENT_EXTENSIONS = [
  "pdf",
  "docx",
  "epub",
  "xlsx",
  "xlsm",
  "xls",
  "csv",
  "tsv",
  "txt",
  "md",
  "markdown",
  "text",
  "log",
  "html",
  "htm",
  "json",
];

/** The file picker's `accept` list. */
export const ATTACHMENT_ACCEPT = [...IMAGE_EXTENSIONS, ...DOCUMENT_EXTENSIONS]
  .map((ext) => `.${ext}`)
  .join(",");

function extension(name: string): string {
  const dot = name.lastIndexOf(".");
  return dot < 0 ? "" : name.slice(dot + 1).toLowerCase();
}

/**
 * Whether `file` attaches as a picture or a document, or `null` when it is
 * neither (a pasted picture may have no extension, so its type decides).
 */
export function attachmentKind(file: Pick<File, "name" | "type">): AttachmentKind | null {
  const ext = extension(file.name);
  if (file.type.startsWith("image/") || IMAGE_EXTENSIONS.includes(ext)) return "image";
  if (DOCUMENT_EXTENSIONS.includes(ext)) return "document";
  return null;
}

/** A file's contents as base64 (the data URL's payload). */
function readBase64(blob: Blob): Promise<string> {
  return new Promise((resolve, reject) => {
    const reader = new FileReader();
    reader.onload = () => {
      const url = String(reader.result);
      resolve(url.slice(url.indexOf(",") + 1));
    };
    reader.onerror = () => reject(reader.error ?? new Error("could not read the file"));
    reader.readAsDataURL(blob);
  });
}

async function loadImage(file: File): Promise<HTMLImageElement> {
  const url = URL.createObjectURL(file);
  try {
    const image = new Image();
    image.src = url;
    await image.decode();
    return image;
  } finally {
    URL.revokeObjectURL(url);
  }
}

/** `image` drawn at most `side` px on its longer side, encoded as `type`. */
function encode(
  image: HTMLImageElement,
  side: number,
  type: "image/png" | "image/jpeg",
  quality: number,
): Promise<Blob> {
  const scale = Math.min(1, side / Math.max(image.naturalWidth, image.naturalHeight));
  const canvas = document.createElement("canvas");
  canvas.width = Math.max(1, Math.round(image.naturalWidth * scale));
  canvas.height = Math.max(1, Math.round(image.naturalHeight * scale));
  const context = canvas.getContext("2d");
  if (!context) return Promise.reject(new Error("could not draw the picture"));
  if (type === "image/jpeg") {
    // JPEG has no transparency; a transparent screenshot would turn black.
    context.fillStyle = "#fff";
    context.fillRect(0, 0, canvas.width, canvas.height);
  }
  context.drawImage(image, 0, 0, canvas.width, canvas.height);
  return new Promise((resolve, reject) =>
    canvas.toBlob(
      (blob) => (blob ? resolve(blob) : reject(new Error("could not encode the picture"))),
      type,
      quality,
    ),
  );
}

/**
 * Prepares `file` for sending. A picture is decoded and re-encoded (PNG stays
 * PNG so screenshot text stays crisp; anything else becomes JPEG) at most
 * 2048 px, with a small preview; a document is sent as it is.
 *
 * @throws Error with a message for the user when the file can't be attached.
 */
export async function prepareAttachment(file: File): Promise<ChatAttachment> {
  const name = file.name || "Pasted image.png";
  const kind = attachmentKind({ name, type: file.type });
  if (kind === null) throw new Error(`${name}: this kind of file can't be attached`);
  if (kind === "document") {
    if (file.size > MAX_DOCUMENT_BYTES) throw new Error(`${name} is too large to attach`);
    if (file.size === 0) throw new Error(`${name} is empty`);
    return {
      name,
      kind,
      mediaType: file.type || "application/octet-stream",
      data: await readBase64(file),
      thumbnail: null,
    };
  }
  if (file.size > MAX_SOURCE_IMAGE_BYTES) throw new Error(`${name} is too large to attach`);
  let image: HTMLImageElement;
  try {
    image = await loadImage(file);
  } catch {
    throw new Error(`${name} could not be opened as a picture`);
  }
  const mediaType = file.type === "image/png" ? "image/png" : "image/jpeg";
  const [full, preview] = await Promise.all([
    encode(image, MAX_IMAGE_SIDE, mediaType, 0.9),
    encode(image, THUMBNAIL_SIDE, "image/jpeg", 0.8),
  ]);
  return {
    name,
    kind,
    mediaType,
    data: await readBase64(full),
    thumbnail: `data:image/jpeg;base64,${await readBase64(preview)}`,
  };
}

/** What a sent message keeps of the composer's attachments. */
export function summarize(items: PendingAttachment[]): AttachmentSummary[] {
  return items.map(({ attachment: { name, kind, thumbnail } }) => ({ name, kind, thumbnail }));
}

/** A file in the composer, before the message is sent. */
export interface PendingAttachment {
  id: string;
  attachment: ChatAttachment;
  /** Where the user added it among the message's files. */
  order: number;
}

/** The composer's attachments and how they are added. */
export interface ComposerAttachments {
  items: PendingAttachment[];
  /** Files still being prepared (sending waits for them). */
  preparing: number;
  /** The last problem adding a file, for the composer to show. */
  error: string | null;
  add: (files: File[]) => Promise<void>;
  remove: (id: string) => void;
  /** Empties the composer once its message is sent. */
  clear: () => void;
  /** Puts back the attachments of a message that failed to send. */
  restore: (items: PendingAttachment[]) => void;
  /** Spread onto the composer: attach on paste and on drop. */
  dropTarget: {
    onDragEnter: (event: DragEvent) => void;
    onDragOver: (event: DragEvent) => void;
    onDragLeave: (event: DragEvent) => void;
    onDrop: (event: DragEvent) => void;
    onPaste: (event: ClipboardEvent) => void;
  };
  /** Whether files are being dragged over the composer. */
  dragOver: boolean;
}

/**
 * Attachment state for one composer. Files dropped on the composer are
 * claimed here and kept from the window-level drop (which on the Knowledge
 * screen adds files to the collection); a pasted picture attaches too.
 *
 * @param prepare - Prepares a file; injectable for tests.
 */
export function useComposerAttachments(
  prepare: (file: File) => Promise<ChatAttachment> = prepareAttachment,
): ComposerAttachments {
  const [items, setItems] = useState<PendingAttachment[]>([]);
  const [preparing, setPreparing] = useState(0);
  const [error, setError] = useState<string | null>(null);
  const [dragOver, setDragOver] = useState(false);
  const depth = useRef(0);
  const count = useRef(0);
  const nextId = useRef(0);
  count.current = items.length + preparing;

  const add = useCallback(
    async (files: File[]) => {
      if (files.length === 0) return;
      setError(null);
      const room = MAX_ATTACHMENTS - count.current;
      const accepted = files.slice(0, Math.max(0, room));
      if (accepted.length < files.length) {
        setError(`Attach at most ${MAX_ATTACHMENTS} files to one message.`);
      }
      count.current += accepted.length;
      setPreparing((n) => n + accepted.length);
      await Promise.all(
        accepted.map(async (file) => {
          // Numbered before preparing starts so a large picture that finishes
          // last still keeps the place the user dropped it in.
          nextId.current += 1;
          const order = nextId.current;
          const id = `attachment-${order}`;
          try {
            const attachment = await prepare(file);
            setItems((current) =>
              [...current, { id, attachment, order }].sort((a, b) => a.order - b.order),
            );
          } catch (e) {
            setError(e instanceof Error ? e.message : String(e));
            count.current -= 1;
          } finally {
            setPreparing((n) => n - 1);
          }
        }),
      );
    },
    [prepare],
  );

  const remove = useCallback((id: string) => {
    setItems((current) => current.filter((item) => item.id !== id));
    setError(null);
  }, []);

  const clear = useCallback(() => {
    setItems([]);
    setError(null);
  }, []);

  const restore = useCallback((saved: PendingAttachment[]) => {
    setItems((current) => [...saved, ...current].slice(0, MAX_ATTACHMENTS));
  }, []);

  // Stop the window's drop handling from also seeing a drag that is over the
  // composer: it would add the file to a collection as well.
  const claim = (event: DragEvent) => {
    if (!carriesFiles(event)) return false;
    event.preventDefault();
    event.stopPropagation();
    return true;
  };

  const dropTarget = {
    onDragEnter: (event: DragEvent) => {
      if (!claim(event)) return;
      depth.current += 1;
      setDragOver(true);
    },
    onDragOver: (event: DragEvent) => {
      claim(event);
    },
    onDragLeave: (event: DragEvent) => {
      if (!claim(event)) return;
      depth.current = Math.max(0, depth.current - 1);
      if (depth.current === 0) setDragOver(false);
    },
    onDrop: (event: DragEvent) => {
      if (!claim(event)) return;
      depth.current = 0;
      setDragOver(false);
      void add(Array.from(event.dataTransfer.files));
    },
    onPaste: (event: ClipboardEvent) => {
      const files = Array.from(event.clipboardData?.files ?? []);
      if (files.length === 0) return;
      // Pasting a file attaches it; pasted text still goes into the box.
      event.preventDefault();
      void add(files);
    },
  };

  return { items, preparing, error, add, remove, clear, restore, dropTarget, dragOver };
}

/** The paperclip: opens the file picker. */
export function AttachButton({
  onFiles,
  disabled = false,
}: {
  onFiles: (files: File[]) => void;
  disabled?: boolean;
}) {
  const input = useRef<HTMLInputElement>(null);
  return (
    <>
      <button
        type="button"
        className="btn-attach"
        aria-label="Attach files"
        title="Attach pictures or documents"
        disabled={disabled}
        onClick={() => input.current?.click()}
      >
        <PaperclipIcon />
      </button>
      <input
        ref={input}
        type="file"
        multiple
        hidden
        accept={ATTACHMENT_ACCEPT}
        data-testid="attachment-input"
        onChange={(event) => {
          const files = Array.from(event.target.files ?? []);
          // Reset so picking the same file again still fires a change.
          event.target.value = "";
          if (files.length > 0) onFiles(files);
        }}
      />
    </>
  );
}

function AttachmentChip({
  name,
  kind,
  thumbnail,
  onRemove,
}: {
  name: string;
  kind: AttachmentKind;
  thumbnail?: string | null;
  onRemove?: () => void;
}) {
  return (
    <li className="attachment-chip" title={name}>
      {kind === "image" && thumbnail ? (
        <img className="attachment-thumb" src={thumbnail} alt="" />
      ) : (
        <span className="attachment-icon">
          <FileIcon />
        </span>
      )}
      <span className="attachment-name">{name}</span>
      {onRemove ? (
        <button
          type="button"
          className="attachment-remove bare"
          aria-label={`Remove ${name}`}
          onClick={onRemove}
        >
          <CloseIcon className="attachment-remove-icon" />
        </button>
      ) : null}
    </li>
  );
}

/** The composer's attachments, each removable, plus any still preparing. */
export function AttachmentTray({ attachments }: { attachments: ComposerAttachments }) {
  const { items, preparing, remove } = attachments;
  if (items.length === 0 && preparing === 0) return null;
  return (
    <ul className="attachment-tray" aria-label="Attached files">
      {items.map(({ id, attachment }) => (
        <AttachmentChip
          key={id}
          name={attachment.name}
          kind={attachment.kind}
          thumbnail={attachment.thumbnail}
          onRemove={() => remove(id)}
        />
      ))}
      {preparing > 0 ? (
        <li className="attachment-chip pending" aria-live="polite">
          Preparing {preparing === 1 ? "a file" : `${preparing} files`}…
        </li>
      ) : null}
    </ul>
  );
}

/** What a sent message attached, shown in its bubble. */
export function SentAttachments({ attachments }: { attachments: AttachmentSummary[] }) {
  if (attachments.length === 0) return null;
  return (
    <ul className="attachment-tray sent" aria-label="Attached files">
      {attachments.map((attachment, i) => (
        <AttachmentChip
          // Names can repeat (two pasted screenshots); order is stable.
          // biome-ignore lint/suspicious/noArrayIndexKey: a saved message's attachments never reorder
          key={i}
          name={attachment.name}
          kind={attachment.kind}
          thumbnail={attachment.thumbnail}
        />
      ))}
    </ul>
  );
}
