import { listen } from "@tauri-apps/api/event";
import { open as openDialog } from "@tauri-apps/plugin-dialog";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { agentListModels } from "../lib/agent";
import { useWindowFileDrop } from "../lib/fileDrop";
import { TRANSLATE_LANGUAGES, translateInstruction } from "../lib/languages";
import { type NodeKind, reconcileLinks } from "../lib/links";
import {
  type Attachment,
  assignNotesToFolders,
  assignNoteToFolder,
  attachDroppedFile,
  attachFile,
  cancelNotionImport,
  classifyNotesIntoFolders,
  createFolder,
  createNote,
  createRecordingSummaryNote,
  deleteAllNotes,
  deleteNote,
  discardRecording,
  type Folder,
  type FolderSuggestion,
  finishRecording,
  getNote,
  getNoteTurns,
  importNotion,
  listAttachments,
  listFolders,
  listNotes,
  listRecordingResults,
  type NoteDetail,
  type NoteSummary,
  openAttachment,
  pauseRecording,
  type RecordingResult,
  type RecoverableRecording,
  recordingStatus,
  recoverRecording,
  removeAttachment,
  resumeRecording,
  retryProcessing,
  scanRecoverableRecordings,
  searchNotes,
  setNoteParent,
  startRecording,
  type TranscriptTurn,
  updateNote,
} from "../lib/notes";
import { aiTransform } from "../lib/transform";
import { ConfirmDialog, Modal, PromptDialog, TypeToConfirmDialog } from "../ui/dialogs";
import {
  ChevronDownIcon,
  MeetingIcon,
  MoreIcon,
  NotesIcon,
  PaperclipIcon,
  PlusIcon,
  RecordIcon,
  SearchIcon,
  StopIcon,
  TrashIcon,
} from "../ui/icons";
import { BacklinksPanel } from "./BacklinksPanel";
import { BlockEditorLazy, type MentionItem } from "./BlockEditorLazy";
import { BrainDumpDialog } from "./BrainDumpDialog";
import { type MentionTarget, parseInitialContent } from "./blockDocument";
import { NoteBanners } from "./NoteBanners";
import "./notes-chrome.css";
import { Markdown } from "../ui/Markdown";
import { useKeepInViewport } from "../ui/menuPosition";
import { SidePanel, SidePanelToggle, useWideLayout } from "../ui/SidePanel";
import { useMenuKeyboard } from "../ui/useMenuKeyboard";
import { useTabList } from "../ui/useTabList";
import { DocumentSaveQueue, type DocumentSaveStatus } from "./documentSaveQueue";
import { splitFolders } from "./folders";
import {
  AUTO_TITLE_DEBOUNCE_MS,
  AUTO_TITLE_INSTRUCTION,
  AUTO_TITLE_MIN_CHARS,
  extOf,
  formatBytes,
  formatElapsed,
  formatWhen,
  SORT_INSTRUCTION,
  sanitizeAutoTitle,
  WAVE,
} from "./format";
import { NoteTree } from "./NoteRow";

type NoteDraft = { detail: NoteDetail; mentions: MentionTarget[] | null };
const noteSaves = new DocumentSaveQueue<NoteDraft>("note", async (id, draft, revision) => {
  const savedRevision = await updateNote(
    id,
    {
      title: draft.detail.title,
      bodyMd: draft.detail.bodyMd,
      manualNotes: draft.detail.manualNotes,
      documentJson: draft.detail.documentJson,
    },
    revision,
  );
  if (draft.mentions) {
    await reconcileLinks(
      "note",
      id,
      draft.mentions.map((m) => ({ kind: m.kind as NodeKind, id: m.id })),
    ).catch(() => {});
  }
  return savedRevision;
});

// Re-export so existing consumers (legacy imports / tests) keep working without
// churn during the world-class refactor.
export { splitFolders } from "./folders";

/** Notes workspace: a list panel (recorder, banners, folders, notes) beside an
 * editor panel (title, live capture, note body, transcript). */
/** When another surface (e.g. Galaxy) asks to open a specific note, App passes
 * its id here; the workspace opens it on mount/change, then clears the request. */
