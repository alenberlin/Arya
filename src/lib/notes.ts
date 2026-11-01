import { invoke } from "@tauri-apps/api/core";
import { commands, run } from "./ipc";

/** A note as returned by create_note. */
export interface Note {
  id: string;
  title: string;
  createdAt: string;
}

export interface NoteSummary {
  id: string;
  title: string;
  processingStatus: string;
  processingError: string | null;
  folderId: string | null;
  /** Parent page, or null for a top-level note (F3 nesting). */
  parentNoteId: string | null;
  createdAt: string;
}

export interface NoteDetail {
  /** Monotonic storage revision used for compare-and-swap saves. */
  revision: number;
  id: string;
  title: string;
  bodyMd: string;
  /** BlockNote block-JSON (the editor's source of truth); empty for legacy notes. */
  documentJson: string;
  manualNotes: string;
  processingStatus: string;
  processingError: string | null;
  folderId: string | null;
  calendarContext: string | null;
  createdAt: string;
}

export interface TranscriptTurn {
  sessionId?: string | null;
  turnIndex: number;
  source: string;
  startMs: number;
  endMs: number;
  speaker: string | null;
  text: string;
}

export interface Folder {
  id: string;
  name: string;
  createdAt: string;
}

export interface RecorderStatus {
  warning: string | null;
  state: "idle" | "recording" | "paused";
  elapsedMs: number;
  level: number;
  sessionId: string | null;
  noteId: string | null;
}

export interface RecoverableRecording {
  sessionId: string;
  noteId: string;
  noteTitle: string;
  partialPath: string;
  sizeBytes: number;
  startedAt: string;
}

export const createNote = (title: string, parentId?: string) =>
  invoke<Note>("create_note", { title, parentId: parentId ?? null });
/** Re-parent a note, or move it to top level with `parentId = null` (F3). */
export const setNoteParent = (noteId: string, parentId: string | null) =>
  invoke<void>("set_note_parent", { noteId, parentId });
export const listNotes = () => run<NoteSummary[]>(commands.listNotes());
export const searchNotes = (query: string) => invoke<NoteSummary[]>("search_notes", { query });
export const getNote = (id: string) => run<NoteDetail>(commands.getNote(id));
export const getNoteTurns = (id: string) => invoke<TranscriptTurn[]>("get_note_turns", { id });
export const updateNote = (
  id: string,
  fields: { title?: string; bodyMd?: string; manualNotes?: string; documentJson?: string },
  expectedRevision?: number,
) =>
  invoke<number>("update_note", {
    expectedRevision: expectedRevision ?? null,
    id,
    title: fields.title ?? null,
    bodyMd: fields.bodyMd ?? null,
    manualNotes: fields.manualNotes ?? null,
    documentJson: fields.documentJson ?? null,
  });
export const deleteNote = (id: string) => run<void>(commands.deleteNote(id));
/** Permanently deletes every note and its recordings/attachments. */
export const deleteAllNotes = () => run<void>(commands.deleteAllNotes());

/** A file attached to a note, copied into the app workspace. */
export interface Attachment {
  id: string;
  noteId: string;
  name: string;
  path: string;
  sizeBytes: number;
  createdAt: string;
}
export const attachFile = (noteId: string, sourcePath: string) =>
  invoke<Attachment>("attach_file", { noteId, sourcePath });

/**
 * Attach one file dropped onto the window. A dropped file exposes its contents
 * but never its path, so the bytes travel as the raw IPC body with the metadata
 * in headers — percent-encoded, since header values must be ASCII and filenames
 * are not.
 */
export async function attachDroppedFile(noteId: string, file: File): Promise<Attachment> {
  if (file.size > 64 * 1024 * 1024) throw new Error("File exceeds the 64 MiB limit");
  const bytes = await file.arrayBuffer();
  return invoke<Attachment>("attach_dropped_file", bytes, {
    headers: {
      "x-note-id": encodeURIComponent(noteId),
      "x-filename": encodeURIComponent(file.name),
    },
  });
}
export const listAttachments = (noteId: string) =>
  invoke<Attachment[]>("list_attachments", { noteId });
