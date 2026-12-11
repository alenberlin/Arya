import { useCallback, useEffect, useRef, useState } from "react";
import {
  type KbCollection,
  kbCreateCollection,
  kbDeleteCollection,
  kbListCollections,
  kbListDocuments,
  kbListSessions,
  kbRenameCollection,
  kbStatus,
} from "../lib/kb";
import { ConfirmDialog, PromptDialog } from "../ui/dialogs";
import { KnowledgeIcon, MoreIcon, PanelLeftIcon, PlusIcon } from "../ui/icons";
import { KbChat } from "./KbChat";
import { KbDocuments } from "./KbDocuments";

/** Remembers the documents panel's collapsed state across sessions. */
const DOCS_COLLAPSED_KEY = "arya-kb-docs-collapsed";
/** Remembers whether the collections pane is folded away for the chat. */
const RAIL_COLLAPSED_KEY = "arya-kb-rail-collapsed";
/** From this window width the documents sit beside the chat; below it they
 * are a drawer over it, so the chat keeps the full width (matches app.css). */
export const KB_WIDE_LAYOUT_PX = 1280;

/** Whether `element` is on screen: the app hides inactive tabs with
 * `display: none` on a wrapper, keeping them mounted. */
function isRendered(element: HTMLElement | null): boolean {
  for (let node = element; node; node = node.parentElement) {
    if (getComputedStyle(node).display === "none") return false;
  }
  return element !== null;
}

function isWideLayout(): boolean {
  return window.innerWidth >= KB_WIDE_LAYOUT_PX;
}

/** Whether a collection's documents start hidden. An empty collection always
 * opens on them: adding documents is all there is to do. Otherwise, below the
 * wide layout they are a drawer over the chat, so a visit opens on the chat;
 * beside the chat, the stored choice wins. */
function initiallyCollapsed(documentCount: number): boolean {
  if (documentCount === 0) return false;
  if (!isWideLayout()) return true;
  return localStorage.getItem(DOCS_COLLAPSED_KEY) === "true";
}

/** Whether the documents sit beside the chat, following window resizes. */
function useWideLayout(): boolean {
  const [wide, setWide] = useState(isWideLayout);
  useEffect(() => {
    const onResize = () => setWide(isWideLayout());
    window.addEventListener("resize", onResize);
    return () => window.removeEventListener("resize", onResize);
  }, []);
  return wide;
}

/**
 * Knowledge Base surface (top-level, between Galaxy and Mind Map): a left rail
 * of collections and a detail pane per collection. A collection is a named RAG
 * database of uploaded documents you ingest on-device and chat against, grounded
 * in citations. This slice owns collection CRUD and status; the detail pane's
 * document ingestion and grounded chat are layered on in later slices.
 */
