import { describe, expect, it, vi } from "vitest";
import { addJournal, listJournal, updateJournal } from "./db";

describe("journal persistence", () => {
  it("a journal write is durable when it resolves", async () => {
    await addJournal({
      id: "send-1",
      kind: "send",
      summary: "1 REV",
      createdAt: 1,
      status: "pending",
    });
    const entries = await listJournal();
    expect(entries).toHaveLength(1);
    expect(entries[0]?.status).toBe("pending");
  });

  it("a journal update merges fields and preserves the rest", async () => {
    await addJournal({
      id: "send-1",
      kind: "send",
      summary: "1 REV",
      createdAt: 1,
      status: "pending",
      asset: "REV",
    });
    const updated = await updateJournal("send-1", {
      status: "confirmed",
      transfer: "rho:id:abc",
    });
    expect(updated.status).toBe("confirmed");
    expect(updated.asset).toBe("REV");
    const [stored] = await listJournal();
    expect(stored?.transfer).toBe("rho:id:abc");
    expect(stored?.asset).toBe("REV");
  });

  it("a journal write rejects when IndexedDB is unavailable", async () => {
    vi.stubGlobal("indexedDB", undefined);
    await expect(
      addJournal({
        id: "send-1",
        kind: "send",
        summary: "1 REV",
        createdAt: 1,
        status: "pending",
      }),
    ).rejects.toBeTruthy();
    vi.unstubAllGlobals();
  });
});
