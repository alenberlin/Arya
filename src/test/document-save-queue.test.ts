import { beforeEach, describe, expect, it, vi } from "vitest";
import { DocumentSaveQueue } from "../notes/documentSaveQueue";

const deferred = <T>() => {
  let resolve!: (value: T) => void;
  let reject!: (error: Error) => void;
  const promise = new Promise<T>((yes, no) => {
    resolve = yes;
    reject = no;
  });
  return { promise, resolve, reject };
};

describe("document save queue", () => {
  beforeEach(() => localStorage.clear());

  it("preserves A when B is edited and serializes successive A snapshots", async () => {
    const first = deferred<number>();
    const write = vi.fn().mockReturnValueOnce(first.promise).mockResolvedValue(2);
    const queue = new DocumentSaveQueue<{ title: string }>("test", write);
    queue.stage("a", { title: "A1" }, 0);
    const draining = queue.flush("a");
    queue.stage("a", { title: "A2" }, 0);
    queue.stage("b", { title: "B1" }, 0);
    expect(write).toHaveBeenCalledTimes(1);
    first.resolve(1);
    await draining;
    await queue.flush("b");
    expect(write.mock.calls).toEqual([
      ["a", { title: "A1" }, 0],
      ["a", { title: "A2" }, 1],
      ["b", { title: "B1" }, 0],
    ]);
    expect(queue.get("a").state).toBe("saved");
  });

  it("retains failed latest drafts across queue recreation and retries them", async () => {
    const failed = vi.fn().mockRejectedValue(new Error("disk full"));
    const queue = new DocumentSaveQueue<{ title: string }>("recovery", failed);
    queue.stage("a", { title: "Keep me" }, 7);
    await queue.flush("a");
    expect(queue.get("a").error).toContain("disk full");
    const write = vi.fn().mockResolvedValue(8);
    const restarted = new DocumentSaveQueue<{ title: string }>("recovery", write);
    expect(restarted.restore("a")?.value.title).toBe("Keep me");
    await restarted.flush("a");
    expect(write).toHaveBeenCalledWith("a", { title: "Keep me" }, 7);
    expect(new DocumentSaveQueue("recovery", write).restore("a")).toBeNull();
  });

  // B9: a rename writes the title outside the snapshot chain. Without
  // serializing it, the canvas's next save would carry a stale revision and fail
  // its compare-and-swap as "changed elsewhere".
  it("runs an exclusive write in the revision chain and rebases pending drafts", async () => {
    const inFlight = deferred<number>();
    const write = vi.fn().mockReturnValueOnce(inFlight.promise).mockResolvedValue(9);
    const queue = new DocumentSaveQueue<{ doc: string }>("test", write);
    queue.stage("m", { doc: "D1" }, 4);
    const draining = queue.flush("m");

    const renamed = deferred<number>();
    const rename = vi.fn(() => renamed.promise);
    const renaming = queue.writeExclusive("m", 4, rename);
    // The in-flight save must finish before the rename reads the revision.
    expect(rename).not.toHaveBeenCalled();
    inFlight.resolve(5);
    await draining;
    await vi.waitFor(() => expect(rename).toHaveBeenCalledWith(5));

    // An edit while the rename is being written must not save with revision 5.
    queue.stage("m", { doc: "D2" }, 5);
    // A flush started now waits for the rename rather than writing.
    const waiting = queue.flush("m");
    await Promise.resolve();
    expect(write).toHaveBeenCalledTimes(1);

    renamed.resolve(6);
    await renaming;
    await waiting;
    expect(queue.revision("m")).toBe(6);
    await queue.flush("m");
    expect(write).toHaveBeenLastCalledWith("m", { doc: "D2" }, 6);
    expect(queue.revision("m")).toBe(9);
  });

  it("uses the given base revision for a document with no saves yet", async () => {
    const queue = new DocumentSaveQueue<{ doc: string }>("test", vi.fn());
    const rename = vi.fn(async (revision: number) => revision + 1);
    await queue.writeExclusive("fresh", 3, rename);
    expect(rename).toHaveBeenCalledWith(3);
    expect(queue.revision("fresh")).toBe(4);
  });

  it("leaves the revision untouched when the exclusive write fails", async () => {
    const queue = new DocumentSaveQueue<{ doc: string }>("test", vi.fn());
    await expect(
      queue.writeExclusive("m", 2, async () => {
        throw new Error("changed elsewhere");
      }),
    ).rejects.toThrow("changed elsewhere");
    expect(queue.revision("m")).toBe(2);
  });
});
