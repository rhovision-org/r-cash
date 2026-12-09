//! Disposable-node qualification for Rholo D-1 deploy signing.
//!
//! Both tests are `#[ignore]` and only run when explicitly requested:
//!
//! ```text
//! RCASH_D1_NODE_URL=http://127.0.0.1:40403 \
//! RCASH_D1_GENESIS=<64 hex> \
//! RCASH_D1_KEY=<funded 32-byte hex secret> \
//! RCASH_D1_SHARD_ID=/testnet \
//! RCASH_D1_NODE_DIGEST=<binary sha256> \
//! RCASH_D1_SDK_COMMIT=$(git rev-parse HEAD) \
//! cargo test -p rcash-sdk --test d1_node -- --ignored --nocapture --test-threads=1
//! ```
//!
//! The public Testnet is deliberately not used. Test A proves a correct-genesis HTTP
//! deploy is admitted and reaches inclusion-block finality. Test B proves the same shard
//! name under another genesis is refused and never processed. Each writes a record under
//! `target/d1-qualification/` for downstream pinning.

use std::path::PathBuf;

use rcash_chain::deploy::DeployOptions;
use rcash_chain::node::NodeClient;
use rcash_chain::{ChainError, ChainIdentity, DeployDomain, GenesisHash, KeyPair};
use rcash_sdk::Client;

fn required(name: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| {
        panic!("{name} is required; see the module documentation in tests/d1_node.rs")
    })
}

fn node_url() -> String {
    required("RCASH_D1_NODE_URL")
}

fn genesis() -> GenesisHash {
    GenesisHash::parse_hex(&required("RCASH_D1_GENESIS")).expect("RCASH_D1_GENESIS is 32 bytes")
}

fn shard() -> String {
    std::env::var("RCASH_D1_SHARD_ID").unwrap_or_else(|_| "/testnet".to_string())
}

fn identity() -> ChainIdentity {
    ChainIdentity::new(
        std::env::var("RCASH_D1_NETWORK_ID").ok(),
        shard(),
        genesis(),
    )
    .expect("identity")
}

fn key() -> KeyPair {
    KeyPair::from_secret_hex(&required("RCASH_D1_KEY")).expect("RCASH_D1_KEY is a secret scalar")
}

/// The operator-attested binary digest, validated so a typo cannot become "evidence".
fn node_digest() -> String {
    let digest = required("RCASH_D1_NODE_DIGEST");
    assert!(
        digest.len() == 64 && digest.chars().all(|c| c.is_ascii_hexdigit()),
        "RCASH_D1_NODE_DIGEST must be a 64-character hex SHA-256"
    );
    digest
}

/// Record the qualification result where the operator can paste it into the issue.
fn record(value: &serde_json::Value) {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let dir = root.join("target").join("d1-qualification");
    std::fs::create_dir_all(&dir).expect("record dir");
    let name = value["result"].as_str().unwrap_or("record");
    let path = dir.join(format!("record-{name}.json"));
    std::fs::write(&path, serde_json::to_string_pretty(value).unwrap()).expect("write record");
    println!("qualification record: {}", path.display());
    println!("{value:#}");
}

