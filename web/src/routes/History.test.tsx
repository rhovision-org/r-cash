import { screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { describe, expect, it, vi } from "vitest";
import History from "./History";
import { addJournal, listJournal } from "../lib/db";
import { renderWithProviders, resetWallet, setFakeClient } from "../test/render";
import type { Rcash } from "../wasm";

const GENESIS = "ab".repeat(32);

function transfer(status = "open") {
  return JSON.stringify({
    sender: "1111",
    asset: "REV",
    amount: 5,
    expiry: 5,
    status,
    memo: "",
    opId: "op",
    stipend: 0,
  });
}

function openWallet(overrides: Partial<Rcash>) {
  resetWallet();
  setFakeClient({
    v4_transfer_info: async () => transfer(),
    height: async () => JSON.stringify({ height: 10 }),
    v4_transfers: async () => JSON.stringify({}),
    signingDomain: () =>
      JSON.stringify({
        scheme: "domainV1",
        shardId: "/root",
        networkId: "testnet",
        genesisHash: GENESIS,
      }),
    v4_refund_transfer: async () => JSON.stringify({}),
    ...overrides,
  });
}

describe("History write safety", () => {
  it("shows unknown entries without offering a blind resend", async () => {
    await addJournal({
      id: "send-unknown",
      kind: "send",
      summary: "1 REV",
      createdAt: 1,
      status: "unknown",
    });
    openWallet({});

    renderWithProviders(<History />);

    expect(
      await screen.findByText(/outcome unknown; check the chain before resending/i),
    ).toBeInTheDocument();
  });

  it("journals a refund before the call and confirms it", async () => {
    await addJournal({
      id: "send-1",
      kind: "send",
      summary: "5 REV",
      createdAt: 1,
      status: "confirmed",
      transfer: "rho:id:t",
      asset: "REV",
      amount: "5",
    });
    const refund = vi.fn(async () => {
      const entries = await listJournal();
      const pending = entries.find(
        (entry) => entry.id === "refund-rho:id:t" && entry.status === "pending",
      );
      expect(pending).toBeDefined();
      expect(pending?.genesisHash).toBe(GENESIS);
      return JSON.stringify({});
    });
    openWallet({ v4_refund_transfer: refund });

    renderWithProviders(<History />);
    const button = await screen.findByRole("button", { name: /^refund$/i });
    await waitFor(() => expect(button).toBeEnabled());
    await userEvent.click(button);

    await waitFor(() => expect(refund).toHaveBeenCalledTimes(1));
    const entries = await listJournal();
    expect(entries.find((entry) => entry.id === "refund-rho:id:t")?.status).toBe(
      "confirmed",
    );
  });

  it("reconcile updates pending entries from the chain", async () => {
    await addJournal({
      id: "send-1",
      kind: "send",
      summary: "5 REV",
      createdAt: 1,
      status: "pending",
      transfer: "rho:id:t",
    });
    openWallet({ v4_transfer_info: async () => transfer("claimed") });

    renderWithProviders(<History />);
    await userEvent.click(
      screen.getByRole("button", { name: /check pending writes/i }),
    );

    await waitFor(async () => {
      const entries = await listJournal();
      expect(entries.find((entry) => entry.id === "send-1")?.status).toBe("confirmed");
    });
  });
});
