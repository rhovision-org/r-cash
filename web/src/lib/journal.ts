// Reconcile the local journal against the chain. Only an explicit on-chain answer clears a
// pending receipt; a failed read leaves it as it was, never "failed".

import type { Rcash } from "../wasm";
import { listJournal, updateJournal, type JournalEntry } from "./db";

interface OpRecord {
  id?: number;
  uri?: string;
  dropped?: boolean;
}

const OPEN_STATUSES: ReadonlySet<string | undefined> = new Set([
  "pending",
  "unknown",
  "submitted",
]);

/**
 * Update every pending/unknown receipt that the chain can now resolve. Returns the number
 * of entries changed. A transport error leaves that entry untouched.
 */
export async function reconcileJournal(client: Rcash): Promise<number> {
  const entries = (await listJournal()).filter((entry) =>
    OPEN_STATUSES.has(entry.status),
  );
  if (entries.length === 0) return 0;

  let updated = 0;
  const checkedAt = Date.now();
  for (const entry of entries) {
    try {
      if (entry.transfer) {
        const info = JSON.parse(await client.v4_transfer_info(entry.transfer)) as {
          status?: string;
        };
        if (
          info.status === "open" ||
          info.status === "claimed" ||
          info.status === "refunded"
        ) {
          await updateJournal(entry.id, { status: "confirmed", lastCheckedAt: checkedAt });
          updated += 1;
        }
        continue;
      }

      if (!entry.opId) continue;
      const ops = JSON.parse(await client.v4_transfers()) as Record<string, OpRecord>;
      const record = ops[entry.opId];
      const patch = reconcileOp(record);
      if (patch) {
        await updateJournal(entry.id, { ...patch, lastCheckedAt: checkedAt });
        updated += 1;
      }
    } catch {
      // The chain could not be read. The receipt stays as it was; never mark it failed.
    }
  }
  return updated;
}

function reconcileOp(record: OpRecord | undefined): Partial<JournalEntry> | null {
  if (!record) {
    // Absent from the op ledger: the deploy may still be pooled. Unknown, not failed.
    return { status: "unknown" };
  }
  if (record.dropped) {
    return { status: "failed", failure: "the transfer was dropped on chain" };
  }
  if (typeof record.uri === "string") {
    return { status: "confirmed", transfer: record.uri };
  }
  // `{ id }` only: the account reserved the op but the transfer has not landed yet.
  return { status: "pending" };
}
