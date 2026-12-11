import { listen } from "@tauri-apps/api/event";
import { useCallback, useEffect, useRef, useState } from "react";
import { agentListModels } from "../lib/agent";
import { copyToClipboard } from "../lib/dictation";
import {
  type AnswerMode,
  type KbCitation,
  type KbMessage,
  type KbSession,
  kbAsk,
  kbCreateSession,
  kbDeleteSession,
  kbGetMessages,
  kbListSessions,
  kbStatus,
} from "../lib/kb";
import {
  AttachButton,
  AttachmentTray,
  SentAttachments,
  summarize,
  useComposerAttachments,
} from "../ui/attachments";
import { CheckIcon, CopyIcon, PlusIcon, SendIcon, TrashIcon } from "../ui/icons";
import { AnswerMarkdown } from "./markdown";

/** Payload of the `kb:answer-delta` event: a piece of an answer being written. */
interface AnswerDelta {
  sessionId: string;
  delta: string;
}

/** How long a copy button shows its tick once the text is on the clipboard. */
const COPIED_MS = 1500;

/**
 * Copies one message to the clipboard: a question as typed, an answer as
 * written (markdown), so its lists and headings survive a paste into a note.
 * Uses the app's native clipboard command, which works in the app window
 * without a browser clipboard permission.
 */
function CopyButton({
  text,
  what,
  onError,
}: {
  text: string;
  what: "question" | "answer";
  onError: (message: string) => void;
}) {
  const [copied, setCopied] = useState(false);
  useEffect(() => {
    if (!copied) return;
    const timer = window.setTimeout(() => setCopied(false), COPIED_MS);
    return () => window.clearTimeout(timer);
  }, [copied]);
  const label = copied ? "Copied" : `Copy ${what}`;
  return (
    <button
      type="button"
      className="kb-msg-copy bare"
      aria-label={label}
      title={label}
      onClick={() => {
        copyToClipboard(text).then(
          () => setCopied(true),
          (e) => onError(`Couldn't copy the ${what}: ${String(e)}`),
        );
      }}
    >
      {copied ? <CheckIcon /> : <CopyIcon />}
    </button>
  );
}

/** "book.pdf · pp. 4–6" for a citation. */
function citationLocation(c: KbCitation): string {
  if (c.page == null) return c.filename;
  if (c.pageEnd != null && c.pageEnd > c.page) return `${c.filename} · pp. ${c.page}–${c.pageEnd}`;
  return `${c.filename} · p. ${c.page}`;
}

/**
 * Grounded chat for one collection. Questions are answered only from the
 * collection's documents, with inline `[D#]` citations and a Sources list.
 * Retrieval uses the collection index; generation uses the configured Ollama endpoint.
 */
