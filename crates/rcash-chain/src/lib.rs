//! Chain integration: deploy data, signing, REV addresses and the rholo node HTTP API.
//!
//! The signing path deliberately calls the node's own crates
//! (the `DeployData` protobuf shape and `rchain_crypto`'s hash/signature functions)
//! rather than reimplementing the cryptography. The small Rholo D-1 deploy-signature
//! framing is mirrored locally, with the shared vector in `tests/parity/` pinning it.
//! R0a's parity tests pin the result.

pub mod address;
pub mod claim;
pub mod deploy;
pub mod error;
pub mod identity;
pub mod keystore;
pub mod poll;
pub mod rho_expr;
pub mod sign;

pub mod node;

pub use node::pool::{
    DiscoveryMode, DiscoveryReport, EndpointSource, NodeEndpoint, PoolOptions, ShardInfo,
    ShardsResponse, WritePlan,
};

pub use address::{
    eth_address_from_public_key, rev_address_from_eth_address, rev_address_from_public_key,
};
pub use deploy::{DeployData, DeployOptions, MAX_DEPLOY_TERM_BYTES};
pub use error::ChainError;
pub use identity::{ChainIdentity, GenesisHash, SignatureScheme, SigningPolicy};
pub use sign::{
    deploy_signature_preimage, DeployDomain, KeyPair, SignedDeploy, DEPLOY_SIGNATURE_TAG,
    DEPLOY_SIGNATURE_TAG_LEN,
};

/// Sign a protocol payload and return the DER signature as lowercase hex.
pub fn sign_payload_hex(key: &KeyPair, payload: &[u8]) -> Result<String, ChainError> {
    Ok(rchain_shared::base16::encode(&key.sign_payload(payload)?))
}

/// The pinned node crate revision.
pub const NODE_COMMIT: &str = "841cb842876369deaa63e3b3e26c20d60e6c74c6";

#[cfg(test)]
mod pin_tests {
    use super::*;

    #[test]
    fn the_node_commit_matches_the_workspace_pin() {
        let workspace = include_str!("../../../Cargo.toml");
        let mut pins = 0;
        for line in workspace
            .lines()
            .filter(|line| line.contains("rholo") && line.contains("rev ="))
        {
            pins += 1;
            assert!(
                line.contains(NODE_COMMIT),
                "the rholo pin drifted from NODE_COMMIT: {line}"
            );
        }
        assert!(pins >= 2, "both rchain crates must be pinned");
    }
}
