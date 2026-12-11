import { useCallback, useEffect, useRef, useState } from "react";
import { isLoopbackEndpoint } from "../lib/modelDestination";
import {
  cancelSpeechDownload,
  deleteSpeechModel,
  downloadSpeechModel,
  formatBytes,
  type KeyProvider,
  type KeysStatus,
  keysClear,
  keysSet,
  keysStatus,
  type OllamaStatus,
  ollamaStatus,
  onSpeechDownloadProgress,
  type SpeechModelStatus,
  speechModelsStatus,
} from "../lib/models";
import { ExternalLink } from "../ui/ExternalLink";

/**
 * Model setup: the three things a fresh install needs before its AI features
 * work — a cloud API key (or), a running Ollama (or), and a downloaded speech
 * model. Rendered inside the Account screen in local mode.
 */
export function ModelSettings() {
  return (
    <>
      <ApiKeysCard />
      <OllamaCard />
      <SpeechModelsCard />
    </>
  );
}

// ---------------------------------------------------------------------------
// Cloud API keys
// ---------------------------------------------------------------------------

const PROVIDERS: {
  id: KeyProvider;
  label: string;
  placeholder: string;
  href: string;
}[] = [
  {
    id: "anthropic",
    label: "Anthropic (Claude)",
    placeholder: "sk-ant-…",
    href: "https://console.anthropic.com/settings/keys",
  },
  {
    id: "openai",
    label: "OpenAI (GPT)",
    placeholder: "sk-…",
    href: "https://platform.openai.com/api-keys",
  },
];

function ApiKeysCard() {
  const [status, setStatus] = useState<KeysStatus>({ openai: false, anthropic: false });

  useEffect(() => {
    void keysStatus()
      .then(setStatus)
      .catch(() => {});
  }, []);

  return (
    <div className="card" style={{ marginBottom: 14 }}>
      <div style={{ fontSize: 14, fontWeight: 600, marginBottom: 4 }}>Cloud API keys</div>
      <div className="muted" style={{ fontSize: 12, marginBottom: 14 }}>
        Optional. Add your own key to use frontier models when you don't run local ones. Keys are
        stored in your macOS Keychain and sent only to the provider — never to us.
      </div>
      {PROVIDERS.map((p) => (
        <ApiKeyRow key={p.id} provider={p} isSet={status[p.id]} onChange={setStatus} />
      ))}
    </div>
  );
}

function ApiKeyRow({
  provider,
  isSet,
  onChange,
}: {
  provider: (typeof PROVIDERS)[number];
  isSet: boolean;
  onChange: (s: KeysStatus) => void;
}) {
  const [value, setValue] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  // A failure keeps what was typed so the user can retry without re-pasting.
  const save = async () => {
    if (!value.trim()) return;
    setBusy(true);
    setError(null);
    try {
      onChange(await keysSet(provider.id, value.trim()));
      setValue("");
    } catch (e) {
      setError(String(e));
    } finally {
      setBusy(false);
    }
  };

  const remove = async () => {
    setBusy(true);
    setError(null);
    try {
      onChange(await keysClear(provider.id));
      setValue("");
    } catch (e) {
      setError(String(e));
    } finally {
      setBusy(false);
    }
  };

  return (
    <div style={{ marginBottom: 12 }}>
      <div className="spread" style={{ alignItems: "baseline", marginBottom: 6 }}>
        <span style={{ fontSize: 13, fontWeight: 500 }}>{provider.label}</span>
        <span className={isSet ? "badge badge-success" : "badge"} style={{ fontSize: 11 }}>
          {isSet ? "Key saved" : "Not set"}
        </span>
      </div>
      <div className="hstack" style={{ gap: 8 }}>
        <input
          type="password"
          aria-label={`${provider.label} API key`}
          className="input"
          style={{ flex: 1, minWidth: 0 }}
          placeholder={isSet ? "Enter a new key to replace" : provider.placeholder}
          value={value}
          autoComplete="off"
          spellCheck={false}
          onChange={(e) => setValue(e.target.value)}
          onKeyDown={(e) => {
            if (e.key === "Enter") void save();
          }}
          disabled={busy}
        />
        <button
          type="button"
          className="btn-primary btn-sm"
          onClick={() => void save()}
          disabled={busy || !value.trim()}
        >
          Save
        </button>
        {isSet ? (
          <button
            type="button"
            className="btn-ghost btn-sm"
            onClick={() => void remove()}
            disabled={busy}
          >
            Remove
          </button>
        ) : null}
      </div>
      {error ? (
        <p role="alert" style={{ fontSize: 12, margin: "6px 0 0" }}>
          {error}
        </p>
      ) : null}
      <ExternalLink className="muted" style={{ fontSize: 11 }} href={provider.href}>
        Get a key ↗
      </ExternalLink>
    </div>
  );
}

