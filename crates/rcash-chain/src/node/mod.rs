//! The rholo node HTTP client.
//!
//! Verified against `node/src/web/http.rs` and `node/src/api/dto.rs`:
//! - `POST /api/v1/deploy` takes `{data, deployer, signature, sigAlgorithm}`.
//! - `GET /api/v1/deploy-status/{sig}` returns an externally tagged status enum.
//! - `GET /api/v1/shards` carries each shard's fixed genesis (Rholo D-1); the client
//!   compares it with a trusted pin before any signed bytes leave the process.
//! - Finality is a separate route: `GET /api/is-finalized/{blockHash}`.
//! - `POST /api/v1/explore-deploy` takes a bare JSON string and does not bind
//!   `deployerId`; `rho:block:data` reports height 0 there.
//! - The public API enables permissive CORS; the admin API does not.
//!
//! One client can serve a pool of nodes. The seed's `GET /api/v1/nodes` (rholo Law 90)
//! is advisory; every entry is re-verified, reads may round-robin, and a signed deploy
//! is sent to exactly one node. A node that returns 404 for the hostlist leaves the
//! client behaving exactly as the old single-endpoint one.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[cfg(not(target_arch = "wasm32"))]
use std::time::Instant;
#[cfg(target_arch = "wasm32")]
use web_time::Instant;

use futures_util::stream::{self, StreamExt};
use serde::Deserialize;

use crate::error::ChainError;
use crate::identity::{ChainIdentity, GenesisHash};
use crate::poll::PollPolicy;
use crate::sign::SignedDeploy;

pub mod pool;
pub mod transport;

use pool::{
    dedupe_endpoints, eligible_write_targets, explicit_endpoints, filter_node_list,
    is_read_retryable, parse_node_list, verify_node, DiscoveryMode, DiscoveryReport,
    EndpointSource, NodeEndpoint, NodeStatusView, PoolOptions, PoolState, RejectedEntry,
    ShardsResponse, WritePlan, DEPLOY_LIFESPAN_BLOCKS, MAX_HOSTLIST_AGE_MS,
};

/// A write is rejected if its anchor leaves less than this many blocks of the
/// 50-block lifespan.
const ANCHOR_SAFETY_MARGIN: i64 = 5;

/// Clears the single-flight discovery flag when the refresh future ends for any
/// reason, including cancellation or panic.
struct RefreshGuard<'a> {
    pool: &'a Arc<Mutex<PoolState>>,
}

impl Drop for RefreshGuard<'_> {
    fn drop(&mut self) {
        self.pool
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .refreshing = false;
    }
}
use transport::{HttpRequest, Method, Transport};

/// Map a non-2xx response to the retry class the caller must act on.
fn classify_http(status: u16, body: String, retry_after: Option<u64>) -> ChainError {
    match status {
        429 => ChainError::RateLimited { retry_after, body },
        503 => ChainError::Unavailable { retry_after, body },
        400 if body.to_ascii_lowercase().contains("admission") => {
            ChainError::AdmissionRefused { status, body }
        }
        _ => ChainError::Http { status, body },
    }
}

/// A node that predates the per-shard genesis route answers 404; name that explicitly so
/// the caller can tell "this node cannot do D-1" from a transient HTTP failure.
fn shard_metadata_error(base: &str, error: ChainError) -> ChainError {
    match error {
        ChainError::Http { status: 404, .. } => ChainError::ShardMetadataUnavailable {
            base: base.to_string(),
        },
        other => other,
    }
}

/// A block summary, reduced to the fields a client needs.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BlockInfo {
    pub block_hash: String,
    pub block_number: i64,
    #[serde(default)]
    pub shard_id: String,
    #[serde(default)]
    pub timestamp: i64,
}

/// The `blockInfo` half of `GET /api/v1/block/{hash}`: what a client needs to confirm
/// that the block a deploy status named is the block the node actually serves.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BlockSummary {
    #[serde(default)]
    pub block_hash: String,
    #[serde(default)]
    pub block_number: i64,
    #[serde(default)]
    pub shard_id: String,
    /// Deploy signatures the merge rejected in this block. A rejected deploy's effect did
    /// not happen, so it is never success even if `deploy-status` said processed.
    #[serde(default)]
    pub rejected_deploys: Vec<String>,
}

/// One deploy listed in a block.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BlockDeploy {
    /// The deploy id (the deploy signature, hex).
    #[serde(default)]
    pub sig: String,
    #[serde(default)]
    pub errored: bool,
    #[serde(default)]
    pub system_deploy_error: String,
}

/// The `GET /api/v1/block/{hash}` body.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BlockResponse {
    pub block_info: BlockSummary,
    #[serde(default)]
    pub deploys: Vec<BlockDeploy>,
}

/// A deploy confirmed included in a finalized block on the signed chain.
///
/// This is the only value that may clear a write receipt. A raw [`DeployStatus`] is the
/// node's provisional claim; it says nothing about merge rejection, block membership or
/// finality.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerifiedInclusion {
    pub block_hash: String,
    pub block_number: i64,
    pub shard_id: String,
    /// The genesis the terminal identity check verified, when one was supplied.
    pub genesis_hash: Option<GenesisHash>,
    /// True when the block lists the deploy as errored; the fee was charged and the effect
    /// did not happen.
    pub errored: bool,
    pub system_deploy_error: Option<String>,
}

/// The deploy execution status returned by the node.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all_fields = "camelCase")]
pub enum DeployStatus {
    ProcessedWithSuccess {
        deploy_result: Vec<serde_json::Value>,
        block: BlockInfo,
    },
    ProcessedWithError {
        deploy_error: String,
        block: BlockInfo,
    },
    NotProcessed {
        status: String,
    },
}

impl DeployStatus {
    /// The node's **provisional** claim that a deploy executed successfully.
    ///
    /// This is not proof of success: a merge can still reject the deploy, the block may not
    /// be final, and the node may have reset to another chain. Only
    /// [`NodeClient::verify_inclusion`] clears a write receipt.
    pub fn is_success(&self) -> bool {
        matches!(self, DeployStatus::ProcessedWithSuccess { .. })
    }

    pub fn is_processed(&self) -> bool {
        !matches!(self, DeployStatus::NotProcessed { .. })
    }

    /// The decoded deploy result on success.
    pub fn deploy_result(&self) -> Option<&[serde_json::Value]> {
        match self {
            DeployStatus::ProcessedWithSuccess { deploy_result, .. } => Some(deploy_result),
            _ => None,
        }
    }

    pub fn block(&self) -> Option<&BlockInfo> {
        match self {
            DeployStatus::ProcessedWithSuccess { block, .. }
            | DeployStatus::ProcessedWithError { block, .. } => Some(block),
            DeployStatus::NotProcessed { .. } => None,
        }
    }

    pub fn deploy_error(&self) -> Option<&str> {
        match self {
            DeployStatus::ProcessedWithError { deploy_error, .. } => Some(deploy_error),
            DeployStatus::ProcessedWithSuccess { .. } | DeployStatus::NotProcessed { .. } => None,
        }
    }

    pub fn status_text(&self) -> String {
        match self {
            DeployStatus::ProcessedWithSuccess { .. } => "processedWithSuccess".into(),
            DeployStatus::ProcessedWithError { .. } => "processedWithError".into(),
            DeployStatus::NotProcessed { status } => format!("notProcessed: {status}"),
        }
    }
}

/// The response to `POST /api/v1/explore-deploy`.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExploreResponse {
    pub expr: Vec<serde_json::Value>,
    pub block: BlockInfo,
    #[serde(default)]
    pub reply_source: String,
}

/// A client for one rholo node's public HTTP API, optionally pooled with its hostlist.
#[derive(Clone)]
pub struct NodeClient {
    base: String,
    transport: Arc<dyn Transport>,
    pool: Arc<Mutex<PoolState>>,
}

impl std::fmt::Debug for NodeClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "NodeClient({})", self.base)
    }
}

impl NodeClient {
    /// Create a client for `base` (for example `http://localhost:40403`).
    ///
    /// Hostlist discovery is enabled; a node that does not publish one is used alone.
    pub fn new(base: impl Into<String>) -> Result<Self, ChainError> {
        Self::new_with_options(base, PoolOptions::default())
    }

    /// Create a client for `base` with explicit pool options.
    pub fn new_with_options(
        base: impl Into<String>,
        options: PoolOptions,
    ) -> Result<Self, ChainError> {
        #[cfg(target_arch = "wasm32")]
        let transport: Arc<dyn Transport> = Arc::new(transport::WasmTransport);
        #[cfg(not(target_arch = "wasm32"))]
        let transport: Arc<dyn Transport> = Arc::new(transport::NativeTransport::new()?);
        Self::with_options(base, transport, options)
    }

    /// Build a client with a caller-supplied transport (tests, alternate backends).
    ///
    /// Discovery is disabled so a fixture transport sees exactly the calls a test scripts.
    pub fn with_transport(
        base: impl Into<String>,
        transport: Arc<dyn Transport>,
    ) -> Result<Self, ChainError> {
        let options = PoolOptions {
            discovery: DiscoveryMode::Disabled,
            ..PoolOptions::default()
        };
        Self::with_options(base, transport, options)
    }

