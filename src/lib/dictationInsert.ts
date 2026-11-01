import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import { useEffect } from "react";

/** The main-window capture request, sent before recognition starts. */
export const DICTATION_CAPTURE_EVENT = "dictation:capture-target";
/** Delivery requests must contain the same attempt ID as their capture request. */
export const DICTATION_INSERT_EVENT = "dictation:insert";

/** Acknowledgement describes delivery only; history persistence is independent. */
export interface DictationDeliveryResult {
  outcome: "confirmed" | "failed" | "unconfirmed";
  message: string | null;
}

/** An immutable capture-time editor selection and its guarded insertion adapter. */
export interface CapturedDictationTarget {
  isCurrent: () => boolean;
  insert: (text: string) => DictationDeliveryResult | Promise<DictationDeliveryResult>;
}

type EditorCapture = (active: Element) => CapturedDictationTarget | null;
const editors = new Set<EditorCapture>();

/** Register a mounted rich editor; unregistering invalidates its captured targets. */
export function registerDictationEditor(capture: EditorCapture): () => void {
  editors.add(capture);
  return () => {
    editors.delete(capture);
  };
}

function captureFormField(el: Element | null): CapturedDictationTarget | null {
  if (
    !(el instanceof HTMLInputElement || el instanceof HTMLTextAreaElement) ||
    !document.hasFocus() ||
    el.disabled ||
    el.readOnly ||
    el.selectionStart === null ||
    el.selectionEnd === null ||
    (el instanceof HTMLInputElement && el.type === "password")
  )
    return null;
  const value = el.value;
  const start = el.selectionStart;
  const end = el.selectionEnd;
  const isCurrent = () =>
    document.hasFocus() &&
    el.isConnected &&
    document.activeElement === el &&
    !el.disabled &&
    !el.readOnly &&
    el.value === value &&
    el.selectionStart === start &&
    el.selectionEnd === end;
  return {
    isCurrent,
    insert: async (text) => {
      const next = value.slice(0, start) + text + value.slice(end);
      if (el.maxLength >= 0 && next.length > el.maxLength) {
        return {
          outcome: "failed",
          message: "The dictated text exceeds this field's length limit. Copy it from history.",
        };
      }
      const proto =
        el instanceof HTMLTextAreaElement
          ? HTMLTextAreaElement.prototype
          : HTMLInputElement.prototype;
      const setValue = Object.getOwnPropertyDescriptor(proto, "value")?.set;
      if (!setValue) return { outcome: "failed", message: "This field cannot accept dictation." };
      setValue.call(el, next);
      el.dispatchEvent(new Event("input", { bubbles: true }));
      el.setSelectionRange(start + text.length, start + text.length);
      // Allow controlled React state to settle before acknowledging the edit.
      await new Promise<void>((resolve) => setTimeout(resolve, 0));
      return el.isConnected && el.value === next
        ? { outcome: "confirmed", message: null }
        : {
            outcome: "unconfirmed",
            message:
              "The field did not retain the expected text. Check it before copying from history.",
          };
    },
  };
}

/**
 * Immediate helper for an explicitly requested local insertion. Dictation events
 * use the captured router below, never this delivery-time focus lookup.
 */
export function insertIntoFocusedFormField(text: string): boolean {
  const target = captureFormField(document.activeElement);
  if (!target?.isCurrent()) return false;
  void target.insert(text);
  return true;
}

interface Attempt {
  target: CapturedDictationTarget | null;
  result?: Promise<DictationDeliveryResult>;
}

/** Bounded, exactly-once in-app delivery routing keyed by native attempt IDs. */
export class DictationTargetRouter {
  private readonly attempts = new Map<string, Attempt>();

  /** Capture focus, selection and current content without moving the caret. */
  capture(attemptId: string): void {
    if (!attemptId || this.attempts.has(attemptId)) return;
    const active = document.hasFocus() ? document.activeElement : null;
    let target = captureFormField(active);
    if (!target && active) {
      for (const capture of editors) {
        const candidate = capture(active);
        if (!candidate) continue;
        target = {
          isCurrent: () =>
            document.hasFocus() &&
            editors.has(capture) &&
            active.isConnected &&
            document.activeElement === active &&
            candidate.isCurrent(),
          insert: candidate.insert,
        };
        break;
      }
    }
    this.attempts.set(attemptId, { target });
    if (this.attempts.size > 64) {
      const oldest = this.attempts.keys().next().value;
      if (oldest !== undefined) this.attempts.delete(oldest);
    }
  }

  /** Deliver at most once. Missing, obsolete and modified destinations fail closed. */
  async deliver(attemptId: string, text: string): Promise<DictationDeliveryResult> {
    const attempt = this.attempts.get(attemptId);
    if (!attempt)
      return {
        outcome: "failed",
        message:
          "The original dictation field could not be captured. Copy the saved text from history.",
      };
    if (attempt.result) return attempt.result;
    attempt.result = Promise.resolve().then(async () => {
      if (!text || !attempt.target?.isCurrent())
        return {
          outcome: "failed",
          message:
            "The original field or selection changed. Your text is saved in history; copy it into the intended field.",
        };
      try {
        return await attempt.target.insert(text);
      } catch (error) {
        return {
          outcome: "unconfirmed",
          message: `The editor could not confirm insertion. ${String(error)}`,
        };
      }
    });
    return attempt.result;
  }
}

/** Install the one main-window event router used by both form and rich-text editors. */
export function useFormFieldDictation(): void {
  useEffect(() => {
    const router = new DictationTargetRouter();
    const unlisteners: UnlistenFn[] = [];
    let disposed = false;
    const keep = (fn: UnlistenFn) => {
      if (disposed) fn();
      else unlisteners.push(fn);
    };
    void listen<{ attemptId: string }>(DICTATION_CAPTURE_EVENT, (event) => {
      if (event.payload?.attemptId) router.capture(event.payload.attemptId);
    }).then(keep);
    void listen<{ attemptId: string; text: string }>(DICTATION_INSERT_EVENT, (event) => {
      const { attemptId, text } = event.payload ?? {};
      if (!attemptId || typeof text !== "string") return;
      void router
        .deliver(attemptId, text)
        .then((result) => invoke("ack_dictation_delivery", { attemptId, ...result }))
        .catch(() => {
          // Native delivery times out to "unconfirmed" if acknowledgement cannot
          // cross IPC. Retrying the insertion here could duplicate an accepted edit.
        });
    }).then(keep);
    return () => {
      disposed = true;
      for (const fn of unlisteners) fn();
    };
  }, []);
}
