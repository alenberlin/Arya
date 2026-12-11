import { invoke } from "@tauri-apps/api/core";
import type { AnswerMode, AttachmentSummary, ChatAttachment } from "./bindings";
import { commands, run } from "./ipc";

export type { AnswerMode };

/**
 * Knowledge Base IPC wrappers. The KB is an on-device RAG surface: uploaded
 * documents organized into collections, ingested locally, and queried with
 * grounded chat. Types mirror the Rust `serde(rename_all = "camelCase")` shapes.
 */

/** A named knowledge base with derived ingestion counts. */
export interface KbCollection {
  id: string;
  name: string;
  description: string;
  createdAt: string;
  updatedAt: string;
  documentCount: number;
  readyCount: number;
  /** The chat model this collection last answered with (unprefixed), if any. */
  chatModel: string | null;
}

export interface KbStatus {
  /** Whether the local embedding model (Ollama) is reachable. */
  embedderAvailable: boolean;
  /** Set when the given chat model likely will not fit in memory alongside search. */
  memoryNotice: string | null;
}

/** Knowledge readiness; pass the chat model (unprefixed) to also check it fits in memory. */
export const kbStatus = (model?: string) => run<KbStatus>(commands.kbStatus(model ?? null));

export const kbListCollections = () => invoke<KbCollection[]>("kb_list_collections");

export const kbCreateCollection = (name: string, description?: string) =>
  invoke<KbCollection>("kb_create_collection", { name, description: description ?? null });

export const kbRenameCollection = (id: string, name: string, description?: string) =>
  invoke<KbCollection>("kb_rename_collection", { id, name, description: description ?? null });

export const kbDeleteCollection = (id: string) => invoke<void>("kb_delete_collection", { id });

export type KbDocStatus = "pending" | "processing" | "ready" | "failed" | "cancelled";

/** A document in a collection, with its ingestion status and extraction metadata. */
export interface KbDocument {
  id: string;
  collectionId: string;
  filename: string;
  ext: string;
  byteSize: number;
  status: KbDocStatus;
  /** How the text was recovered: "text" | "ocr" | "" (still pending). */
  extractor: string;
  pageCount: number;
  chunkCount: number;
  error: string | null;
  createdAt: string;
  updatedAt: string;
  /** Background summaries of a ready document (written after it is searchable). */
  summaryStatus: KbSummaryStatus;
  /** Summaries written so far, of `summaryTotal` planned (0 until planned). */
  summaryDone: number;
  summaryTotal: number;
  summaryError: string | null;
}

export type KbSummaryStatus = "pending" | "running" | "ready" | "failed" | "cancelled";

/** Payload of the `kb:summary` event emitted as a document's summaries are written. */
export interface KbSummaryEvent {
  documentId: string;
  collectionId: string;
  status: KbSummaryStatus;
  done: number;
  total: number;
  error: string | null;
}

/** Payload of the `kb:progress` event emitted as documents ingest. */
export interface KbProgress {
  documentId: string;
  collectionId: string;
  status: KbDocStatus;
  error: string | null;
  /** While processing: what the ingest is doing. */
  stage?: "reading" | "embedding";
  /** While embedding: how far along, 0–100. */
  percent?: number;
}

/** Extensions the ingestion pipeline can read (used for the file-picker filter). */
export const KB_ACCEPT_EXTENSIONS = [
  "pdf",
  "epub",
  "docx",
  "xlsx",
  "xls",
  "csv",
  "tsv",
  "txt",
  "md",
  "markdown",
  "html",
  "htm",
  "json",
  "png",
  "jpg",
  "jpeg",
  "tiff",
  "tif",
  "bmp",
  "webp",
  "gif",
];

/** Whether the ingestion pipeline can read this file, judged by extension. */
export function kbAccepts(filename: string): boolean {
  const ext = filename.includes(".") ? (filename.split(".").pop() ?? "") : "";
  return KB_ACCEPT_EXTENSIONS.includes(ext.toLowerCase());
}

const KB_MAX_UPLOAD_BYTES = 64 * 1024 * 1024;

/**
 * Upload a document's bytes. They travel as the raw IPC body with the metadata
 * in headers — percent-encoded, since header values must be ASCII and
 * filenames are not.
 */