    /// Build a client with both a transport and explicit options.
    pub fn with_options(
        base: impl Into<String>,
        transport: Arc<dyn Transport>,
        options: PoolOptions,
    ) -> Result<Self, ChainError> {
        let base = base.into().trim_end_matches('/').to_string();
        if base.is_empty() {
            return Err(ChainError::Transport("node URL is empty".into()));
        }
        for raw in &options.explicit_nodes {
            if pool::normalize_base(raw).is_none() {
                return Err(ChainError::Transport(format!("invalid node URL: {raw}")));
            }
        }
        let pool = Arc::new(Mutex::new(PoolState::new(options, &base)));
        Ok(Self {
            base,
            transport,
            pool,
        })
    }

    pub fn base_url(&self) -> &str {
        &self.base
    }

    /// The shard every signed deploy carries, and the shard the pool filters for.
    pub fn set_expected_shard(&self, shard: impl Into<String>) {
        let shard = shard.into();
        let mut state = self.lock();
        if state.options.shard_id == shard {
            return;
        }
        state.options.shard_id = shard;
        state.fetched_at = None;
        state.negative_until = None;
        state
            .endpoints
            .retain(|endpoint| endpoint.source != EndpointSource::Hostlist);
    }

    /// The network id to require of hostlist entries. `None` adopts the seed's answer.
    pub fn set_expected_network(&self, network: impl Into<String>) {
        let mut state = self.lock();
        state.options.network_id = Some(network.into());
        state.fetched_at = None;
        state.negative_until = None;
    }

    /// Turn hostlist discovery on or off after construction.
    pub fn set_discovery(&self, mode: DiscoveryMode) {
        let mut state = self.lock();
        state.options.discovery = mode;
        state.fetched_at = None;
        state.negative_until = None;
        if mode == DiscoveryMode::Disabled {
            state
                .endpoints
                .retain(|endpoint| endpoint.source != EndpointSource::Hostlist);
        }
    }

    pub fn discovery_mode(&self) -> DiscoveryMode {
        self.lock().options.discovery
    }

    /// Per-endpoint routing counters for `doctor --json` and the load harness.
    pub fn stats(&self) -> BTreeMap<String, pool::EndpointStats> {
        self.lock().stats.clone()
    }

    /// Replace the explicit endpoint list. Discovery, if enabled, adds to it.
    pub fn set_nodes(&self, nodes: Vec<String>) -> Result<(), ChainError> {
        let mut normalized = Vec::with_capacity(nodes.len());
        for raw in nodes {
            normalized.push(
                pool::normalize_base(&raw)
                    .ok_or_else(|| ChainError::Transport(format!("invalid node URL: {raw}")))?,
            );
        }
        let mut state = self.lock();
        state.options.explicit_nodes = normalized;
        let options = state.options.clone();
        let seed = self.base.clone();
        state.endpoints = fallback_endpoints(&options, &seed);
        state.fetched_at = None;
        state.negative_until = None;
        Ok(())
    }

