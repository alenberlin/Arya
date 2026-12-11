import { describe, expect, it } from "vitest";
import { firstDictationHint, shortcutLabel, translateHint } from "../dictation/copy";

describe("shortcutLabel", () => {
  it("formats global-shortcut syntax as key caps", () => {
    expect(shortcutLabel("ctrl+alt+d")).toBe("Ctrl+Alt+D");
    expect(shortcutLabel("CmdOrCtrl+Shift+space")).toBe("Cmd+Shift+Space");
    expect(shortcutLabel(" alt + F5 ")).toBe("Alt+F5");
  });

  it("names the right-Shift trigger in either spelling", () => {
    expect(shortcutLabel("right shift")).toBe("Right Shift");
    expect(shortcutLabel("Right-Shift")).toBe("Right Shift");
  });

  it("is empty when no hotkey is set", () => {
    expect(shortcutLabel("  ")).toBe("");
  });
});

describe("firstDictationHint", () => {
  it("says hold for push-to-talk and press for toggle", () => {
    expect(firstDictationHint({ shortcut: "right shift", mode: "push-to-talk" })).toMatch(
      /^Hold Right Shift anywhere and speak\./,
    );
    expect(firstDictationHint({ shortcut: "ctrl+alt+d", mode: "toggle" })).toMatch(
      /^Press Ctrl\+Alt\+D anywhere and speak\./,
    );
  });

  it("does not name a key it does not know", () => {
    expect(firstDictationHint(null)).toMatch(/^Use your dictation hotkey anywhere/);
    expect(firstDictationHint({ shortcut: "", mode: "push-to-talk" })).toMatch(
      /^Use your dictation hotkey anywhere/,
    );
  });
});

describe("translateHint", () => {
  it("names the configured speech language and the target", () => {
    expect(translateHint("fr", "German")).toBe(
      "You dictate in French; the text lands in German. History keeps both.",
    );
  });

  it("does not assume English when the language is auto-detected", () => {
    expect(translateHint(null, "Spanish")).toBe(
      "Dictate in any language; the text lands in Spanish. History keeps both.",
    );
    expect(translateHint("", "Spanish")).toMatch(/^Dictate in any language/);
  });
});
