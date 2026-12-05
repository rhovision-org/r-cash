//! Chain identity: the genesis hash and trusted network identity a deploy is signed for.
//!
//! Rholo D-1 binds a deploy signature to the destination shard's genesis. The genesis hash,
//! not the shard name, is the identity: two independent networks can both use `/root`. The
//! wire format itself lives in [`crate::sign`]; this module carries the value and the signer
//! policy that decides which domain a client uses.

use rchain_shared::base16;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::error::ChainError;
use crate::sign::DeployDomain;

/// A genesis block hash: 32 bytes, the identity of one chain.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct GenesisHash([u8; 32]);

impl GenesisHash {
    pub fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    pub fn from_slice(bytes: &[u8]) -> Result<Self, ChainError> {
        let array: [u8; 32] = bytes.try_into().map_err(|_| {
            ChainError::BadHex(format!(
                "genesis hash is {} bytes, expected 32",
                bytes.len()
            ))
        })?;
        Ok(Self(array))
    }

    /// Parse a 64-character hex genesis hash, with an optional `0x` prefix.
    pub fn parse_hex(value: &str) -> Result<Self, ChainError> {
        let trimmed = value.trim();
        let hex = trimmed
            .strip_prefix("0x")
            .or_else(|| trimmed.strip_prefix("0X"))
            .unwrap_or(trimmed);
        if hex.len() != 64 {
            return Err(ChainError::BadHex(format!(
                "genesis hash is {} hex characters, expected 64",
                hex.len()
            )));
        }
        let bytes = base16::decode(&hex.to_ascii_lowercase())
            .ok_or_else(|| ChainError::BadHex(value.to_string()))?;
        Self::from_slice(&bytes)
    }

    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    pub fn to_hex(&self) -> String {
        base16::encode(&self.0)
    }
}

impl std::fmt::Display for GenesisHash {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.to_hex())
    }
}

impl std::str::FromStr for GenesisHash {
    type Err = ChainError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::parse_hex(value)
    }
}

impl Serialize for GenesisHash {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_hex())
    }
}

impl<'de> Deserialize<'de> for GenesisHash {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        Self::parse_hex(&value).map_err(serde::de::Error::custom)
    }
}

/// The trusted identity of the chain a client signs for.
///
/// `network_id` is optional because a caller may pin only the shard and genesis; when it is
/// present the node's reported network id must match.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChainIdentity {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network_id: Option<String>,
    pub shard_id: String,
    pub genesis_hash: GenesisHash,
}

impl ChainIdentity {
    pub fn new(
        network_id: Option<String>,
        shard_id: impl Into<String>,
        genesis_hash: GenesisHash,
    ) -> Result<Self, ChainError> {
        let shard_id = shard_id.into();
        if shard_id.is_empty() {
            return Err(ChainError::SigningDomainUnconfigured {
                detail: "the trusted identity has an empty shard id".into(),
            });
        }
        let network_id = network_id.filter(|id| !id.is_empty());
        Ok(Self {
            network_id,
            shard_id,
            genesis_hash,
        })
    }

    /// Read the identity pins from a `configs/testnet.json`-shaped profile.
    ///
    /// Unknown fields (endpoints, phlo, faucet) are ignored; only `networkId`, `shardId`
    /// and `genesisBlockHash` are used.
    pub fn from_profile_json(bytes: &[u8]) -> Result<Self, ChainError> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Profile {
            #[serde(default)]
            network_id: Option<String>,
            shard_id: String,
            genesis_block_hash: String,
        }
        let profile: Profile = serde_json::from_slice(bytes)?;
        Self::new(
            profile.network_id,
            profile.shard_id,
            GenesisHash::parse_hex(&profile.genesis_block_hash)?,
        )
    }

    /// The D-1 signing domain this identity names.
    pub fn chain_domain(&self) -> DeployDomain {
        DeployDomain::Chain {
            genesis_hash: self.genesis_hash,
        }
    }
}