    /// The endpoints currently known to the pool (the seed alone before discovery).
    pub fn nodes(&self) -> Vec<NodeEndpoint> {
        let state = self.lock();
        if state.endpoints.is_empty() {
            vec![NodeEndpoint::seed(&self.base)]
        } else {
            state.endpoints.clone()
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, PoolState> {
        self.pool
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    async fn request_on(
        &self,
        base: &str,
        method: Method,
        path: &str,
        body: Option<String>,
        timeout: Option<Duration>,
    ) -> Result<String, ChainError> {
        let response = self
            .transport
            .send(HttpRequest {
                method,
                url: format!("{base}{path}"),
                body,
                timeout,
            })
            .await?;
        if !(200..300).contains(&response.status) {
            return Err(classify_http(
                response.status,
                response.body,
                response.retry_after,
            ));
        }
        Ok(response.body)
    }

    /// A seed-only request. Discovery and status diagnostics use this so they cannot
    /// recurse through the pool.
    async fn seed_request(
        &self,
        method: Method,
        path: &str,
        body: Option<String>,
        timeout: Option<Duration>,
    ) -> Result<String, ChainError> {
        let base = self.base.clone();
        self.request_on(&base, method, path, body, timeout).await
    }

    /// `GET /api/v1/status` on the seed only, with no discovery.
    pub async fn seed_status(&self) -> Result<serde_json::Value, ChainError> {
        let body = self
            .seed_request(Method::Get, "/api/v1/status", None, None)
            .await?;
        serde_json::from_str(&body).map_err(Into::into)
    }

    async fn status_on(
        &self,
        base: &str,
        timeout: Option<Duration>,
    ) -> Result<NodeStatusView, ChainError> {
        let body = self
            .request_on(base, Method::Get, "/api/v1/status", None, timeout)
            .await?;
        serde_json::from_str(&body).map_err(Into::into)
    }

    /// `GET /api/v1/shards` on one node, including the per-shard genesis (D-1).
    pub async fn shards_on(
        &self,
        base: &str,
        timeout: Option<Duration>,
    ) -> Result<ShardsResponse, ChainError> {
        let body = self
            .request_on(base, Method::Get, "/api/v1/shards", None, timeout)
            .await?;
        serde_json::from_str(&body).map_err(Into::into)
    }

    /// `GET /api/v1/shards` through read routing (for `doctor` and preflight).
    pub async fn shards(&self) -> Result<ShardsResponse, ChainError> {
        let body = self
            .read_request(Method::Get, "/api/v1/shards", None)
            .await?;
        serde_json::from_str(&body).map_err(Into::into)
    }

    /// The fixed genesis of one shard on one node, with the metadata route mapped to a
    /// typed refusal. This is a read; it signs nothing.
    pub async fn shard_genesis_on(
        &self,
        base: &str,
        shard: &str,
        timeout: Option<Duration>,
    ) -> Result<GenesisHash, ChainError> {
        let shards = self
            .shards_on(base, timeout)
            .await
            .map_err(|error| shard_metadata_error(base, error))?;
        shards.genesis_for(base, shard)
    }

    /// Check one node's destination-shard genesis against a trusted identity.
    ///
    /// This is a read; it signs nothing and sends no signed bytes.
    pub async fn verify_identity_on(
        &self,
        base: &str,
        expected: &ChainIdentity,
        timeout: Option<Duration>,
    ) -> Result<GenesisHash, ChainError> {
        // The live status is checked first: a node serving another shard or network must be
        // refused even if its `/shards` row happens to carry a matching genesis name.
        let status = self.status_on(base, timeout).await?;
        if !status.shard_id.is_empty() && status.shard_id != expected.shard_id {
            return Err(ChainError::SigningShardMismatch {
                expected: expected.shard_id.clone(),
                actual: status.shard_id,
            });
        }
        if let Some(expected_network) = &expected.network_id {
            if !status.network_id.is_empty() && &status.network_id != expected_network {
                return Err(ChainError::SigningNetworkMismatch {
                    base: base.to_string(),
                    expected: expected_network.clone(),
                    actual: status.network_id,
                });
            }
        }
        let shards = self
            .shards_on(base, timeout)
            .await
            .map_err(|error| shard_metadata_error(base, error))?;
        let actual = shards.genesis_for(base, &expected.shard_id)?;
        if actual != expected.genesis_hash {
            return Err(ChainError::GenesisMismatch {
                base: base.to_string(),
                shard: expected.shard_id.clone(),
                expected: expected.genesis_hash.to_hex(),
                actual: actual.to_hex(),
            });
        }
        Ok(actual)
    }

    async fn ensure_ready(&self) {
        let mode = self.lock().options.discovery;
        if mode == DiscoveryMode::Disabled {
            return;
        }
        // Decide under the lock, then release it before any await.
        let wait_for = {
            let mut state = self.lock();
            if state.fresh() {
                return;
            }
            if state.refreshing {
                Some(state.options.probe_timeout)
            } else {
                state.refreshing = true;
                None
            }
        };
        if let Some(timeout) = wait_for {
            // Join the in-flight refresh briefly instead of planning from a
            // seed-only pool. Bounded so a stuck probe cannot block forever.
            let deadline = Instant::now() + timeout.saturating_mul(2);
            while Instant::now() < deadline {
                sleep(Duration::from_millis(50)).await;
                let ready = {
                    let state = self.lock();
                    !state.refreshing || state.fresh()
                };
                if ready {
                    return;
                }
            }
            return;
        }
        // The guard clears `refreshing` on success, failure, panic or cancellation.
        let _guard = RefreshGuard { pool: &self.pool };
        let result = self.refresh_snapshot().await;
        {
            let mut state = self.lock();
            if let Err(error) = result {
                if state.report.is_none() {
                    state.report = Some(DiscoveryReport {
                        unsupported: false,
                        fallback_to_seed: true,
                        network_id: None,
                        primary_shard: None,
                        generated_at: None,
                        generated_age_ms: None,
                        endpoints: state.endpoints.clone(),
                        rejected: Vec::new(),
                        error: Some(error.to_string()),
                    });
                }
            }
        }
    }

    /// Force a discovery cycle and return its report. Lazy operations ignore failures;
    /// this call returns the typed reason.
    pub async fn discover(&self) -> Result<DiscoveryReport, ChainError> {
        self.refresh_snapshot().await
    }

    /// Probe the operator-supplied endpoints and the seed. This is what makes the
    /// cost/speed ranking meaningful when the seed publishes no hostlist at all.
    async fn probe_known(
        &self,
        options: &PoolOptions,
        seed: &str,
        exclude: &BTreeSet<String>,
        include_seed: bool,
    ) -> Vec<NodeEndpoint> {
        let mut bases: Vec<(String, EndpointSource)> = Vec::new();
        let mut seen = BTreeSet::new();
        for raw in &options.explicit_nodes {
            let Some(base) = pool::normalize_base(raw) else {
                continue;
            };
            if !pool::scheme_allowed(&base, seed) {
                continue;
            }
            if exclude.contains(&base) || !seen.insert(base.clone()) {
                continue;
            }
            bases.push((base, EndpointSource::Explicit));
        }
        let seed_base = self.base.clone();
        if include_seed
            && pool::scheme_allowed(&seed_base, seed)
            && !exclude.contains(&seed_base)
            && seen.insert(seed_base.clone())
        {
            bases.push((seed_base, EndpointSource::Seed));
        }

        let client = self;
        let options = options.clone();
        let probes = bases.into_iter().map(|(base, source)| {
            let options = options.clone();
            async move {
                match client.status_on(&base, Some(options.probe_timeout)).await {
                    Ok(status) => NodeEndpoint {
                        base,
                        node_id: (!status.address.is_empty()).then(|| status.address.clone()),
                        network_id: (!status.network_id.is_empty())
                            .then(|| status.network_id.clone()),
                        shard_id: (!status.shard_id.is_empty()).then(|| status.shard_id.clone()),
                        latest_block_number: status.latest_block_number,
                        min_phlo_price: status.min_phlo_price,
                        accepts_deploys: status.accepts_deploys.unwrap_or(true),
                        proposer: status.proposer.unwrap_or(true),
                        node_version: None,
                        is_self: false,
                        source,
                    },
                    Err(_) => NodeEndpoint {
                        // A node that cannot answer status is not a first choice, but it
                        // stays in the list so a later probe can recover it.
                        accepts_deploys: false,
                        source,
                        ..NodeEndpoint::seed(&base)
                    },
                }
            }
        });
        stream::iter(probes)
            .buffer_unordered(options.probe_concurrency.max(1))
            .collect()
            .await
    }

    async fn refresh_snapshot(&self) -> Result<DiscoveryReport, ChainError> {
        let (options, seed) = {
            let state = self.lock();
            (state.options.clone(), self.base.clone())
        };

        let body = match self
            .seed_request(
                Method::Get,
                "/api/v1/nodes",
                None,
                Some(options.probe_timeout),
            )
            .await
        {
            Ok(body) => body,
            Err(ChainError::Http { status: 404, .. }) => {
                let known = self
                    .probe_known(&options, &seed, &BTreeSet::new(), true)
                    .await;
                self.apply_failure(
                    &options,
                    true,
                    "the node does not publish a deploy hostlist",
                    known,
                );
                return Err(ChainError::HostlistUnsupported);
            }
            Err(error) => {
                let known = self
                    .probe_known(&options, &seed, &BTreeSet::new(), true)
                    .await;
                self.apply_failure(&options, false, &error.to_string(), known);
                return Err(error);
            }
        };

        let list = match parse_node_list(&body) {
            Ok(list) => list,
            Err(error) => {
                let known = self
                    .probe_known(&options, &seed, &BTreeSet::new(), true)
                    .await;
                self.apply_failure(&options, false, &format!("hostlist decode: {error}"), known);
                return Err(error);
            }
        };

        if let Some(expected) = &options.network_id {
            if *expected != list.network_id {
                let error = ChainError::HostlistNetworkMismatch {
                    expected: expected.clone(),
                    actual: list.network_id.clone(),
                };
                let known = self
                    .probe_known(&options, &seed, &BTreeSet::new(), true)
                    .await;
                self.apply_failure(&options, false, &error.to_string(), known);
                return Err(error);
            }
        }
        let expected_network = options
            .network_id
            .clone()
            .unwrap_or_else(|| list.network_id.clone());
        let generated_age_ms = now_millis().map(|now| now.saturating_sub(list.generated_at));
        if let Some(age) = generated_age_ms {
            if !(-pool::MAX_HOSTLIST_FUTURE_SKEW_MS..=MAX_HOSTLIST_AGE_MS).contains(&age) {
                let reason = format!("hostlist timestamp is not credible ({age} ms from now)");
                let known = self
                    .probe_known(&options, &seed, &BTreeSet::new(), true)
                    .await;
                self.apply_failure(&options, false, &reason, known);
                return Err(ChainError::NoEligibleNode { reason });
            }
        }

        let (entries, mut rejected) = filter_node_list(&list, &options, &seed);
        let had_entries = !list.nodes.is_empty();
        // Probe before truncating: a dead advertised node must not consume a
        // pool slot. The entry cap only bounds the probe work.
        let entries: Vec<_> = entries
            .into_iter()
            .take(options.max_hostlist_entries)
            .collect();

        let client = self;
        let probes = entries.into_iter().map(|entry| {
            let options = options.clone();
            let expected_network = expected_network.clone();
            async move {
                match client
                    .status_on(&entry.http_url, Some(options.probe_timeout))
                    .await
                {
                    Ok(status) => verify_node(&entry, &status, &options, &expected_network)
                        .map_err(|reason| RejectedEntry {
                            url: entry.http_url.clone(),
                            reason,
                        }),
                    Err(error) => Err(RejectedEntry {
                        url: entry.http_url.clone(),
                        reason: error.to_string(),
                    }),
                }
            }
        });
        let results: Vec<Result<NodeEndpoint, RejectedEntry>> = stream::iter(probes)
            .buffer_unordered(options.probe_concurrency.max(1))
            .collect()
            .await;
        let mut verified = Vec::new();
        for result in results {
            match result {
                Ok(endpoint) => verified.push(endpoint),
                Err(rejection) => rejected.push(rejection),
            }
        }
        // Rank the verified pool deterministically, then apply the pool cap.
        verified.sort_by(|a, b| {
            b.accepts_deploys
                .cmp(&a.accepts_deploys)
                .then(b.latest_block_number.cmp(&a.latest_block_number))
                .then(a.node_id.cmp(&b.node_id))
                .then(a.base.cmp(&b.base))
        });
        verified.truncate(options.max_verified_nodes);

        let verified_any = !verified.is_empty();
        let verified_bases: BTreeSet<String> = verified.iter().map(|e| e.base.clone()).collect();
        // Known endpoints get the same live status treatment, so the cost/speed ranking
        // works even when the seed publishes no hostlist.
        let known = self
            .probe_known(&options, &seed, &verified_bases, !verified_any)
            .await;
        let mut endpoints = verified;
        endpoints.extend(known);
        endpoints = dedupe_endpoints(endpoints);

        if !verified_any {
            let error = if !had_entries {
                ChainError::NoEligibleNode {
                    reason: "the hostlist is empty".into(),
                }
            } else if rejected.is_empty() {
                ChainError::NoEligibleNode {
                    reason: "no hostlist entry verified".into(),
                }
            } else {
                ChainError::HostlistShardMismatch {
                    expected: options.shard_id.clone(),
                }
            };
            self.apply_failure(&options, false, &error.to_string(), endpoints.clone());
            return Err(error);
        }

        let report = DiscoveryReport {
            unsupported: false,
            fallback_to_seed: false,
            network_id: Some(list.network_id),
            primary_shard: Some(list.primary_shard),
            generated_at: Some(list.generated_at),
            generated_age_ms,
            endpoints: endpoints.clone(),
            rejected,
            error: None,
        };
        {
            let mut state = self.lock();
            state.endpoints = endpoints;
            state.fetched_at = Some(Instant::now());
            state.negative_until = None;
            state.unsupported = false;
            state.report = Some(report.clone());
        }
        Ok(report)
    }

    /// Apply a failed cycle. A previous good hostlist snapshot is kept on a transient
    /// failure; a 404 clears it, because the node has stopped publishing one.
    fn apply_failure(
        &self,
        options: &PoolOptions,
        unsupported: bool,
        reason: &str,
        known: Vec<NodeEndpoint>,
    ) -> DiscoveryReport {
        let mut state = self.lock();
        let keeps_hostlist = !unsupported
            && state
                .endpoints
                .iter()
                .any(|e| e.source == EndpointSource::Hostlist);
        if keeps_hostlist {
            // Keep the last hostlist snapshot but refresh the known endpoints' live facts.
            let mut merged = state.endpoints.clone();
            for endpoint in known {
                match merged.iter_mut().find(|e| e.base == endpoint.base) {
                    Some(existing) => *existing = endpoint,
                    None => merged.push(endpoint),
                }
            }
            state.endpoints = dedupe_endpoints(merged);
        } else {
            state.endpoints = dedupe_endpoints(known);
        }
        state.fetched_at = None;
        state.negative_until = Some(Instant::now() + options.negative_ttl);
        state.unsupported = unsupported;
        let report = DiscoveryReport {
            unsupported,
            fallback_to_seed: true,
            network_id: state
                .report
                .as_ref()
                .and_then(|report| report.network_id.clone()),
            primary_shard: state
                .report
                .as_ref()
                .and_then(|report| report.primary_shard.clone()),
            generated_at: state.report.as_ref().and_then(|report| report.generated_at),
            generated_age_ms: state
                .report
                .as_ref()
                .and_then(|report| report.generated_age_ms),
            endpoints: state.endpoints.clone(),
            rejected: Vec::new(),
            error: Some(reason.to_string()),
        };
        state.report = Some(report.clone());
        report
    }

    /// Read routing: one pass over the snapshot, rotated per call, seed last.
    async fn read_request(
        &self,
        method: Method,
        path: &str,
        body: Option<String>,
    ) -> Result<String, ChainError> {
        self.ensure_ready().await;
        let mut candidates = {
            let state = self.lock();
            if state.endpoints.is_empty() {
                vec![NodeEndpoint::seed(&self.base)]
            } else {
                state.endpoints.clone()
            }
        };
        if !candidates.iter().any(|endpoint| endpoint.base == self.base) {
            candidates.push(NodeEndpoint::seed(&self.base));
        }
        let start = {
            let mut state = self.lock();
            let index = state.read_cursor % candidates.len();
            state.read_cursor = state.read_cursor.wrapping_add(1);
            index
        };
        candidates.rotate_left(start);

        let mut last = None;
        for endpoint in candidates {
            match self
                .request_on(&endpoint.base, method, path, body.clone(), None)
                .await
            {
                Ok(response) => return Ok(response),
                Err(error) if is_read_retryable(&error) => last = Some(error),
                Err(error) => return Err(error),
            }
        }
        Err(last.unwrap_or_else(|| ChainError::NoEligibleNode {
            reason: "no read endpoint".into(),
        }))
    }

    /// Choose a write target without checking the shard genesis. **Legacy pre-D-1 only.**
    pub async fn plan_write(&self, configured_phlo_price: i64) -> Result<WritePlan, ChainError> {
        self.plan_write_inner(configured_phlo_price, None, false)
            .await
    }

    /// Choose a D-1 write target: the selected node must serve the destination shard's
    /// genesis, and when `expected` is present it must match it.
    ///
    /// With no pinned identity the discovered genesis is adopted (devnet convenience);
    /// production callers pin the identity from their reviewed network manifest.
    pub async fn plan_write_checked(
        &self,
        configured_phlo_price: i64,
        expected: Option<&ChainIdentity>,
    ) -> Result<WritePlan, ChainError> {
        self.plan_write_inner(configured_phlo_price, expected, true)
            .await
    }

    /// Choose the one node a new signed deploy will be sent to, and the anchor, price and
    /// (for D-1) genesis it must be signed at.
    async fn plan_write_inner(
        &self,
        configured_phlo_price: i64,
        expected: Option<&ChainIdentity>,
        check_domain: bool,
    ) -> Result<WritePlan, ChainError> {
        self.ensure_ready().await;
        let (options, endpoints, start) = {
            let mut state = self.lock();
            let endpoints = if state.endpoints.is_empty() {
                vec![NodeEndpoint::seed(&self.base)]
            } else {
                state.endpoints.clone()
            };
            let index = state.write_cursor % endpoints.len().max(1);
            state.write_cursor = state.write_cursor.wrapping_add(1);
            (state.options.clone(), endpoints, index)
        };

        // Every accepting proposer inside the policy's fee band and tip window
        // is eligible; the rest stay as fallbacks. Rotate only the eligible
        // prefix so a fallback never outranks an eligible node.
        let eligible = eligible_write_targets(&endpoints, &options.routing, configured_phlo_price);
        let eligible_bases: BTreeSet<&str> = eligible
            .iter()
            .map(|endpoint| endpoint.base.as_str())
            .collect();
        let mut fallbacks: Vec<_> = endpoints
            .iter()
            .filter(|endpoint| {
                endpoint.proposer && !eligible_bases.contains(endpoint.base.as_str())
            })
            .cloned()
            .collect();
        fallbacks.sort_by(|a, b| {
            b.accepts_deploys
                .cmp(&a.accepts_deploys)
                .then(a.min_phlo_price.cmp(&b.min_phlo_price))
                .then(b.latest_block_number.cmp(&a.latest_block_number))
                .then(a.node_id.cmp(&b.node_id))
                .then(a.base.cmp(&b.base))
        });
        let eligible_len = eligible.len();
        let mut ordered = eligible;
        if eligible_len > 0 {
            ordered.rotate_left(start % eligible_len);
        }
        ordered.extend(fallbacks);
        if ordered.is_empty() {
            return Err(ChainError::NoEligibleNode {
                reason: "no proposer inside the tip window".into(),
            });
        }
        if eligible_len == 0 {
            let offset = start % ordered.len();
            ordered.rotate_left(offset);
        }

        // Probe statuses in bounded parallel. These are reads; no signed bytes
        // are sent, so the write-once rule is unaffected.
        let probes = ordered.iter().cloned().map(|candidate| {
            let options = options.clone();
            async move {
                let status = self
                    .status_on(&candidate.base, Some(options.probe_timeout))
                    .await;
                (candidate, status)
            }
        });
        let results: Vec<_> = stream::iter(probes)
            .buffer_unordered(options.probe_concurrency.max(1))
            .collect()
            .await;
        let mut statuses: BTreeMap<String, Result<NodeStatusView, ChainError>> = BTreeMap::new();
        for (candidate, status) in results {
            statuses.insert(candidate.base.clone(), status);
        }

        let max_tip_skew = options.routing.max_tip_skew();
        let mut last = String::from("no candidate answered");
        for candidate in ordered {
            let status = match statuses.remove(&candidate.base) {
                Some(Ok(status)) => status,
                Some(Err(error)) => {
                    last = error.to_string();
                    continue;
                }
                None => continue,
            };
            if !status.shard_id.is_empty() && status.shard_id != options.shard_id {
                last = format!("{} is on shard {}", candidate.base, status.shard_id);
                continue;
            }
            if let Some(expected) = &options.network_id {
                if !status.network_id.is_empty() && status.network_id != *expected {
                    last = format!("{} is on network {}", candidate.base, status.network_id);
                    continue;
                }
            }
            if status.proposer == Some(false) {
                last = format!("{} cannot propose", candidate.base);
                continue;
            }
            if status.accepts_deploys == Some(false) {
                last = format!("{} is not accepting deploys", candidate.base);
                continue;
            }
            if status.latest_block_number < 0 {
                last = format!("{} has no block height", candidate.base);
                continue;
            }

            // D-1 identity: a pinned shard/network must agree with the live node, and the
            // node must serve the destination shard's genesis. A mismatch is a hard
            // refusal, not a reason to try another node: the same shard name running
            // under a different genesis is a different chain.
            if let Some(identity) = expected {
                if identity.shard_id != options.shard_id {
                    return Err(ChainError::SigningShardMismatch {
                        expected: identity.shard_id.clone(),
                        actual: options.shard_id.clone(),
                    });
                }
                if let Some(expected_network) = &identity.network_id {
                    if !status.network_id.is_empty() && &status.network_id != expected_network {
                        return Err(ChainError::SigningNetworkMismatch {
                            base: candidate.base.clone(),
                            expected: expected_network.clone(),
                            actual: status.network_id.clone(),
                        });
                    }
                }
            }
            let shard_id = expected
                .map(|identity| identity.shard_id.as_str())
                .unwrap_or(options.shard_id.as_str());
            let genesis_hash = if check_domain {
                let shards = self
                    .shards_on(&candidate.base, Some(options.probe_timeout))
                    .await
                    .map_err(|error| shard_metadata_error(&candidate.base, error))?;
                let actual = shards.genesis_for(&candidate.base, shard_id)?;
                if let Some(identity) = expected {
                    if actual != identity.genesis_hash {
                        return Err(ChainError::GenesisMismatch {
                            base: candidate.base.clone(),
                            shard: shard_id.to_string(),
                            expected: identity.genesis_hash.to_hex(),
                            actual: actual.to_hex(),
                        });
                    }
                }
                Some(actual)
            } else {
                None
            };

            // Anchor near the target's tip within the policy's skew window. The
            // old min-across-candidates anchor could leave as little as one
            // block of the 50-block lifespan.
            // A young chain can be shorter than the skew window. Anchor at 1
            // rather than 0: the platform never proposes a deploy anchored at 0.
            let mut anchor = status
                .latest_block_number
                .saturating_sub(max_tip_skew)
                .max(0);
            if anchor == 0 && status.latest_block_number > 0 {
                anchor = 1;
            }
            if status.latest_block_number - anchor >= DEPLOY_LIFESPAN_BLOCKS - ANCHOR_SAFETY_MARGIN
            {
                last = format!(
                    "{} anchor would leave too little deploy lifespan",
                    candidate.base
                );
                continue;
            }
            let phlo_price = configured_phlo_price.max(status.min_phlo_price);
            {
                let mut state = self.lock();
                state
                    .stats
                    .entry(candidate.base.clone())
                    .or_default()
                    .planned += 1;
            }
            return Ok(WritePlan {
                base: candidate.base.clone(),
                node_id: candidate.node_id.clone(),
                anchor,
                phlo_price,
                accepts_deploys: status.accepts_deploys.unwrap_or(candidate.accepts_deploys),
                genesis_hash,
            });
        }
        Err(ChainError::NoEligibleNode { reason: last })
    }

    /// Bind a deploy id to the node that will receive it. The first binding wins, so a
    /// late retry of the same signed bytes can never move to another node.
    pub fn bind_write(&self, deploy_id: &str, base: &str) {
        let mut state = self.lock();
        state
            .bindings
            .entry(deploy_id.to_string())
            .or_insert_with(|| pool::Binding {
                base: base.to_string(),
                at: Instant::now(),
            });
        while state.bindings.len() > pool::DEFAULT_MAX_BINDINGS {
            let oldest = state
                .bindings
                .iter()
                .min_by_key(|(_, binding)| binding.at)
                .map(|(deploy_id, _)| deploy_id.clone());
            match oldest {
                Some(deploy_id) => {
                    state.bindings.remove(&deploy_id);
                }
                None => break,
            }
        }
    }

    /// The node a deploy id was bound to, if this process bound it.
    pub fn bound_base(&self, deploy_id: &str) -> Option<String> {
        self.lock()
            .bindings
            .get(deploy_id)
            .map(|binding| binding.base.clone())
    }

    /// The bound node, or the seed for a deploy this process did not plan.
    pub fn write_base_for(&self, deploy_id: &str) -> String {
        self.bound_base(deploy_id)
            .unwrap_or_else(|| self.base.clone())
    }

    /// `GET /api/v1/status` through the pool (read routing).
    pub async fn status(&self) -> Result<serde_json::Value, ChainError> {
        let body = self
            .read_request(Method::Get, "/api/v1/status", None)
            .await?;
        serde_json::from_str(&body).map_err(Into::into)
    }

    /// The tip's block number, read from `/api/v1/status`.
    ///
    /// Deploys are anchored at the tip: `validAfterBlockNumber` starts the deploy's
    /// 50-block lifespan, so a deploy anchored at genesis is already expired.
    pub async fn latest_block_number(&self) -> Result<i64, ChainError> {
        let status = self.status().await?;
        status
            .get("latestBlockNumber")
            .and_then(serde_json::Value::as_i64)
            .ok_or_else(|| ChainError::Decode("status has no latestBlockNumber".into()))
    }

    /// Submit a signed deploy. Returns its locally computed deploy id.
    pub async fn deploy(&self, signed: &SignedDeploy) -> Result<String, ChainError> {
        let body = serde_json::to_string(&signed.request_body())?;
        self.deploy_body(&body, &signed.deploy_id, signed.data.term.len())
            .await?;
        Ok(signed.deploy_id.clone())
    }

    /// Submit an exact request body to a chosen node. Used by the plan/bind path, which
    /// must not re-submit the same signed bytes anywhere else.
    pub async fn deploy_body_on(
        &self,
        base: &str,
        body: &str,
        deploy_id: &str,
        term_len: usize,
    ) -> Result<(), ChainError> {
        let response = match self
            .transport
            .send(HttpRequest {
                method: Method::Post,
                url: format!("{base}/api/v1/deploy"),
                body: Some(body.to_string()),
                timeout: None,
            })
            .await
        {
            Ok(response) => response,
            Err(error) => {
                self.record_stats(base, |stats| stats.errors += 1);
                return Err(error);
            }
        };
        if !(200..300).contains(&response.status) {
            if response.status == 429 {
                self.record_stats(base, |stats| stats.rate_limited += 1);
            } else if response.status == 503 {
                self.record_stats(base, |stats| stats.unavailable += 1);
            } else {
                self.record_stats(base, |stats| stats.errors += 1);
            }
            let lower = response.body.to_ascii_lowercase();
            if lower.contains("duplicate")
                || (lower.contains("already") && lower.contains("deploy"))
            {
                return Err(ChainError::Duplicate {
                    deploy_id: deploy_id.to_string(),
                });
            }
            if lower.contains("term is") && lower.contains("bytes") {
                return Err(ChainError::TermTooLarge {
                    bytes: term_len,
                    limit: 64 * 1024,
                });
            }
            if lower.contains("genesis") || lower.contains("signing domain") {
                return Err(ChainError::SigningDomainRefused {
                    status: response.status,
                    body: response.body,
                });
            }
            if response.status == 429 || response.status == 503 {
                return Err(classify_http(
                    response.status,
                    response.body,
                    response.retry_after,
                ));
            }
            return Err(ChainError::DeployRejected(response.body));
        }
        self.record_stats(base, |stats| stats.submitted += 1);
        Ok(())
    }

    fn record_stats(&self, base: &str, update: impl FnOnce(&mut pool::EndpointStats)) {
        let mut state = self.lock();
        update(state.stats.entry(base.to_string()).or_default());
    }

    /// Submit an exact request body to the deploy's bound node (the seed when unbound).
    pub async fn deploy_body(
        &self,
        body: &str,
        deploy_id: &str,
        term_len: usize,
    ) -> Result<(), ChainError> {
        let base = self.write_base_for(deploy_id);
        self.deploy_body_on(&base, body, deploy_id, term_len).await
    }

    /// `GET /api/v1/deploy-status/{signature}`.
    pub async fn deploy_status(&self, deploy_id: &str) -> Result<DeployStatus, ChainError> {
        let path = format!("/api/v1/deploy-status/{deploy_id}");
        if let Some(base) = self.bound_base(deploy_id) {
            match self.request_on(&base, Method::Get, &path, None, None).await {
                Ok(body) => return serde_json::from_str(&body).map_err(Into::into),
                Err(error) if is_read_retryable(&error) => {}
                Err(error) => return Err(error),
            }
        }
        let body = self.read_request(Method::Get, &path, None).await?;
        serde_json::from_str(&body).map_err(Into::into)
    }

    /// Poll until the deploy is processed (success or error) or the timeout expires.
    pub async fn wait_processed(
        &self,
        deploy_id: &str,
        policy: PollPolicy,
    ) -> Result<DeployStatus, ChainError> {
        let start = Instant::now();
        let mut last = "no status yet".to_string();
        let mut attempt = 0u32;
        loop {
            if start.elapsed() >= policy.timeout {
                return Err(ChainError::StillUnknown {
                    deploy_id: deploy_id.to_string(),
                    last,
                });
            }
            let mut retry_after = None;
            match self.deploy_status(deploy_id).await {
                Ok(status) if status.is_processed() => return Ok(status),
                Ok(DeployStatus::NotProcessed { status }) => last = status,
                Ok(_) => unreachable!("is_processed covers every other variant"),
                Err(ChainError::Transport(e)) => last = e,
                Err(ChainError::RateLimited {
                    retry_after: after,
                    body,
                })
                | Err(ChainError::Unavailable {
                    retry_after: after,
                    body,
                }) => {
                    retry_after = after;
                    last = body;
                }
                Err(e) => return Err(e),
            }
            let delay = policy.delay(attempt, deploy_id);
            let delay = match retry_after {
                Some(seconds) => delay.max(Duration::from_secs(seconds)),
                None => delay,
            };
            attempt = attempt.saturating_add(1);
            sleep(delay).await;
        }
    }

    /// `GET /api/is-finalized/{blockHash}` through read routing.
    pub async fn is_finalized(&self, block_hash: &str) -> Result<bool, ChainError> {
        let body = self
            .read_request(
                Method::Get,
                &format!("/api/is-finalized/{block_hash}"),
                None,
            )
            .await?;
        serde_json::from_str(&body).map_err(Into::into)
    }

    /// `GET /api/is-finalized/{blockHash}` on one node.
    ///
    /// A finality read that decides whether a write is safe must hit the node the write was
    /// bound to. Read routing could ask a different chain.
    pub async fn is_finalized_on(&self, base: &str, block_hash: &str) -> Result<bool, ChainError> {
        let body = self
            .request_on(
                base,
                Method::Get,
                &format!("/api/is-finalized/{block_hash}"),
                None,
                None,
            )
            .await?;
        serde_json::from_str(&body).map_err(Into::into)
    }

    /// `GET /api/v1/block/{hash}` on one node.
    pub async fn block_detail_on(
        &self,
        base: &str,
        block_hash: &str,
    ) -> Result<BlockResponse, ChainError> {
        let body = self
            .request_on(
                base,
                Method::Get,
                &format!("/api/v1/block/{block_hash}"),
                None,
                None,
            )
            .await?;
        let detail: BlockResponse = serde_json::from_str(&body)?;
        if !detail
            .block_info
            .block_hash
            .eq_ignore_ascii_case(block_hash)
        {
            return Err(ChainError::BlockMismatch {
                requested: block_hash.to_string(),
                actual: detail.block_info.block_hash,
            });
        }
        Ok(detail)
    }

    /// Poll until the block is final (read routing).
    pub async fn wait_finalized(
        &self,
        block_hash: &str,
        policy: PollPolicy,
    ) -> Result<(), ChainError> {
        self.wait_finalized_in(None, block_hash, policy).await
    }

    /// Poll until the block is final on one node.
    pub async fn wait_finalized_on(
        &self,
        base: &str,
        block_hash: &str,
        policy: PollPolicy,
    ) -> Result<(), ChainError> {
        self.wait_finalized_in(Some(base), block_hash, policy).await
    }

    async fn wait_finalized_in(
        &self,
        base: Option<&str>,
        block_hash: &str,
        policy: PollPolicy,
    ) -> Result<(), ChainError> {
        let start = Instant::now();
        let mut last = "not final".to_string();
        let mut attempt = 0u32;
        loop {
            if start.elapsed() >= policy.timeout {
                return Err(ChainError::StillUnknown {
                    deploy_id: block_hash.to_string(),
                    last,
                });
            }
            let mut retry_after = None;
            let checked = match base {
                Some(base) => self.is_finalized_on(base, block_hash).await,
                None => self.is_finalized(block_hash).await,
            };
            match checked {
                Ok(true) => return Ok(()),
                Ok(false) => last = "not final".to_string(),
                Err(ChainError::Transport(e)) => last = e,
                Err(ChainError::RateLimited {
                    retry_after: after,
                    body,
                })
                | Err(ChainError::Unavailable {
                    retry_after: after,
                    body,
                }) => {
                    retry_after = after;
                    last = body;
                }
                Err(e) => return Err(e),
            }
            let delay = policy.delay(attempt, block_hash);
            let delay = match retry_after {
                Some(seconds) => delay.max(Duration::from_secs(seconds)),
                None => delay,
            };
            attempt = attempt.saturating_add(1);
            sleep(delay).await;
        }
    }

    /// Confirm that a processed deploy is actually included in a finalized block on the
    /// signed chain.
    ///
    /// A `ProcessedWithSuccess` status is the node's provisional claim. A merge can still
    /// reject the deploy, the block may not be final, and the node may have reset to a
    /// different chain since the write. This reads the block from the node the write was
    /// bound to, requires the deploy id in its deploy list and absent from
    /// `rejectedDeploys`, waits for finality, and (when `expected` is supplied) re-checks
    /// the terminal network, shard and genesis.
    pub async fn verify_inclusion(
        &self,
        deploy_id: &str,
        status: &DeployStatus,
        expected: Option<&ChainIdentity>,
        policy: PollPolicy,
    ) -> Result<VerifiedInclusion, ChainError> {
        let block = status.block().ok_or_else(|| {
            ChainError::Decode("a processed deploy must name its inclusion block".into())
        })?;
        let base = self
            .bound_base(deploy_id)
            .unwrap_or_else(|| self.base.clone());
        let detail = self.block_detail_on(&base, &block.block_hash).await?;
        if detail.block_info.block_number != block.block_number {
            return Err(ChainError::BlockMismatch {
                requested: format!(
                    "block {} at height {}",
                    block.block_hash, block.block_number
                ),
                actual: format!(
                    "block {} at height {}",
                    detail.block_info.block_hash, detail.block_info.block_number
                ),
            });
        }
        if let Some(identity) = expected {
            if !detail.block_info.shard_id.is_empty()
                && detail.block_info.shard_id != identity.shard_id
            {
                return Err(ChainError::BlockShardMismatch {
                    expected: identity.shard_id.clone(),
                    actual: detail.block_info.shard_id.clone(),
                });
            }
        }
        if detail
            .block_info
            .rejected_deploys
            .iter()
            .any(|rejected| rejected.eq_ignore_ascii_case(deploy_id))
        {
            return Err(ChainError::MergeRejected {
                deploy_id: deploy_id.to_string(),
                block_hash: block.block_hash.clone(),
            });
        }
        let deployed = detail
            .deploys
            .iter()
            .find(|deployed| deployed.sig.eq_ignore_ascii_case(deploy_id))
            .ok_or_else(|| ChainError::DeployNotIncluded {
                deploy_id: deploy_id.to_string(),
                block_hash: block.block_hash.clone(),
            })?;
        let system_deploy_error = (!deployed.system_deploy_error.is_empty())
            .then(|| deployed.system_deploy_error.clone());
        self.wait_finalized_on(&base, &block.block_hash, policy)
            .await?;
        if let Some(identity) = expected {
            self.verify_identity_on(&base, identity, None).await?;
        }
        Ok(VerifiedInclusion {
            block_hash: block.block_hash.clone(),
            block_number: detail.block_info.block_number,
            shard_id: detail.block_info.shard_id,
            genesis_hash: expected.map(|identity| identity.genesis_hash),
            errored: deployed.errored || system_deploy_error.is_some(),
            system_deploy_error,
        })
    }

    /// `POST /api/v1/explore-deploy` with a bare JSON string term.
    ///
    /// This does not bind `deployerId`, and `rho:block:data` reports height 0 there.
    pub async fn explore(&self, term: &str) -> Result<ExploreResponse, ChainError> {
        let body = serde_json::to_string(term)?;
        let response = self
            .read_request(Method::Post, "/api/v1/explore-deploy", Some(body))
            .await?;
        serde_json::from_str(&response).map_err(Into::into)
    }

    /// `POST /api/v1/explore-deploy-by-block-hash`.
    ///
    /// The body is camelCase (`term`, `blockHash`, `usePreStateHash`); snake_case is
    /// refused with 422. `use_pre_state=false` reads the block's post-state.
    pub async fn explore_at(
        &self,
        term: &str,
        block_hash: &str,
        use_pre_state: bool,
    ) -> Result<ExploreResponse, ChainError> {
        let body = serde_json::to_string(&serde_json::json!({
            "term": term,
            "blockHash": block_hash,
            "usePreStateHash": use_pre_state,
        }))?;
        let response = self
            .read_request(
                Method::Post,
                "/api/v1/explore-deploy-by-block-hash",
                Some(body),
            )
            .await?;
        serde_json::from_str(&response).map_err(Into::into)
    }

    /// `POST /api/v1/faucet` with a REV address. Always the seed: the faucet has its own
    /// per-node ledger and is not a signed deploy.
    pub async fn faucet(&self, address: &str) -> Result<serde_json::Value, ChainError> {
        let body = serde_json::to_string(&serde_json::json!({ "address": address }))?;
        let response = self
            .seed_request(Method::Post, "/api/v1/faucet", Some(body), None)
            .await?;
        serde_json::from_str(&response).map_err(Into::into)
    }

    /// `GET /api/last-finalized-block`.
    pub async fn last_finalized_block(&self) -> Result<BlockInfo, ChainError> {
        let body = self
            .read_request(Method::Get, "/api/last-finalized-block", None)
            .await?;
        // The route wraps the block: `{"blockInfo": {...}}`.
        #[derive(Deserialize)]
        struct Wrapped {
            #[serde(rename = "blockInfo")]
            block_info: BlockInfo,
        }
        let wrapped: Wrapped = serde_json::from_str(&body)?;
        Ok(wrapped.block_info)
    }

    /// `GET /api/v1/block/{hash}`.
    pub async fn block(&self, hash: &str) -> Result<serde_json::Value, ChainError> {
        let body = self
            .read_request(Method::Get, &format!("/api/v1/block/{hash}"), None)
            .await?;
        serde_json::from_str(&body).map_err(Into::into)
    }
}

fn fallback_endpoints(options: &PoolOptions, seed: &str) -> Vec<NodeEndpoint> {
    let mut endpoints = explicit_endpoints(options);
    endpoints.push(NodeEndpoint::seed(seed));
    dedupe_endpoints(endpoints)
}

#[cfg(not(target_arch = "wasm32"))]
fn now_millis() -> Option<i64> {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|duration| duration.as_millis() as i64)
}

#[cfg(target_arch = "wasm32")]
fn now_millis() -> Option<i64> {
    None
}

async fn sleep(duration: Duration) {
    #[cfg(target_arch = "wasm32")]
    gloo_timers::future::TimeoutFuture::new(duration.as_millis() as u32).await;
    #[cfg(not(target_arch = "wasm32"))]
    tokio::time::sleep(duration).await;
}

#[cfg(test)]
mod pool_tests {
    use super::*;
    use async_trait::async_trait;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Mutex as StdMutex;
    use transport::{HttpRequest, HttpResponse, Transport};

    type Log = Arc<StdMutex<Vec<String>>>;
    type Handler = Box<dyn Fn(&HttpRequest) -> Result<HttpResponse, ChainError> + Send + Sync>;

    struct Scripted {
        log: Log,
        handler: Handler,
    }

    #[async_trait(?Send)]
    impl Transport for Scripted {
        async fn send(&self, request: HttpRequest) -> Result<HttpResponse, ChainError> {
            self.log
                .lock()
                .unwrap()
                .push(format!("{:?} {}", request.method, request.url));
            (self.handler)(&request)
        }
    }

    fn response(status: u16, body: impl Into<String>) -> HttpResponse {
        HttpResponse {
            status,
            body: body.into(),
            retry_after: None,
        }
    }

    fn status_body(address: &str, tip: i64, min_phlo_price: i64, accepts: bool) -> String {
        serde_json::json!({
            "address": address,
            "networkId": "testnet",
            "shardId": "/root",
            "latestBlockNumber": tip,
            "minPhloPrice": min_phlo_price,
            "proposer": true,
            "acceptsDeploys": accepts,
        })
        .to_string()
    }

    fn hostlist_body(entries: &[(&str, &str)]) -> String {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        let nodes: Vec<_> = entries
            .iter()
            .map(|(node_id, url)| {
                serde_json::json!({
                    "nodeId": node_id,
                    "httpUrl": url,
                    "networkId": "testnet",
                    "shardId": "/root",
                    "nodeVersion": "0.1.0",
                    "latestBlockNumber": 100,
                    "proposer": true,
                    "acceptsDeploys": true,
                    "self": false,
                })
            })
            .collect();
        serde_json::json!({
            "networkId": "testnet",
            "primaryShard": "/root",
            "generatedAt": now,
            "ownLatestBlockNumber": 100,
            "nodes": nodes,
        })
        .to_string()
    }

    fn options() -> PoolOptions {
        PoolOptions {
            shard_id: "/root".into(),
            network_id: Some("testnet".into()),
            ..PoolOptions::default()
        }
    }

    fn client(
        handler: impl Fn(&HttpRequest) -> Result<HttpResponse, ChainError> + Send + Sync + 'static,
    ) -> (NodeClient, Log) {
        let log: Log = Arc::new(StdMutex::new(Vec::new()));
        let transport = Arc::new(Scripted {
            log: log.clone(),
            handler: Box::new(handler),
        });
        let client = NodeClient::with_options("http://seed:40403", transport, options()).unwrap();
        (client, log)
    }

    fn log_entries(log: &Log) -> Vec<String> {
        log.lock().unwrap().clone()
    }

    fn clear(log: &Log) {
        log.lock().unwrap().clear();
    }

    #[tokio::test]
    async fn plan_write_skips_a_live_closed_node() {
        let (client, _log) = client(|request| {
            if request.url.ends_with("/api/v1/nodes") {
                Ok(response(
                    200,
                    hostlist_body(&[("aa", "http://a:40403"), ("bb", "http://b:40403")]),
                ))
            } else if request.url == "http://a:40403/api/v1/status" {
                Ok(response(200, status_body("aa", 100, 1, false)))
            } else if request.url == "http://b:40403/api/v1/status" {
                Ok(response(200, status_body("bb", 99, 1, true)))
            } else {
                Ok(response(200, "deployed"))
            }
        });
        let plan = client.plan_write(1).await.unwrap();
        assert_eq!(plan.base, "http://b:40403");
    }

    #[tokio::test]
    async fn a_404_hostlist_leaves_the_seed_alone() {
        let (client, log) = client(|request| {
            if request.url.ends_with("/api/v1/nodes") {
                Ok(response(404, "not found"))
            } else if request.url.ends_with("/api/v1/status") {
                Ok(response(200, status_body("seed", 100, 1, true)))
            } else {
                Ok(response(200, "deployed"))
            }
        });

        let plan = client.plan_write(1).await.unwrap();
        assert_eq!(plan.base, "http://seed:40403");
        assert_eq!(plan.anchor, 92);
        client
            .deploy_body_on(&plan.base, "{}", "id", 1)
            .await
            .unwrap();

        let entries = log_entries(&log);
        assert!(entries
            .iter()
            .all(|entry| entry.contains("http://seed:40403")));
        assert_eq!(
            entries
                .iter()
                .filter(|entry| entry.contains("Post"))
                .count(),
            1
        );
        assert!(matches!(
            client.discover().await,
            Err(ChainError::HostlistUnsupported)
        ));
    }

    #[tokio::test]
    async fn discovery_verifies_entries_and_plans_the_lowest_anchor() {
        let (client, log) = client(|request| {
            if request.url == "http://seed:40403/api/v1/nodes" {
                Ok(response(
                    200,
                    hostlist_body(&[("aa", "http://a:40403"), ("bb", "http://b:40403")]),
                ))
            } else if request.url == "http://a:40403/api/v1/status" {
                Ok(response(200, status_body("aa", 100, 1, true)))
            } else if request.url == "http://b:40403/api/v1/status" {
                Ok(response(200, status_body("bb", 99, 5, true)))
            } else {
                Ok(response(200, "deployed"))
            }
        });

        let plan = client.plan_write(1).await.unwrap();
        assert_eq!(plan.base, "http://a:40403");
        assert_eq!(plan.anchor, 92);
        assert_eq!(plan.phlo_price, 1);
        assert_eq!(client.nodes().len(), 2);

        clear(&log);
        let first = client.latest_block_number().await.unwrap();
        let second = client.latest_block_number().await.unwrap();
        assert_eq!(first, 100);
        assert_eq!(second, 99);
        let entries = log_entries(&log);
        assert!(entries[0].contains("http://a:40403/api/v1/status"));
        assert!(entries[1].contains("http://b:40403/api/v1/status"));
    }

    #[tokio::test]
    async fn a_write_refusal_is_not_retried_on_another_node() {
        let (client, log) = client(|request| {
            if request.url == "http://seed:40403/api/v1/nodes" {
                Ok(response(
                    200,
                    hostlist_body(&[("aa", "http://a:40403"), ("bb", "http://b:40403")]),
                ))
            } else if request.url.ends_with("/api/v1/status") {
                let (address, tip) = if request.url.starts_with("http://a:") {
                    ("aa", 100)
                } else {
                    ("bb", 99)
                };
                Ok(response(200, status_body(address, tip, 1, true)))
            } else {
                Ok(response(429, "too many"))
            }
        });

        let plan = client.plan_write(1).await.unwrap();
        clear(&log);
        let error = client
            .deploy_body_on(&plan.base, "{}", "id", 1)
            .await
            .unwrap_err();
        assert!(matches!(error, ChainError::RateLimited { .. }));
        let entries = log_entries(&log);
        assert_eq!(entries.len(), 1);
        assert!(entries[0].starts_with("Post http://a:40403/api/v1/deploy"));
    }

    #[tokio::test]
    async fn reads_fail_over_but_the_cursor_moves() {
        let fail_a = Arc::new(AtomicBool::new(false));
        let fail = fail_a.clone();
        let (client, log) = client(move |request| {
            if request.url == "http://seed:40403/api/v1/nodes" {
                Ok(response(
                    200,
                    hostlist_body(&[("aa", "http://a:40403"), ("bb", "http://b:40403")]),
                ))
            } else if request.url == "http://a:40403/api/v1/status" {
                if fail.load(Ordering::SeqCst) {
                    Ok(response(503, "throttled"))
                } else {
                    Ok(response(200, status_body("aa", 100, 1, true)))
                }
            } else if request.url == "http://b:40403/api/v1/status" {
                Ok(response(200, status_body("bb", 99, 1, true)))
            } else {
                Ok(response(200, "deployed"))
            }
        });

        // Prime discovery while both are healthy, then fail the first read target.
        assert!(client.discover().await.is_ok());
        fail_a.store(true, Ordering::SeqCst);
        clear(&log);
        let tip = client.latest_block_number().await.unwrap();
        assert_eq!(tip, 99);
        let entries = log_entries(&log);
        assert_eq!(entries.len(), 2);
        assert!(entries[0].contains("http://a:40403"));
        assert!(entries[1].contains("http://b:40403"));
    }

    #[tokio::test]
    async fn known_endpoints_are_probed_and_ranked_without_a_hostlist() {
        let options = PoolOptions {
            shard_id: "/root".into(),
            network_id: Some("testnet".into()),
            explicit_nodes: vec!["http://a:40403".into(), "http://b:40403".into()],
            ..PoolOptions::default()
        };
        let log: Log = Arc::new(StdMutex::new(Vec::new()));
        let transport = Arc::new(Scripted {
            log: log.clone(),
            handler: Box::new(|request| {
                if request.url.ends_with("/api/v1/nodes") {
                    Ok(response(404, "not found"))
                } else if request.url == "http://a:40403/api/v1/status" {
                    Ok(response(200, status_body("aa", 100, 1, true)))
                } else if request.url == "http://b:40403/api/v1/status" {
                    Ok(response(200, status_body("bb", 100, 5, true)))
                } else {
                    Ok(response(200, "deployed"))
                }
            }),
        });
        let client = NodeClient::with_options("http://seed:40403", transport, options).unwrap();
        let plan = client.plan_write(1).await.unwrap();
        assert_eq!(plan.base, "http://a:40403");
        assert_eq!(plan.anchor, 92);
        assert_eq!(plan.phlo_price, 1);
        assert_eq!(client.nodes().len(), 3);
    }

    #[tokio::test]
    async fn a_network_mismatch_is_a_typed_discovery_error() {
        let (client, _) = client(|request| {
            if request.url.ends_with("/api/v1/nodes") {
                let mut list: serde_json::Value =
                    serde_json::from_str(&hostlist_body(&[])).unwrap();
                list["networkId"] = serde_json::json!("devnet");
                Ok(response(200, list.to_string()))
            } else {
                Ok(response(200, status_body("seed", 1, 1, true)))
            }
        });
        assert!(matches!(
            client.discover().await,
            Err(ChainError::HostlistNetworkMismatch { .. })
        ));
    }
}

#[cfg(test)]
mod refusal_tests {
    use super::*;
    use async_trait::async_trait;
    use std::sync::Arc;
    use transport::{HttpRequest, HttpResponse, Transport};

    struct Fixed(Result<HttpResponse, ChainError>);

    #[async_trait(?Send)]
    impl Transport for Fixed {
        async fn send(&self, _request: HttpRequest) -> Result<HttpResponse, ChainError> {
            self.0.clone()
        }
    }

    fn client(status: u16, body: &str, retry_after: Option<u64>) -> NodeClient {
        let response = HttpResponse {
            status,
            body: body.to_string(),
            retry_after,
        };
        NodeClient::with_transport("http://node", Arc::new(Fixed(Ok(response)))).unwrap()
    }

    #[tokio::test]
    async fn a_429_is_a_rate_limit_not_a_generic_error() {
        let error = client(429, "too many", Some(2))
            .deploy_body("{}", "deadbeef", 10)
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            ChainError::RateLimited {
                retry_after: Some(2),
                ..
            }
        ));
    }

