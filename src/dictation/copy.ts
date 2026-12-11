// User-facing sentences on the Dictation screen that depend on settings, kept
// pure so the wording is tested against the same function the UI renders.

import type { DictationSettings } from "../lib/dictation";
import { SPEECH_LANGUAGES } from "./options";

// The backend's sentinel for the event-tap trigger (dictation/settings.rs
// RIGHT_SHIFT_TRIGGER); it also accepts the hyphenated spelling.
const RIGHT_SHIFT = new Set(["right shift", "right-shift"]);

const KEY_NAMES: Record<string, string> = {
  ctrl: "Ctrl",
  control: "Ctrl",
  alt: "Alt",
  option: "Option",
  shift: "Shift",
  cmd: "Cmd",
  command: "Cmd",
  super: "Cmd",
  meta: "Cmd",
  cmdorctrl: "Cmd",
  commandorcontrol: "Cmd",
  space: "Space",
};

/**
 * Formats a stored hotkey (global-shortcut syntax such as "ctrl+alt+d", or the
 * "right shift" trigger) the way it reads on a keyboard: "Ctrl+Alt+D".
 *
 * @param shortcut - The `shortcut` field of the dictation settings.
 * @returns The display label, or an empty string when no hotkey is set.
 */
export function shortcutLabel(shortcut: string): string {
  const trimmed = shortcut.trim();
  if (RIGHT_SHIFT.has(trimmed.toLowerCase())) return "Right Shift";
  return trimmed
    .split("+")
    .map((part) => part.trim())
    .filter(Boolean)
    .map((part) => {
      const named = KEY_NAMES[part.toLowerCase()];
      if (named) return named;
      return part.length === 1 ? part.toUpperCase() : part[0].toUpperCase() + part.slice(1);
    })
    .join("+");
}

/**
 * The empty-history hint: how to start a dictation with the configured hotkey
 * and mode.
 *
 * @param settings - The current dictation settings, or null while loading.
 * @returns One or two sentences for the empty state.
 */
export function firstDictationHint(
  settings: Pick<DictationSettings, "shortcut" | "mode"> | null,
): string {
  const after = "Your last dictation shows here so you can copy or translate it.";
  const label = settings ? shortcutLabel(settings.shortcut) : "";
  if (!settings || !label) return `Use your dictation hotkey anywhere and speak. ${after}`;
  const verb = settings.mode === "toggle" ? "Press" : "Hold";
  return `${verb} ${label} anywhere and speak. ${after}`;
}

/**
 * Explains translation using the configured speech language, instead of
 * assuming the user dictates in English.
 *
 * @param language - ISO 639-1 speech language, or null/"" for auto-detect.
 * @param target - The translation target language name.
 * @returns The hint shown under the translation setting.
 */
export function translateHint(language: string | null, target: string): string {
  if (!language) return `Dictate in any language; the text lands in ${target}. History keeps both.`;
  const spoken = SPEECH_LANGUAGES.find((l) => l.code === language)?.label ?? language;
  return `You dictate in ${spoken}; the text lands in ${target}. History keeps both.`;
}