export function KbChat({
  collectionId,
  chatModel = null,
  embedderAvailable,
  hasReadyDocs,
  onAnswered,
  openSessionId = null,
  onSessionOpened,
}: {
  collectionId: string;
  /** The model this collection last answered with (unprefixed), if any. */
  chatModel?: string | null;
  embedderAvailable: boolean | null;
  hasReadyDocs: boolean;
  /** Called after an answer is saved (the collection's remembered model may have changed). */
  onAnswered?: () => void;
  /** A chat of this collection to show (from Galaxy); `onSessionOpened` clears it. */
  openSessionId?: string | null;
  onSessionOpened?: () => void;
}) {
  const [sessions, setSessions] = useState<KbSession[]>([]);
  const [activeId, setActiveId] = useState<string | null>(null);
  const [messagesBySession, setMessagesBySession] = useState<Record<string, KbMessage[]>>({});
  const [pendingIds, setPendingIds] = useState<Set<string>>(new Set());
  const [creating, setCreating] = useState(false);
  const pending = useRef(new Set<string>());
  const deleted = useRef(new Set<string>());
  const loaded = useRef(new Set<string>());
  const messageGeneration = useRef(new Map<string, number>());
  const listGeneration = useRef(0);
  const navigation = useRef(0);
  const collectionRef = useRef(collectionId);
  collectionRef.current = collectionId;
  const messages = activeId ? (messagesBySession[activeId] ?? []) : [];
  const busy = activeId ? pendingIds.has(activeId) : creating;
  const attachments = useComposerAttachments();
  const [input, setInput] = useState("");
  const [error, setError] = useState<string | null>(null);
  // "auto" lets the backend's classifier choose per question.
  const [mode, setMode] = useState<AnswerMode | "auto">("auto");
  // The answer being written, per session, as it streams in.
  const [drafts, setDrafts] = useState<Record<string, string>>({});
  // The citation open in the preview pane.
  const [preview, setPreview] = useState<KbCitation | null>(null);
  // Warning that the chosen model may not fit in memory with search.
  const [memoryNotice, setMemoryNotice] = useState<string | null>(null);
  // Mirror the AgentPanel's model list so KB chat picks an Ollama model that
  // actually exists on this Mac, instead of the Rust default fallback
  // (SuperGemma4-26b) which is rarely installed. The user can pick a different
  // model from the dropdown; the backend remembers the last model that answered
  // in each collection, and it is preselected here while still installed.
  const [models, setModels] = useState<string[]>([]);
  const [model, setModel] = useState<string>("");
  // Read once per mount: the panel remounts this component per collection.
  const rememberedModel = useRef(chatModel ? `ollama:${chatModel}` : null);
  // `agentListModels` returns qualified names like "ollama:ornith-1.5:35b".
  // kb_ask's Rust handler re-prefixes the model it receives, so we strip the
  // provider prefix before sending — otherwise the request goes out as
  // "ollama:ollama:ornith-…", Ollama 404s, and the UI shows
  // "is Ollama running?" even though Ollama is up.
  const stripProvider = (qualified: string) => qualified.replace(/^ollama:/, "");
  const threadRef = useRef<HTMLDivElement>(null);
  const composerRef = useRef<HTMLTextAreaElement>(null);
  const activeRef = useRef<string | null>(null);
  activeRef.current = activeId;
  const selectSession = useCallback((id: string | null) => {
    navigation.current += 1;
    activeRef.current = id;
    setActiveId(id);
    setInput("");
    setError(null);
    setPreview(null);
  }, []);

  // Show each answer as the model writes it; the saved answer replaces it.
  useEffect(() => {
    const unlisten = listen<AnswerDelta>("kb:answer-delta", (event) => {
      const { sessionId, delta } = event.payload;
      if (!pending.current.has(sessionId)) return;
      setDrafts((previous) => ({ ...previous, [sessionId]: (previous[sessionId] ?? "") + delta }));
    });
    return () => {
      void unlisten.then((fn) => fn());
    };
  }, []);

  const clearDraft = useCallback((sessionId: string) => {
    setDrafts((previous) => {
      if (!(sessionId in previous)) return previous;
      const next = { ...previous };
      delete next[sessionId];
      return next;
    });
  }, []);

  /**
   * Size the composer to its content, capped by the CSS max-height. Without
   * this the box stays one line tall: even the placeholder is clipped when it
   * wraps in a narrow column, and typed text scrolls inside a 40px slot.
   */
  const fitComposer = useCallback(() => {
    const box = composerRef.current;
    if (!box) return;
    box.style.height = "auto";
    // scrollHeight excludes the border under border-box sizing, and it accounts
    // for the placeholder when the field is empty.
    box.style.height = `${box.scrollHeight + box.offsetHeight - box.clientHeight}px`;
  }, []);

  // input is a trigger, not a read: the height comes from the DOM, not the value.
  // biome-ignore lint/correctness/useExhaustiveDependencies: refit whenever the text changes
  useEffect(fitComposer, [fitComposer, input]);

  // Wrapping changes with the column width — collapsing the documents panel or
  // resizing the window has to re-fit the box. Only width is acted on, or
  // fitting would retrigger the observer through its own height change.
  useEffect(() => {
    const box = composerRef.current;
    if (!box) return;
    let lastWidth = box.clientWidth;
    const observer = new ResizeObserver((entries) => {
      const width = entries[0]?.contentRect.width ?? lastWidth;
      if (width === lastWidth) return;
      lastWidth = width;
      fitComposer();
    });
    observer.observe(box);
    return () => observer.disconnect();
  }, [fitComposer]);

  const refreshSessions = useCallback(async () => {
    const request = ++listGeneration.current;
    const list = await kbListSessions(collectionId);
    if (collectionRef.current === collectionId && request === listGeneration.current)
      setSessions(list);
    return list;
  }, [collectionId]);

  useEffect(() => {
    let active = true;
    selectSession(null);
    setMessagesBySession({});
    loaded.current.clear();
    const nav = navigation.current;
    void refreshSessions()
      .then((list) => {
        if (active && navigation.current === nav) selectSession(list[0]?.id ?? null);
      })
      .catch((e) => {
        if (active) setError(String(e));
      });
    return () => {
      active = false;
      listGeneration.current += 1;
    };
  }, [refreshSessions, selectSession]);

  // Selecting moves `navigation` on, so the newest-chat pick above stands down
  // whichever of the two runs first.
  useEffect(() => {
    if (!openSessionId || !sessions.some((s) => s.id === openSessionId)) return;
    selectSession(openSessionId);
    onSessionOpened?.();
  }, [openSessionId, sessions, selectSession, onSessionOpened]);

  // Load the agent's model list once so we have an Ollama model that exists.
  // kb_ask's Rust default (SuperGemma4-26b) almost never matches what's
  // installed locally — without this, every chat turns into "is Ollama running?"
  useEffect(() => {
    agentListModels()
      .then((list) => {
        const supported = list.filter((name) => name.startsWith("ollama:"));
        setModels(supported);
        const remembered = rememberedModel.current;
        setModel((current) => {
          if (supported.includes(current)) return current;
          if (remembered && supported.includes(remembered)) return remembered;
          return supported[0] || "";
        });
      })
      .catch(() => {
        // Swallow: an empty list leaves the model as "" and the Rust fallback
        // takes over. The user can still chat; they just won't get the model
        // picker.
      });
  }, []);

  // Re-check memory whenever the model changes; a failed check shows nothing.
  useEffect(() => {
    if (!model) {
      setMemoryNotice(null);
      return;
    }
    let active = true;
    kbStatus(model.replace(/^ollama:/, ""))
      .then((status) => {
        if (active) setMemoryNotice(status.memoryNotice);
      })
      .catch(() => {
        if (active) setMemoryNotice(null);
      });
    return () => {
      active = false;
    };
  }, [model]);

  useEffect(() => {
    if (!activeId || loaded.current.has(activeId)) return;
    let active = true;
    const generation = (messageGeneration.current.get(activeId) ?? 0) + 1;
    messageGeneration.current.set(activeId, generation);
    void kbGetMessages(activeId)
      .then((rows) => {
        if (
          !active ||
          deleted.current.has(activeId) ||
          messageGeneration.current.get(activeId) !== generation
        )
          return;
        loaded.current.add(activeId);
        setMessagesBySession((previous) => ({ ...previous, [activeId]: rows }));
      })
      .catch((e) => {
        if (active) setError(String(e));
      });
    return () => {
      active = false;
    };
  }, [activeId]);

  // Keep the newest message in view. messages/busy are triggers, not reads.
  // biome-ignore lint/correctness/useExhaustiveDependencies: scroll when the thread grows or the thinking row toggles
  useEffect(() => {
    threadRef.current?.scrollTo({ top: threadRef.current.scrollHeight });
  }, [messages, busy]);

  const newChat = async () => {
    const nav = ++navigation.current;
    try {
      const session = await kbCreateSession(collectionId);
      if (collectionRef.current !== collectionId) return;
      setSessions((previous) => [session, ...previous]);
      loaded.current.add(session.id);
      if (navigation.current === nav) selectSession(session.id);
    } catch (e) {
      if (collectionRef.current === collectionId) setError(String(e));
    }
  };

  const deleteChat = async (id: string) => {
    deleted.current.add(id);
    messageGeneration.current.set(id, (messageGeneration.current.get(id) ?? 0) + 1);
    try {
      await kbDeleteSession(id);
      const list = await refreshSessions();
      if (collectionRef.current !== collectionId) return;
      setMessagesBySession((previous) => {
        const next = { ...previous };
        delete next[id];
        return next;
      });
      if (activeRef.current === id) selectSession(list[0]?.id ?? null);
    } catch (e) {
      deleted.current.delete(id);
      if (collectionRef.current === collectionId) setError(String(e));
    }
  };

  const send = async () => {
    const q = input.trim();
    let sid = activeRef.current;
    if (!q || attachments.preparing > 0 || (sid ? pending.current.has(sid) : creating)) return;
    if (sid && !loaded.current.has(sid)) {
      setError("Wait for this conversation to finish loading before sending.");
      return;
    }
    const nav = navigation.current;
    if (!sid) setCreating(true);
    else pending.current.add(sid);
    const attached = attachments.items;
    setInput("");
    setError(null);
    attachments.clear();
    try {
      if (!sid) {
        const session = await kbCreateSession(collectionId);
        sid = session.id;
        if (collectionRef.current !== collectionId) return;
        setSessions((previous) => [session, ...previous]);
        if (navigation.current === nav) selectSession(sid);
      }
      const sessionId = sid;
      if (deleted.current.has(sessionId)) return;
      pending.current.add(sessionId);
      setPendingIds(new Set(pending.current));
      messageGeneration.current.set(sessionId, (messageGeneration.current.get(sessionId) ?? 0) + 1);
      loaded.current.add(sessionId);
      const optimistic: KbMessage = {
        id: `pending:${sessionId}`,
        sessionId,
        role: "user",
        content: q,
        citations: [],
        attachments: summarize(attached),
        createdAt: "",
      };
      setMessagesBySession((previous) => ({
        ...previous,
        [sessionId]: [...(previous[sessionId] ?? []), optimistic],
      }));
      clearDraft(sessionId);
      const answer = await kbAsk(
        sessionId,
        q,
        model ? stripProvider(model) : undefined,
        mode === "auto" ? undefined : mode,
        attached.map((item) => item.attachment),
      );
      onAnswered?.();
      if (collectionRef.current !== collectionId || deleted.current.has(sessionId)) return;
      // Returning to a collection can start an older database snapshot while
      // this answer is pending. Settlement supersedes that snapshot.
      messageGeneration.current.set(sessionId, (messageGeneration.current.get(sessionId) ?? 0) + 1);
      loaded.current.add(sessionId);
      setMessagesBySession((previous) => ({
        ...previous,
        [sessionId]: [
          ...(previous[sessionId] ?? []).filter((m) => m.id !== optimistic.id),
          answer.userMessage,
          answer.assistantMessage,
        ],
      }));
      await refreshSessions();
    } catch (e) {
      if (collectionRef.current === collectionId && sid && !deleted.current.has(sid)) {
        const sessionId = sid;
        setMessagesBySession((previous) => ({
          ...previous,
          [sessionId]: (previous[sessionId] ?? []).map((m) =>
            m.id === `pending:${sessionId}`
              ? { ...m, content: `${q}\n\nNot sent: ${String(e)}` }
              : m,
          ),
        }));
        if (activeRef.current === sid) {
          setError(String(e));
          setInput(q);
          attachments.restore(attached);
        }
      } else if (!sid && navigation.current === nav) {
        setError(String(e));
        setInput(q);
        attachments.restore(attached);
      }
    } finally {
      if (sid) {
        pending.current.delete(sid);
        clearDraft(sid);
      }
      setPendingIds(new Set(pending.current));
      setCreating(false);
    }
  };

  const onKeyDown = (e: React.KeyboardEvent<HTMLTextAreaElement>) => {
    if (e.key === "Enter" && !e.shiftKey) {
      e.preventDefault();
      void send();
    }
  };

  const disabledReason =
    embedderAvailable === false
      ? "Start Ollama to chat with this collection."
      : !hasReadyDocs
        ? "Add and index a document first, then ask away."
        : null;

  return (
    <div className="kb-chat">
      <div className="kb-chat-head">
        <select
          aria-label="Chat session"
          className="kb-chat-sessions"
          value={activeId ?? ""}
          onChange={(e) => selectSession(e.target.value || null)}
        >
          {sessions.length === 0 ? <option value="">New chat</option> : null}
          {sessions.map((s) => (
            <option key={s.id} value={s.id}>
              {s.title}
            </option>
          ))}
        </select>
        <label className="kb-chat-control">
          <span>Mode</span>
          <select
            aria-label="Answer mode"
            value={mode}
            onChange={(e) => setMode(e.target.value as AnswerMode | "auto")}
            title="Lookup answers only with what your books say; Apply also builds something new from them (a plan, a menu), kept apart from what the books say"
          >
            <option value="auto">Auto</option>
            <option value="lookup">Lookup</option>
            <option value="apply">Apply</option>
          </select>
        </label>
        {models.length > 1 ? (
          <label className="kb-chat-control">
            <span>Model</span>
            <select
              aria-label="Model"
              className="kb-chat-model"
              value={model}
              onChange={(e) => setModel(e.target.value)}
              title="Model used to answer questions"
            >
              {models.map((m) => (
                <option key={m} value={m}>
                  {stripProvider(m)}
                </option>
              ))}
            </select>
          </label>
        ) : null}
        <button
          type="button"
          className="btn-sm kb-new-chat"
          title="Start a new chat with this collection"
          onClick={() => void newChat()}
        >
          <PlusIcon />
          New chat
        </button>
        {activeId ? (
          <button
            type="button"
            className="btn-icon"
            aria-label="Delete chat"
            title="Delete chat"
            onClick={() => void deleteChat(activeId)}
          >
            <TrashIcon />
          </button>
        ) : null}
      </div>

      {memoryNotice ? (
        <p className="kb-memory-notice" role="status">
          {memoryNotice}
        </p>
      ) : null}
      <div className="kb-chat-main">
        <div className="kb-chat-thread" ref={threadRef}>
          {messages.length === 0 && !busy ? (
            <div className="kb-chat-empty">
              <h3>Ask your documents</h3>
              <p className="muted">
                Answers come only from this collection, with citations to the exact source.
              </p>
            </div>
          ) : null}
          {messages.map((m) => (
            <div key={m.id} className={`kb-msg ${m.role}`}>
              {m.role === "assistant" ? (
                <div className="kb-msg-body">
                  <AnswerMarkdown
                    text={m.content}
                    onCite={(key) => setPreview(m.citations.find((c) => c.key === key) ?? null)}
                  />
                  <div className="kb-msg-actions">
                    <CopyButton text={m.content} what="answer" onError={setError} />
                  </div>
                </div>
              ) : (
                <div className="kb-msg-body">
                  <SentAttachments attachments={m.attachments ?? []} />
                  {m.content}
                  <div className="kb-msg-actions">
                    <CopyButton text={m.content} what="question" onError={setError} />
                  </div>
                </div>
              )}
              {m.citations.length > 0 ? (
                <div className="kb-sources">
                  <div className="kb-sources-label">Sources</div>
                  {m.citations.map((c) => (
                    <button
                      key={c.key}
                      type="button"
                      className={`kb-source${preview === c ? " active" : ""}`}
                      onClick={() => setPreview(c)}
                    >
                      <span className="kb-source-ref">{c.key}</span>
                      <span className="kb-source-doc">{citationLocation(c)}</span>
                      <span className="kb-source-quote">{c.quote}</span>
                    </button>
                  ))}
                </div>
              ) : null}
            </div>
          ))}
          {busy ? (
            <div className="kb-msg assistant">
              {activeId && drafts[activeId] ? (
                <div className="kb-msg-body kb-draft" aria-live="polite" aria-busy="true">
                  <AnswerMarkdown text={drafts[activeId] ?? ""} onCite={() => {}} />
                  <p className="kb-draft-note muted">
                    Writing… sources are checked when it finishes.
                  </p>
                </div>
              ) : (
                <div className="kb-msg-body kb-thinking">Searching your documents…</div>
              )}
            </div>
          ) : null}
        </div>
        {preview ? (
          <aside className="kb-cite-preview" aria-label={`Source ${preview.key}`}>
            <div className="kb-cite-preview-head">
              <span className="kb-source-ref">{preview.key}</span>
              <span className="kb-cite-preview-doc">{citationLocation(preview)}</span>
              <button
                type="button"
                className="btn-icon"
                aria-label="Close source"
                onClick={() => setPreview(null)}
              >
                ×
              </button>
            </div>
            {preview.headingPath ? (
              <div className="kb-cite-preview-path muted">{preview.headingPath}</div>
            ) : null}
            <div className="kb-cite-preview-text">{preview.passage || preview.quote}</div>
          </aside>
        ) : null}
      </div>

      {error || attachments.error ? (
        <p role="alert" className="kb-chat-error">
          {error ?? attachments.error}
        </p>
      ) : null}

      <div
        className={`kb-chat-composer${attachments.dragOver ? " drag-over" : ""}`}
        {...attachments.dropTarget}
      >
        <AttachmentTray attachments={attachments} />
        <div className="composer-row">
          <AttachButton onFiles={(files) => void attachments.add(files)} disabled={busy} />
          <textarea
            ref={composerRef}
            aria-label="Ask a question"
            placeholder={disabledReason ?? "Ask a question about this collection…"}
            value={input}
            rows={1}
            disabled={busy}
            onChange={(e) => setInput(e.target.value)}
            onKeyDown={onKeyDown}
          />
          <button
            type="button"
            className="btn-send"
            aria-label="Send"
            disabled={busy || !input.trim() || attachments.preparing > 0}
            onClick={() => void send()}
          >
            <SendIcon />
          </button>
        </div>
      </div>
    </div>
  );
}
