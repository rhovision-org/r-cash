// Network presets. The shard is signed into every write: the public testnet
// rejects `/root`, and devnet rejects `/testnet`. Read-only calls do not care.

export interface NetworkProfile {
  name: "devnet" | "testnet" | "custom";
  node: string;
  shard: string;
  /// A trusted network pin. The node must report this id before signing.
  networkId?: string;
  /// The destination shard's genesis (D-1). Without a pin the client discovers it.
  genesisHash?: string;
  signing: "domainV1" | "legacy";
  phloLimit: number;
  phloPrice: number;
  manifestPath: string;
}

export const DEVNET: NetworkProfile = {
  name: "devnet",
  node: "http://localhost:40403",
  shard: "/root",
  // D-1 discovery: the local devnet supplies its own genesis.
  signing: "domainV1",
  phloLimit: 1_000_000,
  phloPrice: 1,
  manifestPath: "/devnet.json",
};

export const TESTNET: NetworkProfile = {
  name: "testnet",
  node: "https://testnet.rhobot.net",
  shard: "/testnet",
  networkId: "testnet-c21611d1de2d748",
  genesisHash:
    "c21611d1de2d748727489cca89fdaed7e9187f0235e7e10f41bff6ec6b7acdd3",
  signing: "domainV1",
  phloLimit: 2_000_000,
  phloPrice: 1,
  manifestPath: "/testnet.json",
};

const TESTNET_HINTS = [
  "rhobot.net",
  "164.90.140.144",
  "167.99.43.214",
];

export function isTestnetNode(node: string): boolean {
  return TESTNET_HINTS.some((hint) => node.includes(hint));
}

export function networkForNode(node: string): NetworkProfile {
  return isTestnetNode(node) ? TESTNET : DEVNET;
}