    #[tokio::test]
    async fn a_503_is_shed_work_not_a_rejection() {
        let error = client(503, "throttled", Some(1))
            .deploy_body("{}", "deadbeef", 10)
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            ChainError::Unavailable {
                retry_after: Some(1),
                ..
            }
        ));
    }

    #[tokio::test]
    async fn a_duplicate_body_names_the_deploy_id() {
        let error = client(400, "deploy already exists: duplicate", None)
            .deploy_body("{}", "deadbeef", 10)
            .await
            .unwrap_err();
        match error {
            ChainError::Duplicate { deploy_id } => assert_eq!(deploy_id, "deadbeef"),
            other => panic!("expected duplicate, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_200_is_accepted() {
        client(200, "{}", None)
            .deploy_body("{}", "deadbeef", 10)
            .await
            .unwrap();
    }
}

#[cfg(test)]
mod inclusion_tests {
    use super::*;
    use async_trait::async_trait;
    use std::sync::{Arc, Mutex};
    use transport::{HttpRequest, HttpResponse, Transport};

    type Log = Arc<Mutex<Vec<String>>>;
    type Handler = Box<dyn Fn(&HttpRequest) -> Result<HttpResponse, ChainError> + Send + Sync>;

    struct Scripted {
        log: Log,
        handler: Handler,
    }

    #[async_trait(?Send)]
    impl Transport for Scripted {
        async fn send(&self, request: HttpRequest) -> Result<HttpResponse, ChainError> {
            self.log.lock().unwrap().push(request.url.clone());
            (self.handler)(&request)
        }
    }

    fn response(status: u16, body: impl Into<String>) -> HttpResponse {
        HttpResponse {
            status,
            body: body.into(),
            retry_after: None,
        }
    }

    fn client(
        handler: impl Fn(&HttpRequest) -> Result<HttpResponse, ChainError> + Send + Sync + 'static,
    ) -> (NodeClient, Log) {
        let log: Log = Arc::new(Mutex::new(Vec::new()));
        let transport = Arc::new(Scripted {
            log: log.clone(),
            handler: Box::new(handler),
        });
        let client = NodeClient::with_transport("http://node:40403", transport).unwrap();
        (client, log)
    }

    fn policy() -> PollPolicy {
        PollPolicy::new(Duration::from_millis(1), Duration::from_millis(25))
    }

    fn status_body(shard: &str, network: &str) -> String {
        serde_json::json!({
            "address": "aa",
            "networkId": network,
            "shardId": shard,
            "latestBlockNumber": 10,
            "minPhloPrice": 1,
            "proposer": true,
            "acceptsDeploys": true,
        })
        .to_string()
    }

    fn shards_body(genesis: &str, shard: &str) -> String {
        serde_json::json!({
            "primaryShard": shard,
            "shardCount": 1,
            "shards": [{
                "shardId": shard,
                "primary": true,
                "genesisHash": genesis,
                "latestBlockNumber": 10
            }]
        })
        .to_string()
    }

    fn block_body(rejected: &[&str], deploys: &[(&str, bool, &str)], shard: &str) -> String {
        let deploys: Vec<_> = deploys
            .iter()
            .map(|(sig, errored, system_error)| {
                serde_json::json!({
                    "sig": sig,
                    "errored": errored,
                    "systemDeployError": system_error,
                })
            })
            .collect();
        serde_json::json!({
            "blockInfo": {
                "blockHash": "beef",
                "blockNumber": 1,
                "shardId": shard,
                "rejectedDeploys": rejected,
            },
            "deploys": deploys,
        })
        .to_string()
    }

    fn processed() -> DeployStatus {
        DeployStatus::ProcessedWithSuccess {
            deploy_result: Vec::new(),
            block: BlockInfo {
                block_hash: "beef".into(),
                block_number: 1,
                shard_id: "/root".into(),
                timestamp: 0,
            },
        }
    }

    fn serving(
        rejected: Vec<String>,
        deploys: Vec<(String, bool, String)>,
        finalized: bool,
    ) -> impl Fn(&HttpRequest) -> Result<HttpResponse, ChainError> + Send + Sync + 'static {
        move |request: &HttpRequest| {
            if request.url.contains("/api/v1/block/") {
                let deploys: Vec<_> = deploys
                    .iter()
                    .map(|(sig, errored, error)| (sig.as_str(), *errored, error.as_str()))
                    .collect();
                let rejected: Vec<&str> = rejected.iter().map(String::as_str).collect();
                Ok(response(200, block_body(&rejected, &deploys, "/root")))
            } else if request.url.contains("/api/is-finalized/") {
                Ok(response(200, finalized.to_string()))
            } else if request.url.ends_with("/api/v1/status") {
                Ok(response(200, status_body("/root", "testnet")))
            } else if request.url.ends_with("/api/v1/shards") {
                Ok(response(200, shards_body(&"ab".repeat(32), "/root")))
            } else {
                panic!("unexpected URL {}", request.url)
            }
        }
    }

    #[tokio::test]
    async fn a_merge_rejected_deploy_is_not_success() {
        let (client, _) = client(serving(
            vec!["dep1".to_string()],
            vec![("dep1".to_string(), false, String::new())],
            true,
        ));
        let error = client
            .verify_inclusion("dep1", &processed(), None, policy())
            .await
            .unwrap_err();
        assert!(
            matches!(error, ChainError::MergeRejected { .. }),
            "{error:?}"
        );
    }

    #[tokio::test]
    async fn a_deploy_missing_from_the_block_list_is_not_included() {
        let (client, _) = client(serving(
            Vec::new(),
            vec![("other".to_string(), false, String::new())],
            true,
        ));
        let error = client
            .verify_inclusion("dep1", &processed(), None, policy())
            .await
            .unwrap_err();
        assert!(
            matches!(error, ChainError::DeployNotIncluded { .. }),
            "{error:?}"
        );
    }

    #[tokio::test]
    async fn an_errored_deploy_in_the_block_is_a_failure() {
        let (client, _) = client(serving(
            Vec::new(),
            vec![("dep1".to_string(), true, "boom".to_string())],
            true,
        ));
        let inclusion = client
            .verify_inclusion("dep1", &processed(), None, policy())
            .await
            .unwrap();
        assert!(inclusion.errored);
        assert_eq!(inclusion.system_deploy_error.as_deref(), Some("boom"));
    }

    #[tokio::test]
    async fn a_block_that_disagrees_with_deploy_status_is_refused() {
        let (client, _) = client(|request| {
            if request.url.contains("/api/v1/block/") {
                Ok(response(
                    200,
                    serde_json::json!({
                        "blockInfo": {"blockHash": "cafe", "blockNumber": 1, "shardId": "/root"},
                        "deploys": [{"sig": "dep1", "errored": false}]
                    })
                    .to_string(),
                ))
            } else {
                panic!("unexpected URL {}", request.url)
            }
        });
        let error = client
            .verify_inclusion("dep1", &processed(), None, policy())
            .await
            .unwrap_err();
        assert!(
            matches!(error, ChainError::BlockMismatch { .. }),
            "{error:?}"
        );
    }

    #[tokio::test]
    async fn success_requires_a_finalized_block() {
        let (client, _) = client(serving(
            Vec::new(),
            vec![("dep1".to_string(), false, String::new())],
            false,
        ));
        let error = client
            .verify_inclusion("dep1", &processed(), None, policy())
            .await
            .unwrap_err();
        assert!(
            matches!(error, ChainError::StillUnknown { .. }),
            "{error:?}"
        );
    }

    #[tokio::test]
    async fn finality_and_block_reads_use_the_bound_node() {
        let (client, log) = client(serving(
            Vec::new(),
            vec![("dep1".to_string(), false, String::new())],
            true,
        ));
        client.bind_write("dep1", "http://bound:40403");
        client
            .verify_inclusion("dep1", &processed(), None, policy())
            .await
            .unwrap();
        let urls = log.lock().unwrap().clone();
        assert!(!urls.is_empty());
        assert!(
            urls.iter()
                .all(|url| url.starts_with("http://bound:40403/")),
            "{urls:?}"
        );
    }

    #[tokio::test]
    async fn a_genesis_change_after_finality_is_refused() {
        let (client, log) = client(|request| {
            if request.url.contains("/api/v1/block/") {
                Ok(response(
                    200,
                    block_body(&[], &[("dep1", false, "")], "/root"),
                ))
            } else if request.url.contains("/api/is-finalized/") {
                Ok(response(200, "true"))
            } else if request.url.ends_with("/api/v1/status") {
                Ok(response(200, status_body("/root", "testnet")))
            } else if request.url.ends_with("/api/v1/shards") {
                // The chain reset after the deploy was signed.
                Ok(response(200, shards_body(&"cd".repeat(32), "/root")))
            } else {
                panic!("unexpected URL {}", request.url)
            }
        });
        let expected = ChainIdentity::new(
            Some("testnet".into()),
            "/root",
            GenesisHash::parse_hex(&"ab".repeat(32)).unwrap(),
        )
        .unwrap();
        let error = client
            .verify_inclusion("dep1", &processed(), Some(&expected), policy())
            .await
            .unwrap_err();
        assert!(
            matches!(error, ChainError::GenesisMismatch { .. }),
            "{error:?}"
        );
        let urls = log.lock().unwrap().clone();
        assert!(urls.iter().any(|url| url.ends_with("/api/v1/shards")));
    }

    #[tokio::test]
    async fn a_terminal_network_mismatch_is_refused() {
        let (client, _) = client(|request| {
            if request.url.contains("/api/v1/block/") {
                Ok(response(
                    200,
                    block_body(&[], &[("dep1", false, "")], "/root"),
                ))
            } else if request.url.contains("/api/is-finalized/") {
                Ok(response(200, "true"))
            } else if request.url.ends_with("/api/v1/status") {
                Ok(response(200, status_body("/root", "someone-else")))
            } else if request.url.ends_with("/api/v1/shards") {
                Ok(response(200, shards_body(&"ab".repeat(32), "/root")))
            } else {
                panic!("unexpected URL {}", request.url)
            }
        });
        let expected = ChainIdentity::new(
            Some("testnet".into()),
            "/root",
            GenesisHash::parse_hex(&"ab".repeat(32)).unwrap(),
        )
        .unwrap();
        let error = client
            .verify_inclusion("dep1", &processed(), Some(&expected), policy())
            .await
            .unwrap_err();
        assert!(
            matches!(error, ChainError::SigningNetworkMismatch { .. }),
            "{error:?}"
        );
    }
}
