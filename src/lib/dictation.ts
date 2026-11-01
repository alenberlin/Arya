import { invoke } from "@tauri-apps/api/core";
import { commands, run } from "./ipc";

export type ActivationMode = "push-to-talk" | "toggle";
export type DictationStyle = "standard" | "casual-lowercase" | "formal";
/** How much cleanup a dictation gets: verbatim / mechanical / local-LLM. */
export type Polish = "raw" | "clean" | "polished";
/** Interpersonal register for the Polished rewrite (F6); ignored by Raw/Clean. */
export type PolishedTone = "neutral" | "polite" | "friendly" | "professional";
/** Which engine translates: local Ollama or cloud (Arya API). */
export type TranslateProvider = "local" | "cloud";

export interface DictationSettings {
  /** Temporary fallback settings must be explicitly restored before overwriting a corrupt file. */
  loadWarning?: string | null;
  shortcut: string;
  mode: ActivationMode;
  style: DictationStyle;
  polish: Polish;
  /** Tone applied to the Polished rewrite (F6). */
  tone: PolishedTone;
  language: string | null;
  microphone: string | null;
  speechModel: string;
  /** Stream the live preview via the online engine instead of whisper re-runs. */
  streaming: boolean;
  cleanupModel: string | null;
  ollamaUrl: string;
  /** Target language for translation (e.g. "German"); null = off. */
  translate: string | null;
  translateProvider: TranslateProvider;
  /** Ollama model for local translation; null = auto (cleanup model or default). */
  translateModel: string | null;
  /** Free GPU residency sooner, prefer CPU inference, skip background KB
   * reindex. Defaults to the ARYA_LOW_POWER env var. */
  lowPower: boolean;
}

export interface DictationStatus {
  accessibilityTrusted: boolean;
  inputMonitoringGranted?: boolean;
  /**
   * `"authorized"`, `"denied"` or `"not-determined"`.
   *
   * The three-state vocabulary is what lets the panel distinguish "you have
   * not been asked yet" from "you refused" instead of collapsing both into a
   * single false and sending the user to System Settings again.
   */
  inputMonitoringState?: string;
  /**
   * Whether macOS considers this build's code signature valid and trusted.
   *
   * A build signed with an untrusted certificate can never hold a privacy
   * grant, so the panel says exactly that rather than repeating a request
   * the user has already satisfied.
   */
  signatureTrusted?: boolean;
  /** Runtime truth about the Right-Shift trigger. */
  trigger?: TapHealth;
  recording: boolean;
  inputDevices: string[];
}

/**
 * Runtime truth about the Right-Shift trigger.
 *
 * macOS's permission APIs say whether a grant exists; this says whether the
 * trigger actually works — whether the event tap was created, and whether it
 * has ever delivered a transition.
 */
export interface TapHealth {
  /** A `CGEventTap` was created successfully. */
  tapCreated: boolean;
  /** How many Right-Shift transitions the tap has delivered since launch. */
  eventsSeen: number;
  /**
   * How many keyboard events of any kind the tap has delivered since launch.
   *
   * Non-zero means the tap is genuinely receiving events from macOS, so a zero
   * `eventsSeen` alongside a non-zero `keysSeen` means "the trigger is alive,
   * the user has not pressed Right Shift yet" rather than "the trigger is
   * dead".
   */
  keysSeen?: number;
  /** How long ago the last transition was seen, in milliseconds. */
  lastEventAgeMs?: number | null;
}

export interface HistoryItem {
  /** Persistence and external delivery are distinct outcomes. */
  deliveryStatus?: string;
  /** The precise delivery verdict, e.g. "inserted" or "anchor_mismatch". */
  deliveryVerdict?: string | null;
  /** Which mechanism delivered the text, when one did. */
  deliveryMechanism?: string | null;
  error?: string | null;
  /** Whether the dictation's audio is still stored, so it can be re-transcribed. */
  hasAudio?: boolean;
  id: string;
  rawText: string;
  cleanText: string;
  translatedText: string | null;
  targetLang: string | null;
  appBundleId: string | null;
  durationMs: number;
  asrMs: number;
  createdAt: string;
}

export interface DictionaryItem {
  id: string;
  pattern: string;
  replacement: string;
}

export const getDictationSettings = async (): Promise<DictationSettings> =>
  (await commands.getDictationSettings()) as DictationSettings;