export function KnowledgeBasePanel({
  openDocumentId,
  openChatId,
  onOpenConsumed,
}: {
  /** A document to show, from a Search or Galaxy result; cleared via `onOpenConsumed`. */
  openDocumentId?: string | null;
  /** A chat to show, from a Galaxy result; cleared via `onOpenConsumed`. */
  openChatId?: string | null;
  onOpenConsumed?: () => void;
} = {}) {
  const [collections, setCollections] = useState<KbCollection[]>([]);
  // The chat the chat pane should show once its collection is open.
  const [chatToOpen, setChatToOpen] = useState<string | null>(null);
  const clearChatToOpen = useCallback(() => setChatToOpen(null), []);
  // Bumped to open the documents panel for a document opened from a result.
  const [revealDocs, setRevealDocs] = useState(0);
  const [activeId, setActiveId] = useState<string | null>(null);
  const [embedderAvailable, setEmbedderAvailable] = useState<boolean | null>(null);
  const [loaded, setLoaded] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const [creating, setCreating] = useState(false);
  const [railCollapsed, setRailCollapsed] = useState(
    () => localStorage.getItem(RAIL_COLLAPSED_KEY) === "true",
  );
  const toggleRail = () => {
    const next = !railCollapsed;
    setRailCollapsed(next);
    localStorage.setItem(RAIL_COLLAPSED_KEY, String(next));
  };
  const [renaming, setRenaming] = useState<KbCollection | null>(null);
  const [deleting, setDeleting] = useState<KbCollection | null>(null);
  const [menuFor, setMenuFor] = useState<{ id: string; x: number; y: number } | null>(null);
  const rootRef = useRef<HTMLDivElement>(null);
  // Every visited tab stays mounted, so the documents panel's window-wide drop
  // listener must only take drops while Knowledge is the tab on screen.
  const isOnScreen = useCallback(() => isRendered(rootRef.current), []);

  const reload = useCallback(async () => {
    try {
      const list = await kbListCollections();
      setCollections(list);
      setActiveId((prev) => {
        if (prev && list.some((c) => c.id === prev)) return prev;
        return list[0]?.id ?? null;
      });
      setError(null);
    } catch (e) {
      setError(String(e));
    } finally {
      setLoaded(true);
    }
  }, []);

  useEffect(() => {
    void reload();
    void kbStatus()
      .then((s) => setEmbedderAvailable(s.embedderAvailable))
      .catch(() => setEmbedderAvailable(false));
  }, [reload]);

  // A result names only its document or chat, so find the collection that
  // holds it. The request is copied here before it is consumed: consuming
  // clears the prop, and a lookup tied to the prop was cancelled by that.
  const [lookup, setLookup] = useState<{ kind: "document" | "chat"; id: string } | null>(null);
  useEffect(() => {
    if (!openDocumentId) return;
    setLookup({ kind: "document", id: openDocumentId });
    onOpenConsumed?.();
  }, [openDocumentId, onOpenConsumed]);
  useEffect(() => {
    if (!openChatId) return;
    setLookup({ kind: "chat", id: openChatId });
    onOpenConsumed?.();
  }, [openChatId, onOpenConsumed]);

  // Collections are few; each check is one local query.
  useEffect(() => {
    if (!lookup) return;
    let cancelled = false;
    void (async () => {
      try {
        for (const collection of await kbListCollections()) {
          const found =
            lookup.kind === "document"
              ? (await kbListDocuments(collection.id)).some((d) => d.id === lookup.id)
              : (await kbListSessions(collection.id)).some((s) => s.id === lookup.id);
          if (cancelled) return;
          if (!found) continue;
          setActiveId(collection.id);
          if (lookup.kind === "document") setRevealDocs((n) => n + 1);
          else setChatToOpen(lookup.id);
          setLookup(null);
          return;
        }
        if (cancelled) return;
        setError(`That ${lookup.kind} is no longer in your knowledge base.`);
        setLookup(null);
      } catch (e) {
        if (cancelled) return;
        setError(String(e));
        setLookup(null);
      }
    })();
    return () => {
      cancelled = true;
    };
  }, [lookup]);

  const onCreate = async (name: string) => {
    setCreating(false);
    try {
      const created = await kbCreateCollection(name);
      await reload();
      setActiveId(created.id);
    } catch (e) {
      setError(String(e));
    }
  };

  const onRename = async (name: string) => {
    const target = renaming;
    setRenaming(null);
    if (!target) return;
    try {
      await kbRenameCollection(target.id, name);
      await reload();
    } catch (e) {
      setError(String(e));
    }
  };

  const onDelete = async () => {
    const target = deleting;
    setDeleting(null);
    if (!target) return;
    try {
      await kbDeleteCollection(target.id);
      await reload();
    } catch (e) {
      setError(String(e));
    }
  };

  const active = collections.find((c) => c.id === activeId) ?? null;

  return (
    <div className="kb" ref={rootRef}>
      <aside className={`kb-rail${railCollapsed ? " collapsed" : ""}`}>
        <div className="kb-rail-head">
          {/* Kept for screen readers when folded: it is the screen's heading. */}
          <h1 className={railCollapsed ? "sr-only" : "kb-rail-title"}>
            <KnowledgeIcon className="kb-rail-title-icon" />
            Knowledge
          </h1>
          <span className="kb-rail-actions">
            {railCollapsed ? null : (
              <button
                type="button"
                className="btn-icon"
                aria-label="New collection"
                title="New collection"
                onClick={() => setCreating(true)}
              >
                <PlusIcon />
              </button>
            )}
            <button
              type="button"
              className="btn-icon"
              aria-expanded={!railCollapsed}
              aria-label={railCollapsed ? "Expand collections" : "Collapse collections"}
              title={railCollapsed ? "Expand collections" : "Collapse collections"}
              onClick={toggleRail}
            >
              <PanelLeftIcon />
            </button>
          </span>
        </div>
        {railCollapsed ? null : (
          <>
            <div className="kb-collections">
              {collections.map((c) => (
                <div key={c.id} className={`kb-collection${c.id === activeId ? " active" : ""}`}>
                  <button
                    type="button"
                    className="kb-collection-main"
                    onClick={() => setActiveId(c.id)}
                  >
                    <span className="kb-collection-name">{c.name}</span>
                    <span className="kb-collection-meta">
                      {c.documentCount === 0
                        ? "empty"
                        : `${c.documentCount} doc${c.documentCount === 1 ? "" : "s"}`}
                      {c.documentCount > c.readyCount ? " · indexing…" : ""}
                    </span>
                  </button>
                  <button
                    type="button"
                    className="btn-icon kb-collection-more"
                    aria-label={`Options for ${c.name}`}
                    onClick={(e) => setMenuFor({ id: c.id, x: e.clientX, y: e.clientY })}
                  >
                    <MoreIcon />
                  </button>
                </div>
              ))}
              {loaded && collections.length === 0 ? (
                <button type="button" className="kb-empty-create" onClick={() => setCreating(true)}>
                  <PlusIcon />
                  <span>Create your first collection</span>
                  <span className="muted">
                    Drop in PDFs, docs, spreadsheets, or images and chat grounded in them.
                  </span>
                </button>
              ) : null}
            </div>

            <div className="kb-rail-foot">
              <span
                className="tier-dot"
                style={{
                  background:
                    embedderAvailable == null
                      ? "var(--text-muted)"
                      : embedderAvailable
                        ? "var(--success)"
                        : "var(--warning)",
                }}
              />
              <span className="muted">
                {embedderAvailable == null
                  ? "checking configured model…"
                  : embedderAvailable
                    ? "Configured Ollama endpoint"
                    : "Start Ollama to ingest & search"}
              </span>
            </div>
          </>
        )}
      </aside>

      <section className="kb-detail">
        {error ? (
          <p role="alert" className="kb-error">
            {error}
          </p>
        ) : null}
        {active ? (
          <CollectionDetail
            collection={active}
            embedderAvailable={embedderAvailable}
            onChanged={reload}
            isOnScreen={isOnScreen}
            revealDocs={revealDocs}
            openChatId={chatToOpen}
            onChatOpened={clearChatToOpen}
          />
        ) : (
          <div className="kb-detail-empty">
            <KnowledgeIcon className="kb-detail-empty-icon" />
            <h2>Your knowledge base</h2>
            <p className="muted">
              Create a collection, add your documents, and ask questions answered only from what you
              uploaded — entirely on your Mac.
            </p>
            <button type="button" className="btn-primary" onClick={() => setCreating(true)}>
              New collection
            </button>
          </div>
        )}
      </section>

      {menuFor ? (
        <>
          <button
            type="button"
            className="menu-backdrop bare"
            aria-label="Close menu"
            onClick={() => setMenuFor(null)}
          />
          <div className="context-menu" style={{ left: menuFor.x, top: menuFor.y }}>
            <button
              type="button"
              onClick={() => {
                const c = collections.find((x) => x.id === menuFor.id) ?? null;
                setMenuFor(null);
                setRenaming(c);
              }}
            >
              Rename
            </button>
            <button
              type="button"
              className="danger"
              onClick={() => {
                const c = collections.find((x) => x.id === menuFor.id) ?? null;
                setMenuFor(null);
                setDeleting(c);
              }}
            >
              Delete
            </button>
          </div>
        </>
      ) : null}

      <PromptDialog
        open={creating}
        title="New collection"
        label="Name"
        placeholder="e.g. Research papers, Contracts, Handbook"
        submitLabel="Create"
        onSubmit={onCreate}
        onCancel={() => setCreating(false)}
      />
      <PromptDialog
        open={renaming != null}
        title="Rename collection"
        label="Name"
        initialValue={renaming?.name ?? ""}
        submitLabel="Save"
        onSubmit={onRename}
        onCancel={() => setRenaming(null)}
      />
      <ConfirmDialog
        open={deleting != null}
        title={`Delete "${deleting?.name ?? ""}"?`}
        message="This permanently removes the collection, its uploaded documents, and its chats. This cannot be undone."
        confirmLabel="Delete"
        danger
        onConfirm={onDelete}
        onCancel={() => setDeleting(null)}
      />
    </div>
  );
}