#[tokio::test]
#[ignore = "requires a disposable D-1 node, a funded key and RCASH_D1_* env"]
async fn a_correct_genesis_deploy_is_admitted_and_finalized() {
    let identity = identity();
    let client = Client::new(node_url(), key())
        .expect("client")
        .with_network_identity(identity.clone());

    // The node must agree with the pin before anything is signed.
    let shards = client.node().shards().await.expect("GET /api/v1/shards");
    let advertised = shards
        .genesis_for(&node_url(), &identity.shard_id)
        .expect("the node serves the pinned shard's genesis");
    assert_eq!(advertised, identity.genesis_hash);

    let outcome = client.deploy_term("Nil").await.expect("deploy admitted");
    assert!(outcome.is_success(), "{:?}", outcome.status);
    assert!(outcome.finalized, "the inclusion block must be final");
    let inclusion = outcome.inclusion.as_ref().expect("a verified inclusion");
    assert!(!inclusion.block_hash.is_empty());
    assert_eq!(
        inclusion.block_hash,
        outcome.status.block().expect("status block").block_hash
    );
    let version = client
        .node()
        .seed_status()
        .await
        .ok()
        .and_then(|status| {
            status
                .get("version")
                .and_then(|value| value.as_str())
                .map(str::to_string)
        })
        .unwrap_or_else(|| "unknown".to_string());

    record(&serde_json::json!({
        "result": "accepted",
        "sdk_commit": required("RCASH_D1_SDK_COMMIT"),
        "node_digest": node_digest(),
        "node_commit": rcash_chain::NODE_COMMIT,
        "node_version": version,
        "network_id": identity.network_id,
        "shard_id": identity.shard_id,
        "genesis_hash": inclusion.genesis_hash.map(|genesis| genesis.to_hex()),
        "scheme": "domainV1",
        "deploy_id": outcome.deploy_id,
        "block_hash": inclusion.block_hash,
        "block_number": inclusion.block_number,
        "finalized": outcome.finalized,
    }));
}

#[tokio::test]
#[ignore = "requires a disposable D-1 node, a funded key and RCASH_D1_* env"]
async fn the_same_shard_under_another_genesis_is_refused() {
    let identity = identity();
    let options = rcash_chain::node::pool::PoolOptions {
        shard_id: identity.shard_id.clone(),
        ..Default::default()
    };
    let node = NodeClient::new_with_options(node_url(), options).expect("node URL");
    let plan = node
        .plan_write_checked(1, None)
        .await
        .expect("plan a D-1 write");
    let advertised = plan.genesis_hash.expect("the plan discovered a genesis");
    assert_eq!(advertised, identity.genesis_hash);

    let mut wrong = *identity.genesis_hash.as_bytes();
    wrong[31] ^= 0xff;
    let wrong = GenesisHash::from_bytes(wrong);

    let data = DeployOptions::new("Nil")
        .timestamp(rcash_chain::deploy::now_millis())
        .phlo(1_000_000, plan.phlo_price)
        .valid_after_block_number(plan.anchor)
        .shard_id(identity.shard_id.clone())
        .build()
        .expect("deploy data");
    let signed = key()
        .sign_deploy(
            data,
            &DeployDomain::Chain {
                genesis_hash: wrong,
            },
        )
        .expect("sign for the wrong genesis");
    let body = serde_json::to_string(&signed.request_body()).unwrap();

    let refusal = node
        .deploy_body_on(&plan.base, &body, &signed.deploy_id, 3)
        .await
        .expect_err("the node must refuse a wrong-genesis deploy");

    // Give admission no second chance: the deploy must not become processed. Transport
    // errors are acceptable evidence (the node never pooled it).
    let status = node.deploy_status(&signed.deploy_id).await;
    assert!(
        status.is_err() || !status.as_ref().unwrap().is_processed(),
        "a refused deploy must not be processed: {status:?}"
    );

    record(&serde_json::json!({
        "result": "refused",
        "sdk_commit": required("RCASH_D1_SDK_COMMIT"),
        "node_digest": node_digest(),
        "node_commit": rcash_chain::NODE_COMMIT,
        "network_id": identity.network_id,
        "shard_id": identity.shard_id,
        "expected_genesis": identity.genesis_hash.to_hex(),
        "wrong_genesis": wrong.to_hex(),
        "deploy_id": signed.deploy_id,
        "refusal": match &refusal {
            ChainError::SigningDomainRefused { status, body } => serde_json::json!({
                "class": "signingDomainRefused", "status": status, "body": body
            }),
            other => serde_json::json!({
                "class": "other", "error": other.to_string()
            }),
        },
    }));
}
