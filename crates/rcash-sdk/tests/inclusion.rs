//! Success is a verified inclusion, not a processed status: a merge rejection, a missing
//! deploy, an errored deploy, a chain reset or a bad anchor must not look like success.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use rcash_chain::node::pool::{DiscoveryMode, PoolOptions};
use rcash_chain::node::transport::{HttpRequest, HttpResponse, Transport};
use rcash_chain::node::NodeClient;
use rcash_chain::poll::PollPolicy;
use rcash_chain::{ChainError, ChainIdentity, GenesisHash, KeyPair};
use rcash_sdk::Client;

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

fn status_body(network: &str) -> String {
    serde_json::json!({
        "address": "aa",
        "networkId": network,
        "shardId": "/root",
        "latestBlockNumber": 10,
        "minPhloPrice": 1,
        "proposer": true,
        "acceptsDeploys": true,
    })
    .to_string()
}

fn shards_body(genesis: &str) -> String {
    serde_json::json!({
        "primaryShard": "/root",
        "shardCount": 1,
        "shards": [{
            "shardId": "/root",
            "primary": true,
            "genesisHash": genesis,
            "latestBlockNumber": 10
        }]
    })
    .to_string()
}

fn processed_body() -> String {
    serde_json::json!({
        "ProcessedWithSuccess": {
            "deployResult": [],
            "block": {"blockHash": "beef", "blockNumber": 1, "shardId": "/root", "timestamp": 0}
        }
    })
    .to_string()
}

fn block_body(rejected: Vec<&str>, deploys: Vec<(&str, bool)>) -> String {
    let deploys: Vec<_> = deploys
        .into_iter()
        .map(|(sig, errored)| serde_json::json!({"sig": sig, "errored": errored}))
        .collect();
    serde_json::json!({
        "blockInfo": {
            "blockHash": "beef",
            "blockNumber": 1,
            "shardId": "/root",
            "rejectedDeploys": rejected,
        },
        "deploys": deploys,
    })
    .to_string()
}

fn key() -> KeyPair {
    KeyPair::from_secret_hex(&"01".repeat(32)).unwrap()
}

fn client(
    handler: impl Fn(&HttpRequest) -> Result<HttpResponse, ChainError> + Send + Sync + 'static,
) -> Client {
    let log: Log = Arc::new(Mutex::new(Vec::new()));
    let transport = Arc::new(Scripted {
        log,
        handler: Box::new(handler),
    });
    let options = PoolOptions {
        discovery: DiscoveryMode::Disabled,
        shard_id: "/root".into(),
        network_id: Some("testnet".into()),
        ..PoolOptions::default()
    };
    let node = NodeClient::with_options("http://seed:40403", transport, options).unwrap();
    Client::with_node(node, Some(key()))
        .with_shard("/root")
        .with_phlo(1_000_000, 1)
        .with_poll(PollPolicy::new(
            Duration::from_millis(1),
            Duration::from_millis(50),
        ))
}

/// The standard happy-path handler; `block` decides what the inclusion block says.
fn serving(
    block: impl Fn(&str) -> String + Send + Sync + 'static,
) -> impl Fn(&HttpRequest) -> Result<HttpResponse, ChainError> + Send + Sync + 'static {
    let sig = Arc::new(Mutex::new(String::new()));
    move |request: &HttpRequest| {
        if request.url.ends_with("/api/v1/status") {
            Ok(response(200, status_body("testnet")))
        } else if request.url.ends_with("/api/v1/shards") {
            Ok(response(200, shards_body(&"ab".repeat(32))))
        } else if request.url.ends_with("/api/v1/deploy") {
            Ok(response(200, "Deployed"))
        } else if request.url.contains("/deploy-status/") {
            let id = request.url.rsplit('/').next().unwrap_or("").to_string();
            *sig.lock().unwrap() = id;
            Ok(response(200, processed_body()))
        } else if request.url.contains("/api/v1/block/") {
            Ok(response(200, block(&sig.lock().unwrap())))
        } else if request.url.contains("/api/is-finalized/") {
            Ok(response(200, "true"))
        } else {
            panic!("unexpected URL {}", request.url)
        }
    }
}

#[tokio::test]
async fn a_merge_rejected_deploy_is_an_error() {
    let client = client(serving(|sig| block_body(vec![sig], vec![(sig, false)])));
    let error = client.deploy_term("Nil").await.unwrap_err();
    assert!(
        matches!(error, ChainError::MergeRejected { .. }),
        "{error:?}"
    );
}

