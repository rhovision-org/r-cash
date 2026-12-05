import { describe, expect, it } from "vitest";
import { DEVNET, TESTNET, isTestnetNode, networkForNode } from "./network";

describe("network presets", () => {
  it("selects /testnet for public endpoints", () => {
    for (const node of [
      "https://testnet.rhobot.net",
      "http://164.90.140.144:40403",
      "http://167.99.43.214:40403",
    ]) {
      expect(isTestnetNode(node)).toBe(true);
      expect(networkForNode(node)).toEqual(TESTNET);
      expect(networkForNode(node).shard).toBe("/testnet");
      expect(networkForNode(node).signing).toBe("domainV1");
      expect(networkForNode(node).genesisHash).toBe(
        "c21611d1de2d748727489cca89fdaed7e9187f0235e7e10f41bff6ec6b7acdd3",
      );
    }
  });

  it("keeps /root for the local devnet", () => {
    expect(isTestnetNode("http://localhost:40403")).toBe(false);
    expect(networkForNode("http://localhost:40403")).toEqual(DEVNET);
    expect(networkForNode("http://localhost:40403").shard).toBe("/root");
    expect(networkForNode("http://localhost:40403").signing).toBe("domainV1");
    expect(networkForNode("http://localhost:40403").genesisHash).toBeUndefined();
  });
});