function kbUploadBytes(
  collectionId: string,
  filename: string,
  bytes: ArrayBuffer,
): Promise<KbDocument> {
  if (bytes.byteLength > KB_MAX_UPLOAD_BYTES) throw new Error("File exceeds the 64 MiB limit");
  return invoke<KbDocument>("kb_add_dropped_document", bytes, {
    headers: {
      "x-collection-id": encodeURIComponent(collectionId),
      "x-filename": encodeURIComponent(filename),
    },
  });
}

/**
 * Add one file dropped onto the window. A dropped file exposes its contents but
 * never its path, so its bytes are uploaded directly.
 */
export async function kbAddDroppedDocument(collectionId: string, file: File): Promise<KbDocument> {
  if (file.size > KB_MAX_UPLOAD_BYTES) throw new Error("File exceeds the 64 MiB limit");
  return kbUploadBytes(collectionId, file.name, await file.arrayBuffer());
}

/**
 * Add pasted text as a Markdown document, so its `#` headings structure it like
 * any other file. The title (default "Pasted text") becomes the filename.
 */
export async function kbAddPastedText(
  collectionId: string,
  title: string,
  text: string,
): Promise<KbDocument> {
  const name = title.replace(/[/\\]/g, "").replace(/\s+/g, " ").trim() || "Pasted text";
  const filename = /\.md$/i.test(name) ? name : `${name}.md`;
  const bytes = new TextEncoder().encode(text);
  return kbUploadBytes(
    collectionId,
    filename,
    bytes.buffer.slice(bytes.byteOffset, bytes.byteOffset + bytes.byteLength),
  );
}

export const kbListDocuments = (collectionId: string) =>
  invoke<KbDocument[]>("kb_list_documents", { collectionId });

export const kbAddDocuments = (collectionId: string, paths: string[]) =>
  invoke<KbDocument[]>("kb_add_documents", { collectionId, paths });

export const kbDeleteDocument = (id: string) => invoke<void>("kb_delete_document", { id });

/** Cancel ingestion while retaining the original document for retry. */
export const kbCancelDocument = (id: string) => invoke<void>("kb_cancel_document", { id });

export const kbReindexDocument = (id: string) => invoke<void>("kb_reindex_document", { id });

/** A source backing an assistant answer, keyed by its inline `[D#]` tag. */
export interface KbCitation {
  key: string;
  documentId: string;
  filename: string;
  page: number | null;
  quote: string;
  /** Last page the passage spans, when it continues past `page`. */
  pageEnd: number | null;
  /** "MAIN COURSE › LAUKI CURRY"; empty when unknown. */
  headingPath: string;
  /** The whole passage the answer was written from; empty in older answers. */
  passage: string;
}

/** A chat session scoped to one collection. */
export interface KbSession {
  id: string;
  collectionId: string;
  title: string;
  createdAt: string;
  updatedAt: string;
}

/** A persisted chat message with its parsed citations. */
export interface KbMessage {
  id: string;
  sessionId: string;
  role: "user" | "assistant";
  content: string;
  citations: KbCitation[];
  /** Files attached to a question; absent in test fixtures and empty on answers. */
  attachments?: AttachmentSummary[];
  createdAt: string;
}

/** The pair of messages produced by one grounded question. */
export interface KbAnswer {
  userMessage: KbMessage;
  assistantMessage: KbMessage;
}

export const kbListSessions = (collectionId: string) =>
  invoke<KbSession[]>("kb_list_sessions", { collectionId });

export const kbCreateSession = (collectionId: string) =>
  invoke<KbSession>("kb_create_session", { collectionId });

export const kbDeleteSession = (id: string) => invoke<void>("kb_delete_session", { id });

export const kbGetMessages = (sessionId: string) =>
  invoke<KbMessage[]>("kb_get_messages", { sessionId });

/**
 * Asks a grounded question in a session, with any files attached to it.
 * Without `mode`, the backend's classifier picks Lookup or Apply.
 */
export const kbAsk = (
  sessionId: string,
  query: string,
  model?: string,
  mode?: AnswerMode,
  attachments?: ChatAttachment[],
) =>
  invoke<KbAnswer>("kb_ask", {
    sessionId,
    query,
    model: model ?? null,
    mode: mode ?? null,
    attachments: attachments?.length ? attachments : null,
  });