export const removeAttachment = (id: string) => invoke<void>("remove_attachment", { id });
export const openAttachment = (id: string) => invoke<void>("open_attachment", { id });

/** Result of importing a Notion export folder (F4). */
export interface ImportReport {
  pagesCreated: number;
  linksResolved: number;
  skipped: number;
  alreadyImported: number;
  cancelled: boolean;
  errors: string[];
}
/** Cancel between pages; committed pages remain available and retries resume. */
export const cancelNotionImport = () => invoke<void>("cancel_notion_import");

/** Import an unzipped Notion "Markdown & CSV" export folder as a page tree. */
export const importNotion = (dirPath: string) => invoke<ImportReport>("import_notion", { dirPath });

/** One proposed note from a brain-dump split (also the shape sent back to create). */
export interface ProposedNote {
  title: string;
  body: string;
}
/** Ask the local model to split a messy brain dump into coherent, single-topic
 * notes. Suggestion only — nothing is written until {@link createNotesFromSplit}. */
export const splitBraindumpIntoNotes = (sourceText: string, model?: string) =>
  invoke<ProposedNote[]>("split_braindump_into_notes", { sourceText, model: model ?? null });
/** Create the accepted notes in one transaction, optionally all in a folder. */
export const createNotesFromSplit = (notes: ProposedNote[], folderId?: string | null) =>
  invoke<string[]>("create_notes_from_split", { notes, folderId: folderId ?? null });
/** Read and concatenate the text of several files (for adding files to a dump). */
export const readTextFiles = (paths: string[]) => invoke<string>("read_text_files", { paths });

export const createFolder = (name: string) => invoke<Folder>("create_folder", { name });
export const listFolders = () => run<Folder[]>(commands.listFolders());
export const deleteFolder = (id: string) => invoke<void>("delete_folder", { id });
export const assignNoteToFolder = (noteId: string, folderId: string | null) =>
  invoke<void>("assign_note_to_folder", { noteId, folderId });

/** One AI-proposed move: a note into an existing folder (F-sort review). */
export interface FolderSuggestion {
  noteId: string;
  folderId: string;
}
/** Ask the local model which existing folder each note best fits. Returns only
 * confident matches — notes it's unsure about are simply omitted, never forced. */
export const classifyNotesIntoFolders = (noteIds: string[], model?: string) =>
  invoke<FolderSuggestion[]>("classify_notes_into_folders", { noteIds, model: model ?? null });
/** Apply confirmed folder moves in one transaction. */
export const assignNotesToFolders = (assignments: FolderSuggestion[]) =>
  invoke<void>("assign_notes_to_folders", { assignments });

export type SourceMode = "microphone-only" | "microphone-and-system";
export const startRecording = (noteId?: string, sourceMode?: SourceMode) =>
  invoke<string>("start_recording", {
    noteId: noteId ?? null,
    sourceMode: sourceMode ?? null,
  });
export const pauseRecording = () => run<void>(commands.pauseRecording());
export const resumeRecording = () => run<void>(commands.resumeRecording());
export const finishRecording = () => run<string>(commands.finishRecording());
export const recordingStatus = () => invoke<RecorderStatus>("recording_status");
export const retryProcessing = (noteId: string) => invoke<void>("retry_processing", { noteId });
export const scanRecoverableRecordings = () =>
  invoke<RecoverableRecording[]>("scan_recoverable_recordings");
export const recoverRecording = (sessionId: string) =>
  invoke<string>("recover_recording", { sessionId });
export const discardRecording = (sessionId: string) =>
  invoke<void>("discard_recording", { sessionId });

/** A generated summary retained independently of the editable note. */
export interface RecordingResult {
  sessionId: string;
  title: string;
  bodyMd: string;
  applied: boolean;
  summaryNoteId: string | null;
  createdAt: string;
}
/** Load durable summaries for all recording sessions attached to a note. */
export const listRecordingResults = (noteId: string) =>
  invoke<RecordingResult[]>("list_recording_results", { noteId });
/** Create (or reopen) a separate note for a preserved generated summary. */
export const createRecordingSummaryNote = (sessionId: string) =>
  invoke<string>("create_recording_summary_note", { sessionId });
