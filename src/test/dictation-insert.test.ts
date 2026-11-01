import { beforeEach, describe, expect, it, vi } from "vitest";
import { insertIntoFocusedFormField } from "../lib/dictationInsert";

describe("insertIntoFocusedFormField", () => {
  beforeEach(() => {
    document.body.innerHTML = "";
  });

  it("inserts at the caret of a focused input and reports success", () => {
    const input = document.createElement("input");
    document.body.append(input);
    input.value = "Hello world";
    input.focus();
    input.setSelectionRange(5, 5); // caret right after "Hello"

    const handled = insertIntoFocusedFormField(", there");

    expect(handled).toBe(true);
    expect(input.value).toBe("Hello, there world");
    expect(input.selectionStart).toBe(12); // caret sits after the inserted text
  });

  it("replaces the current selection rather than duplicating it", () => {
    const input = document.createElement("input");
    document.body.append(input);
    input.value = "draft title";
    input.focus();
    input.setSelectionRange(0, 5); // select "draft"

    insertIntoFocusedFormField("final");

    expect(input.value).toBe("final title");
  });

  it("fires an input event so a React-controlled field updates", () => {
    const input = document.createElement("input");
    document.body.append(input);
    input.focus();
    const onInput = vi.fn();
    input.addEventListener("input", onInput);

    insertIntoFocusedFormField("spoken words");

    expect(onInput).toHaveBeenCalledTimes(1);
    expect(input.value).toBe("spoken words");
  });

  it("works on a textarea", () => {
    const textarea = document.createElement("textarea");
    document.body.append(textarea);
    textarea.value = "line";
    textarea.focus();
    textarea.setSelectionRange(4, 4);

    expect(insertIntoFocusedFormField(" two")).toBe(true);
    expect(textarea.value).toBe("line two");
  });

  it("declines (returns false) when a contenteditable — not a form field — is focused", () => {
    const editable = document.createElement("div");
    editable.contentEditable = "true";
    editable.tabIndex = 0;
    document.body.append(editable);
    editable.focus();

    // The note body is a contenteditable; it must be handled by the editor's own
    // API, not this form-field path — so the helper reports it as unhandled.
    expect(insertIntoFocusedFormField("body text")).toBe(false);
  });
});

// The production event router must use the capture-time destination, not whatever
// happens to have focus after speech recognition completes.
describe("captured in-app dictation targets", () => {
  beforeEach(() => {
    document.body.innerHTML = "";
  });

  it("does not type into a newly focused field", async () => {
    const { DictationTargetRouter } = await import("../lib/dictationInsert");
    const router = new DictationTargetRouter();
    const first = document.createElement("textarea");
    const second = document.createElement("textarea");
    document.body.append(first, second);
    first.focus();
    router.capture("attempt-a");
    second.focus();
    expect((await router.deliver("attempt-a", "Private words")).outcome).toBe("failed");
    expect(first.value).toBe("");
    expect(second.value).toBe("");
  });

  it("rejects changed content or selection, and never repeats a delivered attempt", async () => {
    const { DictationTargetRouter } = await import("../lib/dictationInsert");
    const router = new DictationTargetRouter();
    const input = document.createElement("textarea");
    document.body.append(input);
    input.value = "before";
    input.focus();
    input.setSelectionRange(0, 0);
    router.capture("selection");
    input.setSelectionRange(6, 6);
    expect((await router.deliver("selection", "words")).outcome).toBe("failed");
    router.capture("once");
    const first = router.deliver("once", " café 👋");
    const duplicate = router.deliver("once", " café 👋");
    expect((await first).outcome).toBe("confirmed");
    expect(await duplicate).toEqual(await first);
    expect(input.value).toBe("before café 👋");
  });

  it("fails closed when capture was absent or a captured editor unmounted", async () => {
    const { DictationTargetRouter, registerDictationEditor } = await import(
      "../lib/dictationInsert"
    );
    const router = new DictationTargetRouter();
    expect((await router.deliver("missing", "text")).outcome).toBe("failed");
    const editable = document.createElement("div");
    editable.tabIndex = 0;
    document.body.append(editable);
    editable.focus();
    const insert = vi.fn(() => ({ outcome: "confirmed" as const, message: null }));
    const unregister = registerDictationEditor((active) =>
      active === editable ? { isCurrent: () => true, insert } : null,
    );
    router.capture("editor");
    unregister();
    expect((await router.deliver("editor", "text")).outcome).toBe("failed");
    expect(insert).not.toHaveBeenCalled();
  });
});
