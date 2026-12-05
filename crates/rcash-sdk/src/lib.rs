//! The R-Cash SDK.
//!
//! R0a establishes the client and the deploy lifecycle; the typed protocol operations
//! (account, vault, pool, transfer, oracle) are added in R1/R2 on top of this core.

use futures_util::stream::{self, StreamExt};
use rcash_chain::deploy::DeployOptions;
use rcash_chain::node::pool::WritePlan;
use rcash_chain::node::{DeployStatus, NodeClient};
use rcash_chain::poll::PollPolicy;
use rcash_chain::rho_expr::{Reply, RhoValue};
use rcash_chain::{
    ChainError, ChainIdentity, DeployDomain, GenesisHash, KeyPair, SignedDeploy, SigningPolicy,
};
use rcash_core::manifest::Manifest;
use rcash_core::CoreError;

mod reads;
mod terms;
mod v4;
mod writes;

pub use rcash_chain::rho_expr::{Reply as ProtocolReply, RhoValue as ProtocolValue};
pub use reads::{Balances, FxRate, PriceFeed, Quote, QuoteAdd, Reserves, TransferInfo};
pub use v4::{
    V4BufferInfo, V4CreatedMarket, V4Currency, V4IssuerParams, V4Lock, V4Market, V4Pending,
    V4Price, V4PsmInfo, V4Quote, V4Reserves, V4RiskParams, V4SavingsInfo, V4SavingsPosition,
    V4Sent, V4Slot, V4Terms, V4Totals, V4Transfer, V4Vault,
};
pub use writes::{SwapResult, TxResult};

pub use rcash_chain;

/// A write-ahead signed deploy used for idempotent retries.
#[cfg(not(target_arch = "wasm32"))]
#[derive(serde::Serialize, serde::Deserialize)]
struct CachedDeploy {
    term: String,
    deploy_id: String,
    body: String,
    /// The node this deploy was planned for. Legacy entries have no pin and always went
    /// to the seed; a retry must never move a signed deploy to a different node.
    #[serde(default)]
    node: Option<String>,
    /// `domainV1` or `legacyPreD1`. Missing on entries written before D-1.
    #[serde(default)]
    scheme: Option<String>,
    /// The genesis the body was signed for. Missing on legacy entries.
    #[serde(default)]
    genesis_hash: Option<String>,
}

/// A connected, signing client.
pub struct Client {
    node: NodeClient,
    key: Option<KeyPair>,
    shard_id: String,
    phlo_price: i64,
    phlo_limit: i64,
    poll: PollPolicy,
    manifest: Option<Manifest>,
    v4_manifest: Option<rcash_core::manifest::V4Manifest>,
    /// D-1 by default; a trusted pin may be attached. Legacy is explicit.
    signing: SigningPolicy,
}

impl std::fmt::Debug for Client {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Client")
            .field("node", &self.node)
            .field("key", &self.key)
            .field("shard_id", &self.shard_id)
            .finish()
    }
}

/// What happened to a submitted deploy.
#[derive(Clone, Debug)]
pub struct DeployOutcome {
    pub deploy_id: String,
    pub status: DeployStatus,
    /// True only when the node says the containing block is final.
    pub finalized: bool,
}

impl DeployOutcome {
    pub fn is_success(&self) -> bool {
        self.status.is_success()
    }

    pub fn block_hash(&self) -> Option<&str> {
        self.status.block().map(|b| b.block_hash.as_str())
    }
}

impl Client {
    /// Connect to a node with a key and devnet defaults.
    pub fn new(node_url: impl Into<String>, key: KeyPair) -> Result<Self, ChainError> {
        let node = NodeClient::new(node_url)?;
        Ok(Self {
            node,
            key: Some(key),
            shard_id: "/root".to_string(),
            phlo_price: 1,
            phlo_limit: 1_000_000,
            poll: PollPolicy::default(),
            manifest: None,
            v4_manifest: None,
            signing: SigningPolicy::default(),
        })
    }

    /// Connect for public reads only. Signed operations fail with a clear error.
    pub fn reader(node_url: impl Into<String>) -> Result<Self, ChainError> {
        Ok(Self {
            node: NodeClient::new(node_url)?,
            key: None,
            shard_id: "/root".to_string(),
            phlo_price: 1,
            phlo_limit: 1_000_000,
            poll: PollPolicy::default(),
            manifest: None,
            v4_manifest: None,
            signing: SigningPolicy::default(),
        })
    }

