import { listen } from "@tauri-apps/api/event";
import { open as openDialog } from "@tauri-apps/plugin-dialog";
import { useCallback, useEffect, useRef, useState } from "react";
import { useWindowFileDrop } from "../lib/fileDrop";
import {
  KB_ACCEPT_EXTENSIONS,
  type KbDocument,
  type KbProgress,
  type KbSummaryEvent,
  kbAccepts,
  kbAddDocuments,
  kbAddDroppedDocument,
  kbAddPastedText,
  kbCancelDocument,
  kbDeleteDocument,
  kbListDocuments,
  kbReindexDocument,
} from "../lib/kb";
import { FileIcon, PlusIcon, TrashIcon } from "../ui/icons";
import { KbPasteDialog } from "./KbPasteDialog";

/** Human-readable file size. */
function formatSize(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${Math.round(bytes / 1024)} KB`;
  return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
}

/**
 * Document list + ingestion for one collection. Files are added via the picker
 * or by dropping them anywhere in the window; each ingests on-device in the
 * background, and this list reflects live status from the `kb:progress` event.
 */
export function KbDocuments({
  collectionId,
  embedderAvailable,
  onChanged,
  onFilesDropped,
  acceptsDrops,
}: {
  collectionId: string;
  embedderAvailable: boolean | null;
  onChanged: () => void;
  /** Fired when files are dropped, so a collapsed panel can reveal itself. */
  onFilesDropped?: () => void;
  /** Asked at drop time; a drop is ignored when it returns false (another tab
   * is on screen). Omitted → every window drop is taken. */
  acceptsDrops?: () => boolean;
}) {
  const [documents, setDocuments] = useState<KbDocument[]>([]);
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const [pasting, setPasting] = useState(false);
  // The latest stage and percentage reported for each document being indexed.
  const [live, setLive] = useState<Record<string, Pick<KbProgress, "stage" | "percent">>>({});
  // Read the current collection inside stable event callbacks without
  // resubscribing on every change.
  const collectionRef = useRef(collectionId);
  collectionRef.current = collectionId;

  const loadGeneration = useRef(0);
  const load = useCallback(async () => {
    const generation = ++loadGeneration.current;
    try {
      const rows = await kbListDocuments(collectionId);
      if (collectionRef.current !== collectionId || generation !== loadGeneration.current) return;
      setDocuments(rows);
      setError(null);
    } catch (e) {
      if (collectionRef.current === collectionId && generation === loadGeneration.current)
        setError(String(e));
    }
  }, [collectionId]);

  useEffect(() => {
    void load();
  }, [load]);

  // Refresh as documents transition pending → processing → ready/failed.
  useEffect(() => {
    const unlisten = listen<KbProgress>("kb:progress", (event) => {
      const { collectionId: collection, documentId, stage, percent, status } = event.payload;
      if (collection !== collectionRef.current) return;
      if (stage) {
        // A stage report only moves the progress bar; the row is already processing.
        setLive((previous) => ({ ...previous, [documentId]: { stage, percent } }));
        return;
      }
      if (status !== "processing") {
        setLive((previous) => {
          const next = { ...previous };
          delete next[documentId];
          return next;
        });
      }
      void load();
      onChanged();
    });
    const unlistenSummary = listen<KbSummaryEvent>("kb:summary", (event) => {
      if (event.payload.collectionId === collectionRef.current) void load();
    });
    return () => {
      void unlisten.then((fn) => fn());
      void unlistenSummary.then((fn) => fn());
    };
  }, [load, onChanged]);

  const addPaths = useCallback(
    async (paths: string[]) => {
      if (paths.length === 0) return;
      setBusy(true);
      try {
        await kbAddDocuments(collectionRef.current, paths);
        await load();
        onChanged();
      } catch (e) {
        setError(String(e));
      } finally {
        setBusy(false);
      }
    },
    [load, onChanged],
  );

  const pick = useCallback(async () => {
    try {
      const picked = await openDialog({
        multiple: true,
        title: "Add documents",
        filters: [{ name: "Documents", extensions: KB_ACCEPT_EXTENSIONS }],
      });
      const paths = Array.isArray(picked) ? picked : picked ? [picked] : [];
      await addPaths(paths);
    } catch (e) {
      setError(String(e));
    }
  }, [addPaths]);

  const addFiles = useCallback(
    async (files: File[]) => {
      // Surface the list before ingesting, or a drop onto a collapsed panel
      // looks like nothing happened.
      onFilesDropped?.();
      setBusy(true);
      const skipped = files.filter((f) => !kbAccepts(f.name)).map((f) => f.name);
      const failed: string[] = [];
      try {
        // One call per file: each file's bytes cross the IPC boundary, so they
        // go in turn rather than being held in memory together, and a single
        // unreadable file doesn't strand the rest of the batch.
        for (const file of files.filter((f) => kbAccepts(f.name))) {
          try {
            await kbAddDroppedDocument(collectionRef.current, file);
          } catch (e) {
            failed.push(`${file.name} (${e})`);
          }
        }
        await load();
        onChanged();
      } finally {
        setBusy(false);
      }
      // Set after `load`, which clears the error slot when it succeeds.
      const problems = [
        skipped.length > 0 ? `Arya can't read ${skipped.join(", ")}` : "",
        failed.length > 0 ? `Couldn't add ${failed.join(", ")}` : "",
      ].filter(Boolean);
      if (problems.length > 0) setError(problems.join(". "));
    },
    [load, onChanged, onFilesDropped],
  );

  const addPasted = useCallback(
    async (title: string, text: string) => {
      await kbAddPastedText(collectionRef.current, title, text);
      setPasting(false);
      await load();
      onChanged();
    },
    [load, onChanged],
  );

  // Accept files dropped anywhere in the window while this collection is on screen.
  const dragActive = useWindowFileDrop((files) => {
    if (acceptsDrops?.() ?? true) void addFiles(files);
  });

  const remove = async (id: string) => {
    try {
      await kbDeleteDocument(id);
      await load();
      onChanged();
    } catch (e) {
      setError(String(e));
    }
  };

  const cancel = async (id: string) => {
    try {
      await kbCancelDocument(id);
      await load();
    } catch (e) {
      setError(String(e));
    }
  };

  const reindex = async (id: string) => {
    try {
      await kbReindexDocument(id);
      await load();
    } catch (e) {
      setError(String(e));
    }
  };

  return (
    <div className={`kb-docs${dragActive ? " drag" : ""}`}>
      <div className="kb-docs-toolbar">
        <button
          type="button"
          className="btn-sm btn-primary"
          onClick={() => void pick()}
          disabled={busy}
        >
          <PlusIcon /> Add documents
        </button>
        <button
          type="button"
          className="btn-sm btn-ghost"
          onClick={() => setPasting(true)}
          disabled={busy}
        >
          Paste text
        </button>
        <span className="muted kb-docs-hint">
          or drop files here — PDF, EPUB, Word, Markdown, Excel, CSV, images (up to 64 MiB each)
        </span>
      </div>

      {embedderAvailable === false ? (
        <p className="kb-docs-warn">
          The configured embedding model (Ollama) isn't running, so new documents can't be indexed
          yet. Start Ollama, then use Reindex.
        </p>
      ) : null}
      {error ? (
        <p role="alert" className="kb-docs-warn">
          {error}
        </p>
      ) : null}

      {documents.length === 0 ? (
        <div className="kb-docs-empty">
          <FileIcon className="kb-docs-empty-icon" />
          <p className="muted">
            No documents yet. Add PDFs, EPUBs, Word/Excel files, CSVs, images or pasted text and
            Arya will read them through your configured Ollama endpoint.
          </p>
        </div>
      ) : (
        <ul className="kb-doc-list plain">
          {documents.map((doc) => (
            <li key={doc.id} className="kb-doc">
              <FileIcon className="kb-doc-icon" />
              <div className="kb-doc-main">
                <div className="kb-doc-name" title={doc.filename}>
                  {doc.filename}
                </div>
                <div className="kb-doc-meta">
                  <DocStatus doc={doc} progress={live[doc.id]} />
                </div>
                {doc.status === "processing" && live[doc.id]?.stage === "embedding" ? (
                  <div
                    className="kb-progress"
                    role="progressbar"
                    aria-label={`Indexing ${doc.filename}`}
                    aria-valuemin={0}
                    aria-valuemax={100}
                    aria-valuenow={live[doc.id]?.percent ?? 0}
                  >
                    <div style={{ width: `${live[doc.id]?.percent ?? 0}%` }} />
                  </div>
                ) : null}
                {doc.status === "ready" && doc.summaryStatus === "failed" && doc.summaryError ? (
                  <div className="kb-doc-error">Summaries: {doc.summaryError}</div>
                ) : null}
                {(doc.status === "failed" || doc.status === "cancelled") && doc.error ? (
                  <div className="kb-doc-error">{doc.error}</div>
                ) : null}
              </div>
              <div className="kb-doc-actions">
                {doc.status === "pending" || doc.status === "processing" ? (
                  <button
                    type="button"
                    className="btn-sm btn-ghost"
                    onClick={() => void cancel(doc.id)}
                    aria-label={`Cancel indexing ${doc.filename}`}
                  >
                    Cancel
                  </button>
                ) : null}
                {doc.status === "ready" &&
                (doc.summaryStatus === "pending" || doc.summaryStatus === "running") ? (
                  <button
                    type="button"
                    className="btn-sm btn-ghost"
                    onClick={() => void cancel(doc.id)}
                    aria-label={`Stop summarizing ${doc.filename}`}
                    title="Stop writing summaries; the document stays searchable"
                  >
                    Stop
                  </button>
                ) : null}
                {doc.status === "failed" || doc.status === "cancelled" ? (
                  <button
                    type="button"
                    className="btn-sm btn-ghost"
                    onClick={() => void reindex(doc.id)}
                  >
                    Reindex
                  </button>
                ) : null}
                <button
                  type="button"
                  className="btn-icon"
                  aria-label={`Delete ${doc.filename}`}
                  title="Delete"
                  onClick={() => void remove(doc.id)}
                >
                  <TrashIcon />
                </button>
              </div>
            </li>
          ))}
        </ul>
      )}

      <KbPasteDialog open={pasting} onSubmit={addPasted} onCancel={() => setPasting(false)} />

      {dragActive ? (
        <div className="kb-dropzone-overlay">Drop to add to this collection</div>
      ) : null}
    </div>
  );
}

