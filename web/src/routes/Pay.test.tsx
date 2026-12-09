import { screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { beforeEach, describe, expect, it, vi } from "vitest";
import Pay from "./Pay";
import { listJournal } from "../lib/db";
import { usePreferences } from "../lib/preferences";
import { renderWithProviders, resetWallet, setFakeClient } from "../test/render";
import type { Rcash } from "../wasm";

// The claim hash is not the subject of these tests, and the real one needs an initialised
// wasm module.
vi.mock("../wasm", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../wasm")>();
  return { ...actual, claim_hash: () => "a".repeat(64) };
});

const GENESIS = "ab".repeat(32);

function openWallet(overrides: Partial<Rcash>) {
  resetWallet();
  setFakeClient({
    v4_currencies: async () => "[]",
    height: async () => JSON.stringify({ height: 100 }),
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

async function fillAndSend() {
  renderWithProviders(<Pay />);
  await userEvent.click(
    screen.getByRole("button", { name: /generate claim secret/i }),
  );
  await userEvent.type(screen.getByLabelText("Recipient public key"), "04ab");
  await userEvent.click(screen.getByRole("button", { name: /^send$/i }));
}

describe("Pay default asset", () => {
  beforeEach(() => {
    resetWallet();
    usePreferences.setState({ displayCurrency: "USD" });
    setFakeClient({
      v4_currencies: async () =>
        JSON.stringify([
          {
            code: "USD",
            kind: "stablecoin",
            stablecoinUri: "",
            custodyUri: "",
            paramsUri: "",
            vaultUri: "",
            liquidationUri: "",
            savingsUri: "",
            psmUri: "",
            bufferUri: "",
            paramsHash: "",
            sponsor: "",
            status: "active",
          },
        ]),
    });
  });

  it("defaults to the preferred currency when it is listed", async () => {
    renderWithProviders(<Pay />);
    await waitFor(() =>
      expect(screen.getByLabelText("Asset")).toHaveValue("USD"),
    );
  });
});

describe("Pay write safety", () => {
  beforeEach(() => {
    usePreferences.setState({ displayCurrency: "USD" });
  });

  it("refuses to send when the journal cannot be written", async () => {
    const send = vi.fn(async () =>
      JSON.stringify({ id: 1, transfer: "rho:id:abc" }),
    );
    openWallet({ v4_send_transfer: send });
    vi.stubGlobal("indexedDB", undefined);

    await fillAndSend();

    await waitFor(() =>
      expect(screen.getByText(/nothing was sent/i)).toBeInTheDocument(),
    );
    expect(send).not.toHaveBeenCalled();
    vi.unstubAllGlobals();
  });

  it("writes a pending receipt with the chain identity before the call", async () => {
    const send = vi.fn(async () => {
      const entries = await listJournal();
      const pending = entries.find((entry) => entry.status === "pending");
      expect(pending?.genesisHash).toBe(GENESIS);
      expect(pending?.shardId).toBe("/root");
      expect(pending?.opId).toBeTruthy();
      return JSON.stringify({ id: 1, transfer: "rho:id:abc" });
    });
    openWallet({ v4_send_transfer: send });

    await fillAndSend();

    await waitFor(() => expect(send).toHaveBeenCalledTimes(1));
    const [entry] = await listJournal();
    expect(entry?.status).toBe("confirmed");
    expect(entry?.transfer).toBe("rho:id:abc");
  });

  it("a lost response keeps the receipt and marks it unknown", async () => {
    const send = vi.fn(async () => {
      throw new Error("network error: connection reset");
    });
    openWallet({ v4_send_transfer: send });

    await fillAndSend();

    await waitFor(() =>
      expect(screen.getByText(/outcome is unknown/i)).toBeInTheDocument(),
    );
    expect(send).toHaveBeenCalledTimes(1);
    const [entry] = await listJournal();
    expect(entry?.status).toBe("unknown");
  });

  it("a busy node is retried with the same operation id", async () => {
    let calls = 0;
    const send = vi.fn(async (..._args: unknown[]) => {
      calls += 1;
      if (calls < 3) throw new Error("node refused work under pressure");
      return JSON.stringify({ id: 1, transfer: "rho:id:abc" });
    });
    openWallet({ v4_send_transfer: send });

    await fillAndSend();

    await waitFor(() => expect(send).toHaveBeenCalledTimes(3), { timeout: 5000 });
    const ids = send.mock.calls.map((call) => call[6]);
    expect(new Set(ids).size).toBe(1);
    const [entry] = await listJournal();
    expect(entry?.status).toBe("confirmed");
  });

  it("a refusal is marked failed", async () => {
    const send = vi.fn(async () => {
      throw new Error("the protocol refused the request: amount");
    });
    openWallet({ v4_send_transfer: send });

    await fillAndSend();

    await waitFor(() =>
      expect(screen.getByText(/protocol refused the request/i)).toBeInTheDocument(),
    );
    const [entry] = await listJournal();
    expect(entry?.status).toBe("failed");
  });
});