#[tokio::test]
async fn a_deploy_missing_from_the_block_is_an_error() {
    let client = client(serving(|_sig| {
        block_body(Vec::new(), vec![("other", false)])
    }));
    let error = client.deploy_term("Nil").await.unwrap_err();
    assert!(
        matches!(error, ChainError::DeployNotIncluded { .. }),
        "{error:?}"
    );
}

#[tokio::test]
async fn an_errored_deploy_in_the_block_is_not_success() {
    let client = client(serving(|sig| block_body(Vec::new(), vec![(sig, true)])));
    let outcome = client.deploy_term("Nil").await.unwrap();
    assert!(!outcome.is_success());
    assert!(outcome.inclusion.as_ref().is_some_and(|i| i.errored));
    assert!(outcome.result().is_none());
}

#[tokio::test]
async fn a_genesis_change_after_signing_is_refused() {
    let reads = Arc::new(AtomicUsize::new(0));
    let counter = reads.clone();
    let client = client_with_shards(move || {
        let n = counter.fetch_add(1, Ordering::SeqCst);
        if n == 0 {
            "ab".repeat(32)
        } else {
            // The chain reset between signing and the terminal check.
            "cd".repeat(32)
        }
    });
    let error = client.deploy_term("Nil").await.unwrap_err();
    assert!(
        matches!(error, ChainError::GenesisMismatch { .. }),
        "{error:?}"
    );
}

fn client_with_shards(genesis: impl Fn() -> String + Send + Sync + 'static) -> Client {
    let sig = Arc::new(Mutex::new(String::new()));
    client(move |request| {
        if request.url.ends_with("/api/v1/status") {
            Ok(response(200, status_body("testnet")))
        } else if request.url.ends_with("/api/v1/shards") {
            Ok(response(200, shards_body(&genesis())))
        } else if request.url.ends_with("/api/v1/deploy") {
            Ok(response(200, "Deployed"))
        } else if request.url.contains("/deploy-status/") {
            let id = request.url.rsplit('/').next().unwrap_or("").to_string();
            *sig.lock().unwrap() = id;
            Ok(response(200, processed_body()))
        } else if request.url.contains("/api/v1/block/") {
            Ok(response(
                200,
                block_body(Vec::new(), vec![(sig.lock().unwrap().as_str(), false)]),
            ))
        } else if request.url.contains("/api/is-finalized/") {
            Ok(response(200, "true"))
        } else {
            panic!("unexpected URL {}", request.url)
        }
    })
}

#[tokio::test]
async fn a_terminal_network_mismatch_is_refused() {
    let reads = Arc::new(AtomicUsize::new(0));
    let counter = reads.clone();
    let sig = Arc::new(Mutex::new(String::new()));
    let identity = ChainIdentity::new(
        Some("testnet".into()),
        "/root",
        GenesisHash::parse_hex(&"ab".repeat(32)).unwrap(),
    )
    .unwrap();
    let client = client(move |request| {
        if request.url.ends_with("/api/v1/status") {
            let n = counter.fetch_add(1, Ordering::SeqCst);
            let network = if n == 0 { "testnet" } else { "someone-else" };
            Ok(response(200, status_body(network)))
        } else if request.url.ends_with("/api/v1/shards") {
            Ok(response(200, shards_body(&"ab".repeat(32))))
        } else if request.url.ends_with("/api/v1/deploy") {
            Ok(response(200, "Deployed"))
        } else if request.url.contains("/deploy-status/") {
            let id = request.url.rsplit('/').next().unwrap_or("").to_string();
            *sig.lock().unwrap() = id;
            Ok(response(200, processed_body()))
        } else if request.url.contains("/api/v1/block/") {
            Ok(response(
                200,
                block_body(Vec::new(), vec![(sig.lock().unwrap().as_str(), false)]),
            ))
        } else if request.url.contains("/api/is-finalized/") {
            Ok(response(200, "true"))
        } else {
            panic!("unexpected URL {}", request.url)
        }
    })
    .with_network_identity(identity);
    let error = client.deploy_term("Nil").await.unwrap_err();
    assert!(
        matches!(error, ChainError::SigningNetworkMismatch { .. }),
        "{error:?}"
    );
}

#[tokio::test]
async fn a_zero_anchor_is_refused_before_signing() {
    let client = client(|request| panic!("no request expected: {}", request.url));
    let error = client
        .sign_term_for_genesis("Nil", 0, &"ab".repeat(32))
        .unwrap_err();
    assert!(
        matches!(error, ChainError::InvalidAnchor { anchor: 0 }),
        "{error:?}"
    );
    let error = client.sign_term_legacy("Nil", 0).unwrap_err();
    assert!(
        matches!(error, ChainError::InvalidAnchor { anchor: 0 }),
        "{error:?}"
    );
}
