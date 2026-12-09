import { useState } from "react";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import Unlock from "../components/Unlock";
import { useWallet } from "../lib/store";
import { listJournal, addJournal, updateJournal, type JournalEntry } from "../lib/db";
import { classifyWriteError } from "../lib/errors";
import { reconcileJournal } from "../lib/journal";
import { withBusyRetry } from "../lib/retry";
import { signingDomain } from "../lib/signing";
import type { V4Transfer } from "../lib/types";

export default function History() {
  const { status, client } = useWallet();
  const queryClient = useQueryClient();
  const [busy, setBusy] = useState<string | null>(null);
  const [reconciling, setReconciling] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const journal = useQuery({
    queryKey: ["journal"],
    enabled: status === "unlocked",
    queryFn: async () => (await listJournal()).sort((a, b) => b.createdAt - a.createdAt),
  });

  const height = useQuery({
    queryKey: ["height"],
    enabled: status === "unlocked" && !!client,
    refetchInterval: 5_000,
    queryFn: async () => JSON.parse(await client!.height()) as { height: number },
  });

  const transfers = useQuery({
    queryKey: ["history-transfers", journal.data?.map((entry) => entry.transfer).join(",")],
    enabled: status === "unlocked" && !!client && !!journal.data,
    queryFn: async () => {
      const out: Record<string, V4Transfer> = {};
      for (const entry of journal.data ?? []) {
        if (!entry.transfer) continue;
        try {
          out[entry.transfer] = JSON.parse(
            await client!.v4_transfer_info(entry.transfer),
          ) as V4Transfer;
        } catch {
          // A transfer that a different chain no longer knows is shown from the journal.
        }
      }
      return out;
    },
  });

  if (status !== "unlocked") return <Unlock />;

  const refund = async (entry: JournalEntry) => {
    if (!entry.transfer || !client) return;
    const transfer = entry.transfer;
    setBusy(entry.id);
    setError(null);
    const journalId = `refund-${transfer}`;
    try {
      const domain = signingDomain(client);
      try {
        await addJournal({
          ...entry,
          id: journalId,
          kind: "refund",
          summary: `refunding ${entry.amount ?? ""} ${entry.asset ?? ""}`,
          status: "pending",
          scheme: domain.scheme,
          shardId: domain.shardId,
          networkId: domain.networkId,
          genesisHash: domain.genesisHash,
          createdAt: Date.now(),
        });
      } catch {
        setError("Could not record this refund on this device; nothing was sent.");
        return;
      }

      try {
        await withBusyRetry(async () => client.v4_refund_transfer(transfer));
      } catch (cause) {
        const message = cause instanceof Error ? cause.message : String(cause);
        const outcome = classifyWriteError(message);
        await updateJournal(journalId, {
          status: outcome === "rejected" ? "failed" : "unknown",
          failure: message,
          lastCheckedAt: Date.now(),
        }).catch(() => undefined);
        if (outcome === "busy") {
          setError("The node is too busy; the refund may not have landed. Check History.");
        } else if (outcome === "unknown") {
          setError("The outcome is unknown. Check the transfer before retrying.");
        } else {
          setError(message);
        }
        return;
      }

      await updateJournal(journalId, {
        status: "confirmed",
        lastCheckedAt: Date.now(),
      }).catch(() => undefined);
      await queryClient.invalidateQueries({ queryKey: ["history-transfers"] });
      await queryClient.invalidateQueries({ queryKey: ["journal"] });
      await queryClient.invalidateQueries({ queryKey: ["v4-balances"] });
    } finally {
      setBusy(null);
    }
  };

  const reconcile = async () => {
    if (!client) return;
    setReconciling(true);
    setError(null);
    try {
      await reconcileJournal(client);
      await queryClient.invalidateQueries({ queryKey: ["journal"] });
      await queryClient.invalidateQueries({ queryKey: ["history-transfers"] });
      await queryClient.invalidateQueries({ queryKey: ["v4-balances"] });
    } catch (cause) {
      setError(cause instanceof Error ? cause.message : String(cause));
    } finally {
      setReconciling(false);
    }
  };

  return (
    <section className="panel">
      <h2>History</h2>
      <p className="muted">
        Local journal of sends and claims, reconciled against the on-chain transfer record.
        An open transfer can be refunded after its expiry height.
      </p>

      <div className="row gap">
        <button className="ghost" onClick={reconcile} disabled={reconciling || !client}>
          {reconciling ? "Checking…" : "Check pending writes"}
        </button>
      </div>

      {error && <p className="error">{error}</p>}

      <table className="table">
        <thead>
          <tr>
            <th>When</th>
            <th>Kind</th>
            <th>Detail</th>
            <th>Status</th>
            <th />
          </tr>
        </thead>
        <tbody>
          {(journal.data ?? []).map((entry) => {
            const chain = entry.transfer ? transfers.data?.[entry.transfer] : undefined;
            const expired =
              chain && height.data ? height.data.height >= chain.expiry : false;
            return (
              <tr key={entry.id}>
                <td className="muted small">
                  {new Date(entry.createdAt).toLocaleString()}
                </td>
                <td>{entry.kind}</td>
                <td className="mono small">
                  {entry.summary}
                  {entry.status === "unknown" && !entry.transfer && (
                    <div className="muted small">
                      Outcome unknown; check the chain before resending.
                    </div>
                  )}
                </td>
                <td>{chain?.status ?? entry.status ?? "—"}</td>
                <td>
                  {chain?.status === "open" && expired && (
                    <button
                      className="ghost"
                      disabled={busy === entry.id}
                      onClick={() => refund(entry)}
                    >
                      {busy === entry.id ? "Refunding…" : "Refund"}
                    </button>
                  )}
                </td>
              </tr>
            );
          })}
          {journal.data?.length === 0 && (
            <tr>
              <td colSpan={5} className="muted">
                No activity yet.
              </td>
            </tr>
          )}
        </tbody>
      </table>
    </section>
  );
}
