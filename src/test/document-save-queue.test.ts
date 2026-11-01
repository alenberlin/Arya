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
});
