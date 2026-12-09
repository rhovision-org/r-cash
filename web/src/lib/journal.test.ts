import { describe, expect, it } from "vitest";
import type { Rcash } from "../wasm";
import { addJournal, listJournal } from "./db";
import { reconcileJournal } from "./journal";

function fakeClient(overrides: Partial<Rcash>): Rcash {
  return overrides as unknown as Rcash;
}

describe("journal reconciliation", () => {
  it("a pending send with a transfer is confirmed from the chain", async () => {
    await addJournal({
      id: "send-1",
      kind: "send",
      summary: "1 REV",
      createdAt: 1,
      status: "pending",
      transfer: "rho:id:abc",
    });
    const client = fakeClient({
      v4_transfer_info: async () => JSON.stringify({ status: "claimed" }),
    });
    const updated = await reconcileJournal(client);
    expect(updated).toBe(1);
    const [entry] = await listJournal();
    expect(entry?.status).toBe("confirmed");
  });

  it("a send with only an op id is confirmed from the op ledger", async () => {
    await addJournal({
      id: "send-1",
      kind: "send",
      summary: "1 REV",
      createdAt: 1,
      status: "pending",
      opId: "op-1",
    });
    const client = fakeClient({
      v4_transfers: async () =>
        JSON.stringify({ "op-1": { id: 1, uri: "rho:id:abc" } }),
    });
    await reconcileJournal(client);
    const [entry] = await listJournal();
    expect(entry?.status).toBe("confirmed");
    expect(entry?.transfer).toBe("rho:id:abc");
  });

  it("a dropped op is failed and an absent op is unknown", async () => {
    await addJournal({
      id: "send-dropped",
      kind: "send",
      summary: "dropped",
      createdAt: 1,
      status: "pending",
      opId: "op-dropped",
    });
    await addJournal({
      id: "send-absent",
      kind: "send",
      summary: "absent",
      createdAt: 2,
      status: "pending",
      opId: "op-absent",
    });
    const client = fakeClient({
      v4_transfers: async () =>
        JSON.stringify({ "op-dropped": { dropped: true } }),
    });
    await reconcileJournal(client);
    const entries = await listJournal();
    expect(entries.find((entry) => entry.id === "send-dropped")?.status).toBe("failed");
    expect(entries.find((entry) => entry.id === "send-absent")?.status).toBe("unknown");
  });

  it("a transport error during reconciliation never marks an entry failed", async () => {
    await addJournal({
      id: "send-1",
      kind: "send",
      summary: "1 REV",
      createdAt: 1,
      status: "pending",
      transfer: "rho:id:abc",
    });
    const client = fakeClient({
      v4_transfer_info: async () => {
        throw new Error("network error: connection reset");
      },
    });
    const updated = await reconcileJournal(client);
    expect(updated).toBe(0);
    const [entry] = await listJournal();
    expect(entry?.status).toBe("pending");
  });
});
