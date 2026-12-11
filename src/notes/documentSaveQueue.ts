/** The acknowledged save status for one document; errors never replace the draft. */
export interface DocumentSaveStatus {
  state: "idle" | "saving" | "saved" | "error";
  error: string | null;
}

interface Draft<T> {
  value: T;
  revision: number;
}
interface Entry<T> {
  draft: Draft<T> | null;
  revision: number;
  timer?: ReturnType<typeof setTimeout>;
  running?: Promise<void>;
  status: DocumentSaveStatus;
}

/**
 * Per-document serial writes with a synchronous recovery journal. The queue outlives
 * a mounted editor, so navigation cannot cancel another document's pending save.
 * A failed CAS retains the draft and never silently overwrites a newer database row.
 */
export class DocumentSaveQueue<T> {
  private entries = new Map<string, Entry<T>>();
  private listeners = new Set<(id: string) => void>();
  constructor(
    private readonly namespace: string,
    private readonly write: (id: string, value: T, revision: number) => Promise<number>,
  ) {}

  private key(id: string) {
    return `arya:draft:v1:${this.namespace}:${id}`;
  }
  private emit(id: string) {
    for (const fn of this.listeners) fn(id);
  }

  /** Subscribe to committed/pending/error changes. */
  subscribe(fn: (id: string) => void): () => void {
    this.listeners.add(fn);
    return () => {
      this.listeners.delete(fn);
    };
  }

  /** Inspect status without exposing mutable queue internals. */
  get(id: string): DocumentSaveStatus {
    return this.entries.get(id)?.status ?? { state: "idle", error: null };
  }

  /** Read the last acknowledged base revision for a mounted editor. */
  revision(id: string): number | undefined {
    return this.entries.get(id)?.revision;
  }

  /** Restore a journaled draft. Invalid journals remain untouched for recovery. */
  restore(id: string): Draft<T> | null {
    const existing = this.entries.get(id);
    if (existing) return existing.draft;
    const raw = localStorage.getItem(this.key(id));
    if (!raw) return null;
    const draft = JSON.parse(raw) as Draft<T>;
    if (
      !draft ||
      !Number.isSafeInteger(draft.revision) ||
      draft.revision < 0 ||
      !("value" in draft)
    ) {
      throw new Error("The recovery draft could not be read; its saved data has been preserved.");
    }
    this.entries.set(id, {
      draft,
      revision: draft.revision,
      status: {
        state: "error",
        error: "Recovered unsaved draft. Retry saving or preserve it as a new document.",
      },
    });
    return draft;
  }

  /** Journal the latest snapshot before starting its debounce interval. */
  stage(id: string, value: T, revision: number): void {
    let entry = this.entries.get(id);
    if (!entry) {
      entry = { draft: null, revision, status: { state: "idle", error: null } };
      this.entries.set(id, entry);
    } else if (!entry.draft && !entry.running) {
      entry.revision = Math.max(entry.revision, revision);
    }
    entry.draft = { value, revision: entry.revision };
    entry.status = { state: "saving", error: null };
    try {
      localStorage.setItem(this.key(id), JSON.stringify(entry.draft));
    } catch (error) {
      entry.status = {
        state: "error",
        error: `Recovery storage unavailable; keep this window open until saved. ${String(error)}`,
      };
    }
    if (entry.timer) clearTimeout(entry.timer);
    entry.timer = setTimeout(() => void this.flush(id), 600);
    this.emit(id);
  }

  /** Drain the latest snapshot, one write at a time for this document. */
  async flush(id: string): Promise<void> {
    const entry = this.entries.get(id);
    if (!entry) return;
    if (entry.timer) {
      clearTimeout(entry.timer);
      entry.timer = undefined;
    }
    if (entry.running) return entry.running;
    entry.running = (async () => {
      while (entry.draft && this.entries.get(id) === entry) {
        const snapshot = entry.draft;
        entry.status = { state: "saving", error: null };
        this.emit(id);
        try {
          const revision = await this.write(id, snapshot.value, entry.revision);
          if (this.entries.get(id) !== entry) return;
          entry.revision = revision;
          if (entry.draft === snapshot) {
            entry.draft = null;
            localStorage.removeItem(this.key(id));
            entry.status = { state: "saved", error: null };
          } else {
            entry.draft.revision = revision;
            localStorage.setItem(this.key(id), JSON.stringify(entry.draft));
          }
        } catch (error) {
          entry.status = { state: "error", error: String(error) };
          this.emit(id);
          return;
        }
        this.emit(id);
      }
    })();
    await entry.running;
    entry.running = undefined;
  }

  /**
   * Run a write outside the snapshot chain (a rename) without breaking it. It
   * waits for any in-flight save, writes against the acknowledged revision, and
   * rebases a draft staged meanwhile onto the result, so the next save does not
   * fail its compare-and-swap. Saves staged during the write wait for it.
   *
   * @param id - The document.
   * @param baseRevision - The revision to write against when nothing was saved yet.
   * @param write - Performs the write at the given revision; resolves to the new one.
   * @throws Whatever `write` throws; the revision is then left unchanged.
   */
  async writeExclusive(
    id: string,
    baseRevision: number,
    write: (revision: number) => Promise<number>,
  ): Promise<void> {
    let entry = this.entries.get(id);
    if (!entry) {
      entry = { draft: null, revision: baseRevision, status: { state: "idle", error: null } };
      this.entries.set(id, entry);
    }
    if (entry.timer) {
      clearTimeout(entry.timer);
      entry.timer = undefined;
    }
    while (entry.running) await entry.running;
    const target = entry;
    // Held as `running` so a flush started meanwhile waits instead of writing
    // with the revision this write is about to replace.
    const exclusive = (async () => {
      target.revision = await write(target.revision);
      if (target.draft) {
        target.draft.revision = target.revision;
        localStorage.setItem(this.key(id), JSON.stringify(target.draft));
      }
    })();
    target.running = exclusive;
    try {
      await exclusive;
    } finally {
      target.running = undefined;
      this.emit(id);
      if (target.draft && this.entries.get(id) === target) {
        target.timer = setTimeout(() => void this.flush(id), 600);
      }
    }
  }

  /** Flush all pending documents on navigation/shutdown; journals cover abrupt exit. */
  async flushAll(): Promise<void> {
    await Promise.all([...this.entries.keys()].map((id) => this.flush(id)));
  }

  /** Discard recovery only after explicit document deletion or user discard. */
  forget(id: string): void {
    const entry = this.entries.get(id);
    if (entry?.timer) clearTimeout(entry.timer);
    this.entries.delete(id);
    localStorage.removeItem(this.key(id));
  }
}