export function NotesWorkspace({
  openNoteId,
  onOpenConsumed,
  active = true,
}: {
  openNoteId?: string | null;
  onOpenConsumed?: () => void;
  /** Whether Notes is the tab on screen. The shell keeps hidden tabs mounted, so
   * window-wide listeners such as file drops must stand down while this is false. */
  active?: boolean;
} = {}) {
  const [notes, setNotes] = useState<NoteSummary[]>([]);
  const [folders, setFolders] = useState<Folder[]>([]);
  const [activeFolder, setActiveFolder] = useState<string | null>(null);
  const [openTabs, setOpenTabs] = useState<string[]>([]);
  const wide = useWideLayout();
  // Below the wide layout the list is a drawer over the editor.
  const [listOpen, setListOpen] = useState(false);
  const [activeNoteId, setActiveNoteId] = useState<string | null>(null);
  const [detail, setDetail] = useState<NoteDetail | null>(null);
  const [corruptNote, setCorruptNote] = useState<NoteDetail | null>(null);
  const [recordingResults, setRecordingResults] = useState<RecordingResult[]>([]);
  const [turns, setTurns] = useState<TranscriptTurn[]>([]);
  const [attachments, setAttachments] = useState<Attachment[]>([]);
  const [recorder, setRecorder] = useState<{ state: string; elapsedMs: number }>({
    state: "idle",
    elapsedMs: 0,
  });
  const [recoverables, setRecoverables] = useState<RecoverableRecording[]>([]);
  const [meeting, setMeeting] = useState<{ appName: string } | null>(null);
  const [upcoming, setUpcoming] = useState<{ title: string; startsInMin: number } | null>(null);
  const [livePreview, setLivePreview] = useState<string | null>(null);
  const [systemAudioWarning, setSystemAudioWarning] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [folderDialogOpen, setFolderDialogOpen] = useState(false);
  const [deleteTargetId, setDeleteTargetId] = useState<string | null>(null);
  const [clearAllOpen, setClearAllOpen] = useState(false);
  const [noteMenu, setNoteMenu] = useState<{ id: string; x: number; y: number } | null>(null);
  const [dragOverFolder, setDragOverFolder] = useState<string | null>(null);
  const [folderMenuOpen, setFolderMenuOpen] = useState(false);
  const [folderMenuFilter, setFolderMenuFilter] = useState("");
  const [moveFilter, setMoveFilter] = useState("");
  const folderMenuRef = useRef<HTMLDivElement | null>(null);
  // Local Ollama model to use for auto-title + sort. Loaded once on mount so
  // an untitled note can name itself within ~3s of body content appearing.
  // Stored without the "ollama:" provider prefix; aiTransform will re-prefix
  // when the provider is "local".
  const [localModel, setLocalModel] = useState<string>("");
  // AI folder-sort: null = idle; otherwise the review modal is open with the
  // model's proposed moves and a per-note accept toggle.
  const [sortReview, setSortReview] = useState<FolderSuggestion[] | null>(null);
  const [sortRejected, setSortRejected] = useState<Set<string>>(() => new Set());
  const [sortingFolders, setSortingFolders] = useState(false);
  const [filter, setFilter] = useState("");
  const [searchResults, setSearchResults] = useState<NoteSummary[]>([]);
  const [sortPreview, setSortPreview] = useState<string | null>(null);
  // Render a bounded prefix of a very long note list and let the user expand —
  // avoids building thousands of DOM rows for the pathological "10k notes" case
  // without a full virtualization dependency or risking drag-drop/menu wiring.
  const [showAllNotes, setShowAllNotes] = useState(false);
  const [sorting, setSorting] = useState(false);
  // Brain-dump → coherent notes. Open with an optional seed (a note's body) and
  // source note id (offer to delete the original after splitting).
  const [brainDump, setBrainDump] = useState<{
    seedText?: string;
    sourceNoteId?: string | null;
  } | null>(null);
  const [editorEpoch, setEditorEpoch] = useState(0);
  const [appendRequest, setAppendRequest] = useState<
    { token: number; markdown: string } | undefined
  >(undefined);
  const appendTokenRef = useRef(0);
  const [saveState, setSaveState] = useState<DocumentSaveStatus["state"]>("idle");
  const [expanded, setExpanded] = useState<Set<string>>(() => new Set());
  const [notice, setNotice] = useState<string | null>(null);
  const [importing, setImporting] = useState(false);
  const [importErrors, setImportErrors] = useState<string[]>([]);
  const activeNoteRef = useRef<string | null>(null);
  activeNoteRef.current = activeNoteId;
  const savedDetailRef = useRef<NoteDetail | null>(null);
  const menuRef = useRef<HTMLDivElement | null>(null);
  useKeepInViewport(menuRef, noteMenu);
  useMenuKeyboard(menuRef, noteMenu !== null, () => setNoteMenu(null));
  // The folder dropdown's wrapper also holds its trigger, so the keyboard
  // behaviour needs the menu element itself.
  const folderMenuListRef = useRef<HTMLDivElement | null>(null);
  useMenuKeyboard(folderMenuListRef, folderMenuOpen, () => setFolderMenuOpen(false));
  const mentionsRef = useRef<MentionTarget[]>([]);
  const deletedNoteIds = useRef(new Set<string>());
  // Mirrors `detail` so the debounced auto-title callback below can read the
  // truly-current title/id when it fires, not a stale render-time closure.
  const detailRef = useRef<NoteDetail | null>(null);
  detailRef.current = detail;
  const autoTitleTimer = useRef<ReturnType<typeof setTimeout> | null>(null);

  // Close the note context menu on any click outside it, or on Escape.
  useEffect(() => {
    if (!noteMenu) return;
    setMoveFilter("");
    const onDown = (e: MouseEvent) => {
      if (menuRef.current && e.target instanceof Node && menuRef.current.contains(e.target)) {
        return;
      }
      setNoteMenu(null);
    };
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") setNoteMenu(null);
    };
    document.addEventListener("mousedown", onDown);
    document.addEventListener("keydown", onKey);
    return () => {
      document.removeEventListener("mousedown", onDown);
      document.removeEventListener("keydown", onKey);
    };
  }, [noteMenu]);

  // Close the folder-overflow dropdown on any click outside it, or on Escape.
  useEffect(() => {
    if (!folderMenuOpen) return;
    const onDown = (e: MouseEvent) => {
      if (
        folderMenuRef.current &&
        e.target instanceof Node &&
        folderMenuRef.current.contains(e.target)
      ) {
        return;
      }
      setFolderMenuOpen(false);
    };
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") setFolderMenuOpen(false);
    };
    document.addEventListener("mousedown", onDown);
    document.addEventListener("keydown", onKey);
    return () => {
      document.removeEventListener("mousedown", onDown);
      document.removeEventListener("keydown", onKey);
    };
  }, [folderMenuOpen]);

  const refreshNotes = useCallback(async () => {
    try {
      const [n, f] = await Promise.all([listNotes(), listFolders()]);
      setNotes(n);
      setFolders(f);
    } catch (e) {
      setError(String(e));
    }
  }, []);

  /** Move a note to a folder (or out of one). Used by both drag-drop and the
   * right-click menu. Keeps an open note's detail in sync. */
  const moveNote = useCallback(
    async (noteId: string, folderId: string | null) => {
      try {
        await assignNoteToFolder(noteId, folderId);
        await refreshNotes();
        if (savedDetailRef.current?.id === noteId) {
          savedDetailRef.current = { ...savedDetailRef.current, folderId };
        }
        setDetail((d) => (d && d.id === noteId ? { ...d, folderId } : d));
      } catch (e) {
        setError(String(e));
      }
    },
    [refreshNotes],
  );

  const openReqRef = useRef(0);
  const openNote = useCallback(async (id: string) => {
    // Monotonic request token: a rapid A→B click must not let A's slower
    // response overwrite B's editor.
    void noteSaves.flushAll();
    const req = ++openReqRef.current;
    setActiveNoteId(id);
    setSaveState("idle");
    setCorruptNote(null);
    setOpenTabs((tabs) => (tabs.includes(id) ? tabs : [...tabs, id]));
    try {
      await noteSaves.flush(id);
      const [nextDetail, nextTurns, nextAttachments, nextResults] = await Promise.all([
        getNote(id),
        getNoteTurns(id),
        listAttachments(id),
        listRecordingResults(id),
      ]);
      if (openReqRef.current !== req) return; // superseded by a newer open
      savedDetailRef.current = nextDetail;
      const recovered = noteSaves.restore(id);
      const displayDetail = recovered ? { ...nextDetail, ...recovered.value.detail } : nextDetail;
      try {
        parseInitialContent(displayDetail.documentJson);
      } catch (error) {
        setDetail(null);
        setCorruptNote(displayDetail);
        setError(String(error));
        return;
      }
      setDetail(displayDetail);
      setSaveState(noteSaves.get(id).state);
      if (recovered) setError(noteSaves.get(id).error ?? "Recovered unsaved note draft.");
      setTurns(nextTurns);
      setRecordingResults(nextResults ?? []);
      setAttachments(nextAttachments);
    } catch (e) {
      if (openReqRef.current === req) setError(String(e));
    }
  }, []);

  // Honour an external open request (e.g. Galaxy's "Open"), then clear it.
  useEffect(() => {
    if (!openNoteId) return;
    void openNote(openNoteId);
    onOpenConsumed?.();
  }, [openNoteId, openNote, onOpenConsumed]);

  /** F15: resolve a mentioned node's text and apply the instruction to it. Only
   * notes are resolvable today; returns "" (insert nothing) on any failure. */
  const runInlineCommand = useCallback(
    async (mention: { kind: string; id: string; label: string }, instruction: string) => {
      try {
        if (mention.kind !== "note") return "";
        const target = await getNote(mention.id);
        const source = target.bodyMd.trim();
        if (!source) {
          setError(`"${mention.label || "That note"}" has no text to use yet.`);
          return "";
        }
        return await aiTransform(source, instruction);
      } catch (e) {
        setError(String(e));
        return "";
      }
    },
    [],
  );

  /** Translate a note and append the result side-by-side within the same note,
   * as new blocks after the original (which is left intact). Opens the note
   * first so the translation lands in its live editor. */
  const translateNote = useCallback(
    async (id: string, lang: string) => {
      setNoteMenu(null);
      try {
        if (activeNoteRef.current !== id) await openNote(id);
        const note = await getNote(id);
        const source = note.bodyMd.trim();
        if (!source) {
          setError("This note has no text to translate yet.");
          return;
        }
        setNotice(`Translating to ${lang}…`);
        const translated = await aiTransform(source, translateInstruction(lang));
        // The user may have navigated away during the model call; only append
        // if the note is still the open one.
        if (activeNoteRef.current !== id) {
          setNotice(null);
          return;
        }
        appendTokenRef.current += 1;
        setAppendRequest({
          token: appendTokenRef.current,
          markdown: `## ${lang}\n\n${translated}`,
        });
        setNotice(`Translated to ${lang}.`);
      } catch (e) {
        setNotice(null);
        setError(String(e));
      }
    },
    [openNote],
  );

  /** Create a new page nested under `parentId`, open it, and expand the parent. */
  const addSubPage = useCallback(
    async (parentId: string) => {
      try {
        const note = await createNote("New note", parentId);
        await refreshNotes();
        setExpanded((s) => new Set(s).add(parentId));
        await openNote(note.id);
      } catch (e) {
        setError(String(e));
      }
    },
    [refreshNotes, openNote],
  );

  /** Move a nested note back to the top level (F3). */
  const moveToTopLevel = useCallback(
    async (noteId: string) => {
      try {
        await setNoteParent(noteId, null);
        await refreshNotes();
      } catch (e) {
        setError(String(e));
      }
    },
    [refreshNotes],
  );

  /** Import an unzipped Notion export folder as a page tree (F4). */
  const importFromNotion = useCallback(async () => {
    try {
      const picked = await openDialog({
        directory: true,
        title: "Choose your unzipped Notion export folder",
      });
      if (!picked || Array.isArray(picked)) return;
      setImporting(true);
      setImportErrors([]);
      setNotice("Importing from Notion…");
      const report = await importNotion(picked);
      await refreshNotes();
      const pages = `${report.pagesCreated} page${report.pagesCreated === 1 ? "" : "s"}`;
      const links = report.linksResolved
        ? `, ${report.linksResolved} link${report.linksResolved === 1 ? "" : "s"}`
        : "";
      const skipped = report.skipped ? ` (${report.skipped} skipped)` : "";
      const existing = report.alreadyImported ? `, ${report.alreadyImported} already imported` : "";
      setImportErrors(report.errors ?? []);
      setNotice(
        `${report.cancelled ? "Import cancelled. Saved" : "Imported"} ${pages} from Notion${links}${existing}${skipped}.`,
      );
    } catch (e) {
      setNotice(null);
      setError(String(e));
    } finally {
      setImporting(false);
    }
  }, [refreshNotes]);

  /** Create a blank note and open it, ready to type or dictate into (hold Right
   * Shift). Lands in "All notes" unless a folder is active. */
  const createNewNote = useCallback(async () => {
    try {
      const note = await createNote("New note");
      if (activeFolder) await assignNoteToFolder(note.id, activeFolder);
      await refreshNotes();
      await openNote(note.id);
    } catch (e) {
      setError(String(e));
    }
  }, [activeFolder, refreshNotes, openNote]);

  /** AI folder-sort (suggest-then-confirm): ask the local model which existing
   * folder each unfoldered note best fits, then open the review modal. Notes
   * the model is unsure about are left out of the proposal, never force-moved. */
  const runFolderSort = useCallback(async () => {
    if (folders.length === 0) {
      setNotice("Create a folder first, then Arya can sort notes into it.");
      return;
    }
    const targets = notes.filter((n) => !n.folderId).map((n) => n.id);
    if (targets.length === 0) {
      setNotice("Every note is already in a folder.");
      return;
    }
    setSortingFolders(true);
    setNotice(`Sorting ${targets.length} note${targets.length === 1 ? "" : "s"}…`);
    try {
      const suggestions = await classifyNotesIntoFolders(targets);
      setSortingFolders(false);
      setNotice(null);
      if (suggestions.length === 0) {
        setNotice("No confident folder matches — nothing to suggest.");
        return;
      }
      setSortRejected(new Set());
      setSortReview(suggestions);
    } catch (e) {
      setSortingFolders(false);
      setNotice(null);
      setError(String(e));
    }
  }, [folders, notes]);

  /** Apply the accepted rows from the sort review in one transaction. */
  const applyFolderSort = useCallback(async () => {
    if (!sortReview) return;
    const accepted = sortReview.filter((s) => !sortRejected.has(s.noteId));
    try {
      if (accepted.length > 0) {
        await assignNotesToFolders(accepted);
        await refreshNotes();
      }
      setSortReview(null);
      setNotice(
        accepted.length > 0
          ? `Sorted ${accepted.length} note${accepted.length === 1 ? "" : "s"} into folders.`
          : null,
      );
    } catch (e) {
      setError(String(e));
    }
  }, [sortReview, sortRejected, refreshNotes]);

  const refreshAttachments = useCallback(async (noteId: string) => {
    try {
      setAttachments(await listAttachments(noteId));
    } catch (e) {
      setError(String(e));
    }
  }, []);

  const attachFiles = useCallback(
    async (noteId: string, paths: string[]) => {
      for (const path of paths) {
        try {
          await attachFile(noteId, path);
        } catch (e) {
          setError(String(e));
        }
      }
      if (activeNoteRef.current === noteId) await refreshAttachments(noteId);
    },
    [refreshAttachments],
  );

  const pickAttachments = useCallback(async () => {
    const noteId = activeNoteRef.current;
    if (!noteId) return;
    try {
      const picked = await openDialog({ multiple: true, title: "Attach files" });
      const paths = Array.isArray(picked) ? picked : picked ? [picked] : [];
      if (paths.length > 0) await attachFiles(noteId, paths);
    } catch (e) {
      setError(String(e));
    }
  }, [attachFiles]);

  // Attach files dropped anywhere on the window to the open note, but only while
  // Notes is on screen: a drop meant for another tab must not land here too.
  const dragActive = useWindowFileDrop(
    (files) => {
      const noteId = activeNoteRef.current;
      if (!noteId) return;
      void (async () => {
        for (const file of files) {
          try {
            await attachDroppedFile(noteId, file);
          } catch (e) {
            setError(String(e));
          }
        }
        if (activeNoteRef.current === noteId) await refreshAttachments(noteId);
      })();
    },
    active && activeNoteId !== null,
  );

  useEffect(() => {
    void refreshNotes();
    void scanRecoverableRecordings()
      .then(setRecoverables)
      .catch(() => {});
    // Load the agent's Ollama model list so auto-title and sort can call a
    // model that's actually installed (otherwise they fall back to a default
    // that almost never exists locally and silently fail).
    void agentListModels()
      .then((list) => {
        const qualified = list[0] ?? "";
        // agentListModels returns "ollama:<name>"; aiTransform re-prefixes when
        // provider is "local", so we strip the provider prefix here.
        setLocalModel(qualified.replace(/^ollama:/, "").replace(/^openai:/, ""));
      })
      .catch(() => {});
    const unlisten = listen<{ noteId: string; status: string }>("note:processing", (event) => {
      void refreshNotes();
      if (event.payload.status === "ready") {
        setLivePreview(null);
        const id = event.payload.noteId;
        if (activeNoteRef.current === id) {
          void Promise.all([getNoteTurns(id), listRecordingResults(id)])
            .then(([nextTurns, results]) => {
              if (activeNoteRef.current !== id) return;
              setTurns(nextTurns);
              setRecordingResults(results ?? []);
              // A clean buffer can safely reload the saved canonical document.
              if (["saved", "idle"].includes(noteSaves.get(id).state)) void openNote(id);
            })
            .catch((error) => setError(String(error)));
        }
      }
    });
    const unlistenMeeting = listen<{ appName: string }>("meeting:detected", (event) => {
      setMeeting(event.payload);
    });
    const unlistenCleared = listen("meeting:cleared", () => setMeeting(null));
    const unlistenUpcoming = listen<{ title: string; startsInMin: number }>(
      "calendar:upcoming",
      (event) => setUpcoming(event.payload),
    );
    const unlistenPreview = listen<{ noteId: string; text: string }>("note:live-preview", (event) =>
      setLivePreview(event.payload.text),
    );
    const unlistenSystemWarn = listen<string>("recording:system-audio-unavailable", (event) =>
      setSystemAudioWarning(event.payload),
    );
    const poll = setInterval(() => {
      void recordingStatus()
        .then((s) => {
          setRecorder({ state: s.state, elapsedMs: s.elapsedMs });
          if (s.warning) setError(s.warning);
        })
        .catch(() => {});
    }, 500);
    return () => {
      void unlisten.then((fn) => fn());
      void unlistenMeeting.then((fn) => fn());
      void unlistenCleared.then((fn) => fn());
      void unlistenUpcoming.then((fn) => fn());
      void unlistenPreview.then((fn) => fn());
      void unlistenSystemWarn.then((fn) => fn());
      clearInterval(poll);
      void noteSaves.flushAll();
    };
  }, [refreshNotes, openNote]);

  // Debounced content filter: searches titles + bodies + transcripts server-side.
  useEffect(() => {
    const q = filter.trim();
    if (!q) {
      setSearchResults([]);
      return;
    }
    const t = setTimeout(() => {
      void searchNotes(q)
        .then(setSearchResults)
        .catch(() => {});
    }, 180);
    return () => clearTimeout(t);
  }, [filter]);

  const closeTab = (id: string) => {
    setOpenTabs((tabs) => tabs.filter((t) => t !== id));
    if (activeNoteId === id) {
      openReqRef.current += 1;
      setCorruptNote(null);
      setActiveNoteId(null);
      setDetail(null);
      savedDetailRef.current = null;
      setTurns([]);
      setRecordingResults([]);
    }
  };

  useEffect(() => {
    const unsubscribe = noteSaves.subscribe((id) => {
      const status = noteSaves.get(id);
      if (activeNoteRef.current === id) {
        setSaveState(status.state);
        if (status.error) setError(status.error);
        if (status.state === "saved") {
          const revision = noteSaves.revision(id);
          setDetail((current) =>
            current?.id === id && revision !== undefined ? { ...current, revision } : current,
          );
          setError(null);
        }
      }
      if (status.state === "saved") void refreshNotes();
    });
    const flush = () => void noteSaves.flushAll();
    window.addEventListener("pagehide", flush);
    return () => {
      unsubscribe();
      window.removeEventListener("pagehide", flush);
      flush();
    };
  }, [refreshNotes]);

  const editDetail = (
    fields: Partial<Pick<NoteDetail, "title" | "bodyMd" | "manualNotes" | "documentJson">>,
  ) => {
    const current = detailRef.current;
    if (!current) return;
    const next = { ...current, ...fields };
    detailRef.current = next;
    setDetail(next);
    const mentions =
      fields.documentJson !== undefined
        ? [...mentionsRef.current]
        : (noteSaves.restore(next.id)?.value.mentions ?? null);
    noteSaves.stage(next.id, { detail: next, mentions }, next.revision);
  };
  // Mirrors `editDetail` so a callback that was frozen (via useCallback with
  // stable deps) long before this render can still reach the CURRENT
  // implementation at fire time, instead of a stale one whose own closed-over
  // `detail` is permanently the value from whenever that callback was first
  // created (e.g. null, on the component's very first render).
  const editDetailRef = useRef(editDetail);
  editDetailRef.current = editDetail;

  /** F-auto-title: once an untitled note has enough body content, ask the
   * (local by default) model for a short title — debounced so it fires once
   * typing pauses, not on every keystroke, and only while the title is still
   * exactly the unedited "New note" default. Re-checks both the note id and
   * the title at fire time (via `detailRef`) so a note switch, a manual
   * rename, or a prior auto-title landing first never gets clobbered by a
   * late response. Applies the result through `editDetailRef.current` rather
   * than `editDetail` directly: this callback is created once (stable `[]`
   * deps, so the debounce timer survives re-renders) and would otherwise
   * permanently hold the `editDetail` closure from whichever render first
   * created it — on first mount that closure's own `detail` is `null`
   * forever, so every apply would silently no-op via editDetail's own early
   * `if (!detail) return`. Reading through the ref always gets the current
   * implementation instead. */
  const scheduleAutoTitle = useCallback(
    (noteId: string, bodyMd: string) => {
      if (autoTitleTimer.current) clearTimeout(autoTitleTimer.current);
      if (bodyMd.trim().length < AUTO_TITLE_MIN_CHARS) return;
      autoTitleTimer.current = setTimeout(() => {
        void aiTransform(bodyMd, AUTO_TITLE_INSTRUCTION, "local", localModel || undefined)
          .then((result) => {
            const title = sanitizeAutoTitle(result);
            const current = detailRef.current;
            if (title && current?.id === noteId && current.title === "New note") {
              editDetailRef.current({ title });
            }
          })
          .catch(() => {
            // Silent: this is a background nicety, not a user-initiated action.
            // Ollama being unavailable should never surface as a note error.
          });
      }, AUTO_TITLE_DEBOUNCE_MS);
    },
    [localModel],
  );

  const onRecord = async (sourceMode?: "microphone-only" | "microphone-and-system") => {
    try {
      if (recorder.state === "idle") {
        setSystemAudioWarning(null);
        setLivePreview(null);
        const noteId = await startRecording(activeNoteId ?? undefined, sourceMode);
        setMeeting(null);
        await refreshNotes();
        await openNote(noteId);
      } else {
        await finishRecording();
      }
    } catch (e) {
      setError(String(e));
      void scanRecoverableRecordings()
        .then(setRecoverables)
        .catch(() => {});
    }
  };

  // Nodes offered in the editor's `@`-mention menu (notes for now; other node
  // kinds join as those surfaces land). The open note can't mention itself.
  const mentionItems = useMemo<MentionItem[]>(
    () =>
      notes
        .filter((n) => n.id !== detail?.id)
        .map((n) => ({ kind: "note" as const, id: n.id, label: n.title })),
    [notes, detail?.id],
  );

  const baseNotes = filter.trim() ? searchResults : notes;
  // "All notes" is the unfiled bucket: a note lives in exactly one place —
  // there, or in a single folder. Moving it to a folder removes it from here.
  // Memoized: every keystroke re-renders the workspace, and re-filtering +
  // re-sorting the whole list each time is the dominant per-keystroke cost for
  // a large note collection.
  const visibleNotes = useMemo(
    () =>
      baseNotes
        .filter((n) => (activeFolder ? n.folderId === activeFolder : !n.folderId))
        .slice()
        // Guarantee newest-first regardless of source ordering.
        .sort((a, b) => b.createdAt.localeCompare(a.createdAt)),
    [baseNotes, activeFolder],
  );

  // F3 nesting: a page tree for browse mode (no filter). Roots are the
  // folder-visible notes with no visible parent; children nest beneath them
  // (from the full list, so a child shows even if its folder differs).
  const treeMode = !filter.trim();
  const { visible: visibleFolders, overflow: overflowFolders } = splitFolders(
    folders,
    activeFolder,
  );
  const sortAccepted = sortReview?.filter((s) => !sortRejected.has(s.noteId)) ?? [];
  const { noteIds, childrenByParent } = useMemo(() => {
    const noteIds = new Set(notes.map((n) => n.id));
    const childrenByParent = new Map<string, NoteSummary[]>();
    for (const n of notes) {
      if (n.parentNoteId && noteIds.has(n.parentNoteId)) {
        const siblings = childrenByParent.get(n.parentNoteId) ?? [];
        siblings.push(n);
        childrenByParent.set(n.parentNoteId, siblings);
      }
    }
    return { noteIds, childrenByParent };
  }, [notes]);
  const rootNotes = useMemo(
    () => visibleNotes.filter((n) => !n.parentNoteId || !noteIds.has(n.parentNoteId)),
    [visibleNotes, noteIds],
  );
  const listSource = treeMode ? rootNotes : visibleNotes;
  const NOTE_LIST_CAP = 300;

  const toggleExpand = (id: string) =>
    setExpanded((s) => {
      const next = new Set(s);
      if (next.has(id)) next.delete(id);
      else next.add(id);
      return next;
    });

  /** A folder tab: click to filter, and a drop target for dragging a note in. */
  const folderChip = (folder: Folder) => (
    <button
      key={folder.id}
      type="button"
      className={`${activeFolder === folder.id ? "btn-sm btn-primary" : "btn-sm btn-ghost"}${
        dragOverFolder === folder.id ? " drop-hot" : ""
      }`}
      onClick={() => setActiveFolder(folder.id)}
      onDragOver={(e) => {
        e.preventDefault();
        setDragOverFolder(folder.id);
      }}
      onDragLeave={() => setDragOverFolder((f) => (f === folder.id ? null : f))}
      onDrop={(e) => {
        e.preventDefault();
        const id = e.dataTransfer.getData("text/plain");
        setDragOverFolder(null);
        if (id) void moveNote(id, folder.id);
      }}
    >
      {folder.name}
    </button>
  );

  const renderNoteRows = (items: NoteSummary[]): React.JSX.Element[] =>
    NoteTree({
      items,
      depth: 0,
      treeMode,
      expanded,
      childrenByParent,
      activeNoteId,
      onOpen: (id) => {
        setListOpen(false);
        return openNote(id);
      },
      onContextMenu: (note, x, y) => setNoteMenu({ id: note.id, x, y }),
      onToggleExpand: toggleExpand,
      onRequestDelete: (id) => setDeleteTargetId(id),
    });

  const tabTitle = (id: string) => notes.find((n) => n.id === id)?.title ?? "Note";
  const noteTabs = useTabList(openTabs, activeNoteId, (id) => void openNote(id));
  const recording = recorder.state !== "idle";
  const source = detail && recording ? "mic + system audio" : "";

  return (
    <div className="screen">
      {/* LIST PANEL */}
      <SidePanel
        id="notes-list-panel"
        label="Note list"
        width={314}
        wide={wide}
        open={listOpen}
        onClose={() => setListOpen(false)}
      >
        <div className="panel-head">
          <div className="spread hstack" style={{ marginBottom: 12 }}>
            <div className="panel-title">Notes</div>
            <div className="hstack" style={{ gap: 2 }}>
              {notes.length > 0 ? (
                <button
                  type="button"
                  className="btn-icon bare note-del-all"
                  aria-label="delete all notes"
                  title="Delete all notes"
                  onClick={() => setClearAllOpen(true)}
                >
                  <TrashIcon />
                </button>
              ) : null}
              <button
                type="button"
                className="btn-icon bare"
                aria-label="new note"
                title="New note"
                onClick={() => void createNewNote()}
              >
                <PlusIcon />
              </button>
            </div>
          </div>
          <div className="filter-field" style={{ marginBottom: 12 }}>
            <SearchIcon className="filter-icon" />
            <input
              aria-label="filter notes"
              placeholder="Filter notes by title or content…"
              value={filter}
              onChange={(e) => setFilter(e.target.value)}
            />
          </div>
          <div className="recorder-bar">
            {!recording ? (
              <>
                <button
                  type="button"
                  className="btn-primary"
                  onClick={() => void onRecord()}
                  aria-label="record"
                >
                  <RecordIcon /> Record
                </button>
                <button
                  type="button"
                  aria-label="record meeting"
                  title="Record microphone plus system audio"
                  onClick={() => void onRecord("microphone-and-system")}
                >
                  <MeetingIcon /> Meeting
                </button>
              </>
            ) : (
              <>
                <button
                  type="button"
                  className="btn-primary"
                  onClick={() => void onRecord()}
                  aria-label="Stop recording"
                >
                  <StopIcon /> Stop · {formatElapsed(recorder.elapsedMs)}
                </button>
                {recorder.state === "recording" ? (
                  <button type="button" className="btn-sm" onClick={() => void pauseRecording()}>
                    Pause
                  </button>
                ) : (
                  <button type="button" className="btn-sm" onClick={() => void resumeRecording()}>
                    Resume
                  </button>
                )}
              </>
            )}
          </div>
        </div>

        <div className="panel-body">
          <NoteBanners
            upcoming={upcoming}
            meeting={meeting}
            systemAudioWarning={systemAudioWarning}
            recoverables={recoverables}
            recording={recording}
            onRecordMeeting={() => void onRecord("microphone-and-system")}
            onDismissUpcoming={() => setUpcoming(null)}
            onDismissMeeting={() => setMeeting(null)}
            onRecover={(sessionId) => {
              void recoverRecording(sessionId).then(() => {
                setRecoverables((list) => list.filter((x) => x.sessionId !== sessionId));
                return refreshNotes();
              });
            }}
            onDiscard={(sessionId) => {
              void discardRecording(sessionId).then(() => {
                setRecoverables((list) => list.filter((x) => x.sessionId !== sessionId));
              });
            }}
          />

          {notice ? (
            <div
              className="banner"
              style={{
                margin: "0 8px 8px",
                background: "var(--accent-ghost)",
                color: "var(--accent)",
              }}
            >
              <span style={{ flex: 1 }}>{notice}</span>
              {importing ? (
                <button
                  type="button"
                  className="btn-sm btn-ghost"
                  onClick={() => void cancelNotionImport().catch((e) => setError(String(e)))}
                >
                  Cancel import
                </button>
              ) : null}
              <button
                type="button"
                className="tab-close bare"
                aria-label="dismiss"
                onClick={() => setNotice(null)}
              >
                ×
              </button>
            </div>
          ) : null}

          {importErrors.length > 0 ? (
            <details role="alert" style={{ margin: "0 8px 8px" }}>
              <summary>
                {importErrors.length} import issue{importErrors.length === 1 ? "" : "s"}
              </summary>
              <ul>
                {[...new Set(importErrors)].map((message) => (
                  <li key={message}>{message}</li>
                ))}
              </ul>
            </details>
          ) : null}

          <nav aria-label="folders" className="hstack wrap" style={{ padding: "4px 8px 8px" }}>
            <button
              type="button"
              className={`${activeFolder ? "btn-sm btn-ghost" : "btn-sm btn-primary"}${
                dragOverFolder === "__all__" ? " drop-hot" : ""
              }`}
              onClick={() => setActiveFolder(null)}
              onDragOver={(e) => {
                e.preventDefault();
                setDragOverFolder("__all__");
              }}
              onDragLeave={() => setDragOverFolder((f) => (f === "__all__" ? null : f))}
              onDrop={(e) => {
                e.preventDefault();
                const id = e.dataTransfer.getData("text/plain");
                setDragOverFolder(null);
                if (id) void moveNote(id, null);
              }}
            >
              All notes
            </button>
            {visibleFolders.map(folderChip)}
            {overflowFolders.length > 0 ? (
              <div className="folder-dd" ref={folderMenuRef}>
                <button
                  type="button"
                  className="btn-sm btn-ghost hstack"
                  aria-haspopup="true"
                  aria-expanded={folderMenuOpen}
                  title="More folders"
                  onClick={() => {
                    setFolderMenuFilter("");
                    setFolderMenuOpen((o) => !o);
                  }}
                >
                  More
                  <ChevronDownIcon />
                </button>
                {folderMenuOpen ? (
                  <div className="folder-menu" role="menu" ref={folderMenuListRef}>
                    {folders.length > 8 ? (
                      <input
                        // biome-ignore lint/a11y/noAutofocus: opening the folder menu should focus its filter
                        autoFocus
                        className="folder-menu-filter"
                        placeholder="Filter folders…"
                        value={folderMenuFilter}
                        onChange={(e) => setFolderMenuFilter(e.target.value)}
                        aria-label="Filter folders"
                      />
                    ) : null}
                    <div className="folder-menu-list">
                      {overflowFolders
                        .filter((f) =>
                          f.name.toLowerCase().includes(folderMenuFilter.trim().toLowerCase()),
                        )
                        .map((f) => (
                          <button
                            key={f.id}
                            type="button"
                            role="menuitem"
                            aria-current={activeFolder === f.id ? "true" : undefined}
                            onClick={() => {
                              setActiveFolder(f.id);
                              setFolderMenuOpen(false);
                            }}
                          >
                            {f.name}
                          </button>
                        ))}
                      {overflowFolders.filter((f) =>
                        f.name.toLowerCase().includes(folderMenuFilter.trim().toLowerCase()),
                      ).length === 0 ? (
                        <div className="folder-menu-empty">No folders match.</div>
                      ) : null}
                    </div>
                  </div>
                ) : null}
              </div>
            ) : null}
            <button
              type="button"
              className="btn-sm btn-ghost"
              aria-label="new folder"
              title="New folder"
              style={{ paddingInline: 9 }}
              onClick={() => setFolderDialogOpen(true)}
            >
              <PlusIcon />
            </button>
            <div className="hstack" style={{ marginLeft: "auto", gap: 4 }}>
              <button
                type="button"
                className="btn-sm btn-ghost"
                title="Turn a messy brain dump into coherent, separate notes"
                onClick={() => setBrainDump({})}
              >
                Brain dump
              </button>
              <button
                type="button"
                className="btn-sm btn-ghost"
                title="Sort unfoldered notes into folders with AI"
                disabled={sortingFolders}
                onClick={() => void runFolderSort()}
              >
                {sortingFolders ? "Sorting…" : "Auto-sort"}
              </button>
              <button
                type="button"
                className="btn-sm btn-ghost"
                title="Import an unzipped Notion export folder"
                disabled={importing}
                onClick={() => void importFromNotion()}
              >
                Import
              </button>
            </div>
          </nav>

          <ul aria-label="notes" className="plain">
            {renderNoteRows(showAllNotes ? listSource : listSource.slice(0, NOTE_LIST_CAP))}
            {listSource.length === 0 ? (
              <li className="empty">
                {filter.trim()
                  ? "No notes match your filter."
                  : "No notes yet. Press Record to capture one."}
              </li>
            ) : null}
          </ul>
          {listSource.length > NOTE_LIST_CAP && !showAllNotes ? (
            <button type="button" className="btn-sm" onClick={() => setShowAllNotes(true)}>
              Show all {listSource.length} notes
            </button>
          ) : null}
        </div>
      </SidePanel>

      {/* EDITOR PANEL */}
      <div className="panel panel-grow">
        {openTabs.length > 0 || !wide ? (
          <div className="panel-head hstack" style={{ paddingBottom: 8, gap: 8 }}>
            <SidePanelToggle
              controls="notes-list-panel"
              label="Note list"
              wide={wide}
              open={listOpen}
              onToggle={() => setListOpen((o) => !o)}
            />
            <div
              role="tablist"
              aria-label="open notes"
              className="tabstrip"
              style={{ margin: 0, border: "none", padding: 0, flex: 1, minWidth: 0 }}
            >
              {openTabs.map((id) => {
                const tab = noteTabs.tabProps(id);
                return (
                  <span key={id} className={id === activeNoteId ? "tab tab-current" : "tab"}>
                    <button
                      type="button"
                      className="tab bare"
                      {...tab}
                      aria-keyshortcuts="Delete"
                      onClick={() => void openNote(id)}
                      onKeyDown={(e) => {
                        // The × is out of the Tab order (one stop per tab list),
                        // so the key the Mac labels Delete closes the tab instead.
                        if (e.key === "Delete" || e.key === "Backspace") {
                          e.preventDefault();
                          closeTab(id);
                          return;
                        }
                        tab.onKeyDown(e);
                      }}
                    >
                      {tabTitle(id)}
                    </button>
                    {/* A tab list may hold only tabs, so the × is a pointer
                        shortcut hidden from assistive tech; Delete on the tab
                        does the same. */}
                    <button
                      type="button"
                      className="tab-close bare"
                      tabIndex={-1}
                      aria-hidden="true"
                      aria-label={`close ${tabTitle(id)}`}
                      onClick={() => closeTab(id)}
                    >
                      ×
                    </button>
                  </span>
                );
              })}
            </div>
          </div>
        ) : null}

        {corruptNote ? (
          <div className="panel-body" {...noteTabs.panelProps}>
            <p role="alert">{error}</p>
            <p>
              The original blocks remain untouched. You can copy the preserved data or recover the
              Markdown text into a separate note.
            </p>
            <textarea aria-label="Preserved note data" readOnly value={corruptNote.documentJson} />
            <button
              type="button"
              onClick={() => {
                const original = corruptNote;
                void createNote(`Recovered ${original.title}`)
                  .then(async (copy) => {
                    await updateNote(copy.id, {
                      bodyMd: original.bodyMd,
                      manualNotes: original.manualNotes,
                      documentJson: "",
                    });
                    await refreshNotes();
                    await openNote(copy.id);
                  })
                  .catch((e) => setError(String(e)));
              }}
            >
              Recover Markdown as new note
            </button>
          </div>
        ) : null}
        {!detail && !corruptNote && error ? <p role="alert">{error}</p> : null}
        {detail ? (
          <div
            className="panel-body note-doc"
            style={{ padding: "22px 28px 28px", maxWidth: 760, width: "100%", margin: "0 auto" }}
            {...noteTabs.panelProps}
          >
            {error ? (
              <p role="alert" style={{ marginBottom: 12 }}>
                {error}
              </p>
            ) : null}
            {dragActive ? (
              <div
                className="banner"
                style={{
                  marginBottom: 12,
                  background: "var(--accent-ghost)",
                  color: "var(--accent)",
                }}
              >
                Drop files to attach to this note
              </div>
            ) : null}
            {recording ? (
              <div className="hstack" style={{ marginBottom: 6 }}>
                <span
                  className="status-chip status--rec"
                  style={{ background: "var(--accent-ghost)" }}
                >
                  <span className="dot-pulse" />
                  Recording
                </span>
                <span className="mono muted" style={{ fontSize: 12 }}>
                  {formatElapsed(recorder.elapsedMs)}
                  {source ? ` · ${source}` : ""}
                </span>
              </div>
            ) : null}
            <div className="note-detail-head">
              <input
                aria-label="note title"
                className="note-title"
                value={detail.title}
                onChange={(e) => editDetail({ title: e.target.value })}
              />
              {saveState === "error" && detail ? (
                <>
                  <button type="button" onClick={() => void noteSaves.flush(detail.id)}>
                    Retry save
                  </button>
                  <button
                    type="button"
                    onClick={() => {
                      const draft = detail;
                      void createNote(`${draft.title} (recovered)`)
                        .then(async (created) => {
                          await updateNote(
                            created.id,
                            {
                              title: draft.title,
                              bodyMd: draft.bodyMd,
                              documentJson: draft.documentJson,
                              manualNotes: draft.manualNotes,
                            },
                            0,
                          );
                          noteSaves.forget(draft.id);
                          await refreshNotes();
                          await openNote(created.id);
                        })
                        .catch((e) => setError(String(e)));
                    }}
                  >
                    Save draft as new note
                  </button>
                </>
              ) : null}
              {saveState !== "idle" ? (
                <span className="note-savechip" data-state={saveState}>
                  {saveState === "saving"
                    ? "Saving…"
                    : saveState === "error"
                      ? "Unsaved draft"
                      : "Saved"}
                </span>
              ) : null}
              <button
                type="button"
                className="btn-icon bare note-more-btn"
                aria-label="Note options"
                title="Folder, delete, and more"
                onClick={(e) => {
                  const r = e.currentTarget.getBoundingClientRect();
                  setNoteMenu({ id: detail.id, x: r.right - 210, y: r.bottom + 4 });
                }}
              >
                <MoreIcon />
              </button>
            </div>
            <div className="note-meta">
              {[
                detail.folderId ? folders.find((f) => f.id === detail.folderId)?.name : null,
                formatWhen(detail.createdAt),
              ]
                .filter(Boolean)
                .join(" · ") || "Draft"}
            </div>
            {recording ? (
              <div className="waveform" style={{ margin: "12px 0" }} aria-hidden="true">
                {WAVE.map((b, i) => (
                  <span
                    // biome-ignore lint/suspicious/noArrayIndexKey: fixed decorative bar set
                    key={i}
                    style={{ height: b.h, animationDelay: b.d, animationDuration: b.t }}
                  />
                ))}
              </div>
            ) : null}
            {detail.calendarContext
              ? (() => {
                  try {
                    const ctx = JSON.parse(detail.calendarContext) as {
                      title: string;
                      attendees: string[];
                    };
                    return ctx.attendees.length > 0 ? (
                      <small style={{ display: "block", marginTop: 4 }}>
                        Attendees: {ctx.attendees.join(", ")}
                      </small>
                    ) : null;
                  } catch {
                    return null;
                  }
                })()
              : null}
            {detail.processingStatus === "failed" ? (
              <div className="banner banner-danger" role="alert" style={{ marginTop: 14 }}>
                <span>Processing failed: {detail.processingError}</span>
                <button
                  type="button"
                  className="btn-sm"
                  onClick={() => void retryProcessing(detail.id)}
                >
                  Retry
                </button>
              </div>
            ) : null}
            {recording && livePreview ? (
              <blockquote
                aria-label="live preview"
                className="live-preview"
                style={{ marginTop: 14 }}
              >
                {livePreview}
              </blockquote>
            ) : null}

            {/* The note is one document. The manual-notes capture only appears
                while recording — that's the only time you jot alongside a live
                transcript; afterwards it's folded into the note during
                processing, so a permanent second field just confused things. */}
            {recording ? (
              <label style={{ marginTop: 18 }}>
                Notes while recording
                <textarea
                  aria-label="manual notes"
                  value={detail.manualNotes}
                  onChange={(e) => editDetail({ manualNotes: e.target.value })}
                  rows={3}
                  style={{ marginTop: 6 }}
                />
              </label>
            ) : null}
            <div className="note-editor-field" style={{ marginTop: 14 }}>
              {detail.bodyMd.trim() ? (
                <div
                  className="hstack"
                  style={{ justifyContent: "flex-end", marginBottom: 6, gap: 4 }}
                >
                  <button
                    type="button"
                    className="btn-sm btn-ghost"
                    title="Split this dump into separate, single-topic notes"
                    onClick={() =>
                      setBrainDump({ seedText: detail.bodyMd, sourceNoteId: detail.id })
                    }
                  >
                    Split into notes
                  </button>
                  <button
                    type="button"
                    className="btn-sm btn-ghost"
                    disabled={sorting}
                    title="Reorganize this note into coherent sections"
                    onClick={() => {
                      if (sorting) return;
                      setSorting(true);
                      void aiTransform(detail.bodyMd, SORT_INSTRUCTION)
                        .then(setSortPreview)
                        .catch((e) => setError(String(e)))
                        .finally(() => setSorting(false));
                    }}
                  >
                    {sorting ? "Sorting…" : "Sort"}
                  </button>
                </div>
              ) : null}
              <BlockEditorLazy
                key={`${detail.id}:${editorEpoch}`}
                initialDocumentJson={detail.documentJson}
                initialBodyMd={detail.bodyMd}
                mentionItems={mentionItems}
                onChange={(documentJson, bodyMd, mentions) => {
                  if (deletedNoteIds.current.has(detail.id)) return;
                  if (activeNoteRef.current === detail.id) {
                    mentionsRef.current = mentions;
                    editDetail({ documentJson, bodyMd });
                    if (detail.title === "New note") scheduleAutoTitle(detail.id, bodyMd);
                  } else {
                    // The old editor may flush after selection changed. Preserve its
                    // snapshot under its own identity, never under the active note.
                    const base = noteSaves.restore(detail.id)?.value.detail ?? detail;
                    noteSaves.stage(
                      detail.id,
                      {
                        detail: { ...base, documentJson, bodyMd },
                        mentions,
                      },
                      base.revision,
                    );
                    void noteSaves.flush(detail.id);
                  }
                }}
                onOpenNode={(kind, id) => {
                  if (kind === "note") void openNote(id);
                }}
                onInlineCommand={runInlineCommand}
                appendRequest={appendRequest}
              />
            </div>
            <BacklinksPanel
              noteId={detail.id}
              notes={notes}
              onOpen={(kind, id) => {
                if (kind === "note") void openNote(id);
              }}
            />

            {attachments.length > 0 ? (
              <ul aria-label="attachments" className="plain" style={{ marginTop: 18 }}>
                {attachments.map((a) => (
                  <li
                    key={a.id}
                    className="card-sunken hstack spread"
                    style={{ padding: "7px 10px", margin: "5px 0" }}
                  >
                    <button
                      type="button"
                      className="hstack"
                      style={{
                        gap: 8,
                        minWidth: 0,
                        background: "none",
                        border: "none",
                        cursor: "pointer",
                        padding: 0,
                        textAlign: "left",
                      }}
                      title={`Open ${a.name}`}
                      onClick={() => void openAttachment(a.id).catch((e) => setError(String(e)))}
                    >
                      <span
                        className="mono"
                        style={{
                          fontSize: 10,
                          fontWeight: 600,
                          padding: "2px 5px",
                          borderRadius: 4,
                          background: "var(--surface-sunken)",
                          color: "var(--text-secondary)",
                          flexShrink: 0,
                        }}
                      >
                        {extOf(a.name)}
                      </span>
                      <span
                        style={{
                          overflow: "hidden",
                          textOverflow: "ellipsis",
                          whiteSpace: "nowrap",
                        }}
                      >
                        {a.name}
                      </span>
                      <span className="mono muted" style={{ fontSize: 11, flexShrink: 0 }}>
                        {formatBytes(a.sizeBytes)}
                      </span>
                    </button>
                    <button
                      type="button"
                      className="tab-close bare"
                      aria-label={`remove ${a.name}`}
                      onClick={() =>
                        void removeAttachment(a.id)
                          .then(() => refreshAttachments(a.noteId))
                          .catch((e) => setError(String(e)))
                      }
                    >
                      ×
                    </button>
                  </li>
                ))}
              </ul>
            ) : null}
            <div className="note-attach-row">
              <button
                type="button"
                className="btn-icon bare note-attach-btn"
                aria-label="Attach a file"
                title="Attach a file (or drop one onto this note)"
                onClick={() => void pickAttachments()}
              >
                <PaperclipIcon />
              </button>
            </div>

            {recordingResults.length > 0 ? (
              <section aria-label="Recording summaries">
                <h3>Recording summaries</h3>
                {recordingResults.map((result) => (
                  <details key={result.sessionId}>
                    <summary>
                      {result.title} · {new Date(result.createdAt).toLocaleString()}
                    </summary>
                    {!result.applied ? (
                      <p>Your note was preserved. This summary is saved separately.</p>
                    ) : null}
                    <Markdown text={result.bodyMd} />
                    <button
                      type="button"
                      onClick={() => {
                        void createRecordingSummaryNote(result.sessionId)
                          .then(async (id) => {
                            await refreshNotes();
                            await openNote(id);
                          })
                          .catch((error) => setError(String(error)));
                      }}
                    >
                      {result.summaryNoteId ? "Open summary note" : "Create summary note"}
                    </button>
                  </details>
                ))}
              </section>
            ) : null}
            {turns.length > 0 ? (
              <details style={{ marginTop: 22 }} open>
                <summary className="section-label" style={{ cursor: "pointer", marginBottom: 14 }}>
                  Transcript · {turns.length} turns
                </summary>
                <ul aria-label="transcript turns" className="transcript">
                  {turns.map((turn) => (
                    <li key={`${turn.sessionId ?? "legacy"}:${turn.turnIndex}`}>
                      <span className="ts">{formatElapsed(turn.startMs)}</span>
                      <div style={{ minWidth: 0 }}>
                        {turn.speaker ? <div className="speaker">{turn.speaker}</div> : null}
                        <div className="line">{turn.text}</div>
                      </div>
                    </li>
                  ))}
                </ul>
              </details>
            ) : null}
          </div>
        ) : (
          <div className="panel-body">
            <div className="empty note-empty">
              <span className="note-empty-icon">
                <NotesIcon />
              </span>
              <div className="note-empty-title">Your notes live here</div>
              <p>Select a note from the list, press Record to capture one, or start typing.</p>
              <button
                type="button"
                className="btn-sm btn-primary"
                onClick={() => void createNewNote()}
              >
                New note
              </button>
            </div>
          </div>
        )}
      </div>

      <PromptDialog
        open={folderDialogOpen}
        title="New folder"
        label="Folder name"
        placeholder="e.g. Work"
        submitLabel="Create folder"
        onSubmit={(name) => {
          setFolderDialogOpen(false);
          void createFolder(name).then(refreshNotes);
        }}
        onCancel={() => setFolderDialogOpen(false)}
      />
      <ConfirmDialog
        open={deleteTargetId !== null}
        title="Delete note?"
        message="This permanently removes the note and its transcript."
        confirmLabel="Delete note"
        danger
        onConfirm={() => {
          const id = deleteTargetId;
          setDeleteTargetId(null);
          if (id) {
            void noteSaves
              .flush(id)
              .then(() => deleteNote(id))
              .then(() => {
                deletedNoteIds.current.add(id);
                noteSaves.forget(id);
                closeTab(id);
                return refreshNotes();
              })
              .catch((e) => setError(String(e)));
          }
        }}
        onCancel={() => setDeleteTargetId(null)}
      />
      <TypeToConfirmDialog
        open={clearAllOpen}
        title="Delete all notes?"
        message="This permanently deletes every note, along with its transcript and attachments. This cannot be undone."
        phrase="confirm"
        confirmLabel="Delete all notes"
        onConfirm={() => {
          setClearAllOpen(false);
          void noteSaves
            .flushAll()
            .then(() => deleteAllNotes())
            .then(() => {
              // Everything the editor and list referenced is gone — reset it,
              // and drop any active filter so the list can't show stale hits.
              for (const note of notes) {
                deletedNoteIds.current.add(note.id);
                noteSaves.forget(note.id);
              }
              setOpenTabs([]);
              setActiveNoteId(null);
              setDetail(null);
              savedDetailRef.current = null;
              setTurns([]);
              setRecordingResults([]);
              setAttachments([]);
              setFilter("");
              setSearchResults([]);
              return refreshNotes();
            })
            .catch((e) => setError(String(e)));
        }}
        onCancel={() => setClearAllOpen(false)}
      />

      <Modal
        open={sortReview !== null}
        onClose={() => setSortReview(null)}
        labelledBy="sort-review-title"
      >
        <h3 id="sort-review-title" className="modal-title">
          Sort into folders
        </h3>
        <p className="modal-message">
          Arya suggests a folder for each note below. Skip any you don't want, then apply — nothing
          moves until you do.
        </p>
        <div className="sort-review-list">
          {(sortReview ?? []).map((s) => {
            const note = notes.find((n) => n.id === s.noteId);
            const folder = folders.find((f) => f.id === s.folderId);
            const skipped = sortRejected.has(s.noteId);
            return (
              <div key={s.noteId} className={`sort-review-row${skipped ? " skipped" : ""}`}>
                <div className="sort-review-text">
                  <span className="sort-review-title">{note?.title || "Untitled"}</span>{" "}
                  <span className="sort-review-folder">→ {folder?.name ?? "—"}</span>
                </div>
                <button
                  type="button"
                  className="btn-sm btn-ghost sort-review-toggle"
                  onClick={() =>
                    setSortRejected((r) => {
                      const next = new Set(r);
                      if (next.has(s.noteId)) next.delete(s.noteId);
                      else next.add(s.noteId);
                      return next;
                    })
                  }
                >
                  {skipped ? "Keep" : "Skip"}
                </button>
              </div>
            );
          })}
        </div>
        <div className="modal-actions">
          <button type="button" className="btn-ghost" onClick={() => setSortReview(null)}>
            Cancel
          </button>
          <button
            type="button"
            className="btn-primary"
            disabled={sortAccepted.length === 0}
            onClick={() => void applyFolderSort()}
          >
            {sortAccepted.length > 0
              ? `Move ${sortAccepted.length} note${sortAccepted.length === 1 ? "" : "s"}`
              : "Move notes"}
          </button>
        </div>
      </Modal>

      <Modal
        open={sortPreview !== null}
        onClose={() => setSortPreview(null)}
        labelledBy="sort-preview-title"
        className="modal-card"
        // Discarding throws away a model run; only Discard or Escape should.
        dismissOnBackdrop={false}
      >
        <div id="sort-preview-title" className="panel-title" style={{ marginBottom: 4 }}>
          Sorted note
        </div>
        <p className="muted" style={{ margin: "0 0 12px", fontSize: 13 }}>
          A reorganized version of your notes, grouped into coherent sections. Accept to replace the
          note, or discard.
        </p>
        <div className="sort-preview">
          <Markdown text={sortPreview ?? ""} />
        </div>
        <div className="hstack spread" style={{ marginTop: 14 }}>
          <button type="button" className="btn-sm btn-ghost" onClick={() => setSortPreview(null)}>
            Discard
          </button>
          <button
            type="button"
            className="btn-primary"
            onClick={() => {
              const sorted = sortPreview;
              setSortPreview(null);
              if (!sorted || !detail) return;
              editDetail({ documentJson: "", bodyMd: sorted });
              setEditorEpoch((e) => e + 1);
              void noteSaves.flush(detail.id);
            }}
          >
            Accept &amp; replace
          </button>
        </div>
      </Modal>

      <BrainDumpDialog
        open={brainDump !== null}
        onClose={() => setBrainDump(null)}
        folders={folders}
        seedText={brainDump?.seedText}
        sourceNoteId={brainDump?.sourceNoteId}
        onCreated={(count, deletedSourceNoteId) => {
          // The "delete original" flow removed the note this dialog was seeded
          // from; close it so the editor doesn't keep showing a deleted note.
          if (deletedSourceNoteId) closeTab(deletedSourceNoteId);
          void refreshNotes();
          setNotice(`Created ${count} note${count === 1 ? "" : "s"} from your brain dump.`);
        }}
      />

      {noteMenu ? (
        <div
          ref={menuRef}
          className="context-menu"
          style={{ top: noteMenu.y, left: noteMenu.x }}
          role="menu"
        >
          <button
            type="button"
            role="menuitem"
            onClick={() => {
              const id = noteMenu.id;
              setNoteMenu(null);
              void addSubPage(id);
            }}
          >
            Add sub-page
          </button>
          {notes.find((n) => n.id === noteMenu.id)?.parentNoteId ? (
            <button
              type="button"
              role="menuitem"
              onClick={() => {
                const id = noteMenu.id;
                setNoteMenu(null);
                void moveToTopLevel(id);
              }}
            >
              Move to top level
            </button>
          ) : null}
          <div className="context-menu-sep" />
          <div className="context-menu-label">Move to</div>
          <button
            type="button"
            role="menuitem"
            disabled={!notes.find((n) => n.id === noteMenu.id)?.folderId}
            onClick={() => {
              void moveNote(noteMenu.id, null);
              setNoteMenu(null);
            }}
          >
            All notes
          </button>
          {folders.length > 8 ? (
            <input
              className="folder-menu-filter"
              placeholder="Filter folders…"
              value={moveFilter}
              onChange={(e) => setMoveFilter(e.target.value)}
              aria-label="Filter folders"
            />
          ) : null}
          <div className="context-menu-scroll">
            {folders
              .filter((f) => f.name.toLowerCase().includes(moveFilter.trim().toLowerCase()))
              .map((f) => (
                <button
                  key={f.id}
                  type="button"
                  role="menuitem"
                  disabled={notes.find((n) => n.id === noteMenu.id)?.folderId === f.id}
                  onClick={() => {
                    void moveNote(noteMenu.id, f.id);
                    setNoteMenu(null);
                  }}
                >
                  {f.name}
                </button>
              ))}
          </div>
          {folders.length === 0 ? (
            <div className="context-menu-empty">No folders yet — add one with +</div>
          ) : null}
          <div className="context-menu-sep" />
          <div className="context-menu-label">Translate to</div>
          <div className="context-menu-scroll">
            {TRANSLATE_LANGUAGES.map((l) => (
              <button
                key={l}
                type="button"
                role="menuitem"
                onClick={() => void translateNote(noteMenu.id, l)}
              >
                {l}
              </button>
            ))}
          </div>
          <div className="context-menu-sep" />
          <button
            type="button"
            role="menuitem"
            className="danger"
            onClick={() => {
              const id = noteMenu.id;
              setNoteMenu(null);
              setDeleteTargetId(id);
            }}
          >
            Delete note
          </button>
        </div>
      ) : null}
    </div>
  );
}