    /// Build a client around a caller-supplied node client (fixture transport).
    pub fn with_node(node: NodeClient, key: Option<KeyPair>) -> Self {
        Self {
            node,
            key,
            shard_id: "/root".to_string(),
            phlo_price: 1,
            phlo_limit: 1_000_000,
            poll: PollPolicy::default(),
            manifest: None,
            v4_manifest: None,
            signing: SigningPolicy::default(),
        }
    }

    /// Attach the deployment manifest used by typed reads.
    pub fn with_manifest(mut self, manifest: Manifest) -> Self {
        self.manifest = Some(manifest);
        self
    }

    /// The manifest, if one is attached.
    pub fn manifest(&self) -> Option<&Manifest> {
        self.manifest.as_ref()
    }

    pub(crate) fn require_manifest(&self) -> Result<&Manifest, ChainError> {
        self.manifest.as_ref().ok_or_else(|| {
            ChainError::Core(CoreError::BadManifest(
                "client has no deployment manifest; load deployments/devnet.json".into(),
            ))
        })
    }

    pub fn with_phlo(mut self, limit: i64, price: i64) -> Self {
        self.set_phlo(limit, price);
        self
    }

    pub fn with_shard(mut self, shard: impl Into<String>) -> Self {
        self.set_shard(shard);
        self
    }

    /// Change the phlo limit and price for later signed writes.
    pub fn set_phlo(&mut self, limit: i64, price: i64) {
        self.phlo_limit = limit;
        self.phlo_price = price;
    }

    /// Change the deploy shard. The pool invalidates its hostlist snapshot, because the
    /// entries were filtered for the old shard.
    ///
    /// A trusted genesis pin belongs to exactly one shard, so switching to a different
    /// shard drops the pin and returns to D-1 discovery. Re-pin after switching.
    pub fn set_shard(&mut self, shard: impl Into<String>) {
        let shard = shard.into();
        if let SigningPolicy::DomainV1 {
            expected: Some(identity),
        } = &self.signing
        {
            if identity.shard_id != shard {
                self.signing = SigningPolicy::DomainV1 { expected: None };
            }
        }
        self.shard_id = shard;
        self.node.set_expected_shard(self.shard_id.clone());
    }

    /// Attach the trusted network/shard/genesis. The identity's shard becomes the client's
    /// shard, and the node pool rejects another network or shard.
    pub fn with_network_identity(mut self, identity: ChainIdentity) -> Self {
        self.set_network_identity(identity);
        self
    }

    pub fn set_network_identity(&mut self, identity: ChainIdentity) {
        self.shard_id = identity.shard_id.clone();
        self.node.set_expected_shard(self.shard_id.clone());
        if let Some(network) = &identity.network_id {
            self.node.set_expected_network(network.clone());
        }
        self.signing = SigningPolicy::DomainV1 {
            expected: Some(identity),
        };
    }

    /// Pin only the genesis for the current shard.
    pub fn with_expected_genesis(mut self, genesis_hex: &str) -> Result<Self, ChainError> {
        self.set_expected_genesis(genesis_hex)?;
        Ok(self)
    }

    pub fn set_expected_genesis(&mut self, genesis_hex: &str) -> Result<(), ChainError> {
        let genesis = GenesisHash::parse_hex(genesis_hex)?;
        // Keep a network pin the caller already configured.
        let network = self.signing.identity().and_then(|id| id.network_id.clone());
        let identity = ChainIdentity::new(network, self.shard_id.clone(), genesis)?;
        self.signing = SigningPolicy::DomainV1 {
            expected: Some(identity),
        };
        Ok(())
    }

    /// Explicitly sign the historical pre-D-1 preimage. Only for a pre-D-1 endpoint.
    pub fn with_legacy_signing(mut self) -> Self {
        self.set_legacy_signing();
        self
    }

    pub fn set_legacy_signing(&mut self) {
        self.signing = SigningPolicy::LegacyPreD1;
    }

    pub fn signing_policy(&self) -> &SigningPolicy {
        &self.signing
    }

    /// Replace the whole signing policy (used by language bindings to reset to discovery).
    pub fn set_signing_policy(&mut self, policy: SigningPolicy) {
        self.signing = policy;
    }

    /// Set the shard and phlo used by signed writes in one call.
    pub fn set_network(&mut self, shard: impl Into<String>, limit: i64, price: i64) {
        self.set_shard(shard);
        self.set_phlo(limit, price);
    }

