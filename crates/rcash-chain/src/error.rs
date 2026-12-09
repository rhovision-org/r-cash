//! Chain-client errors.
//!
//! The variants distinguish the cases a caller must not conflate: a request that never
//! reached the node is safe to retry, a deploy the node refused is safe to retry, a deploy
//! that executed and reverted charged phlo and changed nothing, and a deploy whose fate is
//! unknown must not be retried blindly.

use rcash_core::CoreError;

/// An error from deploy construction, signing or node communication.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ChainError {
    #[error(transparent)]
    Core(#[from] CoreError),
    #[error("invalid key: {0}")]
    BadKey(String),
    #[error("invalid hex: {0}")]
    BadHex(String),
    #[error("signing failed: {0}")]
    Crypto(String),
    #[error("network error: {0}")]
    Transport(String),
    #[error("node returned HTTP {status}: {body}")]
    Http { status: u16, body: String },
    /// The node's per-peer rate limit. Safe to retry after the named delay.
    #[error("node rate-limited the request (retry after {retry_after:?}): {body}")]
    RateLimited {
        retry_after: Option<u64>,
        body: String,
    },
    /// The node shed work under pressure before decoding the body. Safe to retry.
    #[error("node refused work under pressure (retry after {retry_after:?}): {body}")]
    Unavailable {
        retry_after: Option<u64>,
        body: String,
    },
    /// Admission refused the work for a reason that will not change by retrying the same bytes.
    #[error("node admission refused the work: HTTP {status}: {body}")]
    AdmissionRefused { status: u16, body: String },
    /// A byte-identical deploy is already known to the node.
    #[error("the deploy is already known to the node: {deploy_id}")]
    Duplicate { deploy_id: String },
    #[error("the deploy term is {bytes} bytes; the node parses at most {limit}")]
    TermTooLarge { bytes: usize, limit: usize },
    #[error("could not decode the node response: {0}")]
    Decode(String),
    #[error("the node rejected the deploy: {0}")]
    DeployRejected(String),
    #[error("the protocol refused the request: {0}")]
    Refused(String),
    #[error("the deploy executed and failed: {error}")]
    DeployFailed {
        error: String,
        block_hash: Option<String>,
    },
    #[error("the deploy is still unknown after the timeout (last status: {last}); do not retry a value-moving deploy blindly")]
    StillUnknown { deploy_id: String, last: String },
    #[error("keystore error: {0}")]
    Keystore(String),
    /// The seed does not publish a hostlist: `GET /api/v1/nodes` returned 404.
    #[error("the node does not publish a deploy hostlist (GET /api/v1/nodes returned 404)")]
    HostlistUnsupported,
    /// The hostlist is for a different network than the client expects.
    #[error("hostlist network mismatch: client expects {expected}, list reports {actual}")]
    HostlistNetworkMismatch { expected: String, actual: String },
    /// The hostlist has no entry for the client's shard.
    #[error("hostlist shard mismatch: no entry matches {expected}")]
    HostlistShardMismatch { expected: String },
    /// Discovery produced no usable endpoint.
    #[error("no eligible node: {reason}")]
    NoEligibleNode { reason: String },
    /// A signing client has no trusted identity and the call cannot discover one.
    #[error("signing is not configured: {detail}")]
    SigningDomainUnconfigured { detail: String },
    /// The trusted identity and the client disagree about which shard is being signed.
    #[error("the trusted identity names shard {expected} but the client signs for {actual}")]
    SigningShardMismatch { expected: String, actual: String },
    /// The node reports a different network id than the trusted identity.
    #[error("network mismatch on {base}: expected {expected}, node reports {actual}")]
    SigningNetworkMismatch {
        base: String,
        expected: String,
        actual: String,
    },
    /// The node does not expose the per-shard genesis metadata D-1 requires.
    #[error("{base} does not serve GET /api/v1/shards")]
    ShardMetadataUnavailable { base: String },
    /// The node answered the shards route but does not validate the requested shard.
    #[error("{base} does not serve shard {shard}")]
    ShardNotServed { base: String, shard: String },
    /// The shard's genesis is not fixed yet (or the response omitted it).
    #[error("{base} has not fixed a genesis for shard {shard}")]
    GenesisUnavailable { base: String, shard: String },
    /// The same shard name is running under a different genesis than the trusted pin.
    #[error(
        "genesis mismatch on {base} for shard {shard}: pinned {expected}, node reports {actual}"
    )]
    GenesisMismatch {
        base: String,
        shard: String,
        expected: String,
        actual: String,
    },
    /// The node refused a deploy because its signature domain did not match admission.
    #[error("node refused the deploy signing domain: HTTP {status}: {body}")]
    SigningDomainRefused { status: u16, body: String },
    /// A write-ahead cached deploy was signed under a different scheme or genesis.
    #[error("operation '{op}' was signed under {cached} but the client now signs {current}; use a new operation id")]
    CachedSigningDomainMismatch {
        op: String,
        cached: String,
        current: String,
    },
    /// A merge rejected the deploy: it is listed in the carrying block's `rejectedDeploys`.
    /// The effect did not happen and the same signed bytes can never be included.
    #[error("deploy {deploy_id} is listed in {block_hash} rejectedDeploys")]
    MergeRejected {
        deploy_id: String,
        block_hash: String,
    },
    /// The block a status named does not list the deploy at all.
    #[error("deploy {deploy_id} is not in the deploy list of {block_hash}")]
    DeployNotIncluded {
        deploy_id: String,
        block_hash: String,
    },
    /// A block response describes a different block (or shard) than the request named.
    #[error("the block response for {requested} describes {actual}")]
    BlockMismatch { requested: String, actual: String },
    /// The block a deploy landed in belongs to a different shard than the trusted identity.
    #[error("the inclusion block is on shard {actual}, but the trusted identity names {expected}")]
    BlockShardMismatch { expected: String, actual: String },
    /// A contactless signer was asked to anchor a deploy at block 0, which is never proposed.
    #[error("deploy anchor {anchor} is invalid; validAfterBlockNumber must be at least 1 (0 is never proposed)")]
    InvalidAnchor { anchor: i64 },
}

impl From<serde_json::Error> for ChainError {
    fn from(value: serde_json::Error) -> Self {
        ChainError::Decode(value.to_string())
    }
}
