import { useCallback, useEffect, useLayoutEffect, useRef, useState } from "react";
import {
  type AgentEvent,
  type AgentMessage,
  type AgentSession,
  agentCancel,
  agentCreateSession,
  agentDeleteSession,
  agentGetMessages,
  agentListModels,
  agentListSessions,
  agentSend,
  agentSteer,
  convertSessionToNote,
  modelPrivacy,
} from "../lib/agent";
import { agentBranchSession } from "../lib/ecosystem";
import { TRANSLATE_LANGUAGES, translateInstruction } from "../lib/languages";
import { ollamaStatus } from "../lib/models";
import { getNote, updateNote } from "../lib/notes";
import { aiTransform } from "../lib/transform";
import { AttachButton, AttachmentTray, summarize, useComposerAttachments } from "../ui/attachments";
import { useConfirm } from "../ui/dialogs";
import { AgentIcon, CheckIcon, LockIcon, SendIcon } from "../ui/icons";
import { Markdown } from "../ui/Markdown";
import { SidePanel, SidePanelToggle, useWideLayout } from "../ui/SidePanel";
import { useMenuKeyboard } from "../ui/useMenuKeyboard";
import { useAgentActivity } from "./AgentActivity";
import { AgentSessionList } from "./AgentSessionList";
import { MessageView, toolSummary } from "./MessageView";
import { promptPrivacyNote } from "./privacy";
import { SafetyCard } from "./SafetyCard";
import { type LiveTurn, NO_CHAT_MODEL_MESSAGE } from "./types";

/** Pixels from the bottom within which the log counts as "at the end" and keeps
 * following new output; covers sub-pixel rounding and a sliver of overscroll. */
const FOLLOW_SLACK_PX = 48;

/** Agent chat: sessions, streaming turns, steering. Tool approvals and the
 * per-chat running state live in {@link useAgentActivity}, which outlives this view. */