    pub fn with_poll(mut self, poll: PollPolicy) -> Self {
        self.poll = poll;
        self
    }

    pub fn node(&self) -> &NodeClient {
        &self.node
    }

    pub fn key(&self) -> Option<&KeyPair> {
        self.key.as_ref()
    }

    fn signing_key(&self) -> Result<&KeyPair, ChainError> {
        self.key
            .as_ref()
            .ok_or_else(|| ChainError::BadKey("this client has no signing key (read-only)".into()))
    }

    pub fn address(&self) -> Result<String, ChainError> {
        self.signing_key()?.rev_address()
    }

    /// Sign a term as a deploy for the configured trusted genesis, without submitting it.
    ///
    /// This is synchronous and contactless. A D-1 client with no pin cannot know the
    /// destination genesis here; pin one with [`Self::set_network_identity`] or
    /// [`Self::set_expected_genesis`], or use a deploy method, which discovers and
    /// verifies the node's genesis before signing.
    ///
    /// `valid_after_block_number` anchors the deploy's 50-block lifespan; pass the current
    /// tip, not 0, or the node pools a deploy that can never be proposed.
    pub fn sign_term(
        &self,
        term: &str,
        valid_after_block_number: i64,
    ) -> Result<SignedDeploy, ChainError> {
        let domain = self.pinned_domain()?;
        self.sign_term_at(term, valid_after_block_number, self.phlo_price, domain)
    }

    /// Sign for an explicit genesis without changing the client's policy.
    pub fn sign_term_for_genesis(
        &self,
        term: &str,
        valid_after_block_number: i64,
        genesis_hex: &str,
    ) -> Result<SignedDeploy, ChainError> {
        let genesis = GenesisHash::parse_hex(genesis_hex)?;
        self.sign_term_at(
            term,
            valid_after_block_number,
            self.phlo_price,
            Some(DeployDomain::Chain {
                genesis_hash: genesis,
            }),
        )
    }

    /// Sign the bare protobuf preimage. Only for an explicitly chosen pre-D-1 endpoint.
    pub fn sign_term_legacy(
        &self,
        term: &str,
        valid_after_block_number: i64,
    ) -> Result<SignedDeploy, ChainError> {
        self.sign_term_at(term, valid_after_block_number, self.phlo_price, None)
    }

    /// The domain a synchronous signature must use, or a refusal.
    fn pinned_domain(&self) -> Result<Option<DeployDomain>, ChainError> {
        match &self.signing {
            SigningPolicy::LegacyPreD1 => Ok(None),
            SigningPolicy::DomainV1 {
                expected: Some(identity),
            } => {
                if identity.shard_id != self.shard_id {
                    return Err(ChainError::SigningShardMismatch {
                        expected: identity.shard_id.clone(),
                        actual: self.shard_id.clone(),
                    });
                }
                Ok(Some(identity.chain_domain()))
            }
            SigningPolicy::DomainV1 { expected: None } => {
                Err(ChainError::SigningDomainUnconfigured {
                    detail: "no trusted genesis pin; set one or use a deploy method that verifies the node"
                        .into(),
                })
            }
        }
    }

    /// Sign at an explicit anchor and price — the values a `WritePlan` chose.
    fn sign_term_at(
        &self,
        term: &str,
        valid_after_block_number: i64,
        phlo_price: i64,
        domain: Option<DeployDomain>,
    ) -> Result<SignedDeploy, ChainError> {
        let data = DeployOptions::new(term)
            .shard_id(self.shard_id.clone())
            .valid_after_block_number(valid_after_block_number)
            .phlo(self.phlo_limit, phlo_price)
            .build()?;
        let key = self.signing_key()?;
        match domain {
            Some(domain) => key.sign_deploy(data, &domain),
            None => key.sign_deploy_legacy(data),
        }
    }

