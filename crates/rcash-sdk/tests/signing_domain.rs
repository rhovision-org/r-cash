//! D-1 signing policy: the client checks the destination shard's genesis before signing,
//! refuses a mismatched or unknown identity without posting, and keeps the pre-D-1 preimage
//! behind an explicit opt-in.

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use rcash_chain::node::pool::{DiscoveryMode, PoolOptions};
use rcash_chain::node::transport::{HttpRequest, HttpResponse, Transport};
use rcash_chain::{ChainError, DeployData, DeployDomain, GenesisHash, KeyPair};
use rcash_sdk::Client;

type Log = Arc<Mutex<Vec<(String, String)>>>;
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
            .push((format!("{:?}", request.method), request.url.clone()));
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

fn status_body(shard: &str) -> String {
    serde_json::json!({
        "address": "aa",
        "networkId": "testnet",
        "shardId": shard,
        "latestBlockNumber": 100,
        "minPhloPrice": 1,
        "proposer": true,
        "acceptsDeploys": true,
    })
    .to_string()
}

fn shards_body(genesis: Option<&str>, shard: &str) -> String {
    serde_json::json!({
        "primaryShard": shard,
        "shardCount": 1,
        "shards": [{
            "shardId": shard,
            "primary": true,
            "genesisHash": genesis.unwrap_or(""),
            "latestBlockNumber": 100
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

fn block_body(sig: &str, shard: &str) -> String {
    serde_json::json!({
        "blockInfo": {
            "blockHash": "beef",
            "blockNumber": 1,
            "shardId": shard,
            "rejectedDeploys": []
        },
        "deploys": [{"sig": sig, "errored": false, "systemDeployError": ""}]
    })
    .to_string()
}

fn key() -> KeyPair {
    KeyPair::from_secret_hex(&"01".repeat(32)).unwrap()
}

fn client(
    handler: impl Fn(&HttpRequest) -> Result<HttpResponse, ChainError> + Send + Sync + 'static,
) -> (Client, Log) {
    let log: Log = Arc::new(Mutex::new(Vec::new()));
    let transport = Arc::new(Scripted {
        log: log.clone(),
        handler: Box::new(handler),
    });
    let options = PoolOptions {
        discovery: DiscoveryMode::Disabled,
        shard_id: "/root".into(),
        network_id: Some("testnet".into()),
        ..PoolOptions::default()
    };
    let node = rcash_chain::node::NodeClient::with_options("http://seed:40403", transport, options)
        .unwrap();
    (
        Client::with_node(node, Some(key()))
            .with_shard("/root")
            .with_phlo(1_000_000, 1),
        log,
    )
}

fn post_urls(log: &Log) -> Vec<String> {
    log.lock()
        .unwrap()
        .iter()
        .filter(|(method, _)| method == "Post")
        .map(|(_, url)| url.clone())
        .collect()
}

/// The normal happy-path node: `/root` fixed at genesis `ab...`, a deploy accepted and a
/// block final.
fn serving(
    genesis: &str,
    shard: &str,
) -> impl Fn(&HttpRequest) -> Result<HttpResponse, ChainError> {
    let shard = shard.to_string();
    let genesis = genesis.to_string();
    let sig = Arc::new(Mutex::new(String::new()));
    move |request: &HttpRequest| {
        if request.url.ends_with("/api/v1/status") {
            Ok(response(200, status_body(&shard)))
        } else if request.url.ends_with("/api/v1/shards") {
            Ok(response(200, shards_body(Some(&genesis), &shard)))
        } else if request.url.ends_with("/api/v1/deploy") {
            Ok(response(200, "Deployed"))
        } else if request.url.contains("/deploy-status/") {
            *sig.lock().unwrap() = request.url.rsplit('/').next().unwrap_or("").to_string();
            Ok(response(200, processed_body()))
        } else if request.url.contains("/api/v1/block/") {
            Ok(response(200, block_body(&sig.lock().unwrap(), &shard)))
        } else if request.url.contains("/api/is-finalized/") {
            Ok(response(200, "true"))
        } else {
            panic!("unexpected URL {}", request.url)
        }
    }
}

#[tokio::test]
async fn a_d1_deploy_discovers_and_signs_the_node_genesis() {
    let bodies: Arc<Mutex<Vec<serde_json::Value>>> = Arc::new(Mutex::new(Vec::new()));
    let captured = bodies.clone();
    let happy = serving(&"ab".repeat(32), "/root");
    let (client, log) = client(move |request: &HttpRequest| {
        if request.url.ends_with("/api/v1/deploy") {
            captured
                .lock()
                .unwrap()
                .push(serde_json::from_str(request.body.as_deref().unwrap()).unwrap());
            Ok(response(200, "Deployed"))
        } else {
            happy(request)
        }
    });

    client.deploy_term("Nil").await.unwrap();

    let urls: Vec<String> = log
        .lock()
        .unwrap()
        .iter()
        .map(|(_, url)| url.clone())
        .collect();
    let shards = urls
        .iter()
        .position(|url| url.ends_with("/api/v1/shards"))
        .expect("shards read");
    let deploy = urls
        .iter()
        .position(|url| url.ends_with("/api/v1/deploy"))
        .expect("deploy post");
    assert!(
        shards < deploy,
        "the genesis is read before signing: {urls:?}"
    );

    let body = bodies.lock().unwrap().pop().unwrap();
    let data: DeployData = serde_json::from_value(body["data"].clone()).unwrap();
    let domain = DeployDomain::Chain {
        genesis_hash: GenesisHash::parse_hex(&"ab".repeat(32)).unwrap(),
    };
    let expected = key().sign_deploy(data.clone(), &domain).unwrap();
    assert_eq!(body["signature"], expected.signature_hex);
    assert_eq!(body["deployer"], expected.deployer_hex);
}

#[tokio::test]
async fn a_wrong_pinned_genesis_is_refused_before_posting() {
    let (client, log) = client(serving(&"cd".repeat(32), "/root"));
    let client = client.with_expected_genesis(&"ab".repeat(32)).unwrap();

    let error = client.deploy_term("Nil").await.unwrap_err();
    assert!(
        matches!(error, ChainError::GenesisMismatch { .. }),
        "{error:?}"
    );
    assert!(
        post_urls(&log).is_empty(),
        "nothing may be signed or posted"
    );
}

#[tokio::test]
async fn an_unknown_node_genesis_is_refused_before_posting() {
    let (client, log) = client(|request: &HttpRequest| {
        if request.url.ends_with("/api/v1/shards") {
            Ok(response(200, shards_body(None, "/root")))
        } else if request.url.ends_with("/api/v1/status") {
            Ok(response(200, status_body("/root")))
        } else if request.url.ends_with("/api/v1/deploy") {
            panic!("a deploy must not be posted: {}", request.url)
        } else {
            panic!("unexpected URL {}", request.url)
        }
    });
    let client = client.with_expected_genesis(&"ab".repeat(32)).unwrap();

    let error = client.deploy_term("Nil").await.unwrap_err();
    assert!(
        matches!(error, ChainError::GenesisUnavailable { .. }),
        "{error:?}"
    );
    assert!(post_urls(&log).is_empty());
}

#[tokio::test]
async fn a_shard_not_served_by_the_node_is_refused_before_posting() {
    let (mut client, log) = client(|request: &HttpRequest| {
        if request.url.ends_with("/api/v1/status") {
            // No shard on the status, so the pool does not reject the candidate.
            Ok(response(200, status_body("")))
        } else if request.url.ends_with("/api/v1/shards") {
            Ok(response(200, shards_body(Some(&"ab".repeat(32)), "/root")))
        } else if request.url.ends_with("/api/v1/deploy") {
            panic!("a deploy must not be posted: {}", request.url)
        } else {
            panic!("unexpected URL {}", request.url)
        }
    });
    client.set_shard("/other");

    let error = client.deploy_term("Nil").await.unwrap_err();
    assert!(
        matches!(error, ChainError::ShardNotServed { .. }),
        "{error:?}"
    );
    assert!(post_urls(&log).is_empty());
}

#[tokio::test]
async fn legacy_signing_is_opt_in_and_skips_the_shards_read() {
    let (client, log) = client(serving(&"ab".repeat(32), "/root"));
    let client = client.with_legacy_signing();

    client.deploy_term("Nil").await.unwrap();

    let urls = log.lock().unwrap().clone();
    assert!(!urls.iter().any(|(_, url)| url.ends_with("/api/v1/shards")));
    assert_eq!(post_urls(&log), vec!["http://seed:40403/api/v1/deploy"]);
}

#[tokio::test]
async fn an_unpinned_contactless_signature_is_refused() {
    let (client, log) = client(serving(&"ab".repeat(32), "/root"));
    let error = client.sign_term("Nil", 10).unwrap_err();
    assert!(
        matches!(error, ChainError::SigningDomainUnconfigured { .. }),
        "{error:?}"
    );
    assert!(post_urls(&log).is_empty());
}

#[tokio::test]
async fn a_legacy_cache_entry_is_refused_under_d1() {
    let (client, log) = client(serving(&"ab".repeat(32), "/root"));
    let dir = std::env::temp_dir().join(format!("rcash-d1-legacy-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("op.json"),
        r#"{"term":"Nil","deploy_id":"deadbeef","body":"{}"}"#,
    )
    .unwrap();

    let error = client
        .deploy_term_cached("Nil", "op", &dir)
        .await
        .unwrap_err();
    assert!(
        matches!(error, ChainError::CachedSigningDomainMismatch { .. }),
        "{error:?}"
    );
    assert!(post_urls(&log).is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

/// A per-test temporary directory, removed on drop so tests cannot share a cache.
struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "rcash-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[tokio::test]
async fn a_lost_response_is_retried_from_the_persisted_receipt() {
    let dir = TempDir::new("lost-response");
    let cache_path = dir.0.join("op.json");
    let posts = Arc::new(AtomicUsize::new(0));
    let bodies: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let sig = Arc::new(Mutex::new(String::new()));
    let counter = posts.clone();
    let captured = bodies.clone();
    let seen = sig.clone();
    let (client, _log) = client(move |request| {
        if request.url.ends_with("/api/v1/status") {
            Ok(response(200, status_body("/root")))
        } else if request.url.ends_with("/api/v1/shards") {
            Ok(response(200, shards_body(Some(&"ab".repeat(32)), "/root")))
        } else if request.url.ends_with("/api/v1/deploy") {
            captured
                .lock()
                .unwrap()
                .push(request.body.clone().unwrap_or_default());
            assert!(
                cache_path.exists(),
                "the receipt must be durable before the POST"
            );
            let attempt = counter.fetch_add(1, Ordering::SeqCst);
            if attempt == 0 {
                Err(ChainError::Transport("response lost".into()))
            } else {
                Ok(response(200, "Deployed"))
            }
        } else if request.url.contains("/deploy-status/") {
            let id = request.url.rsplit('/').next().unwrap_or("").to_string();
            *seen.lock().unwrap() = id;
            if counter.load(Ordering::SeqCst) >= 2 {
                Ok(response(200, processed_body()))
            } else {
                Ok(response(200, r#"{"NotProcessed":{"status":"pooled"}}"#))
            }
        } else if request.url.contains("/api/v1/block/") {
            Ok(response(200, block_body(&seen.lock().unwrap(), "/root")))
        } else if request.url.contains("/api/is-finalized/") {
            Ok(response(200, "true"))
        } else {
            panic!("unexpected URL {}", request.url)
        }
    });

    let first = client.deploy_term_cached("Nil", "op", &dir.0).await;
    assert!(matches!(first, Err(ChainError::Transport(_))), "{first:?}");
    let second = client
        .deploy_term_cached("Nil", "op", &dir.0)
        .await
        .unwrap();
    assert!(second.is_success());

    assert_eq!(posts.load(Ordering::SeqCst), 2);
    let bodies = bodies.lock().unwrap();
    assert_eq!(bodies.len(), 2);
    assert_eq!(bodies[0], bodies[1], "the retry reuses the signed bytes");
}

#[tokio::test]
async fn a_refused_receipt_sends_nothing() {
    let path = std::env::temp_dir().join(format!("rcash-refused-receipt-{}", std::process::id()));
    let _ = std::fs::remove_file(&path);
    std::fs::write(&path, b"not a directory").unwrap();
    let (client, log) = client(|request| panic!("nothing may be sent: {}", request.url));

    let error = client
        .deploy_term_cached("Nil", "op", &path)
        .await
        .unwrap_err();
    assert!(matches!(error, ChainError::Transport(_)), "{error:?}");
    assert!(
        log.lock().unwrap().is_empty(),
        "a refused receipt must send nothing"
    );
    let _ = std::fs::remove_file(&path);
}

#[tokio::test]
async fn an_uncached_lost_response_is_not_retried() {
    let posts = Arc::new(AtomicUsize::new(0));
    let counter = posts.clone();
    let (client, _log) = client(move |request| {
        if request.url.ends_with("/api/v1/status") {
            Ok(response(200, status_body("/root")))
        } else if request.url.ends_with("/api/v1/shards") {
            Ok(response(200, shards_body(Some(&"ab".repeat(32)), "/root")))
        } else if request.url.ends_with("/api/v1/deploy") {
            counter.fetch_add(1, Ordering::SeqCst);
            Err(ChainError::Transport("response lost".into()))
        } else {
            panic!("unexpected URL {}", request.url)
        }
    });

    let error = client.deploy_term("Nil").await.unwrap_err();
    assert!(matches!(error, ChainError::Transport(_)), "{error:?}");
    assert_eq!(
        posts.load(Ordering::SeqCst),
        1,
        "an uncached submit has no receipt to retry from"
    );
}

#[tokio::test]
async fn a_d1_cached_replay_rechecks_the_node_genesis() {
    let (client, log) = client(serving(&"cd".repeat(32), "/root"));
    let dir = std::env::temp_dir().join(format!("rcash-d1-replay-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("op.json"),
        format!(
            r#"{{"term":"Nil","deploy_id":"deadbeef","body":"{{}}","scheme":"domainV1","genesis_hash":"{}"}}"#,
            "ab".repeat(32)
        ),
    )
    .unwrap();

    let error = client
        .deploy_term_cached("Nil", "op", &dir)
        .await
        .unwrap_err();
    assert!(
        matches!(error, ChainError::GenesisMismatch { .. }),
        "{error:?}"
    );
    assert!(post_urls(&log).is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}