// ---------------------------------------------------------------------------
// Ollama (local models)
// ---------------------------------------------------------------------------

function OllamaCard() {
  const [status, setStatus] = useState<OllamaStatus | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [checking, setChecking] = useState(false);

  const check = useCallback(async () => {
    setChecking(true);
    try {
      setStatus(await ollamaStatus());
      setError(null);
    } catch (e) {
      // A failed check proves nothing about Ollama: drop the last result
      // rather than keep showing "Connected", and say why.
      setStatus(null);
      setError(String(e));
    } finally {
      setChecking(false);
    }
  }, []);

  useEffect(() => {
    void check();
  }, [check]);

  const reachable = status?.reachable ?? false;
  const noModels = reachable && (status?.modelCount ?? 0) === 0;

  return (
    <div className="card" style={{ marginBottom: 14 }}>
      <div className="spread" style={{ alignItems: "baseline", marginBottom: 4 }}>
        <div style={{ fontSize: 14, fontWeight: 600 }}>Local models (Ollama)</div>
        <span
          className={reachable ? "badge badge-success" : "badge badge-warning"}
          style={{ fontSize: 11 }}
        >
          {reachable
            ? `Connected · ${status?.modelCount} model${status?.modelCount === 1 ? "" : "s"}`
            : "Not detected"}
        </span>
      </div>
      <div className="muted" style={{ fontSize: 12, marginBottom: 12 }}>
        {status?.url && isLoopbackEndpoint(status.url)
          ? "Configured on this Mac. Ollama receives prompts and selected context; offline use requires installed models and tools that do not access the network."
          : "Configured endpoint may be remote. Prompts and selected context are sent to that endpoint."}
        {status?.url ? (
          <div>
            Endpoint: <code>{status.url}</code>
          </div>
        ) : null}
      </div>

      {error ? (
        <p role="alert" style={{ fontSize: 12, margin: "0 0 12px" }}>
          {error}
        </p>
      ) : null}

      {!reachable ? (
        <ol
          className="muted"
          style={{ fontSize: 12.5, margin: "0 0 12px", paddingLeft: 18, lineHeight: 1.7 }}
        >
          <li>
            Install Ollama from{" "}
            <ExternalLink href="https://ollama.com/download">ollama.com/download</ExternalLink>.
          </li>
          <li>
            Open Terminal and pull a model, e.g. <code>ollama pull llama3.2</code>.
          </li>
          <li>Come back and check again — Arya finds it automatically.</li>
        </ol>
      ) : noModels ? (
        <div className="muted" style={{ fontSize: 12.5, marginBottom: 12 }}>
          Ollama is running but has no chat models yet. Pull one, e.g.{" "}
          <code>ollama pull llama3.2</code>.
        </div>
      ) : null}

      <button
        type="button"
        className="btn-ghost btn-sm"
        onClick={() => void check()}
        disabled={checking}
      >
        {checking ? "Checking…" : "Check again"}
      </button>
    </div>
  );
}

// ---------------------------------------------------------------------------
// Speech (Whisper) models
// ---------------------------------------------------------------------------

const SPEECH_LABELS: Record<string, string> = {
  "whisper-large-v3-turbo-q5_0": "High accuracy · multilingual",
  "whisper-base.en": "Fast · English only",
  "whisper-tiny.en": "Tiny · English only",
};