    /// Plan a write and resolve the domain to sign under.
    ///
    /// D-1 reads the destination shard's genesis from the planned node and refuses if a
    /// trusted pin disagrees. No signed bytes leave the client before this returns.
    async fn plan_write_for_signing(
        &self,
    ) -> Result<(WritePlan, Option<DeployDomain>), ChainError> {
        match &self.signing {
            SigningPolicy::LegacyPreD1 => {
                let plan = self.node.plan_write(self.phlo_price).await?;
                Ok((plan, None))
            }
            SigningPolicy::DomainV1 { expected } => {
                if let Some(identity) = expected {
                    if identity.shard_id != self.shard_id {
                        return Err(ChainError::SigningShardMismatch {
                            expected: identity.shard_id.clone(),
                            actual: self.shard_id.clone(),
                        });
                    }
                }
                let plan = self
                    .node
                    .plan_write_checked(self.phlo_price, expected.as_ref())
                    .await?;
                let genesis =
                    plan.genesis_hash
                        .ok_or_else(|| ChainError::SigningDomainUnconfigured {
                            detail: "the planned node did not report a destination-shard genesis"
                                .into(),
                        })?;
                if let Some(identity) = expected {
                    if genesis != identity.genesis_hash {
                        return Err(ChainError::GenesisMismatch {
                            base: plan.base.clone(),
                            shard: identity.shard_id.clone(),
                            expected: identity.genesis_hash.to_hex(),
                            actual: genesis.to_hex(),
                        });
                    }
                }
                Ok((
                    plan,
                    Some(DeployDomain::Chain {
                        genesis_hash: genesis,
                    }),
                ))
            }
        }
    }

    /// Submit a term and wait until it is processed and its block is final.
    pub async fn deploy_term(&self, term: &str) -> Result<DeployOutcome, ChainError> {
        let (plan, domain) = self.plan_write_for_signing().await?;
        let signed = self.sign_term_at(term, plan.anchor, plan.phlo_price, domain)?;
        let body = serde_json::to_string(&signed.request_body())?;
        let deploy_id = signed.deploy_id.clone();
        self.node.bind_write(&deploy_id, &plan.base);
        self.node
            .deploy_body_on(&plan.base, &body, &deploy_id, term.len())
            .await?;
        let status = self.node.wait_processed(&deploy_id, self.poll).await?;
        let mut finalized = false;
        if let Some(block) = status.block() {
            finalized = self
                .node
                .wait_finalized(&block.block_hash, self.poll)
                .await
                .is_ok();
        }
        Ok(DeployOutcome {
            deploy_id,
            status,
            finalized,
        })
    }

    /// Deploy independent terms with bounded concurrency, preserving input order.
    ///
    /// Each term is planned, signed and submitted independently, so concurrent
    /// calls rotate across the pool's eligible nodes. The result is in input
    /// order; a failed term does not cancel the others.
    pub async fn deploy_terms(
        &self,
        terms: &[&str],
        concurrency: usize,
    ) -> Vec<Result<DeployOutcome, ChainError>> {
        let futures = terms
            .iter()
            .map(|term| async move { self.deploy_term(term).await });
        stream::iter(futures)
            .buffered(concurrency.max(1))
            .collect()
            .await
    }

    /// Submit independent terms with bounded concurrency, preserving input order.
    /// Use `wait` on the returned ids to await finality.
    pub async fn submit_terms(
        &self,
        terms: &[&str],
        concurrency: usize,
    ) -> Vec<Result<String, ChainError>> {
        let futures = terms
            .iter()
            .map(|term| async move { self.submit_term(term).await });
        stream::iter(futures)
            .buffered(concurrency.max(1))
            .collect()
            .await
    }