/// How a signing client binds its deploys.
///
/// The default is D-1: the client reads the destination shard's genesis from the node it is
/// about to write to and adopts it. A configured [`ChainIdentity`] is a trusted pin and is
/// compared before signing. Pre-D-1 signing is never selected implicitly.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SigningPolicy {
    /// Rholo D-1. `expected` is the trusted identity, if the caller pinned one.
    DomainV1 { expected: Option<ChainIdentity> },
    /// The historical protobuf-only preimage. Only for an explicitly chosen pre-D-1 endpoint.
    LegacyPreD1,
}

impl SigningPolicy {
    pub fn scheme_name(&self) -> &'static str {
        match self {
            Self::DomainV1 { .. } => SignatureScheme::DomainV1.as_str(),
            Self::LegacyPreD1 => SignatureScheme::LegacyPreD1.as_str(),
        }
    }

    pub fn genesis_hash(&self) -> Option<GenesisHash> {
        match self {
            Self::DomainV1 { expected } => expected.as_ref().map(|id| id.genesis_hash),
            Self::LegacyPreD1 => None,
        }
    }

    pub fn identity(&self) -> Option<&ChainIdentity> {
        match self {
            Self::DomainV1 { expected } => expected.as_ref(),
            Self::LegacyPreD1 => None,
        }
    }
}

impl Default for SigningPolicy {
    fn default() -> Self {
        Self::DomainV1 { expected: None }
    }
}

/// The signature scheme recorded on a signed deploy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SignatureScheme {
    DomainV1,
    LegacyPreD1,
}

impl SignatureScheme {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::DomainV1 => "domainV1",
            Self::LegacyPreD1 => "legacyPreD1",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "domainV1" => Some(Self::DomainV1),
            "legacyPreD1" => Some(Self::LegacyPreD1),
            _ => None,
        }
    }
}

impl std::fmt::Display for SignatureScheme {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn genesis_hashes_parse_and_round_trip() {
        let hex = "ab".repeat(32);
        let hash = GenesisHash::parse_hex(&hex).unwrap();
        assert_eq!(hash.to_hex(), hex);
        assert_eq!(GenesisHash::parse_hex(&format!("0x{hex}")).unwrap(), hash);
        assert_eq!(
            GenesisHash::parse_hex(&hex.to_ascii_uppercase()).unwrap(),
            hash
        );
    }

    #[test]
    fn malformed_genesis_hashes_are_refused() {
        assert!(GenesisHash::parse_hex("").is_err());
        assert!(GenesisHash::parse_hex("ab").is_err());
        assert!(GenesisHash::parse_hex(&"zz".repeat(32)).is_err());
        assert!(GenesisHash::from_slice(&[0u8; 31]).is_err());
    }

    #[test]
    fn a_profile_supplies_the_identity() {
        let profile = br#"{
            "networkId": "testnet-c21611d1de2d748",
            "shardId": "/testnet",
            "genesisBlockHash": "c21611d1de2d748727489cca89fdaed7e9187f0235e7e10f41bff6ec6b7acdd3",
            "http": "https://example.invalid",
            "phloLimit": 2000000
        }"#;
        let identity = ChainIdentity::from_profile_json(profile).unwrap();
        assert_eq!(identity.shard_id, "/testnet");
        assert_eq!(
            identity.network_id.as_deref(),
            Some("testnet-c21611d1de2d748")
        );
        assert_eq!(
            identity.genesis_hash.to_hex(),
            "c21611d1de2d748727489cca89fdaed7e9187f0235e7e10f41bff6ec6b7acdd3"
        );
    }

    #[test]
    fn an_empty_shard_is_refused() {
        let identity = ChainIdentity::new(None, "", GenesisHash::from_bytes([7; 32]));
        assert!(identity.is_err());
    }

    #[test]
    fn the_default_policy_is_d1_and_discovers() {
        assert_eq!(
            SigningPolicy::default(),
            SigningPolicy::DomainV1 { expected: None }
        );
    }
}
