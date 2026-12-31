//! Real-node D-1 compatibility matrix. Explicitly ignored outside the isolated CI lane.
use rcash_chain::deploy::DeployOptions;
use rcash_chain::node::NodeClient;
use rcash_chain::{ChainError, ChainIdentity, DeployDomain, GenesisHash, KeyPair};
use rcash_sdk::Client;

fn required(name: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| panic!("{name} is required for isolated D-1 matrix"))
}

fn identity() -> ChainIdentity {
    ChainIdentity::new(
        None,
        "/root",
        GenesisHash::parse_hex(&required("RCASH_D1_GENESIS")).expect("32 byte genesis"),
    )
    .expect("chain identity")
}

#[tokio::test]
#[ignore = "requires the source-pinned, network-isolated synthetic D-1 node"]
async fn legacy_and_wrong_genesis_refused_correct_genesis_finalized() {
    let url = required("RCASH_D1_NODE_URL");
    assert_eq!(url, "http://127.0.0.1:40403", "loopback fixture only");
    let identity = identity();
    let key = KeyPair::from_secret_hex(&required("RCASH_D1_KEY")).expect("synthetic key");
    let options = rcash_chain::node::pool::PoolOptions {
        shard_id: identity.shard_id.clone(),
        ..Default::default()
    };
    let node = NodeClient::new_with_options(url.as_str(), options).expect("node");
    let plan = node
        .plan_write_checked(1, Some(&identity))
        .await
        .expect("live genesis and anchor agree");
    assert_eq!(plan.base, url);
    assert_eq!(plan.genesis_hash, Some(identity.genesis_hash));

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
    let negative = [
        ("legacy-protobuf", key.sign_deploy_legacy(data.clone())),
        (
            "wrong-genesis",
            key.sign_deploy(
                data,
                &DeployDomain::Chain {
                    genesis_hash: wrong,
                },
            ),
        ),
    ];
    for (label, signed) in negative {
        let signed = signed.expect("sign negative control");
        let body = serde_json::to_string(&signed.request_body()).expect("wire body");
        let refusal = node
            .deploy_body_on(&plan.base, &body, &signed.deploy_id, 3)
            .await
            .expect_err("invalid signature must be refused by admission");
        // Older SDK classification recognizes 'genesis' or 'signing domain'; the node
        // may instead return the literal 'Deploy signature is invalid'. Require that
        // actual admission reason, never accept transport or unrelated failures.
        let message = match &refusal {
            ChainError::DeployRejected(body) | ChainError::SigningDomainRefused { body, .. } => {
                body
            }
            other => panic!("{label}: unrelated refusal {other}"),
        };
        assert!(
            message
                .to_ascii_lowercase()
                .contains("deploy signature is invalid"),
            "{label}: wrong admission reason: {message}"
        );
        let status = node.deploy_status(&signed.deploy_id).await;
        assert!(!status.as_ref().is_ok_and(|s| s.is_processed()));
        println!(
            "{label} refused: deploy_id={} reason={message}",
            signed.deploy_id
        );
    }

    let wrong_identity = ChainIdentity::new(None, "/root", wrong).expect("wrong identity");
    assert!(matches!(
        node.plan_write_checked(1, Some(&wrong_identity)).await,
        Err(ChainError::GenesisMismatch { .. })
    ));
    println!("wrong identity failed checked planning before any submission");

    let client = Client::new(url.as_str(), key)
        .expect("client")
        .with_network_identity(identity.clone());
    let outcome = client.deploy_term("Nil").await.expect("D-1 admission");
    assert!(outcome.is_success(), "{:?}", outcome.status);
    assert!(outcome.finalized);
    assert!(outcome.result().is_some());
    let inclusion = outcome.inclusion.expect("verified inclusion");
    assert!(!inclusion.errored);
    assert_eq!(inclusion.shard_id, identity.shard_id);
    assert_eq!(inclusion.genesis_hash, Some(identity.genesis_hash));
    assert_eq!(
        inclusion.block_hash,
        outcome.status.block().expect("status block").block_hash
    );
    println!(
        "{}",
        serde_json::json!({
            "result": "correct-D1-finalized",
            "node_source": required("RCASH_D1_NODE_COMMIT"),
            "node_digest": required("RCASH_D1_NODE_DIGEST"),
            "sdk_source": required("RCASH_D1_SDK_COMMIT"),
            "genesis_hash": identity.genesis_hash.to_hex(),
            "shard_id": identity.shard_id,
            "deploy_id": outcome.deploy_id,
            "block_hash": inclusion.block_hash,
            "block_number": inclusion.block_number,
            "finalized": true
        })
    );
}