    /// Submit a term under an operation id, reusing the exact signed bytes on retry.
    ///
    /// The cache is a write-ahead record: the request body and deploy id are written
    /// before the POST. A retry checks `deploy-status` first and only resubmits when the
    /// deploy is still pooled or unknown; a duplicate is treated as already accepted.
    /// A cached entry signed for a different term is a hard error.
    ///
    /// A deploy rejected by a merge cannot be re-included. The caller must prove the
    /// effect absent at a finalized block, then delete the entry and use a **new**
    /// operation id so a fresh deploy is signed.
    #[cfg(not(target_arch = "wasm32"))]
    pub async fn deploy_term_cached(
        &self,
        term: &str,
        op: &str,
        cache_dir: &std::path::Path,
    ) -> Result<DeployOutcome, ChainError> {
        let safe: String = op
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        if safe.is_empty() {
            return Err(ChainError::Decode("empty operation id".into()));
        }
        std::fs::create_dir_all(cache_dir)
            .map_err(|e| ChainError::Transport(format!("op cache: {e}")))?;
        let path = cache_dir.join(format!("{safe}.json"));
        let cached: Option<CachedDeploy> = match std::fs::read(&path) {
            Ok(bytes) => Some(
                serde_json::from_slice(&bytes)
                    .map_err(|e| ChainError::Decode(format!("op cache: {e}")))?,
            ),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(ChainError::Transport(format!("op cache: {e}"))),
        };

        let deploy_id = match cached {
            Some(entry) => {
                if entry.term != term {
                    return Err(ChainError::Decode(format!(
                        "operation '{op}' was signed for a different term; refusing to reuse it"
                    )));
                }
                // Legacy entries have no node pin; old clients always sent to the seed.
                let base = entry
                    .node
                    .clone()
                    .unwrap_or_else(|| self.node.base_url().to_string());
                self.validate_cached_domain(op, &entry, &base).await?;
                self.node.bind_write(&entry.deploy_id, &base);
                match self.node.deploy_status(&entry.deploy_id).await {
                    Ok(status) if status.is_processed() => {
                        return self.finish_outcome(entry.deploy_id, status).await;
                    }
                    Ok(_) | Err(ChainError::Decode(_)) => {
                        match self
                            .node
                            .deploy_body_on(&base, &entry.body, &entry.deploy_id, entry.term.len())
                            .await
                        {
                            Ok(()) | Err(ChainError::Duplicate { .. }) => {}
                            Err(e) => return Err(e),
                        }
                    }
                    Err(ChainError::Transport(_))
                    | Err(ChainError::RateLimited { .. })
                    | Err(ChainError::Unavailable { .. }) => {
                        return Err(ChainError::Transport(
                            "op cache: node status unavailable; retry the operation".into(),
                        ));
                    }
                    Err(e) => return Err(e),
                }
                entry.deploy_id
            }
            None => {
                let (plan, domain) = self.plan_write_for_signing().await?;
                let signed = self.sign_term_at(term, plan.anchor, plan.phlo_price, domain)?;
                let body = serde_json::to_string(&signed.request_body())?;
                let entry = CachedDeploy {
                    term: term.to_string(),
                    deploy_id: signed.deploy_id.clone(),
                    body: body.clone(),
                    node: Some(plan.base.clone()),
                    scheme: Some(signed.scheme.as_str().to_string()),
                    genesis_hash: signed
                        .domain
                        .and_then(|domain| domain.genesis_hash())
                        .map(|genesis| genesis.to_hex()),
                };
                let bytes = serde_json::to_vec(&entry)?;
                let tmp = path.with_extension("json.tmp");
                std::fs::write(&tmp, bytes)
                    .map_err(|e| ChainError::Transport(format!("op cache: {e}")))?;
                std::fs::rename(&tmp, &path)
                    .map_err(|e| ChainError::Transport(format!("op cache: {e}")))?;
                self.node.bind_write(&signed.deploy_id, &plan.base);
                match self
                    .node
                    .deploy_body_on(&plan.base, &body, &signed.deploy_id, term.len())
                    .await
                {
                    Ok(()) | Err(ChainError::Duplicate { .. }) => {}
                    Err(e) => return Err(e),
                }
                signed.deploy_id
            }
        };

        let status = self.node.wait_processed(&deploy_id, self.poll).await?;
        self.finish_outcome(deploy_id, status).await
    }

