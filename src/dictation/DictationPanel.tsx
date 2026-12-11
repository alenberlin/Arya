import { listen } from "@tauri-apps/api/event";
import { useCallback, useEffect, useRef, useState } from "react";
import {
  clearDictationHistory,
  convertDictationToNote,
  convertDictationToPlainNote,
  copyToClipboard,
  createDictionaryEntry,
  type DictationSettings,
  type DictationStatus,
  type DictationTranslation,
  type DictionaryItem,
  deleteDictationHistoryItem,
  deleteDictionaryEntry,
  deleteSpeakerProfile,
  dictationPrepareStreaming,
  enrollSpeakerProfile,
  getDictationSettings,
  getDictationStatus,
  type HistoryItem,
  listAllDictationTranslations,
  listDictationHistory,
  listDictionaryEntries,
  listOllamaModels,
  listSpeakerProfiles,
  openAccessibilitySettings,
  openInputMonitoringSettings,
  retranscribeDictation,
  type SpeakerProfile,
  setDictationSettings,
  translateDictation,
} from "../lib/dictation";
import { TRANSLATE_LANGUAGES } from "../lib/languages";
import { TypeToConfirmDialog, useConfirm } from "../ui/dialogs";
import { useKeepInViewport } from "../ui/menuPosition";
import { SidePanel, SidePanelToggle, useWideLayout } from "../ui/SidePanel";
import { useMenuKeyboard } from "../ui/useMenuKeyboard";
import { firstDictationHint, translateHint } from "./copy";
import { POLISH_LEVELS, SPEECH_LANGUAGES, SPEECH_MODELS, STYLES, TONES } from "./options";
import { RecentDictations } from "./RecentDictations";

/** Dictation settings (hotkey, style, mic, voice profiles, dictionary) beside a
 * recent-dictations column. */
