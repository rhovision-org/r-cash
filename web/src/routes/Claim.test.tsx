import { screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { Route, Routes } from "react-router-dom";
import { describe, expect, it, vi } from "vitest";
import Claim from "./Claim";
import { listJournal } from "../lib/db";
import { renderWithProviders, resetWallet, setFakeClient } from "../test/render";
import type { Rcash } from "../wasm";

const URI = "rho:id:abc";
const SECRET = "a".repeat(64);
const GENESIS = "ab".repeat(32);
const ROUTE = `/claim/${URI}/${SECRET}`;

function transfer() {
  return JSON.stringify({
    sender: "1111",
    asset: "REV",
    amount: 5,
    expiry: 50,
    status: "open",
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
    signingDomain: () =>
      JSON.stringify({
        scheme: "domainV1",
        shardId: "/root",
        networkId: "testnet",
        genesisHash: GENESIS,
      }),
    ...overrides,
  });
}

async function clickClaim() {
  renderWithProviders(
    <Routes>
      <Route path="/claim/:uri/:secret" element={<Claim />} />
    </Routes>,
    { route: ROUTE },
  );
  const button = await screen.findByRole("button", {
    name: /claim into my account/i,
  });
  await waitFor(() => expect(button).toBeEnabled());
  await userEvent.click(button);
}

describe("Claim write safety", () => {
  it("refuses to claim when the receipt cannot be written", async () => {
    const claim = vi.fn(async () => JSON.stringify({ baseUnits: 5 }));
    openWallet({ v4_claim_transfer: claim });
    vi.stubGlobal("indexedDB", undefined);

    await clickClaim();

    await waitFor(() =>
      expect(screen.getByText(/nothing was sent/i)).toBeInTheDocument(),
    );
    expect(claim).not.toHaveBeenCalled();
    vi.unstubAllGlobals();
  });

  it("claims and updates the receipt to confirmed", async () => {
    const claim = vi.fn(async () => JSON.stringify({ baseUnits: 5 }));
    openWallet({ v4_claim_transfer: claim });

    await clickClaim();

    await waitFor(() => expect(claim).toHaveBeenCalledTimes(1));
    const entries = await listJournal();
    const receipt = entries.find((entry) => entry.id === `claim-${URI}`);
    expect(receipt?.status).toBe("confirmed");
    expect(receipt?.genesisHash).toBe(GENESIS);
  });

  it("a lost claim response is unknown, not failed", async () => {
    const claim = vi.fn(async () => {
      throw new Error("network error: connection reset");
    });
    openWallet({ v4_claim_transfer: claim });

    await clickClaim();

    await waitFor(() =>
      expect(screen.getByText(/outcome is unknown/i)).toBeInTheDocument(),
    );
    const entries = await listJournal();
    const receipt = entries.find((entry) => entry.id === `claim-${URI}`);
    expect(receipt?.status).toBe("unknown");
  });
});
