// The active signing identity, as reported by the wasm wallet.

import type { Rcash } from "../wasm";

export interface SigningDomain {
  scheme: "domainV1" | "legacyPreD1";
  shardId: string;
  networkId: string | null;
  genesisHash: string | null;
}

/**
 * Read the signing identity before a write so the receipt records which chain it was made
 * under. An unpinned devnet profile reports `genesisHash: null`; record that honestly rather
 * than invent one.
 */
export function signingDomain(client: Rcash): SigningDomain {
  try {
    const parsed = JSON.parse(client.signingDomain()) as Partial<SigningDomain>;
    return {
      scheme: parsed.scheme === "legacyPreD1" ? "legacyPreD1" : "domainV1",
      shardId: parsed.shardId ?? "",
      networkId: parsed.networkId ?? null,
      genesisHash: parsed.genesisHash ?? null,
    };
  } catch {
    return { scheme: "domainV1", shardId: "", networkId: null, genesisHash: null };
  }
}
