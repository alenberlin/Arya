import { useEffect, useRef } from "react";
import type { DictationTranslation, HistoryItem } from "../lib/dictation";
import { CheckIcon, CopyIcon } from "../ui/icons";
import { menuAnchor } from "../ui/menuPosition";
import { PaneState } from "../ui/PaneState";

/** How the delivery landed, in the user's terms. */
export function deliveryLabel(item: HistoryItem): string {
  switch (item.deliveryVerdict) {
    case "inserted":
      return "Saved · inserted";
    case "anchor_mismatch":
      return "Saved · inserted, exact position unconfirmed";
    case "unverified":
      return "Saved · sent, not confirmed — copy if needed";
    case "transcript_region_removed":
      return "Saved · the app discarded it — copy to recover";
    case "blocked":
      return "Saved · this app rejects pasted text — copy to recover";
    case "on_clipboard":
      return "Saved · copied to your clipboard — press ⌘V to paste";
    case "failed":
      return "Saved · not delivered — copy to recover";
    default:
      break;
  }
  switch (item.deliveryStatus) {
    case "confirmed":
      return "Saved · delivery confirmed";
    case "unconfirmed":
      return "Saved · delivery unconfirmed — copy if needed";
    case "failed":
      return "Saved · delivery failed — copy to recover";
    default:
      return "Saved";
  }
}

interface Props {
  loading: boolean;
  error: string | null;
  hasMore: boolean;
  onLoadMore: () => void;
  onRefresh: () => void;
  history: HistoryItem[];
  /** On-demand translations (F8) keyed by dictation id, shown below the original. */
  translations: Record<string, DictationTranslation[]>;
  notice: string | null;
  copiedId: string | null;
  onClearAll: () => void;
  onOpenMenu: (id: string, x: number, y: number) => void;
  onCopy: (id: string, text: string) => void;
  /** Transcribe a row's stored audio again. */
  onRetranscribe: (id: string) => void;
  /** The row being re-transcribed right now, if any. */
  retranscribingId: string | null;
  /** A row opened from Search or Galaxy: scrolled into view and highlighted. */
  focusId?: string | null;
}

/** The right-hand column of the Dictation screen: the recent-dictation history
 * with copy / ⋯ actions and a "Clear all" affordance. */
export function RecentDictations({
  loading,
  error,
  hasMore,
  onLoadMore,
  onRefresh,
  history,
  translations,
  notice,
  copiedId,
  onClearAll,
  onOpenMenu,
  onCopy,
  onRetranscribe,
  retranscribingId,
  focusId = null,
}: Props) {
  const listRef = useRef<HTMLUListElement>(null);
  const focusPresent = focusId !== null && history.some((item) => item.id === focusId);
  useEffect(() => {
    if (!focusPresent || !focusId) return;
    const rows = listRef.current?.querySelectorAll<HTMLElement>("li[data-id]") ?? [];
    const row = Array.from(rows).find((el) => el.dataset.id === focusId);
    // jsdom has no scrollIntoView; real WebKit always does.
    row?.scrollIntoView?.({ block: "center" });
  }, [focusId, focusPresent]);

  return (
    <div className="panel" style={{ width: 300, flex: "0 0 300px" }}>
      <div className="panel-head hstack spread">
        <span className="section-label">Recent dictations</span>
        <button type="button" className="btn-sm" onClick={onRefresh} disabled={loading}>
          Refresh
        </button>
        {history.length > 0 ? (
          <button type="button" className="btn-sm btn-danger" onClick={onClearAll}>
            Clear all
          </button>
        ) : null}
      </div>
      <div className="panel-body">
        {error ? <p role="alert">{error}</p> : null}
        {loading ? <p role="status">Loading history…</p> : null}
        {notice ? (
          <p role="status" className="muted" style={{ fontSize: 12, padding: "0 4px 8px" }}>
            {notice}
          </p>
        ) : null}
        <ul ref={listRef} aria-label="dictation history" className="plain">
          {history.map((item) => (
            <li
              key={item.id}
              data-id={item.id}
              aria-current={item.id === focusId ? "true" : undefined}
              className={item.id === focusId ? "card-sunken is-focused" : "card-sunken"}
              style={{ margin: "4px 0", padding: 12 }}
              onContextMenu={(e) => {
                e.preventDefault();
                const at = menuAnchor(e);
                onOpenMenu(item.id, at.x, at.y);
              }}
            >
              <p className="muted" style={{ fontSize: 11, margin: "0 0 6px" }}>
                {deliveryLabel(item)}
              </p>
              {item.error ? <p style={{ fontSize: 12 }}>{item.error}</p> : null}
              {item.translatedText ? (
                <>
                  <div style={{ fontSize: 13, lineHeight: 1.55, marginBottom: 3 }}>
                    {item.translatedText}
                  </div>
                  <div className="muted" style={{ fontSize: 12, lineHeight: 1.5, marginBottom: 6 }}>
                    <span className="mono" style={{ fontSize: 9.5 }}>
                      {item.targetLang ? `${item.targetLang} ← EN` : "EN"}
                    </span>{" "}
                    {item.cleanText}
                  </div>
                </>
              ) : (
                <div style={{ fontSize: 13, lineHeight: 1.55, marginBottom: 6 }}>
                  {item.cleanText}
                </div>
              )}
              {(translations[item.id] ?? []).map((t) => (
                <div key={t.id} style={{ fontSize: 13, lineHeight: 1.55, marginTop: 4 }}>
                  <span className="mono muted" style={{ fontSize: 9.5, marginRight: 6 }}>
                    {t.lang}
                  </span>
                  {t.text}
                </div>
              ))}
              <div className="spread hstack">
                <span className="mono muted" style={{ fontSize: 10.5 }}>
                  {(item.durationMs / 1000).toFixed(1)}s · ASR {item.asrMs}ms
                  {item.appBundleId ? ` · ${item.appBundleId}` : ""}
                </span>
                <span className="hstack" style={{ gap: 2 }}>
                  {item.hasAudio ? (
                    <button
                      type="button"
                      className="btn-sm"
                      disabled={retranscribingId !== null}
                      onClick={() => onRetranscribe(item.id)}
                    >
                      {retranscribingId === item.id ? "Transcribing…" : "Re-transcribe"}
                    </button>
                  ) : null}
                  <button
                    type="button"
                    className="tab-close bare"
                    aria-label={copiedId === item.id ? "copied" : "copy text"}
                    title={copiedId === item.id ? "Copied!" : "Copy text"}
                    onClick={() => onCopy(item.id, item.translatedText ?? item.cleanText)}
                  >
                    {copiedId === item.id ? (
                      <CheckIcon className="hist-action-icon copied" />
                    ) : (
                      <CopyIcon className="hist-action-icon" />
                    )}
                  </button>
                  <button
                    type="button"
                    className="tab-close bare"
                    aria-label="dictation actions"
                    onClick={(e) => {
                      const at = menuAnchor(e);
                      onOpenMenu(item.id, at.x, at.y);
                    }}
                  >
                    ⋯
                  </button>
                </span>
              </div>
            </li>
          ))}
        </ul>
        {hasMore ? (
          <button type="button" onClick={onLoadMore} disabled={loading}>
            Load older dictations
          </button>
        ) : null}
        {history.length === 0 && !loading && !error ? (
          <PaneState
            kind="empty"
            title="No dictations yet"
            description="Hold the Right Shift key anywhere and speak. Your last dictation shows here so you can copy or translate it."
          />
        ) : null}
      </div>
    </div>
  );
}