/** What an indexing document is doing: queued, reading, or indexing n%. */
function indexingLabel(doc: KbDocument, progress?: Pick<KbProgress, "stage" | "percent">): string {
  if (doc.status === "pending") return "Queued";
  if (progress?.stage === "embedding") return `Indexing ${progress.percent ?? 0}%`;
  return "Reading…";
}

/** The summaries' state for a searchable document; nothing once they are written. */
function summaryLabel(doc: KbDocument): string | null {
  switch (doc.summaryStatus) {
    case "pending":
      return "Summaries queued";
    case "running":
      return doc.summaryTotal > 0
        ? `Summarizing ${doc.summaryDone}/${doc.summaryTotal}`
        : "Summarizing…";
    case "failed":
      return "Summaries failed";
    case "cancelled":
      return "Summaries stopped";
    default:
      return null;
  }
}

/** The status line for one document: a badge plus a short summary. */
function DocStatus({
  doc,
  progress,
}: {
  doc: KbDocument;
  progress?: Pick<KbProgress, "stage" | "percent">;
}) {
  if (doc.status === "pending" || doc.status === "processing") {
    return (
      <>
        <span className="badge badge-warning kb-badge-pulse">{indexingLabel(doc, progress)}</span>
        <span className="muted">{formatSize(doc.byteSize)}</span>
      </>
    );
  }
  if (doc.status === "cancelled")
    return <span className="badge badge-warning">Cancelled · file retained</span>;
  if (doc.status === "failed") {
    return <span className="badge badge-danger">Failed</span>;
  }
  const kind = doc.extractor === "ocr" ? "OCR" : "Text";
  const summaries = summaryLabel(doc);
  return (
    <>
      <span className="badge badge-success">{summaries ? "Searchable" : "Ready"}</span>
      {summaries ? (
        <span
          className={`badge ${doc.summaryStatus === "failed" ? "badge-danger" : "badge-warning"}${doc.summaryStatus === "running" ? " kb-badge-pulse" : ""}`}
        >
          {summaries}
        </span>
      ) : null}
      <span className="badge badge-accent">{kind}</span>
      <span className="muted">
        {doc.chunkCount} chunk{doc.chunkCount === 1 ? "" : "s"}
        {doc.pageCount > 1 ? ` · ${doc.pageCount} pages` : ""} · {formatSize(doc.byteSize)}
      </span>
    </>
  );
}
