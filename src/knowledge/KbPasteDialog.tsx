import { useEffect, useId, useState } from "react";
import { Modal } from "../ui/dialogs";

/**
 * Collects a title and pasted text to add to a collection. Stays open until
 * `onSubmit` resolves, so a failed add never loses what was pasted.
 */
export function KbPasteDialog({
  open,
  onSubmit,
  onCancel,
}: {
  open: boolean;
  /** Adds the text; rejects with a message to show in the dialog. */
  onSubmit: (title: string, text: string) => Promise<void>;
  onCancel: () => void;
}) {
  const id = useId();
  const [title, setTitle] = useState("");
  const [text, setText] = useState("");
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    if (open) {
      setTitle("");
      setText("");
      setError(null);
    }
  }, [open]);

  const submit = async () => {
    setSaving(true);
    setError(null);
    try {
      await onSubmit(title, text);
    } catch (e) {
      setError(String(e));
    } finally {
      setSaving(false);
    }
  };

  return (
    <Modal open={open} onClose={onCancel} labelledBy={id}>
      <h3 id={id} className="modal-title">
        Paste text
      </h3>
      <form
        onSubmit={(e) => {
          e.preventDefault();
          if (text.trim() && !saving) void submit();
        }}
      >
        <div className="modal-label">Title</div>
        <input
          // biome-ignore lint/a11y/noAutofocus: focusing the first field of a modal is expected
          autoFocus
          value={title}
          onChange={(e) => setTitle(e.target.value)}
          placeholder="Pasted text"
          aria-label="Title"
        />
        <div className="modal-label">Text</div>
        <textarea
          className="kb-paste-text"
          value={text}
          onChange={(e) => setText(e.target.value)}
          placeholder="Paste notes, an article or a chapter. Lines starting with # become headings."
          aria-label="Text"
          rows={12}
        />
        {error ? (
          <p role="alert" className="kb-docs-warn">
            {error}
          </p>
        ) : null}
        <div className="modal-actions">
          <button type="button" className="btn-ghost" onClick={onCancel}>
            Cancel
          </button>
          <button type="submit" className="btn-primary" disabled={!text.trim() || saving}>
            Add
          </button>
        </div>
      </form>
    </Modal>
  );
}