    /// A cached body may only be replayed under the scheme and genesis it was signed for.
    ///
    /// A D-1 client never replays pre-D-1 bytes, and it re-checks the node's genesis before
    /// re-POSTing, so an operation cache cannot carry a deploy across a chain replacement.
    #[cfg(not(target_arch = "wasm32"))]
    async fn validate_cached_domain(
        &self,
        op: &str,
        entry: &CachedDeploy,
        base: &str,
    ) -> Result<(), ChainError> {
        let cached = entry.scheme.as_deref().unwrap_or("legacyPreD1");
        match &self.signing {
            SigningPolicy::LegacyPreD1 => {
                if cached != "legacyPreD1" {
                    return Err(ChainError::CachedSigningDomainMismatch {
                        op: op.to_string(),
                        cached: cached.to_string(),
                        current: "legacyPreD1".to_string(),
                    });
                }
                Ok(())
            }
            SigningPolicy::DomainV1 { expected } => {
                if cached != "domainV1" {
                    return Err(ChainError::CachedSigningDomainMismatch {
                        op: op.to_string(),
                        cached: cached.to_string(),
                        current: "domainV1".to_string(),
                    });
                }
                let cached_genesis = entry.genesis_hash.clone().ok_or_else(|| {
                    ChainError::CachedSigningDomainMismatch {
                        op: op.to_string(),
                        cached: "domainV1 without a genesis".to_string(),
                        current: "domainV1".to_string(),
                    }
                })?;
                if let Some(identity) = expected {
                    if identity.shard_id != self.shard_id {
                        return Err(ChainError::SigningShardMismatch {
                            expected: identity.shard_id.clone(),
                            actual: self.shard_id.clone(),
                        });
                    }
                    if cached_genesis != identity.genesis_hash.to_hex() {
                        return Err(ChainError::GenesisMismatch {
                            base: base.to_string(),
                            shard: identity.shard_id.clone(),
                            expected: identity.genesis_hash.to_hex(),
                            actual: cached_genesis,
                        });
                    }
                    self.node.verify_identity_on(base, identity, None).await?;
                } else {
                    let actual = self
                        .node
                        .shard_genesis_on(base, &self.shard_id, None)
                        .await?;
                    if actual.to_hex() != cached_genesis {
                        return Err(ChainError::GenesisMismatch {
                            base: base.to_string(),
                            shard: self.shard_id.clone(),
                            expected: cached_genesis,
                            actual: actual.to_hex(),
                        });
                    }
                }
                Ok(())
            }
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    async fn finish_outcome(
        &self,
        deploy_id: String,
        status: DeployStatus,
    ) -> Result<DeployOutcome, ChainError> {
        let mut finalized = false;
        if let Some(block) = status.block() {
            finalized = self
                .node
                .wait_finalized(&block.block_hash, self.poll)
                .await
                .is_ok();
        }
        Ok(DeployOutcome {
            deploy_id,
            status,
            finalized,
        })
    }

    /// Submit a term without waiting.
    pub async fn submit_term(&self, term: &str) -> Result<String, ChainError> {
        let (plan, domain) = self.plan_write_for_signing().await?;
        let signed = self.sign_term_at(term, plan.anchor, plan.phlo_price, domain)?;
        let body = serde_json::to_string(&signed.request_body())?;
        let deploy_id = signed.deploy_id.clone();
        self.node.bind_write(&deploy_id, &plan.base);
        self.node
            .deploy_body_on(&plan.base, &body, &deploy_id, term.len())
            .await?;
        Ok(deploy_id)
    }

    /// Wait for a previously submitted deploy id.
    pub async fn wait(&self, deploy_id: &str) -> Result<DeployStatus, ChainError> {
        self.node.wait_processed(deploy_id, self.poll).await
    }

    /// The current finalized tip height, for absolute transfer expiries.
    pub async fn height(&self) -> Result<i64, ChainError> {
        Ok(self.node.last_finalized_block().await?.block_number)
    }

    /// Run a public read and decode the protocol reply it returns.
    pub(crate) async fn explore_reply(&self, term: &str) -> Result<Reply, ChainError> {
        let response = self.node.explore(term).await?;
        let first = response
            .expr
            .first()
            .ok_or_else(|| ChainError::Decode("explore-deploy returned no value".into()))?;
        Reply::from_value(&RhoValue::decode(first)?)
    }

    /// Run a public read and decode the raw value (for arms that do not reply as
    /// `(true, …)`), or `None` when the term produced no value.
    pub(crate) async fn explore_value(&self, term: &str) -> Result<Option<RhoValue>, ChainError> {
        let response = self.node.explore(term).await?;
        match response.expr.first() {
            Some(value) => Ok(Some(RhoValue::decode(value)?)),
            None => Ok(None),
        }
    }

    /// Run a signed read and decode the raw value it sent to `deployId`.
    pub(crate) async fn signed_value(&self, term: &str) -> Result<RhoValue, ChainError> {
        let outcome = self.deploy_term(term).await?;
        // A processed deploy is not an accepted effect. A merge can reject it, so a
        // value-moving call must not report success before its block is finalized.
        if !outcome.finalized {
            return Err(ChainError::StillUnknown {
                deploy_id: outcome.deploy_id.clone(),
                last: "processed but not finalized".into(),
            });
        }
        match &outcome.status {
            DeployStatus::ProcessedWithSuccess { deploy_result, .. } => {
                let first = deploy_result.first().ok_or_else(|| {
                    ChainError::Decode("the deploy succeeded but returned no value".into())
                })?;
                RhoValue::decode(first)
            }
            DeployStatus::ProcessedWithError {
                deploy_error,
                block,
            } => Err(ChainError::DeployFailed {
                error: deploy_error.clone(),
                block_hash: Some(block.block_hash.clone()),
            }),
            DeployStatus::NotProcessed { status } => Err(ChainError::StillUnknown {
                deploy_id: outcome.deploy_id.clone(),
                last: status.clone(),
            }),
        }
    }
}