export const setDictationSettings = (settings: DictationSettings, replaceCorrupt = false) =>
  invoke<void>("set_dictation_settings", { settings, replaceCorrupt });
/** Installed Ollama model names, for the translation-model picker. */
export const listOllamaModels = () => run<string[]>(commands.listOllamaModels());
export const getDictationStatus = async (): Promise<DictationStatus> => commands.dictationStatus();
export const openAccessibilitySettings = () => commands.openAccessibilitySettings();
/** Open the permission pane required by the Right Shift event tap. */
export const openInputMonitoringSettings = () => invoke<void>("open_input_monitoring_settings");
/** Read a bounded page; offset is advanced by the number of returned rows. */
export const listDictationHistory = (limit = 200, offset = 0) =>
  invoke<{ items: HistoryItem[]; recoveryWarning: string | null }>("list_dictation_history", {
    limit,
    offset,
  });

/** Transcribe a saved dictation's stored audio again; resolves to the new text. */
export const retranscribeDictation = (id: string) =>
  invoke<string>("retranscribe_dictation", { id });

/** An on-demand translation of a saved dictation (F8), stored non-destructively. */
export interface DictationTranslation {
  id: string;
  dictationId: string;
  lang: string;
  text: string;
  model: string;
  createdAt: string;
}
/** Translate a saved dictation into `targetLang` and store it below the original. */
export const translateDictation = (id: string, targetLang: string) =>
  invoke<DictationTranslation>("translate_dictation", { id, targetLang });
/** A dictation's on-demand translations, oldest first. */
export const listDictationTranslations = (id: string) =>
  invoke<DictationTranslation[]>("list_dictation_translations", { id });
/** All on-demand dictation translations (for rendering history in one load). */
export const listAllDictationTranslations = () =>
  invoke<DictationTranslation[]>("list_all_dictation_translations");
export const deleteDictationHistoryItem = (id: string) =>
  invoke<void>("delete_dictation_history_item", { id });
export const clearDictationHistory = () => invoke<void>("clear_dictation_history");
/** Stops a hands-free dictation (the pill's Stop button): transcribe + insert. */
export const dictationStop = () => commands.dictationStop();
/** Cancels the current dictation (the pill's ✕): discard, no insert. */
export const dictationCancel = () => commands.dictationCancel();
/** Sets a one-off polish level for the current dictation (not persisted). */
export const dictationSetSessionPolish = (polish: Polish) =>
  invoke<void>("dictation_set_session_polish", { polish });
/** Pins the given polish as the default for the app the dictation targets. */
export const dictationPinApp = (polish: Polish) => invoke<void>("dictation_pin_app", { polish });
/** Removes the pin for the app the current dictation targets. */
export const dictationUnpinApp = () => run<void>(commands.dictationUnpinApp());
/** Downloads and loads the streaming model so the live preview is ready. */
export const dictationPrepareStreaming = () => invoke<void>("dictation_prepare_streaming");
/** Copies text to the system clipboard. */
export const copyToClipboard = (text: string) => invoke<void>("copy_to_clipboard", { text });
/** Generates a meeting-minutes note from a dictation; returns the new note id. */
export const convertDictationToNote = (id: string) =>
  invoke<string>("convert_dictation_to_note", { id });
/** Converts a dictation into a plain note (its text as the body); returns the note id. */
export const convertDictationToPlainNote = (id: string) =>
  invoke<string>("convert_dictation_to_plain_note", { id });
export const listDictionaryEntries = () => invoke<DictionaryItem[]>("list_dictionary_entries");
export const createDictionaryEntry = (pattern: string, replacement: string) =>
  invoke<DictionaryItem>("create_dictionary_entry", { pattern, replacement });
export const deleteDictionaryEntry = (id: string) =>
  invoke<void>("delete_dictionary_entry", { id });

export interface SpeakerProfile {
  id: string;
  name: string;
  createdAt: string;
}

export const enrollSpeakerProfile = (name: string, seconds?: number) =>
  invoke<SpeakerProfile>("enroll_speaker_profile", { name, seconds: seconds ?? null });
export const listSpeakerProfiles = () => invoke<SpeakerProfile[]>("list_speaker_profiles");
export const deleteSpeakerProfile = (id: string) => invoke<void>("delete_speaker_profile", { id });