export function AgentPanel({
  openSessionId,
  onOpenConsumed,
  newChatRequested = false,
  onNewChatConsumed,
}: {
  /** A chat to open, from a Search or Galaxy result; cleared via `onOpenConsumed`. */
  openSessionId?: string | null;
  onOpenConsumed?: () => void;
  /** Start a new chat once a model is known; cleared via `onNewChatConsumed`. */
  newChatRequested?: boolean;
  onNewChatConsumed?: () => void;
} = {}) {
  const { isRunning, setRunning, subscribe } = useAgentActivity();
  const [confirm, confirmDialog] = useConfirm();
  const [sessions, setSessions] = useState<AgentSession[]>([]);
  const [models, setModels] = useState<string[]>([]);
  const [model, setModel] = useState<string>("");
  const [modelsLoaded, setModelsLoaded] = useState(false);
  const [active, setActive] = useState<AgentSession | null>(null);
  const [messages, setMessages] = useState<AgentMessage[]>([]);
  const [live, setLive] = useState<LiveTurn | null>(null);
  const [unsaved, setUnsaved] = useState<string | null>(null);
  const [input, setInput] = useState("");
  const attachments = useComposerAttachments();
  const [steerText, setSteerText] = useState("");
  const [error, setError] = useState<string | null>(null);
  const [notice, setNotice] = useState<string | null>(null);
  const [sessionMenu, setSessionMenu] = useState<{ id: string; x: number; y: number } | null>(null);
  const sessionMenuRef = useRef<HTMLDivElement | null>(null);
  // The configured Ollama endpoint, for the privacy note; null while unknown,
  // which the note never treats as "on this Mac".
  const [ollamaUrl, setOllamaUrl] = useState<string | null>(null);
  useEffect(() => {
    let live = true;
    ollamaStatus()
      .then((status) => {
        if (live) setOllamaUrl(status.url);
      })
      .catch(() => {});
    return () => {
      live = false;
    };
  }, []);
  const wide = useWideLayout();
  // Below the wide layout the chat list is a drawer over the conversation.
  const [chatsOpen, setChatsOpen] = useState(false);
  useMenuKeyboard(sessionMenuRef, sessionMenu !== null, () => setSessionMenu(null));
  const unsavedTurns = useRef(new Map<string, string>());
  const activeRef = useRef<string | null>(null);
  activeRef.current = active?.id ?? null;
  const composerRef = useRef<HTMLTextAreaElement>(null);
  const logRef = useRef<HTMLDivElement>(null);
  // Whether the log follows new output. Cleared when the reader scrolls up to
  // re-read, restored when they scroll back to the end or open a chat.
  const followRef = useRef(true);
  const running = active ? isRunning(active.id) : false;
  // A new chat is stored when its first message is sent; until the shell
  // answers, a second Enter must not create (and send to) another one.
  const creatingRef = useRef(false);
  const [creating, setCreating] = useState(false);
  const busy = running || creating;
  // A chat keeps the model it started with. Once that model is gone (removed
  // from Ollama, or a cloud key taken away), sends go to the picked model.
  const modelGone =
    active !== null && modelsLoaded && models.length > 0 && !models.includes(active.model);

  // Grow the composer with its content — from a five-row floor (CSS min-height)
  // up to a cap, past which it scrolls — so pasting or writing several lines
  // stays readable without a manual drag-resize. `input` drives it: it's the
  // signal to re-measure after each commit (typing *and* the clear on send),
  // even though the measurement reads the DOM rather than the value itself.
  // biome-ignore lint/correctness/useExhaustiveDependencies: input is the intended re-measure trigger
  useLayoutEffect(() => {
    const el = composerRef.current;
    if (!el) return;
    el.style.height = "auto";
    if (el.scrollHeight > 0) el.style.height = `${el.scrollHeight}px`;
  }, [input]);

  const refreshSessions = useCallback(async () => {
    try {
      setSessions(await agentListSessions());
    } catch (e) {
      setError(String(e));
    }
  }, []);

  const openSession = useCallback(async (session: AgentSession) => {
    setActive(session);
    followRef.current = true;
    const pending = unsavedTurns.current.get(session.id);
    setLive(pending === undefined ? null : { text: pending, reasoning: "", tools: [] });
    try {
      const list = await agentGetMessages(session.id);
      if (activeRef.current !== session.id) return;
      setMessages(list);
      unsavedTurns.current.delete(session.id);
      setLive(null);
    } catch (e) {
      setError(String(e));
    }
  }, []);

  useEffect(() => {
    if (!openSessionId) return;
    onOpenConsumed?.();
    // Read the list fresh: the chat may be newer than the one loaded on mount.
    void agentListSessions()
      .then((list) => {
        setSessions(list);
        const session = list.find((s) => s.id === openSessionId);
        if (session) return openSession(session);
        setError("That chat no longer exists.");
      })
      .catch((e) => setError(String(e)));
  }, [openSessionId, onOpenConsumed, openSession]);

  // Auto-dismiss transient notices.
  useEffect(() => {
    if (!notice) return;
    const t = setTimeout(() => setNotice(null), 4000);
    return () => clearTimeout(t);
  }, [notice]);

  const openSessionMenu = (id: string, clientX: number, clientY: number) => {
    const x = Math.max(8, Math.min(clientX, window.innerWidth - 232));
    const y = Math.max(8, Math.min(clientY, window.innerHeight - 300));
    setSessionMenu({ id, x, y });
  };

  // Close the session ⋯ menu on any outside click or Escape.
  useEffect(() => {
    if (!sessionMenu) return;
    const onDown = (e: MouseEvent) => {
      if (
        sessionMenuRef.current &&
        e.target instanceof Node &&
        sessionMenuRef.current.contains(e.target)
      ) {
        return;
      }
      setSessionMenu(null);
    };
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") setSessionMenu(null);
    };
    document.addEventListener("mousedown", onDown);
    document.addEventListener("keydown", onKey);
    return () => {
      document.removeEventListener("mousedown", onDown);
      document.removeEventListener("keydown", onKey);
    };
  }, [sessionMenu]);

  /** Convert a chat to a note (markdown transcript). */
  const convertChatToNote = (id: string) => {
    setSessionMenu(null);
    setNotice("Creating note…");
    void convertSessionToNote(id)
      .then(() => setNotice("Note created — see the Notes tab."))
      .catch((e) => {
        setNotice(null);
        setError(String(e));
      });
  };

  /** Convert a chat to a note, then append its translation side-by-side. The
   * note is fresh markdown (no rich blocks), so appending is lossless. */
  const translateChatToNote = (id: string, lang: string) => {
    setSessionMenu(null);
    setNotice(`Translating chat to ${lang}…`);
    void convertSessionToNote(id)
      .then(async (noteId) => {
        const note = await getNote(noteId);
        const translated = await aiTransform(note.bodyMd, translateInstruction(lang));
        const combined = `${note.bodyMd}\n\n---\n\n## ${lang}\n\n${translated}`;
        await updateNote(noteId, { bodyMd: combined });
        setNotice(`Translated chat to ${lang} — see the Notes tab.`);
      })
      .catch((e) => {
        setNotice(null);
        setError(String(e));
      });
  };

  useEffect(() => {
    void refreshSessions();
    void agentListModels()
      .then((list) => {
        setModels(list);
        setModel((current) => current || list[0] || "");
      })
      .catch((e) => setError(String(e)))
      .finally(() => setModelsLoaded(true));

    // Approvals and running state are tracked by the activity provider; this
    // view mirrors only the open chat's stream.
    const unsubscribe = subscribe((sessionId: string, event: AgentEvent) => {
      if (event.kind === "persistence-failed") {
        setError(event.message);
        setUnsaved(sessionId);
        unsavedTurns.current.set(sessionId, event.text);
        if (sessionId === activeRef.current) {
          setLive((turn) => ({ text: event.text, reasoning: "", tools: turn?.tools ?? [] }));
        }
        return;
      }
      if (event.kind === "turn-finished") {
        if (sessionId !== activeRef.current) return;
        if (event.externalActionsMayContinue)
          setError(
            "Local work stopped. Cancellation was requested from external tools; their remote actions may still complete.",
          );
        // Keep the live block visible until the refetch returns the persisted
        // assistant message; clear it inside the `.then` so the streaming text
        // doesn't flash to empty during the refetch window.
        const sid = activeRef.current;
        if (sid) {
          agentGetMessages(sid)
            .then((list) => {
              if (activeRef.current !== sid) return;
              setMessages(list);
              setLive(null);
              unsavedTurns.current.delete(sid);
              setUnsaved((current) => (current === sid ? null : current));
            })
            .catch((e) => setError(String(e)));
        } else {
          setLive(null);
        }
        void refreshSessions();
        return;
      }
      if (sessionId !== activeRef.current) return;
      switch (event.kind) {
        case "turn-started":
          setLive({ text: "", reasoning: "", tools: [] });
          break;
        case "text-delta":
          setLive((t) => (t ? { ...t, text: t.text + event.delta } : t));
          break;
        case "reasoning-delta":
          setLive((t) => (t ? { ...t, reasoning: t.reasoning + event.delta } : t));
          break;
        case "tool-call":
          setLive((t) =>
            t
              ? {
                  ...t,
                  tools: [
                    ...t.tools,
                    {
                      callId: event.callId,
                      name: event.name,
                      args: event.args,
                      label: event.label,
                    },
                  ],
                }
              : t,
          );
          break;
        case "tool-result":
          setLive((t) =>
            t
              ? {
                  ...t,
                  tools: t.tools.map((tool) =>
                    tool.callId === event.callId ? { ...tool, result: event.result } : tool,
                  ),
                }
              : t,
          );
          break;
        case "error":
          setError(event.message);
          break;
        default:
          break;
      }
    });
    return unsubscribe;
  }, [refreshSessions, subscribe]);

  // Keep the newest output in view while following. Runs before paint so the
  // log never flashes the old scroll position.
  // biome-ignore lint/correctness/useExhaustiveDependencies: messages and live are the re-scroll triggers
  useLayoutEffect(() => {
    const log = logRef.current;
    if (log && followRef.current) log.scrollTop = log.scrollHeight;
  }, [messages, live]);

  const onLogScroll = () => {
    const log = logRef.current;
    if (!log) return;
    followRef.current = log.scrollHeight - log.scrollTop - log.clientHeight <= FOLLOW_SLACK_PX;
  };

  const showRenamed = useCallback(async (sessionId: string) => {
    try {
      const list = await agentListSessions();
      setSessions(list);
      const fresh = list.find((s) => s.id === sessionId);
      if (fresh && activeRef.current === sessionId) setActive(fresh);
    } catch (e) {
      setError(String(e));
    }
  }, []);

  /** Leaves the open chat for a blank one. Nothing is stored until the first
   * message is sent, so chats that are never used don't pile up. */
  const startNewChat = useCallback(() => {
    activeRef.current = null;
    setActive(null);
    setMessages([]);
    setLive(null);
    followRef.current = true;
    composerRef.current?.focus();
  }, []);

  useEffect(() => {
    if (!newChatRequested || !modelsLoaded) return;
    onNewChatConsumed?.();
    if (model) startNewChat();
    else setError(NO_CHAT_MODEL_MESSAGE);
  }, [newChatRequested, modelsLoaded, model, onNewChatConsumed, startNewChat]);

  const onSend = async () => {
    const attached = attachments.items;
    if (running || creatingRef.current || unsaved || attachments.preparing > 0) return;
    if (!input.trim() && attached.length === 0) return;
    if (!active && !model) {
      setError(NO_CHAT_MODEL_MESSAGE);
      return;
    }
    let sessionId = active?.id ?? null;
    const text = input.trim();
    // Count the chat as running from the moment of sending: turn-started arrives
    // later, and a second Enter in between would otherwise send twice.
    if (sessionId) setRunning(sessionId, true);
    followRef.current = true;
    setInput("");
    attachments.clear();
    setMessages((m) => [
      ...m,
      {
        id: `local-${crypto.randomUUID()}`,
        role: "user",
        contentJson: JSON.stringify(
          attached.length > 0
            ? { text, tools: [], attachments: summarize(attached) }
            : { text, tools: [] },
        ),
        createdAt: new Date().toISOString(),
      },
    ]);
    try {
      if (!sessionId) {
        creatingRef.current = true;
        setCreating(true);
        const session = await agentCreateSession(model);
        sessionId = session.id;
        setRunning(sessionId, true);
        // Stay on the new chat unless another one was opened meanwhile.
        if (activeRef.current === null) {
          activeRef.current = session.id;
          setActive(session);
        }
      }
      const created = !active;
      const switchTo = modelGone ? model : undefined;
      await agentSend(
        sessionId,
        text,
        attached.map((item) => item.attachment),
        switchTo,
      );
      if (switchTo) {
        const switched = sessionId;
        setActive((a) => (a && a.id === switched ? { ...a, model: switchTo } : a));
        void refreshSessions();
      }
      // The shell names a new chat after its first message as it sends it, so
      // the list (and the open chat's header) is read once that is done.
      if (created) void showRenamed(sessionId);
    } catch (e) {
      if (sessionId) setRunning(sessionId, false);
      setError(String(e));
      // The draft comes back so a failed send loses nothing.
      setInput(text);
      attachments.restore(attached);
    } finally {
      creatingRef.current = false;
      setCreating(false);
    }
  };

  const onBranch = useCallback(
    (messageId: string) => {
      if (!active) return;
      void agentBranchSession(active.id, messageId)
        .then((s) => {
          void refreshSessions();
          return openSession(s);
        })
        .catch((e) => setError(String(e)));
    },
    [active, refreshSessions, openSession],
  );

  const tier = model ? modelPrivacy(model) : null;
  // The open chat's own model decides where its prompts go, unless it is gone
  // and the next message moves the chat to the picked one.
  const chatModel = active && !modelGone ? active.model : model;
  const privacy = chatModel ? promptPrivacyNote(chatModel, ollamaUrl) : null;

  return (
    <div className="screen">
      {/* SESSION PANEL */}
      <SidePanel
        id="agent-chats-panel"
        label="Chats"
        width={270}
        wide={wide}
        open={chatsOpen}
        onClose={() => setChatsOpen(false)}
      >
        <AgentSessionList
          sessions={sessions}
          activeId={active?.id ?? null}
          models={models}
          model={model}
          onNewSession={() => {
            setChatsOpen(false);
            startNewChat();
          }}
          onSelectSession={(s) => {
            setChatsOpen(false);
            void openSession(s);
          }}
          onSetModel={setModel}
          modelsLoaded={modelsLoaded}
          onOpenSessionMenu={openSessionMenu}
        />
      </SidePanel>

      {/* CONVERSATION PANEL */}
      <div className="panel panel-grow">
        {active || !wide ? (
          <div className="panel-head hstack spread">
            <SidePanelToggle
              controls="agent-chats-panel"
              label="Chats"
              wide={wide}
              open={chatsOpen}
              onToggle={() => setChatsOpen((o) => !o)}
            />
            {active ? (
              <>
                <div className="panel-title truncate" style={{ flex: 1, minWidth: 0 }}>
                  {active.title}
                </div>
                <span className="mono muted" style={{ fontSize: 11 }}>
                  {active.model} · {active.mode}
                </span>
              </>
            ) : null}
          </div>
        ) : null}

        {error ? (
          <div className="banner banner-danger" role="alert" style={{ margin: "12px 22px 0" }}>
            <div className="spread hstack">
              <span>{error}</span>
              {unsaved ? (
                <button
                  type="button"
                  className="btn-sm"
                  onClick={() => {
                    const sid = unsaved;
                    void agentGetMessages(sid)
                      .then((list) => {
                        if (activeRef.current === sid) {
                          setMessages(list);
                          setLive(null);
                        }
                        unsavedTurns.current.delete(sid);
                        setUnsaved(null);
                        setError(null);
                      })
                      .catch((e) => setError(String(e)));
                  }}
                >
                  Retry saving
                </button>
              ) : null}
              <button type="button" className="btn-sm" onClick={() => setError(null)}>
                Dismiss
              </button>
            </div>
          </div>
        ) : null}

        {tier ? <SafetyCard tier={tier} /> : null}

        <div
          ref={logRef}
          className="panel-body"
          role="log"
          aria-label="agent conversation"
          onScroll={onLogScroll}
        >
          {!active && messages.length === 0 ? (
            <div className="empty">
              <AgentIcon className="muted" />
              <p style={{ marginTop: 8 }}>
                Ask anything, or tell Arya to do something. It can search your notes, work with
                files in its workspace, and run programs you approve.
              </p>
            </div>
          ) : null}
          {messages.map((message) => (
            <MessageView
              key={message.id}
              message={message}
              branchable={!message.id.startsWith("local-")}
              onBranch={onBranch}
            />
          ))}
          {live ? (
            <div className="msg-assistant" style={{ marginBottom: 22 }}>
              <div className="agent-avatar">
                <AgentIcon />
              </div>
              <div style={{ flex: 1, minWidth: 0 }}>
                {live.reasoning ? (
                  <details className="reason" open>
                    <summary>Reasoning</summary>
                    <div className="reason-body" style={{ whiteSpace: "pre-wrap" }}>
                      {live.reasoning}
                    </div>
                  </details>
                ) : null}
                {live.tools.length > 0 ? (
                  <div className="stack" style={{ gap: 8, marginBottom: 14 }}>
                    {live.tools.map((tool) => (
                      <div key={tool.callId} className="tool-chip">
                        {tool.result ? (
                          <CheckIcon className="tool-check" />
                        ) : (
                          <span className="spinner" />
                        )}
                        <span className="tool-name">{tool.name}</span>
                        <span className="tool-args">
                          {tool.result || tool.label ? toolSummary(tool) : "working…"}
                        </span>
                      </div>
                    ))}
                  </div>
                ) : null}
                {live.text ? (
                  <Markdown text={live.text} className="agent-reply streaming" />
                ) : (
                  <span className="caret" />
                )}
              </div>
            </div>
          ) : null}
        </div>

        <div style={{ padding: "14px 22px 18px", borderTop: "1px solid var(--border-subtle)" }}>
          {running ? (
            <div className="hstack" style={{ marginBottom: 8 }}>
              <input
                aria-label="steer"
                placeholder="Steer the agent…"
                value={steerText}
                onChange={(e) => setSteerText(e.target.value)}
              />
              <button
                type="button"
                onClick={() => {
                  if (active && steerText.trim()) {
                    void agentSteer(active.id, steerText.trim()).catch((e) => setError(String(e)));
                    setSteerText("");
                  }
                }}
              >
                Steer
              </button>
              <button
                type="button"
                onClick={() => {
                  if (active) void agentCancel(active.id).catch((e) => setError(String(e)));
                }}
              >
                Stop
              </button>
            </div>
          ) : null}
          {modelGone && active ? (
            <p
              role="status"
              aria-label="chat model unavailable"
              className="banner banner-info"
              style={{ margin: "0 0 10px" }}
            >
              This chat's model, {active.model}, isn't available any more. Your next message
              continues it with {model}.
            </p>
          ) : null}
          <form
            onSubmit={(e) => {
              e.preventDefault();
              void onSend();
            }}
            className={`composer${attachments.dragOver ? " drag-over" : ""}`}
            {...attachments.dropTarget}
          >
            <AttachmentTray attachments={attachments} />
            <div className="composer-row">
              <AttachButton onFiles={(files) => void attachments.add(files)} disabled={busy} />
              <textarea
                ref={composerRef}
                aria-label="agent composer"
                placeholder="Ask, paste, or tell Arya to do something…"
                value={input}
                onChange={(e) => setInput(e.target.value)}
                rows={5}
                style={{ flex: 1 }}
                onKeyDown={(e) => {
                  // Enter submits; Shift+Enter inserts a newline; Cmd/Ctrl+Enter
                  // also submits, for hands-on-keyboard sending from anywhere in
                  // a multi-line draft.
                  if (e.key !== "Enter") return;
                  if (e.metaKey || e.ctrlKey) {
                    e.preventDefault();
                    void onSend();
                  } else if (!e.shiftKey) {
                    e.preventDefault();
                    void onSend();
                  }
                }}
              />
              <button
                type="submit"
                className="btn-send"
                aria-label="send"
                disabled={
                  busy ||
                  attachments.preparing > 0 ||
                  (!input.trim() && attachments.items.length === 0)
                }
              >
                <SendIcon />
              </button>
            </div>
          </form>
          {attachments.error ? (
            <p role="alert" className="attachment-error">
              {attachments.error}
            </p>
          ) : null}
          {privacy ? (
            <div className="privacy-note">
              {privacy.onThisMac ? <LockIcon /> : null}
              {privacy.text}
            </div>
          ) : null}
        </div>
      </div>

      {notice ? (
        <div
          role="status"
          style={{
            position: "fixed",
            bottom: 16,
            left: "50%",
            transform: "translateX(-50%)",
            zIndex: 950,
            padding: "8px 14px",
            background: "var(--surface-raise)",
            border: "1px solid var(--border)",
            borderRadius: "var(--r-md)",
            boxShadow: "var(--shadow-lg)",
            fontSize: "var(--fs-sm)",
            color: "var(--text)",
          }}
        >
          {notice}
        </div>
      ) : null}

      {sessionMenu ? (
        <div
          ref={sessionMenuRef}
          className="context-menu"
          style={{ top: sessionMenu.y, left: sessionMenu.x }}
          role="menu"
        >
          <button type="button" role="menuitem" onClick={() => convertChatToNote(sessionMenu.id)}>
            Convert to note
          </button>
          <div className="context-menu-label">Translate to</div>
          <div className="context-menu-scroll">
            {TRANSLATE_LANGUAGES.map((l) => (
              <button
                key={l}
                type="button"
                role="menuitem"
                onClick={() => translateChatToNote(sessionMenu.id, l)}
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
              const id = sessionMenu.id;
              setSessionMenu(null);
              void confirm({
                title: "Delete this chat?",
                message: "Its messages are removed from this Mac. This cannot be undone.",
                confirmLabel: "Delete",
              })
                .then(async (confirmed) => {
                  if (!confirmed) return;
                  await agentDeleteSession(id);
                  if (activeRef.current === id) {
                    setActive(null);
                    setMessages([]);
                  }
                  await refreshSessions();
                })
                .catch((e) => setError(String(e)));
            }}
          >
            Delete
          </button>
        </div>
      ) : null}
      {confirmDialog}
    </div>
  );
}