export function DictationPanel({
  active = true,
  openId,
  onOpenConsumed,
}: {
  active?: boolean;
  /** A history entry to reveal, from a Search or Galaxy result; cleared via `onOpenConsumed`. */
  openId?: string | null;
  onOpenConsumed?: () => void;
} = {}) {
  const [settings, setSettings] = useState<DictationSettings | null>(null);
  const [status, setStatus] = useState<DictationStatus | null>(null);
  const [history, setHistory] = useState<HistoryItem[]>([]);
  const [historyLoading, setHistoryLoading] = useState(false);
  const [historyError, setHistoryError] = useState<string | null>(null);
  const [hasMoreHistory, setHasMoreHistory] = useState(false);
  const historyGeneration = useRef(0);
  const refreshGeneration = useRef(0);
  const historyOffset = useRef(0);
  const [translations, setTranslations] = useState<Record<string, DictationTranslation[]>>({});
  const [dictionary, setDictionary] = useState<DictionaryItem[]>([]);
  const [profiles, setProfiles] = useState<SpeakerProfile[]>([]);
  const [profileName, setProfileName] = useState("");
  const [enrolling, setEnrolling] = useState(false);
  const [pattern, setPattern] = useState("");
  const [replacement, setReplacement] = useState("");
  const [error, setError] = useState<string | null>(null);
  const [saved, setSaved] = useState(false);
  const [clearOpen, setClearOpen] = useState(false);
  // The settings as last loaded from or written to disk: the rollback target.
  const lastSaved = useRef<DictationSettings | null>(null);
  const [confirm, confirmDialog] = useConfirm();
  const [notice, setNotice] = useState<string | null>(null);
  const [menuFor, setMenuFor] = useState<{ id: string; x: number; y: number } | null>(null);
  const wide = useWideLayout();
  // Below the wide layout the history is a drawer over the settings.
  const [historyOpen, setHistoryOpen] = useState(false);
  const [copiedId, setCopiedId] = useState<string | null>(null);
  const [retranscribingId, setRetranscribingId] = useState<string | null>(null);
  const [ollamaModels, setOllamaModels] = useState<string[]>([]);
  const menuRef = useRef<HTMLDivElement | null>(null);
  useKeepInViewport(menuRef, menuFor);
  useMenuKeyboard(menuRef, menuFor !== null, () => setMenuFor(null));

  // Open the ⋯ menu, clamped so it never spills off the bottom/right edge.
  const openMenu = (id: string, clientX: number, clientY: number) => {
    const MENU_W = 240;
    const MENU_H = 290;
    const x = Math.max(8, Math.min(clientX, window.innerWidth - MENU_W - 8));
    const y = Math.max(8, Math.min(clientY, window.innerHeight - MENU_H - 8));
    setMenuFor({ id, x, y });
  };

  const copyText = async (id: string, text: string) => {
    try {
      await copyToClipboard(text);
      setCopiedId(id);
      window.setTimeout(() => setCopiedId((c) => (c === id ? null : c)), 1400);
    } catch (e) {
      setError(String(e));
    }
  };

  // Close the ⋯ menu on any outside click or Escape.
  useEffect(() => {
    if (!menuFor) return;
    const onDown = (e: MouseEvent) => {
      if (menuRef.current && e.target instanceof Node && menuRef.current.contains(e.target)) return;
      setMenuFor(null);
    };
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") setMenuFor(null);
    };
    document.addEventListener("mousedown", onDown);
    document.addEventListener("keydown", onKey);
    return () => {
      document.removeEventListener("mousedown", onDown);
      document.removeEventListener("keydown", onKey);
    };
  }, [menuFor]);

  const convertToMinutes = (id: string) => {
    setMenuFor(null);
    setNotice("Generating meeting minutes…");
    void convertDictationToNote(id)
      .then(() => setNotice("Meeting minutes created — see the Notes tab."))
      .catch((e) => {
        setNotice(null);
        setError(String(e));
      });
  };

  const convertToNote = (id: string) => {
    setMenuFor(null);
    setNotice("Creating note…");
    void convertDictationToPlainNote(id)
      .then(() => setNotice("Note created — see the Notes tab."))
      .catch((e) => {
        setNotice(null);
        setError(String(e));
      });
  };

  const refreshHistory = useCallback(async (append = false) => {
    const generation = ++historyGeneration.current;
    setHistoryLoading(true);
    setHistoryError(null);
    const offset = append ? historyOffset.current : 0;
    try {
      const result = await listDictationHistory(200, offset);
      const page = result.items;
      if (generation !== historyGeneration.current) return;
      setHistoryError(result.recoveryWarning);
      setHistory((previous) => {
        const rows = append ? [...previous, ...page] : page;
        return [...new Map(rows.map((row) => [row.id, row])).values()];
      });
      historyOffset.current = offset + page.length;
      setHasMoreHistory(page.length === 200);
    } catch (e) {
      if (generation === historyGeneration.current) setHistoryError(String(e));
    } finally {
      if (generation === historyGeneration.current) setHistoryLoading(false);
    }
  }, []);

  // The entry a Search or Galaxy result asked for. History is paged, so older
  // pages load until it appears or the history runs out.
  const [focusId, setFocusId] = useState<string | null>(null);
  useEffect(() => {
    if (!openId) return;
    onOpenConsumed?.();
    setFocusId(openId);
    // Below the wide layout the history is a drawer; open it to show the entry.
    setHistoryOpen(true);
    // Start from a fresh first page; the entry may be newer than the list held.
    void refreshHistory();
  }, [openId, onOpenConsumed, refreshHistory]);
  useEffect(() => {
    if (!focusId || historyLoading) return;
    if (history.some((item) => item.id === focusId)) return;
    if (hasMoreHistory && !historyError) {
      void refreshHistory(true);
      return;
    }
    setFocusId(null);
    if (!historyError) setNotice("That dictation is no longer in your history.");
  }, [focusId, history, hasMoreHistory, historyLoading, historyError, refreshHistory]);

  const wasActive = useRef(active);
  useEffect(() => {
    if (active && !wasActive.current) void refreshHistory();
    wasActive.current = active;
  }, [active, refreshHistory]);

  const refresh = useCallback(async () => {
    const generation = ++refreshGeneration.current;
    void refreshHistory();
    const apply = <T,>(request: Promise<T>, setter: (value: T) => void) =>
      request
        .then((value) => {
          if (generation === refreshGeneration.current) setter(value);
        })
        .catch((e) => {
          if (generation === refreshGeneration.current) setError(String(e));
        });
    await Promise.all([
      apply(getDictationSettings(), (loaded) => {
        lastSaved.current = loaded;
        setSettings(loaded);
      }),
      apply(getDictationStatus(), setStatus),
      apply(listDictionaryEntries(), setDictionary),
      apply(listSpeakerProfiles(), setProfiles),
      apply(listAllDictationTranslations(), (rows) => {
        const byDictation: Record<string, DictationTranslation[]> = {};
        for (const t of rows) {
          byDictation[t.dictationId] ??= [];
          byDictation[t.dictationId].push(t);
        }
        setTranslations(byDictation);
      }),
    ]);
  }, [refreshHistory]);

  /** Transcribe a saved dictation's stored audio again and refresh its row. */
  const retranscribe = async (id: string) => {
    const confirmed = await confirm({
      title: "Replace this dictation's text?",
      message:
        "Its saved audio is transcribed again and the new text replaces what is saved now. The current text cannot be restored.",
      confirmLabel: "Re-transcribe",
    });
    if (!confirmed) return;
    setRetranscribingId(id);
    setNotice("Transcribing again…");
    void retranscribeDictation(id)
      .then(() => {
        setNotice("Transcribed again — the history text was replaced.");
        return refreshHistory();
      })
      .catch((e) => {
        setNotice(null);
        setError(String(e));
      })
      .finally(() => setRetranscribingId(null));
  };

  /** Translate a saved dictation into `lang` and show it below the original. */
  const translateTo = (id: string, lang: string) => {
    setMenuFor(null);
    setNotice(`Translating to ${lang}…`);
    void translateDictation(id, lang)
      .then(() => {
        setNotice(`Translated to ${lang}.`);
        return refresh();
      })
      .catch((e) => {
        setNotice(null);
        setError(String(e));
      });
  };

  useEffect(() => {
    void refresh();
  }, [refresh]);

  // Permission state changes while the user is in System Settings, so the
  // status is polled instead of read once. macOS decides when a grant starts
  // matching a build, and the panel has to notice that — otherwise a stale
  // banner keeps telling a user whose permission is working that it is not.
  useEffect(() => {
    if (!active) return;
    let disposed = false;
    const poll = () => {
      void getDictationStatus()
        .then((value) => {
          if (!disposed) setStatus(value);
        })
        .catch(() => {
          // A transient failure to read the status is not worth surfacing;
          // the next poll retries.
        });
    };
    const timer = window.setInterval(poll, 2000);
    window.addEventListener("focus", poll);
    return () => {
      disposed = true;
      window.clearInterval(timer);
      window.removeEventListener("focus", poll);
    };
  }, [active]);

  // A dictation can complete while this panel is hidden (on Notes / Knowledge
  // tabs), so the user comes back to a stale history list and thinks their words
  // were never saved. The HUD already emits a `dictation:state` when each
  // utterance finishes; listen for it and refresh the history in-place. Both
  // Idle (success — there's a final text) and Error (failure — no row will
  // appear but the user can see at least that something finished) trigger a
  // refresh so the panel stays in sync with what the Rust side actually saved.
  useEffect(() => {
    let unlisten: (() => void) | undefined;
    let disposed = false;
    void listen<{ state: string; message: string | null; text: string | null }>(
      "dictation:state",
      (event) => {
        if (event.payload.state === "idle" || event.payload.state === "error") {
          void refresh();
        }
      },
    ).then((fn) => {
      if (disposed) fn();
      else unlisten = () => fn();
    });
    // Recovery after a crash, and saves outside a live dictation, add rows
    // without a dictation:state transition.
    let unlistenHistory: (() => void) | undefined;
    void listen("dictation:history-changed", () => void refreshHistory()).then((fn) => {
      if (disposed) fn();
      else unlistenHistory = fn;
    });
    const onFocus = () => void refreshHistory();
    window.addEventListener("focus", onFocus);
    return () => {
      disposed = true;
      unlisten?.();
      unlistenHistory?.();
      window.removeEventListener("focus", onFocus);
      historyGeneration.current += 1;
      refreshGeneration.current += 1;
    };
  }, [refresh, refreshHistory]);

  // Best-effort: populate the translation-model picker from Ollama.
  useEffect(() => {
    void listOllamaModels()
      .then(setOllamaModels)
      .catch(() => {});
  }, []);

  const save = async (next: DictationSettings) => {
    setSettings(next);
    setSaved(false);
    try {
      await setDictationSettings(next);
      lastSaved.current = next;
      setError(null);
      setSaved(true);
    } catch (e) {
      // Roll back to what is on disk. Not the state before this call: the
      // hotkey field edits that state directly, so it may already hold the
      // rejected value.
      if (lastSaved.current) setSettings(lastSaved.current);
      setError(String(e));
    }
  };

  const historyPanel = (
    <SidePanel
      id="dictation-history-panel"
      label="Recent dictations"
      side="right"
      width={300}
      wide={wide}
      open={historyOpen}
      onClose={() => setHistoryOpen(false)}
    >
      <RecentDictations
        loading={historyLoading}
        error={historyError}
        hasMore={hasMoreHistory}
        onLoadMore={() => void refreshHistory(true)}
        onRefresh={() => void refreshHistory()}
        history={history}
        translations={translations}
        notice={notice}
        copiedId={copiedId}
        onClearAll={() => setClearOpen(true)}
        onOpenMenu={openMenu}
        onCopy={copyText}
        focusId={focusId}
        emptyHint={firstDictationHint(settings)}
        onRetranscribe={(id) => void retranscribe(id)}
        retranscribingId={retranscribingId}
      />
    </SidePanel>
  );
  const historyToggle = (
    <SidePanelToggle
      controls="dictation-history-panel"
      label="Recent dictations"
      wide={wide}
      open={historyOpen}
      onToggle={() => setHistoryOpen((o) => !o)}
    />
  );

  if (!settings) {
    return (
      <div className="screen">
        <div className="panel panel-grow">
          <div className="panel-body">
            {historyToggle}
            <p style={{ padding: 20 }}>
              {error ? `Settings unavailable: ${error}` : "Loading dictation settings…"}
            </p>
            {error ? (
              <button type="button" onClick={() => void refresh()}>
                Retry settings
              </button>
            ) : null}
          </div>
        </div>
        {historyPanel}
      </div>
    );
  }

  return (
    <div className="screen">
      {/* SETTINGS PANEL */}
      <div className="panel panel-grow">
        <div className="panel-body" style={{ padding: "26px 30px" }}>
          <div className="hstack spread" style={{ gap: 8 }}>
            <h1>Dictation</h1>
            {historyToggle}
          </div>
          <p className="muted" style={{ margin: "4px 0 24px" }}>
            Hold a hotkey, speak, release. Speech recognition runs on this Mac; cleanup and
            translation follow your configured provider. Saved text stays available if insertion is
            not confirmed.
          </p>

          {error ? (
            <p role="alert" style={{ marginBottom: 12 }}>
              {error}
            </p>
          ) : null}
          {settings.loadWarning ? (
            <div className="banner banner-warning" role="alert" style={{ marginBottom: 14 }}>
              <span>{settings.loadWarning}</span>
              <button
                type="button"
                className="btn-sm"
                onClick={() => {
                  void setDictationSettings(settings, true)
                    .then(() => getDictationSettings())
                    .then((restored) => {
                      lastSaved.current = restored;
                      setSettings(restored);
                      setError(null);
                      setSaved(true);
                    })
                    .catch((e) => setError(String(e)));
                }}
              >
                Restore default settings
              </button>
            </div>
          ) : null}
          {status && !status.signatureTrusted ? (
            <div className="banner banner-warning" role="alert" style={{ marginBottom: 14 }}>
              <span>
                This build is signed with a certificate macOS does not trust, so it can never be
                granted Accessibility or Input Monitoring. Re-sign it with a trusted identity (see
                scripts/create-signing-cert.sh).
              </span>
            </div>
          ) : null}

          {status && !status.accessibilityTrusted ? (
            <div className="banner banner-warning" role="alert" style={{ marginBottom: 14 }}>
              <span>
                Accessibility permission is required to insert text. If you already granted it,
                remove Arya and add it again — macOS matches a grant to the exact build that was
                signed.
              </span>
              <button
                type="button"
                className="btn-sm"
                onClick={() => void openAccessibilitySettings()}
              >
                Open System Settings
              </button>
            </div>
          ) : null}

          {status?.inputMonitoringGranted === false &&
          settings.shortcut.toLowerCase().replaceAll(" ", "") === "rightshift" ? (
            <div className="banner banner-warning" role="alert">
              <span>
                {status.inputMonitoringState === "denied"
                  ? "Input Monitoring is not granted, so Arya cannot read Right Shift."
                  : "Input Monitoring permission is required for Right Shift."}
                {status.trigger?.tapCreated
                  ? " The trigger is installed and waiting."
                  : " The trigger is not installed yet."}
              </span>
              <button
                type="button"
                className="btn-sm"
                onClick={() =>
                  void openInputMonitoringSettings().catch((error: unknown) =>
                    setError(String(error)),
                  )
                }
              >
                Open Input Monitoring
              </button>
            </div>
          ) : null}
          <div className="stack" style={{ maxWidth: 560, gap: 14 }}>
            <div className="card-sunken">
              <div className="spread hstack">
                <div>
                  <div style={{ fontSize: 14, fontWeight: 600 }}>Hotkey</div>
                  <div className="muted" style={{ fontSize: 12.5 }}>
                    Hold to dictate
                  </div>
                </div>
                <input
                  className="mono"
                  style={{ width: 130, textAlign: "center" }}
                  value={settings.shortcut}
                  onChange={(e) => setSettings({ ...settings, shortcut: e.target.value })}
                  onBlur={() => void save(settings)}
                  aria-label="dictation hotkey"
                />
              </div>
              <div className="spread hstack" style={{ marginTop: 14 }}>
                <div style={{ fontSize: 14, fontWeight: 600 }}>Mode</div>
                <select
                  aria-label="mode"
                  style={{ width: "auto" }}
                  value={settings.mode}
                  onChange={(e) =>
                    void save({ ...settings, mode: e.target.value as DictationSettings["mode"] })
                  }
                >
                  <option value="push-to-talk">Push to talk</option>
                  <option value="toggle">Toggle</option>
                </select>
              </div>
              {saved ? (
                <small style={{ display: "block", marginTop: 10, color: "var(--success)" }}>
                  Saved.
                </small>
              ) : null}
            </div>

            <div className="card-sunken">
              <div style={{ fontSize: 14, fontWeight: 600, marginBottom: 10 }}>Cleanup</div>
              <div className="seg" style={{ width: "100%", gap: 8 }}>
                {POLISH_LEVELS.map((p) => (
                  <button
                    key={p.value}
                    type="button"
                    className="seg-btn"
                    aria-pressed={settings.polish === p.value}
                    style={{ flex: 1 }}
                    onClick={() => void save({ ...settings, polish: p.value })}
                  >
                    {p.label}
                  </button>
                ))}
              </div>
              <div style={{ fontSize: 14, fontWeight: 600, margin: "14px 0 10px" }}>Style</div>
              <div className="seg" style={{ width: "100%", gap: 8 }}>
                {STYLES.map((s) => (
                  <button
                    key={s.value}
                    type="button"
                    className="seg-btn"
                    aria-pressed={settings.style === s.value}
                    style={{ flex: 1 }}
                    onClick={() => void save({ ...settings, style: s.value })}
                  >
                    {s.label}
                  </button>
                ))}
              </div>
              <div style={{ fontSize: 14, fontWeight: 600, margin: "14px 0 10px" }}>
                Polished tone
                <span className="muted" style={{ fontWeight: 400, fontSize: 12.5, marginLeft: 6 }}>
                  applied when Polished
                </span>
              </div>
              <div className="seg" style={{ width: "100%", gap: 8 }}>
                {TONES.map((t) => (
                  <button
                    key={t.value}
                    type="button"
                    className="seg-btn"
                    aria-pressed={settings.tone === t.value}
                    style={{ flex: 1 }}
                    onClick={() => void save({ ...settings, tone: t.value })}
                  >
                    {t.label}
                  </button>
                ))}
              </div>
            </div>

            <div className="card-sunken">
              <div className="spread hstack">
                <div>
                  <div style={{ fontSize: 14, fontWeight: 600 }}>Recognition model</div>
                  <div className="muted" style={{ fontSize: 12.5 }}>
                    Higher accuracy for dictated wording
                  </div>
                </div>
                <select
                  aria-label="recognition model"
                  style={{ width: "auto" }}
                  value={settings.speechModel}
                  onChange={(e) => void save({ ...settings, speechModel: e.target.value })}
                >
                  {SPEECH_MODELS.map((model) => (
                    <option key={model.value} value={model.value}>
                      {model.label}
                    </option>
                  ))}
                </select>
              </div>
              <div className="spread hstack" style={{ marginTop: 12 }}>
                <div style={{ fontSize: 14, fontWeight: 600 }}>Speech language</div>
                <select
                  aria-label="speech language"
                  style={{ width: "auto" }}
                  value={settings.language ?? ""}
                  onChange={(e) => void save({ ...settings, language: e.target.value || null })}
                >
                  {SPEECH_LANGUAGES.map((l) => (
                    <option key={l.code} value={l.code}>
                      {l.label}
                    </option>
                  ))}
                </select>
              </div>
              {SPEECH_MODELS.find((m) => m.value === settings.speechModel)?.englishOnly &&
              settings.language !== "en" ? (
                <p className="muted" style={{ marginTop: 10, marginBottom: 0, fontSize: 12.5 }}>
                  This recognition model only understands English — choose “High accuracy ·
                  multilingual” to dictate in other languages.
                </p>
              ) : null}
            </div>

            <div className="card-sunken">
              <div className="spread hstack">
                <div style={{ fontSize: 14, fontWeight: 600 }}>Translate to</div>
                <select
                  aria-label="translate to"
                  style={{ width: "auto" }}
                  value={settings.translate ?? ""}
                  onChange={(e) => void save({ ...settings, translate: e.target.value || null })}
                >
                  <option value="">Off</option>
                  {TRANSLATE_LANGUAGES.map((l) => (
                    <option key={l} value={l}>
                      {l}
                    </option>
                  ))}
                </select>
              </div>
              {settings.translate ? (
                <>
                  <div className="spread hstack" style={{ marginTop: 12 }}>
                    <div className="muted" style={{ fontSize: 12.5, maxWidth: 320 }}>
                      {translateHint(settings.language, settings.translate)}
                    </div>
                    <select
                      aria-label="translation engine"
                      style={{ width: "auto" }}
                      value={settings.translateProvider}
                      onChange={(e) =>
                        void save({
                          ...settings,
                          translateProvider: e.target
                            .value as DictationSettings["translateProvider"],
                        })
                      }
                    >
                      <option value="local">Configured Ollama endpoint</option>
                      <option value="cloud">Cloud</option>
                    </select>
                  </div>
                  {settings.translateProvider === "local" ? (
                    <div className="spread hstack" style={{ marginTop: 10 }}>
                      <div className="muted" style={{ fontSize: 12.5 }}>
                        Local model
                      </div>
                      <select
                        aria-label="translation model"
                        style={{ width: "auto", maxWidth: 280 }}
                        value={settings.translateModel ?? ""}
                        onChange={(e) =>
                          void save({ ...settings, translateModel: e.target.value || null })
                        }
                      >
                        <option value="">Auto</option>
                        {ollamaModels.map((m) => (
                          <option key={m} value={m}>
                            {m}
                          </option>
                        ))}
                      </select>
                    </div>
                  ) : null}
                </>
              ) : null}
            </div>

            <div className="card-sunken">
              <div style={{ fontSize: 14, fontWeight: 600, marginBottom: 10 }}>Microphone</div>
              <select
                value={settings.microphone ?? ""}
                onChange={(e) => void save({ ...settings, microphone: e.target.value || null })}
                aria-label="microphone device"
              >
                <option value="">System default</option>
                {status?.inputDevices.map((device) => (
                  <option key={device} value={device}>
                    {device}
                  </option>
                ))}
              </select>
            </div>

            <div className="card-sunken">
              <label className="spread hstack" style={{ cursor: "pointer" }}>
                <div>
                  <div style={{ fontSize: 14, fontWeight: 600 }}>Live streaming preview</div>
                  <div className="muted" style={{ fontSize: 12.5 }}>
                    Show words as you speak. Downloads a small model on first use; the inserted text
                    still uses Whisper.
                  </div>
                </div>
                <input
                  type="checkbox"
                  checked={settings.streaming}
                  onChange={(e) => {
                    const on = e.target.checked;
                    void save({ ...settings, streaming: on });
                    if (on) {
                      setNotice("Preparing the streaming model…");
                      void dictationPrepareStreaming()
                        .then(() => setNotice("Streaming preview ready."))
                        .catch((err) => {
                          setNotice(null);
                          setError(String(err));
                        });
                    }
                  }}
                  aria-label="live streaming preview"
                />
              </label>
            </div>

            <div className="card-sunken">
              <label className="spread hstack" style={{ cursor: "pointer" }}>
                <div>
                  <div style={{ fontSize: 14, fontWeight: 600 }}>Low-power mode</div>
                  <div className="muted" style={{ fontSize: 12.5 }}>
                    Skip background KB reindex, idle speech engines sooner, and prefer CPU
                    inference. Helpful on older Macs or when running on battery.
                  </div>
                </div>
                <input
                  type="checkbox"
                  checked={settings.lowPower}
                  onChange={(e) => void save({ ...settings, lowPower: e.target.checked })}
                  aria-label="low-power mode"
                />
              </label>
            </div>

            <div className="card-sunken">
              <div className="spread hstack" style={{ marginBottom: 12 }}>
                <div style={{ fontSize: 14, fontWeight: 600 }}>Voice profiles</div>
              </div>
              <small className="muted" style={{ display: "block", marginBottom: 10 }}>
                Enroll voices so meeting notes use real names. Speak naturally for six seconds after
                pressing Enroll.
              </small>
              <ul aria-label="voice profiles" className="plain hstack wrap" style={{ gap: 10 }}>
                {profiles.map((profile) => (
                  <li key={profile.id}>
                    <span className="chip">
                      <span className="avatar" style={{ width: 22, height: 22, fontSize: 11 }}>
                        {profile.name.charAt(0).toUpperCase()}
                      </span>
                      {profile.name}
                      <button
                        type="button"
                        className="tab-close bare"
                        aria-label={`delete ${profile.name}`}
                        onClick={() => void deleteSpeakerProfile(profile.id).then(refresh)}
                      >
                        ×
                      </button>
                    </span>
                  </li>
                ))}
              </ul>
              <form
                className="hstack"
                style={{ marginTop: 10 }}
                onSubmit={(e) => {
                  e.preventDefault();
                  if (!profileName.trim()) return;
                  setEnrolling(true);
                  void enrollSpeakerProfile(profileName.trim())
                    .then(() => {
                      setProfileName("");
                      return refresh();
                    })
                    .catch((err) => setError(String(err)))
                    .finally(() => setEnrolling(false));
                }}
              >
                <input
                  placeholder="name"
                  value={profileName}
                  onChange={(e) => setProfileName(e.target.value)}
                  aria-label="profile name"
                />
                <button type="submit" disabled={enrolling}>
                  {enrolling ? "Listening…" : "Enroll (6s)"}
                </button>
              </form>
            </div>

            <div className="card-sunken">
              <div style={{ fontSize: 14, fontWeight: 600, marginBottom: 10 }}>
                Custom dictionary
              </div>
              <ul aria-label="dictionary" className="plain hstack wrap" style={{ gap: 7 }}>
                {dictionary.map((entry) => (
                  <li key={entry.id}>
                    <span className="chip chip-mono">
                      {entry.pattern} → {entry.replacement}
                      <button
                        type="button"
                        className="tab-close bare"
                        aria-label={`delete ${entry.pattern}`}
                        onClick={() => void deleteDictionaryEntry(entry.id).then(refresh)}
                      >
                        ×
                      </button>
                    </span>
                  </li>
                ))}
              </ul>
              <form
                className="hstack"
                style={{ marginTop: 10 }}
                onSubmit={(e) => {
                  e.preventDefault();
                  void createDictionaryEntry(pattern, replacement)
                    .then(() => {
                      setPattern("");
                      setReplacement("");
                      return refresh();
                    })
                    .catch((err) => setError(String(err)));
                }}
              >
                <input
                  placeholder="heard as"
                  value={pattern}
                  onChange={(e) => setPattern(e.target.value)}
                  aria-label="dictionary pattern"
                />
                <input
                  placeholder="replace with"
                  value={replacement}
                  onChange={(e) => setReplacement(e.target.value)}
                  aria-label="dictionary replacement"
                />
                <button type="submit">Add</button>
              </form>
            </div>
          </div>
        </div>
      </div>

      {/* RECENT DICTATIONS PANEL */}
      {historyPanel}

      {menuFor ? (
        <div
          ref={menuRef}
          className="context-menu"
          style={{ top: menuFor.y, left: menuFor.x }}
          role="menu"
        >
          <button type="button" role="menuitem" onClick={() => convertToNote(menuFor.id)}>
            Convert to note
          </button>
          <button type="button" role="menuitem" onClick={() => convertToMinutes(menuFor.id)}>
            Convert to meeting minutes
          </button>
          <div className="context-menu-sep" />
          <div className="context-menu-label">Translate to</div>
          <div className="context-menu-scroll">
            {TRANSLATE_LANGUAGES.map((l) => (
              <button
                key={l}
                type="button"
                role="menuitem"
                onClick={() => translateTo(menuFor.id, l)}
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
              const id = menuFor.id;
              setMenuFor(null);
              void confirm({
                title: "Delete this dictation?",
                message: "Its text and saved audio are removed. This cannot be undone.",
                confirmLabel: "Delete",
              })
                .then(async (confirmed) => {
                  if (!confirmed) return;
                  await deleteDictationHistoryItem(id);
                  await refresh();
                })
                .catch((e) => setError(String(e)));
            }}
          >
            Delete
          </button>
        </div>
      ) : null}

      {confirmDialog}
      <TypeToConfirmDialog
        open={clearOpen}
        title="Clear all dictation history?"
        message="This permanently deletes every saved dictation and cannot be undone."
        phrase="confirm"
        confirmLabel="Delete everything"
        onConfirm={() => {
          setClearOpen(false);
          void clearDictationHistory()
            .then(refresh)
            .catch((e) => setError(String(e)));
        }}
        onCancel={() => setClearOpen(false)}
      />
    </div>
  );
}