/**
 * Detail pane for one collection: a header plus its documents. Grounded chat is
 * layered into the body in a later slice.
 */
function CollectionDetail({
  collection,
  embedderAvailable,
  onChanged,
  isOnScreen,
  revealDocs = 0,
  openChatId = null,
  onChatOpened,
}: {
  collection: KbCollection;
  embedderAvailable: boolean | null;
  onChanged: () => void;
  isOnScreen: () => boolean;
  /** Opens the documents panel whenever it changes (not persisted as a choice). */
  revealDocs?: number;
  /** A chat of this collection to show; `onChatOpened` clears it. */
  openChatId?: string | null;
  onChatOpened?: () => void;
}) {
  const headingRef = useRef<HTMLHeadingElement>(null);
  const wide = useWideLayout();
  const [docsCollapsed, setDocsCollapsed] = useState(() =>
    initiallyCollapsed(collection.documentCount),
  );
  // This component stays mounted across collections, so each newly selected
  // one gets its own starting state (set during render, so it never flashes
  // the previous collection's). A reveal request below still wins.
  const [shownId, setShownId] = useState(collection.id);
  if (shownId !== collection.id) {
    setShownId(collection.id);
    setDocsCollapsed(initiallyCollapsed(collection.documentCount));
  }
  // Refocus the heading when the selection changes, for screen-reader context.
  useEffect(() => {
    headingRef.current?.focus?.();
  }, []);

  useEffect(() => {
    if (revealDocs > 0) setDocsCollapsed(false);
  }, [revealDocs]);

  // Only the side-by-side layout is a preference worth keeping; the drawer is
  // a passing overlay.
  const collapseDocs = useCallback(
    (next: boolean) => {
      if (wide) localStorage.setItem(DOCS_COLLAPSED_KEY, String(next));
      setDocsCollapsed(next);
    },
    [wide],
  );
  // While the drawer is open it covers the chat, so the toggle is the way back.
  const backToChat = !docsCollapsed && !wide;

  // Escape closes the drawer when it covers the chat.
  useEffect(() => {
    if (docsCollapsed) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape" && !wide) collapseDocs(true);
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [docsCollapsed, wide, collapseDocs]);

  return (
    <div className="kb-collection-detail">
      <header className="kb-detail-head">
        <div className="kb-detail-heading">
          <h2 tabIndex={-1} ref={headingRef}>
            {collection.name}
          </h2>
          {collection.description ? <p className="muted">{collection.description}</p> : null}
        </div>
        <button
          type="button"
          className="btn-sm btn-ghost kb-docs-toggle"
          aria-expanded={!docsCollapsed}
          aria-controls="kb-docs-panel"
          title={
            backToChat
              ? "Close the documents and return to the chat"
              : docsCollapsed
                ? "Show the documents panel"
                : "Hide the documents panel"
          }
          onClick={() => collapseDocs(!docsCollapsed)}
        >
          <PanelLeftIcon />
          {backToChat ? "Back to chat" : docsCollapsed ? "Show documents" : "Hide documents"}
          {collection.documentCount > 0 && !backToChat ? (
            <span className="kb-docs-count">{collection.documentCount}</span>
          ) : null}
        </button>
      </header>
      <div className="kb-detail-body kb-split">
        {/* Hidden rather than unmounted: KbDocuments owns the window-wide file
            drop listener, which has to keep working while the panel is away. */}
        {docsCollapsed ? null : (
          <button
            type="button"
            className="kb-docs-backdrop bare"
            aria-label="Close documents"
            tabIndex={-1}
            onClick={() => collapseDocs(true)}
          />
        )}
        <div id="kb-docs-panel" className={`kb-docs-col${docsCollapsed ? " collapsed" : ""}`}>
          <KbDocuments
            key={collection.id}
            collectionId={collection.id}
            embedderAvailable={embedderAvailable}
            onChanged={onChanged}
            onFilesDropped={() => collapseDocs(false)}
            acceptsDrops={isOnScreen}
          />
        </div>
        <div className="kb-chat-col">
          <KbChat
            key={collection.id}
            collectionId={collection.id}
            chatModel={collection.chatModel}
            embedderAvailable={embedderAvailable}
            hasReadyDocs={collection.readyCount > 0}
            onAnswered={onChanged}
            openSessionId={openChatId}
            onSessionOpened={onChatOpened}
          />
        </div>
      </div>
    </div>
  );
}