/**
 * Speech model downloads with progress and cancel. Shared by Account → Models
 * and the onboarding "Try dictation" step, which cannot open Account yet.
 */
export function SpeechModelsCard() {
  const [error, setError] = useState<string | null>(null);
  const [models, setModels] = useState<SpeechModelStatus[]>([]);
  const [progress, setProgress] = useState<Record<string, number>>({});
  const [busy, setBusy] = useState<string | null>(null);
  const busyRef = useRef<string | null>(null);
  busyRef.current = busy;

  const refresh = useCallback(async () => {
    setModels(await speechModelsStatus());
  }, []);

  useEffect(() => {
    void refresh().catch((error: unknown) => setError(String(error)));
    const unlisten = onSpeechDownloadProgress((p) => {
      setProgress((prev) => ({
        ...prev,
        [p.id]: p.total > 0 ? Math.round((p.received / p.total) * 100) : (prev[p.id] ?? 0),
      }));
      if (p.done) void refresh().catch((error: unknown) => setError(String(error)));
    });
    return () => {
      void unlisten.then((fn) => fn());
    };
  }, [refresh]);

  const download = async (id: string) => {
    setError(null);
    setBusy(id);
    setProgress((prev) => ({ ...prev, [id]: 0 }));
    try {
      await downloadSpeechModel(id);
      await refresh();
    } catch (error) {
      setError(String(error));
    } finally {
      setBusy(null);
      setProgress((prev) => {
        const next = { ...prev };
        delete next[id];
        return next;
      });
    }
  };

  const remove = async (id: string) => {
    setError(null);
    setBusy(id);
    try {
      await deleteSpeechModel(id);
      await refresh();
    } catch (error) {
      setError(String(error));
    } finally {
      setBusy(null);
    }
  };

  return (
    <div className="card" style={{ marginBottom: 14 }}>
      <div style={{ fontSize: 14, fontWeight: 600, marginBottom: 4 }}>Speech models (Whisper)</div>
      <div className="muted" style={{ fontSize: 12, marginBottom: 14 }}>
        On-device transcription for dictation and meeting notes. Download your selected model before
        dictating. Downloads can be cancelled and retried.
      </div>
      {error ? <p role="alert">{error}</p> : null}
      {models.map((m) => {
        const downloading = busy === m.id && m.id in progress;
        const pct = progress[m.id] ?? 0;
        return (
          <div key={m.id} style={{ marginBottom: 12 }}>
            <div className="spread" style={{ alignItems: "baseline" }}>
              <span style={{ fontSize: 13, fontWeight: 500 }}>{SPEECH_LABELS[m.id] ?? m.id}</span>
              <span className="mono muted" style={{ fontSize: 11.5 }}>
                {formatBytes(m.approxBytes)}
              </span>
            </div>
            <div className="hstack" style={{ gap: 8, marginTop: 6 }}>
              {m.downloaded ? (
                <>
                  <span className="badge badge-success" style={{ fontSize: 11 }}>
                    Downloaded
                  </span>
                  <button
                    type="button"
                    className="btn-ghost btn-sm"
                    onClick={() => void remove(m.id)}
                    disabled={busy !== null}
                  >
                    Remove
                  </button>
                </>
              ) : downloading ? (
                <div style={{ flex: 1 }}>
                  <div className="meter">
                    <div
                      className="meter-fill"
                      style={{ width: `${pct}%`, background: "var(--accent)" }}
                    />
                  </div>
                  <div className="mono muted" style={{ fontSize: 11, marginTop: 4 }}>
                    Downloading… {pct}%
                  </div>
                  <button
                    type="button"
                    className="btn-ghost btn-sm"
                    onClick={() =>
                      void cancelSpeechDownload(m.id).catch((error: unknown) =>
                        setError(String(error)),
                      )
                    }
                  >
                    Cancel download
                  </button>
                </div>
              ) : (
                <button
                  type="button"
                  className="btn-primary btn-sm"
                  onClick={() => void download(m.id)}
                  disabled={busy !== null}
                >
                  Download
                </button>
              )}
            </div>
          </div>
        );
      })}
    </div>
  );
}
