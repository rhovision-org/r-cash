//! WASM facade for the browser: wallet, encrypted keystore and the SDK operations.
//!
//! The private key lives only in this module. The UI receives the keystore JSON (for
//! IndexedDB), addresses, and operation results — never a secret except the claim secret,
//! which is bearer authority the sender must see to share.

mod keystore;

use rcash_chain::address::eth_address_from_public_key;
use rcash_chain::deploy::DeployOptions;
use rcash_chain::rho_expr::RhoValue;
use rcash_chain::{ChainError, ChainIdentity, DeployDomain, GenesisHash, KeyPair, SigningPolicy};
use rcash_core::manifest::Manifest;
use rcash_core::Amount;
use rcash_sdk::Client;
use wasm_bindgen::prelude::*;

/// The crate version.
#[wasm_bindgen]
pub fn version() -> String {
    env!("CARGO_PKG_VERSION").to_string()
}

/// The canonical `rcash:claim:v1` hash over the caller-supplied operation id,
/// asset, display amount and 32-byte secret (hex in, hex out). Binds the claim
/// to `[opId, assetId, amount, secretHex]`, matching `TransferContract@"claim"`.
#[wasm_bindgen]
pub fn claim_hash(
    op_id: &str,
    asset: &str,
    amount: &str,
    secret_hex: &str,
) -> Result<String, JsValue> {
    let amount = parse_amount(amount)?;
    rcash_chain::claim::claim_hash(op_id, asset, amount, secret_hex).map_err(js_err)
}

#[wasm_bindgen]
pub fn node_commit() -> String {
    "841cb842876369deaa63e3b3e26c20d60e6c74c6".to_string()
}

/// A fixed genesis for the browser parity fixture. It is a test vector, not a network.
const PARITY_GENESIS: &str = "abababababababababababababababababababababababababababababababab";

fn parity_data(term: &str) -> Result<rcash_chain::deploy::DeployData, JsValue> {
    DeployOptions::new(term)
        .timestamp(1_700_000_000_000)
        .phlo(1_000_000, 1)
        .valid_after_block_number(12_345)
        .shard_id("/root")
        .build()
        .map_err(js_err)
}

fn parity_json(key: &KeyPair, signed: &rcash_chain::SignedDeploy) -> Result<String, JsValue> {
    let address = key.rev_address().map_err(js_err)?;
    Ok(format!(
        r#"{{"scheme":"{}","genesisHash":"{}","deployer":"{}","signature":"{}","deployId":"{}","address":"{}"}}"#,
        signed.scheme.as_str(),
        signed
            .domain
            .and_then(|domain| domain.genesis_hash())
            .map(|genesis| genesis.to_hex())
            .unwrap_or_default(),
        signed.deployer_hex,
        signed.signature_hex,
        signed.deploy_id,
        address
    ))
}

/// Sign the browser parity fixture under the D-1 genesis domain (test-only).
#[wasm_bindgen]
pub fn parity_sign(secret_hex: &str, term: &str) -> Result<String, JsValue> {
    let key = KeyPair::from_secret_hex(secret_hex).map_err(js_err)?;
    let domain = DeployDomain::Chain {
        genesis_hash: GenesisHash::parse_hex(PARITY_GENESIS).map_err(js_err)?,
    };
    let signed = key
        .sign_deploy(parity_data(term)?, &domain)
        .map_err(js_err)?;
    parity_json(&key, &signed)
}

/// Sign the historical protobuf-only parity fixture (test-only).
#[wasm_bindgen]
pub fn parity_sign_legacy(secret_hex: &str, term: &str) -> Result<String, JsValue> {
    let key = KeyPair::from_secret_hex(secret_hex).map_err(js_err)?;
    let signed = key.sign_deploy_legacy(parity_data(term)?).map_err(js_err)?;
    parity_json(&key, &signed)
}

/// A connected wallet and SDK client.
#[wasm_bindgen]
pub struct Rcash {
    node: String,
    nodes: Vec<String>,
    hostlist: bool,
    shard_id: String,
    network_id: Option<String>,
    /// A typed genesis pin. A malformed pin cannot be stored, so it can never silently
    /// downgrade to D-1 discovery.
    genesis_hash: Option<GenesisHash>,
    legacy_signing: bool,
    phlo_limit: i64,
    phlo_price: i64,
    manifest: Option<Manifest>,
    v4_manifest: Option<rcash_core::manifest::V4Manifest>,
    client: Option<Client>,
}

#[wasm_bindgen]
impl Rcash {
    /// Create a client for `node` and a deployment manifest (JSON).
    #[wasm_bindgen(constructor)]
    pub fn new(node: &str, manifest_json: &str) -> Result<Rcash, JsValue> {
        let (manifest, v4_manifest) = if manifest_json.contains("\"root_uri\"") {
            (
                None,
                Some(rcash_core::manifest::V4Manifest::from_json(manifest_json).map_err(js_err)?),
            )
        } else {
            (
                Some(Manifest::from_json(manifest_json).map_err(js_err)?),
                None,
            )
        };
        Ok(Self {
            node: node.to_string(),
            nodes: Vec::new(),
            hostlist: true,
            shard_id: "/root".to_string(),
            network_id: None,
            genesis_hash: None,
            legacy_signing: false,
            phlo_limit: 1_000_000,
            phlo_price: 1,
            manifest,
            v4_manifest,
            client: None,
        })
    }

    /// Generate a key, unlock it, and return the encrypted keystore JSON.
    pub fn create_wallet(&mut self, password: &str) -> Result<String, JsValue> {
        let key = KeyPair::generate().map_err(js_err)?;
        let eth = eth_address_from_public_key(key.public_bytes()).map_err(js_err)?;
        let document = keystore::encrypt(key.secret_bytes(), &eth, password)
            .map_err(|e| JsValue::from_str(&e))?;
        self.client = Some(self.build_client(key));
        Ok(document)
    }

    /// Decrypt a keystore and unlock the wallet. Returns the REV address.
    pub fn unlock(&mut self, document: &str, password: &str) -> Result<String, JsValue> {
        let secret = keystore::decrypt(document, password).map_err(|e| JsValue::from_str(&e))?;
        let key = KeyPair::from_secret_bytes(&secret).map_err(js_err)?;
        let address = key.rev_address().map_err(js_err)?;
        self.client = Some(self.build_client(key));
        Ok(address)
    }

    /// Drop the key from memory.
    pub fn lock(&mut self) {
        self.client = None;
    }

    pub fn is_unlocked(&self) -> bool {
        self.client.is_some()
    }

    /// The unlocked wallet's public key, for receive.
    pub fn public_key(&self) -> Option<String> {
        self.client
            .as_ref()
            .and_then(|client| client.key().map(|key| key.public_hex()))
    }

    /// The unlocked wallet's REV address.
    pub fn address(&self) -> Option<String> {
        self.client
            .as_ref()
            .and_then(|client| client.address().ok())
    }

    /// Encrypt the current key with a (possibly new) password.
    pub fn export_keystore(&self, password: &str) -> Result<String, JsValue> {
        let client = self.client().map_err(js_err)?;
        let key = client
            .key()
            .ok_or_else(|| JsValue::from_str("wallet is locked"))?;
        let eth = eth_address_from_public_key(key.public_bytes()).map_err(js_err)?;
        keystore::encrypt(key.secret_bytes(), &eth, password).map_err(|e| JsValue::from_str(&e))
    }

    /// The current finalized tip height.
    pub async fn height(&self) -> Result<String, JsValue> {
        let height = self.reader().height().await.map_err(js_err)?;
        to_json(serde_json::json!({"height": height}))
    }

    /// Node status.
    pub async fn status(&self) -> Result<String, JsValue> {
        let client = self.reader();
        let status = client.node().status().await.map_err(js_err)?;
        to_json(status)
    }

    /// Native REV balance of an address, in base units.
    pub async fn rev_balance(&self, address: &str) -> Result<String, JsValue> {
        let client = self.reader();
        let balance = client.native_rev_balance(address).await.map_err(js_err)?;
        to_json(serde_json::json!({
            "baseUnits": balance,
            "rev": Amount::raw(balance).to_decimal(),
        }))
    }

    /// Request devnet REV.
    pub async fn faucet(&self, address: &str) -> Result<String, JsValue> {
        let client = self.reader();
        let response = client.node().faucet(address).await.map_err(js_err)?;
        to_json(response)
    }

    /// Account balances for comma-separated assets, in one signed deploy.
    pub async fn balances(&self, assets_csv: &str) -> Result<String, JsValue> {
        let assets: Vec<&str> = assets_csv
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();
        let client = self.client().map_err(js_err)?;
        let balances = client.balances(&assets).await.map_err(js_err)?;
        let amounts: serde_json::Map<String, serde_json::Value> = balances
            .amounts
            .iter()
            .map(|(asset, amount)| {
                (
                    asset.clone(),
                    serde_json::json!({
                        "decimal": amount.to_decimal(),
                        "baseUnits": amount.value(),
                    }),
                )
            })
            .collect();
        to_json(serde_json::json!({
            "ownerId": balances.owner_id,
            "amounts": amounts,
        }))
    }

    /// Fund the Account with REV from the native vault.
    pub async fn deposit_rev(&self, amount: &str) -> Result<String, JsValue> {
        let amount = parse_amount(amount)?;
        let client = self.client().map_err(js_err)?;
        let balance = client.deposit_rev(amount).await.map_err(js_err)?;
        to_json(serde_json::json!({
            "balance": balance.to_decimal(),
            "baseUnits": balance.value(),
        }))
    }

    /// A signed oracle read (accurate freshness).
    pub async fn oracle_price(&self, currency: &str) -> Result<String, JsValue> {
        let client = self.client().map_err(js_err)?;
        let feed = client.oracle_price_signed(currency).await.map_err(js_err)?;
        to_json(serde_json::json!({
            "price": feed.price,
            "height": feed.height,
            "fresh": feed.fresh,
            "reason": feed.reason,
        }))
    }

    /// A signed cross-rate read.
    pub async fn oracle_pair(&self, base: &str, quote: &str) -> Result<String, JsValue> {
        let client = self.client().map_err(js_err)?;
        let rate = client
            .oracle_pair_signed(base, quote)
            .await
            .map_err(js_err)?;
        to_json(serde_json::json!({
            "rate": rate.rate,
            "fresh": rate.fresh,
            "reason": rate.reason,
        }))
    }

    /// A signed pool quote.
    pub async fn pool_quote(&self, asset_in: &str, amount: &str) -> Result<String, JsValue> {
        let amount = parse_amount(amount)?;
        let client = self.client().map_err(js_err)?;
        let quote = client
            .pool_quote_signed(asset_in, amount)
            .await
            .map_err(js_err)?;
        to_json(serde_json::json!({
            "amountOut": quote.amount_out,
            "fee": quote.fee,
            "rate": quote.rate,
            "maxIn": quote.max_in,
        }))
    }

    /// Signed quote of the KES side matching an NGN deposit.
    pub async fn pool_quote_add(&self, base: &str) -> Result<String, JsValue> {
        let base = parse_amount(base)?;
        let client = self.client().map_err(js_err)?;
        let quote = client.pool_quote_add_signed(base).await.map_err(js_err)?;
        to_json(serde_json::json!({
            "base": quote.base,
            "quote": quote.quote,
        }))
    }

    /// Signed pool reserves.
    pub async fn pool_reserves(&self) -> Result<String, JsValue> {
        let client = self.client().map_err(js_err)?;
        let reserves = client.pool_reserves_signed().await.map_err(js_err)?;
        to_json(serde_json::json!({
            "reserveBase": reserves.base,
            "reserveQuote": reserves.quote,
            "totalShares": reserves.total_shares,
            "rate": reserves.rate,
            "fresh": reserves.fresh,
            "paused": reserves.paused,
        }))
    }

    pub async fn convert(
        &self,
        from: &str,
        to: &str,
        amount: &str,
        min_out: &str,
    ) -> Result<String, JsValue> {
        let amount = parse_amount(amount)?;
        let min_out = parse_amount(min_out)?;
        let client = self.client().map_err(js_err)?;
        let result = client
            .convert(from, to, amount, min_out)
            .await
            .map_err(js_err)?;
        to_json(serde_json::json!({
            "amountOut": result.amount_out,
            "fee": result.fee,
        }))
    }

    pub async fn add_liquidity(
        &self,
        base: &str,
        quote: &str,
        min_shares: &str,
    ) -> Result<String, JsValue> {
        let base = parse_amount(base)?;
        let quote = parse_amount(quote)?;
        let min_shares = parse_amount(min_shares)?;
        let client = self.client().map_err(js_err)?;
        let shares = client
            .add_liquidity(base, quote, min_shares)
            .await
            .map_err(js_err)?;
        to_json(serde_json::json!({ "shares": shares }))
    }

    pub async fn remove_liquidity(
        &self,
        shares: &str,
        min_base: &str,
        min_quote: &str,
    ) -> Result<String, JsValue> {
        let shares = parse_amount(shares)?;
        let min_base = parse_amount(min_base)?;
        let min_quote = parse_amount(min_quote)?;
        let client = self.client().map_err(js_err)?;
        let burned = client
            .remove_liquidity(shares, min_base, min_quote)
            .await
            .map_err(js_err)?;
        to_json(serde_json::json!({ "shares": burned }))
    }

    /// Send a claimable transfer; returns the transfer id, secret and claim fragment.
    pub async fn send_transfer(
        &self,
        source: &str,
        dest: &str,
        amount: &str,
        min_dest: &str,
        expiry_blocks: i64,
    ) -> Result<String, JsValue> {
        let amount = parse_amount(amount)?;
        let min_dest = parse_amount(min_dest)?;
        let client = self.client().map_err(js_err)?;
        let secret = rcash_chain::claim::generate_secret_hex().map_err(js_err)?;
        // Legacy v0.4 `AccountBody` path: its TransferBook still verifies the
        // raw secret digest, which the campaign did not canonicalise.
        let hash = rcash_chain::claim::legacy_secret_digest(&secret).map_err(js_err)?;
        let tip = client.node().latest_block_number().await.map_err(js_err)?;
        let expiry = tip + expiry_blocks;
        let transfer_id = client
            .send_transfer(source, dest, amount, min_dest, &hash, expiry)
            .await
            .map_err(js_err)?;
        to_json(serde_json::json!({
            "transferId": transfer_id,
            "claimSecret": secret,
            "claimHash": hash,
            "expiryHeight": expiry,
            "claimFragment": format!("#/claim/{transfer_id}/{secret}"),
        }))
    }

    pub async fn claim_transfer(
        &self,
        id: i64,
        dest: &str,
        secret: &str,
    ) -> Result<String, JsValue> {
        let client = self.client().map_err(js_err)?;
        let amount = client
            .claim_transfer(id, dest, secret)
            .await
            .map_err(js_err)?;
        to_json(serde_json::json!({
            "claimed": amount.to_decimal(),
            "baseUnits": amount.value(),
        }))
    }

    pub async fn refund_transfer(&self, id: i64, dest: &str) -> Result<String, JsValue> {
        let client = self.client().map_err(js_err)?;
        let amount = client.refund_transfer(id, dest).await.map_err(js_err)?;
        to_json(serde_json::json!({
            "refunded": amount.to_decimal(),
            "baseUnits": amount.value(),
        }))
    }

    pub async fn transfer_info(&self, id: i64) -> Result<String, JsValue> {
        let client = self.reader();
        let info = client.transfer_info(id).await.map_err(js_err)?;
        to_json(serde_json::json!({
            "sender": info.sender,
            "source": info.source,
            "dest": info.dest,
            "amount": info.amount,
            "claimHash": info.claim_hash_hex,
            "expiry": info.expiry,
            "status": info.status,
        }))
    }

    pub async fn transfer_next_id(&self) -> Result<String, JsValue> {
        let client = self.reader();
        let next = client.transfer_next_id().await.map_err(js_err)?;
        to_json(serde_json::json!({ "nextId": next }))
    }
    // ---- v0.4 surface -------------------------------------------------------

    /// A listed currency's stablecoin and vault URIs.
    pub async fn v4_currency(&self, code: &str) -> Result<String, JsValue> {
        let c = self.reader().v4_currency(code).await.map_err(js_err)?;
        to_json(serde_json::json!({
            "code": c.code, "kind": c.kind,
            "stablecoinUri": c.stablecoin_uri,
            "vaultUri": c.vault_uri, "paramsHash": c.params_hash, "status": c.status,
            "assetUri": c.asset_uri, "decimals": c.decimals,
            "chain": c.chain, "custodian": c.custodian,
        }))
    }

    /// The market record for a direct pair.
    pub async fn v4_market(&self, base: &str, quote: &str) -> Result<String, JsValue> {
        let m = self.reader().v4_market(base, quote).await.map_err(js_err)?;
        match m {
            Some(m) => to_json(serde_json::json!({
                "marketId": m.market_id, "base": m.base, "quote": m.quote,
                "version": m.version, "termsHash": m.terms_hash, "status": m.status,
            })),
            None => to_json(serde_json::Value::Null),
        }
    }

    /// A market's pool and seed-lock URIs.
    pub async fn v4_slot(&self, market: &str) -> Result<String, JsValue> {
        let s = self.reader().v4_slot(market).await.map_err(js_err)?;
        to_json(serde_json::json!({"pool": s.pool_uri, "lock": s.lock_uri}))
    }

    /// A pool's reserves.
    pub async fn v4_reserves(&self, pool: &str) -> Result<String, JsValue> {
        let r = self.reader().v4_reserves(pool).await.map_err(js_err)?;
        to_json(serde_json::json!({
            "base": r.base, "quote": r.quote,
            "totalShares": r.total_shares, "seeded": r.seeded,
        }))
    }

    /// A pool quote for a direction and input amount.
    pub async fn v4_quote(
        &self,
        pool: &str,
        direction: &str,
        amount: &str,
    ) -> Result<String, JsValue> {
        // A v4 quote is a signed read: it needs a block context for oracle freshness.
        let q = self
            .client()
            .map_err(js_err)?
            .v4_quote(pool, direction, parse_amount(amount)?)
            .await
            .map_err(js_err)?;
        to_json(serde_json::json!({
            "amountOut": q.amount_out, "fee": q.fee, "rate": q.rate,
        }))
    }

    /// The seed lock's state.
    pub async fn v4_lock_info(&self, lock: &str) -> Result<String, JsValue> {
        let l = self.reader().v4_lock_info(lock).await.map_err(js_err)?;
        to_json(serde_json::json!({
            "funded": l.funded, "released": l.released, "cancelled": l.cancelled,
            "untilHeight": l.until_height, "shares": l.shares,
        }))
    }

    /// A stablecoin's total supply.
    pub async fn v4_supply(&self, stablecoin: &str) -> Result<String, JsValue> {
        let supply = self.reader().v4_supply(stablecoin).await.map_err(js_err)?;
        to_json(serde_json::json!({"supply": supply}))
    }

    /// A transfer's public record.
    pub async fn v4_transfer_info(&self, transfer: &str) -> Result<String, JsValue> {
        let t = self.reader().v4_transfer(transfer).await.map_err(js_err)?;
        to_json(serde_json::json!({
            "sender": t.sender, "asset": t.asset, "amount": t.amount,
            "expiry": t.expiry, "status": t.status,
        }))
    }

    /// The unlocked account's balance of one asset.
    pub async fn v4_balance(&self, asset: &str) -> Result<String, JsValue> {
        let balance = self
            .client()
            .map_err(js_err)?
            .v4_balance(asset)
            .await
            .map_err(js_err)?;
        to_json(serde_json::json!({"asset": asset, "baseUnits": balance}))
    }

    /// Fund the account with REV.
    pub async fn v4_fund_rev(&self, amount: &str) -> Result<String, JsValue> {
        let balance = self
            .client()
            .map_err(js_err)?
            .v4_fund_rev(parse_amount(amount)?)
            .await
            .map_err(js_err)?;
        to_json(serde_json::json!({"asset": "REV", "baseUnits": balance}))
    }

    /// Send a claimable transfer to a recipient public key.
    pub async fn v4_send_transfer(
        &self,
        to_pub: &str,
        asset: &str,
        amount: &str,
        secret_hash: &str,
        expiry: i64,
        memo: &str,
        op_id: &str,
        stipend: &str,
    ) -> Result<String, JsValue> {
        let sent = self
            .client()
            .map_err(js_err)?
            .v4_send_transfer(
                to_pub,
                asset,
                parse_amount(amount)?,
                secret_hash,
                expiry,
                memo,
                op_id,
                parse_amount(stipend)?,
            )
            .await
            .map_err(js_err)?;
        to_json(serde_json::json!({"id": sent.id, "transfer": sent.uri}))
    }

    /// Claim a transfer with its secret.
    pub async fn v4_claim_transfer(&self, transfer: &str, secret: &str) -> Result<String, JsValue> {
        let balance = self
            .client()
            .map_err(js_err)?
            .v4_claim_transfer(transfer, secret)
            .await
            .map_err(js_err)?;
        to_json(serde_json::json!({"transfer": transfer, "baseUnits": balance}))
    }

    /// Refund an expired transfer.
    pub async fn v4_refund_transfer(&self, transfer: &str) -> Result<String, JsValue> {
        let balance = self
            .client()
            .map_err(js_err)?
            .v4_refund_transfer(transfer)
            .await
            .map_err(js_err)?;
        to_json(serde_json::json!({"transfer": transfer, "baseUnits": balance}))
    }

    /// Swap through a pool, depositing the output into the account.
    pub async fn v4_swap(
        &self,
        pool: &str,
        direction: &str,
        asset_in: &str,
        asset_out: &str,
        amount: &str,
        min_out: &str,
    ) -> Result<String, JsValue> {
        let out = self
            .client()
            .map_err(js_err)?
            .v4_swap(
                pool,
                direction,
                asset_in,
                asset_out,
                parse_amount(amount)?,
                parse_amount(min_out)?,
            )
            .await
            .map_err(js_err)?;
        to_json(serde_json::json!({"pool": pool, "amountOut": out}))
    }

    /// Add both sides of a market and lock the seed LP.
    pub async fn v4_add_liquidity(
        &self,
        pool: &str,
        lock: &str,
        base: &str,
        quote: &str,
        base_amount: &str,
        quote_amount: &str,
        until_height: i64,
        min_shares: &str,
    ) -> Result<String, JsValue> {
        let shares = self
            .client()
            .map_err(js_err)?
            .v4_add_liquidity(
                pool,
                lock,
                base,
                quote,
                parse_amount(base_amount)?,
                parse_amount(quote_amount)?,
                until_height,
                parse_amount(min_shares)?,
            )
            .await
            .map_err(js_err)?;
        to_json(serde_json::json!({"shares": shares}))
    }

    /// Release the seed LP and remove it into the account.
    pub async fn v4_release_lp(
        &self,
        lock: &str,
        pool: &str,
        base: &str,
        quote: &str,
        min_base: &str,
        min_quote: &str,
    ) -> Result<String, JsValue> {
        let shares = self
            .client()
            .map_err(js_err)?
            .v4_release_lp(
                lock,
                pool,
                base,
                quote,
                parse_amount(min_base)?,
                parse_amount(min_quote)?,
            )
            .await
            .map_err(js_err)?;
        to_json(serde_json::json!({"lock": lock, "shares": shares}))
    }

    /// Mint a stablecoin against REV into the account.
    pub async fn v4_vault_mint(
        &self,
        vault: &str,
        currency: &str,
        collateral: &str,
        mint: &str,
    ) -> Result<String, JsValue> {
        let debt = self
            .client()
            .map_err(js_err)?
            .v4_vault_mint(
                vault,
                currency,
                parse_amount(collateral)?,
                parse_amount(mint)?,
            )
            .await
            .map_err(js_err)?;
        to_json(serde_json::json!({"vault": vault, "debt": debt}))
    }

    /// Repay vault debt.
    pub async fn v4_vault_repay(
        &self,
        vault: &str,
        currency: &str,
        amount: &str,
    ) -> Result<String, JsValue> {
        let debt = self
            .client()
            .map_err(js_err)?
            .v4_vault_repay(vault, currency, parse_amount(amount)?)
            .await
            .map_err(js_err)?;
        to_json(serde_json::json!({"vault": vault, "debt": debt}))
    }

    /// Withdraw REV collateral into the account.
    pub async fn v4_vault_withdraw(&self, vault: &str, amount: &str) -> Result<String, JsValue> {
        let withdrawn = self
            .client()
            .map_err(js_err)?
            .v4_vault_withdraw(vault, parse_amount(amount)?)
            .await
            .map_err(js_err)?;
        to_json(serde_json::json!({"vault": vault, "baseUnits": withdrawn}))
    }
}

impl Rcash {
    fn client(&self) -> Result<&Client, ChainError> {
        self.client
            .as_ref()
            .ok_or_else(|| ChainError::BadKey("wallet is locked".into()))
    }

    /// The pooled node client for the current network, endpoints and hostlist setting.
    fn build_node(&self) -> rcash_chain::node::NodeClient {
        use rcash_chain::node::pool::{DiscoveryMode, PoolOptions};
        let options = PoolOptions {
            discovery: if self.hostlist {
                DiscoveryMode::Enabled
            } else {
                DiscoveryMode::Disabled
            },
            shard_id: self.shard_id.clone(),
            explicit_nodes: self.nodes.clone(),
            ..PoolOptions::default()
        };
        rcash_chain::node::NodeClient::new_with_options(self.node.clone(), options)
            .expect("node URL is valid")
    }

    /// Apply the configured signing scheme: explicit legacy, a trusted genesis pin, or
    /// D-1 discovery (the client default).
    fn apply_signing_to(
        client: &mut Client,
        legacy: bool,
        network_id: Option<&str>,
        genesis_hash: Option<GenesisHash>,
        shard_id: &str,
    ) {
        if legacy {
            client.set_legacy_signing();
            return;
        }
        if let Some(hash) = genesis_hash {
            // A genesis pin is verified by `set_genesis` / `set_network_identity` before it
            // is stored, and the shard is validated non-empty, so this cannot fall back to
            // discovery on invalid input.
            let identity =
                ChainIdentity::new(network_id.map(str::to_string), shard_id.to_string(), hash)
                    .expect("invariant: the shard id is validated non-empty");
            client.set_network_identity(identity);
        }
    }

    fn build_client(&self, key: KeyPair) -> Client {
        let mut client = Client::with_node(self.build_node(), Some(key))
            .with_shard(self.shard_id.clone())
            .with_phlo(self.phlo_limit, self.phlo_price);
        Self::apply_signing_to(
            &mut client,
            self.legacy_signing,
            self.network_id.as_deref(),
            self.genesis_hash,
            &self.shard_id,
        );
        if let Some(manifest) = &self.manifest {
            client = client.with_manifest(manifest.clone());
        }
        if let Some(manifest) = &self.v4_manifest {
            client = client.with_v4_manifest(manifest.clone());
        }
        client
    }

    /// A keyless client, for public reads that do not need `deployerId`.
    fn reader(&self) -> Client {
        let mut client = Client::with_node(self.build_node(), None)
            .with_shard(self.shard_id.clone())
            .with_phlo(self.phlo_limit, self.phlo_price);
        Self::apply_signing_to(
            &mut client,
            self.legacy_signing,
            self.network_id.as_deref(),
            self.genesis_hash,
            &self.shard_id,
        );
        if let Some(manifest) = &self.manifest {
            client = client.with_manifest(manifest.clone());
        }
        if let Some(manifest) = &self.v4_manifest {
            client = client.with_v4_manifest(manifest.clone());
        }
        client
    }
}

#[wasm_bindgen]
impl Rcash {
    /// Set the shard and phlo used by signed writes (devnet `/root`, testnet `/testnet`).
    ///
    /// An unlocked client is updated in place so a live session switches shards without
    /// a re-unlock, and the pool drops any hostlist snapshot filtered for the old shard.
    pub fn set_network(
        &mut self,
        shard_id: String,
        phlo_limit: i64,
        phlo_price: i64,
    ) -> Result<(), JsValue> {
        self.configure_network(shard_id, phlo_limit, phlo_price)
            .map_err(js_err)
    }

    fn configure_network(
        &mut self,
        shard_id: String,
        phlo_limit: i64,
        phlo_price: i64,
    ) -> Result<(), String> {
        if shard_id.is_empty() {
            return Err("shard id is empty".into());
        }
        if self.genesis_hash.is_some() && self.shard_id != shard_id {
            // A genesis pin belongs to one shard; switching drops it and returns to
            // D-1 discovery. Network pins are re-applied with set_network_identity.
            self.genesis_hash = None;
            self.network_id = None;
        }
        self.shard_id = shard_id;
        self.phlo_limit = phlo_limit;
        self.phlo_price = phlo_price;
        let legacy = self.legacy_signing;
        let network = self.network_id.clone();
        let genesis = self.genesis_hash;
        let shard = self.shard_id.clone();
        if let Some(client) = &mut self.client {
            client.set_network(shard.clone(), phlo_limit, phlo_price);
            Self::apply_signing_to(client, legacy, network.as_deref(), genesis, &shard);
        }
        Ok(())
    }

    /// Set the trusted shard, network and genesis (D-1) in one call.
    #[wasm_bindgen(js_name = setNetworkIdentity)]
    pub fn set_network_identity(
        &mut self,
        shard_id: String,
        network_id: String,
        genesis_hash: String,
        phlo_limit: i64,
        phlo_price: i64,
    ) -> Result<(), JsValue> {
        self.pin_network_identity(shard_id, network_id, &genesis_hash, phlo_limit, phlo_price)
            .map_err(js_err)
    }

    /// Validate and apply a trusted shard/network/genesis pin. Returns a plain error so it
    /// is testable on the host, where `JsValue` cannot be constructed.
    fn pin_network_identity(
        &mut self,
        shard_id: String,
        network_id: String,
        genesis_hash: &str,
        phlo_limit: i64,
        phlo_price: i64,
    ) -> Result<(), String> {
        let hash = GenesisHash::parse_hex(genesis_hash).map_err(|error| error.to_string())?;
        let identity = ChainIdentity::new(
            Some(network_id).filter(|id| !id.is_empty()),
            shard_id.clone(),
            hash,
        )
        .map_err(|error| error.to_string())?;
        // Everything is validated before any state is mutated.
        self.shard_id = shard_id;
        self.network_id = identity.network_id.clone();
        self.genesis_hash = Some(hash);
        self.legacy_signing = false;
        self.phlo_limit = phlo_limit;
        self.phlo_price = phlo_price;
        if let Some(client) = &mut self.client {
            client.set_network(self.shard_id.clone(), phlo_limit, phlo_price);
            client.set_network_identity(identity);
        }
        Ok(())
    }

    /// Validate and apply a genesis pin. A malformed pin is refused before any state
    /// changes, so it can never silently downgrade to D-1 discovery.
    fn pin_genesis(&mut self, genesis_hash: &str) -> Result<(), String> {
        let hash = GenesisHash::parse_hex(genesis_hash).map_err(|error| error.to_string())?;
        self.genesis_hash = Some(hash);
        self.legacy_signing = false;
        if let Some(client) = &mut self.client {
            client
                .set_expected_genesis(&hash.to_hex())
                .map_err(|error| error.to_string())?;
        }
        Ok(())
    }

    /// Pin only the genesis for the current shard (D-1).
    #[wasm_bindgen(js_name = setGenesis)]
    pub fn set_genesis(&mut self, genesis_hash: String) -> Result<(), JsValue> {
        self.pin_genesis(&genesis_hash).map_err(js_err)
    }

    /// Explicitly use the pre-D-1 preimage. Only for a pre-D-1 endpoint.
    #[wasm_bindgen(js_name = setLegacySigning)]
    pub fn set_legacy_signing(&mut self, enabled: bool) {
        self.legacy_signing = enabled;
        let network = self.network_id.clone();
        let genesis = self.genesis_hash;
        let shard = self.shard_id.clone();
        if let Some(client) = &mut self.client {
            if enabled {
                client.set_legacy_signing();
            } else if genesis.is_some() {
                Self::apply_signing_to(client, false, network.as_deref(), genesis, &shard);
            } else {
                client.set_signing_policy(SigningPolicy::DomainV1 { expected: None });
            }
        }
    }

    /// The active signing scheme and pins, as JSON.
    #[wasm_bindgen(js_name = signingDomain)]
    pub fn signing_domain(&self) -> String {
        serde_json::json!({
            "scheme": if self.legacy_signing { "legacyPreD1" } else { "domainV1" },
            "shardId": self.shard_id,
            "networkId": self.network_id,
            "genesisHash": self.genesis_hash.map(|hash| hash.to_hex()),
        })
        .to_string()
    }

    /// Replace the explicit endpoint list. Accepts a JSON array or comma-separated string.
    pub fn set_nodes(&mut self, nodes: &str) -> Result<(), JsValue> {
        let parsed: Vec<String> = if nodes.trim_start().starts_with('[') {
            serde_json::from_str(nodes).map_err(js_err)?
        } else {
            nodes
                .split(',')
                .map(str::trim)
                .filter(|node| !node.is_empty())
                .map(str::to_string)
                .collect()
        };
        for node in &parsed {
            if rcash_chain::node::pool::normalize_base(node).is_none() {
                return Err(JsValue::from_str(&format!("invalid node URL: {node}")));
            }
        }
        self.nodes = parsed;
        if let Some(client) = &self.client {
            client
                .node()
                .set_nodes(self.nodes.clone())
                .map_err(js_err)?;
        }
        Ok(())
    }

    /// Enable or disable hostlist discovery for later operations.
    pub fn set_hostlist(&mut self, enabled: bool) {
        self.hostlist = enabled;
        if let Some(client) = &self.client {
            client.node().set_discovery(if enabled {
                rcash_chain::node::pool::DiscoveryMode::Enabled
            } else {
                rcash_chain::node::pool::DiscoveryMode::Disabled
            });
        }
    }

    /// The endpoints currently known to the pool, as JSON.
    pub fn node_list(&self) -> Result<String, JsValue> {
        let nodes = match &self.client {
            Some(client) => client.node().nodes(),
            None => self.build_node().nodes(),
        };
        serde_json::to_string(&nodes).map_err(js_err)
    }

    /// Force a hostlist refresh and return its report as JSON.
    pub async fn discover_nodes(&self) -> Result<String, JsValue> {
        let report = self.build_node().discover().await.map_err(js_err)?;
        serde_json::to_string(&report).map_err(js_err)
    }

    /// Every listed currency.
    pub async fn v4_currencies(&self) -> Result<String, JsValue> {
        let list = self
            .client()
            .map_err(js_err)?
            .v4_currencies()
            .await
            .map_err(js_err)?;
        let out: Vec<serde_json::Value> = list
            .iter()
            .map(|c| {
                serde_json::json!({
                    "code": c.code, "kind": c.kind,
                    "stablecoinUri": c.stablecoin_uri,
                    "custodyUri": c.custody_uri, "paramsUri": c.params_uri,
                    "vaultUri": c.vault_uri, "liquidationUri": c.liquidation_uri,
                    "savingsUri": c.savings_uri, "psmUri": c.psm_uri,
                    "bufferUri": c.buffer_uri, "paramsHash": c.params_hash,
                    "sponsor": c.sponsor, "status": c.status,
                    "assetUri": c.asset_uri, "decimals": c.decimals,
                    "chain": c.chain, "custodian": c.custodian,
                })
            })
            .collect();
        to_json(serde_json::json!(out))
    }

    /// Every staged or listed market.
    pub async fn v4_markets(&self) -> Result<String, JsValue> {
        let list = self
            .client()
            .map_err(js_err)?
            .v4_markets()
            .await
            .map_err(js_err)?;
        let out: Vec<serde_json::Value> = list
            .iter()
            .map(|m| {
                serde_json::json!({
                    "marketId": m.market_id, "slug": m.slug, "base": m.base,
                    "quote": m.quote, "version": m.version,
                    "termsHash": m.terms_hash, "status": m.status,
                })
            })
            .collect();
        to_json(serde_json::json!(out))
    }

    /// A market's canonical terms record as JSON strings.
    pub async fn v4_terms(&self, terms_hash: &str) -> Result<String, JsValue> {
        let terms = self
            .client()
            .map_err(js_err)?
            .v4_terms(terms_hash)
            .await
            .map_err(js_err)?;
        to_json(serde_json::json!({
            "values": terms.values,
            "terms": terms.terms.iter().map(|(k, v)| (k.clone(), rho_json(v))).collect::<serde_json::Map<String, serde_json::Value>>(),
        }))
    }

    /// The caller's vault position.
    pub async fn v4_vault(&self, vault: &str) -> Result<String, JsValue> {
        let v = self
            .client()
            .map_err(js_err)?
            .v4_vault(vault)
            .await
            .map_err(js_err)?;
        to_json(serde_json::json!({
            "ownerId": v.owner_id, "collateral": v.collateral, "debt": v.debt,
            "storedDebt": v.stored_debt, "accruedInterest": v.accrued_interest,
            "lastHeight": v.last_height, "health": v.health, "fresh": v.fresh,
            "rate": v.rate,
        }))
    }

    /// The issuer's accounting totals.
    pub async fn v4_totals(&self, vault: &str) -> Result<String, JsValue> {
        let t = self
            .client()
            .map_err(js_err)?
            .v4_totals(vault)
            .await
            .map_err(js_err)?;
        to_json(serde_json::json!({
            "totalDebt": t.total_debt, "totalAccruedInterest": t.total_accrued_interest,
            "totalCollateral": t.total_collateral, "badDebt": t.bad_debt,
            "sin": t.sin, "psmDebt": t.psm_debt, "paused": t.paused, "rev": t.rev,
        }))
    }

    /// Savings-pool state.
    pub async fn v4_savings_info(&self, savings: &str) -> Result<String, JsValue> {
        let s = self
            .client()
            .map_err(js_err)?
            .v4_savings_info(savings)
            .await
            .map_err(js_err)?;
        to_json(serde_json::json!({
            "totalShares": s.total_shares, "totalAssets": s.total_assets,
            "shareValueE8": s.share_value_e8, "rev": s.rev,
        }))
    }

    /// The caller's savings position.
    pub async fn v4_savings_position(&self, savings: &str) -> Result<String, JsValue> {
        let p = self
            .client()
            .map_err(js_err)?
            .v4_savings_position(savings)
            .await
            .map_err(js_err)?;
        to_json(serde_json::json!({"shares": p.shares}))
    }

    /// PSM state.
    pub async fn v4_psm_info(&self, psm: &str) -> Result<String, JsValue> {
        let p = self
            .client()
            .map_err(js_err)?
            .v4_psm_info(psm)
            .await
            .map_err(js_err)?;
        to_json(serde_json::json!({
            "stableDebt": p.stable_debt, "feeBps": p.fee_bps,
            "ceiling": p.ceiling, "revBalance": p.rev_balance, "rev": p.rev,
        }))
    }

    /// Surplus-buffer state.
    pub async fn v4_buffer_info(&self, buffer: &str) -> Result<String, JsValue> {
        let b = self
            .client()
            .map_err(js_err)?
            .v4_buffer_info(buffer)
            .await
            .map_err(js_err)?;
        to_json(serde_json::json!({
            "surplus": b.surplus, "sin": b.sin,
            "savingsShareBps": b.savings_share_bps, "rev": b.rev,
        }))
    }

    /// Risk parameters and hashes.
    pub async fn v4_risk_params(&self, params: &str) -> Result<String, JsValue> {
        let r = self
            .client()
            .map_err(js_err)?
            .v4_risk_params(params)
            .await
            .map_err(js_err)?;
        to_json(serde_json::json!({
            "params": r.params.iter().map(|(k, v)| (k.clone(), rho_json(v))).collect::<serde_json::Map<String, serde_json::Value>>(),
            "genesis": r.genesis.iter().map(|(k, v)| (k.clone(), rho_json(v))).collect::<serde_json::Map<String, serde_json::Value>>(),
            "paramsHash": r.params_hash, "currentHash": r.current_hash, "rev": r.rev,
        }))
    }

    /// The caller's transfer op ledger.
    pub async fn v4_transfers(&self) -> Result<String, JsValue> {
        let map = self
            .client()
            .map_err(js_err)?
            .v4_transfers()
            .await
            .map_err(js_err)?;
        to_json(serde_json::json!(map
            .iter()
            .map(|(k, v)| (k.clone(), rho_json(v)))
            .collect::<serde_json::Map<String, serde_json::Value>>()))
    }

    /// Open or reuse the caller's vault.
    pub async fn v4_vault_open(&self, vault: &str) -> Result<String, JsValue> {
        self.client()
            .map_err(js_err)?
            .v4_vault_open(vault)
            .await
            .map_err(js_err)?;
        to_json(serde_json::json!({"ok": true}))
    }

    /// Deposit REV collateral.
    pub async fn v4_vault_deposit(&self, vault: &str, amount: &str) -> Result<String, JsValue> {
        let collateral = self
            .client()
            .map_err(js_err)?
            .v4_vault_deposit(vault, parse_amount(amount)?)
            .await
            .map_err(js_err)?;
        to_json(serde_json::json!({"collateral": collateral}))
    }

    /// Liquidate an unhealthy vault.
    #[allow(clippy::too_many_arguments)]
    pub async fn v4_vault_liquidate(
        &self,
        liquidation: &str,
        currency: &str,
        owner: &str,
        amount: &str,
        min_collateral: &str,
    ) -> Result<String, JsValue> {
        let seized = self
            .client()
            .map_err(js_err)?
            .v4_vault_liquidate(
                liquidation,
                currency,
                owner,
                parse_amount(amount)?,
                parse_amount(min_collateral)?,
            )
            .await
            .map_err(js_err)?;
        to_json(serde_json::json!({"seized": seized}))
    }

    /// Deposit stablecoin into savings.
    pub async fn v4_savings_deposit(
        &self,
        savings: &str,
        currency: &str,
        amount: &str,
    ) -> Result<String, JsValue> {
        let shares = self
            .client()
            .map_err(js_err)?
            .v4_savings_deposit(savings, currency, parse_amount(amount)?)
            .await
            .map_err(js_err)?;
        to_json(serde_json::json!({"shares": shares}))
    }

    /// Withdraw savings shares.
    pub async fn v4_savings_withdraw(
        &self,
        savings: &str,
        currency: &str,
        shares: &str,
    ) -> Result<String, JsValue> {
        let amount = self
            .client()
            .map_err(js_err)?
            .v4_savings_withdraw(savings, currency, parse_amount(shares)?)
            .await
            .map_err(js_err)?;
        to_json(serde_json::json!({"baseUnits": amount}))
    }

    /// Redeem stablecoin at par through the PSM.
    pub async fn v4_psm_sell(
        &self,
        psm: &str,
        currency: &str,
        amount: &str,
        min_rev: &str,
    ) -> Result<String, JsValue> {
        let out = self
            .client()
            .map_err(js_err)?
            .v4_psm_sell(psm, currency, parse_amount(amount)?, parse_amount(min_rev)?)
            .await
            .map_err(js_err)?;
        to_json(serde_json::json!({"revOut": out}))
    }

    /// Mint stablecoin at par through the PSM.
    pub async fn v4_psm_buy(
        &self,
        psm: &str,
        currency: &str,
        rev_amount: &str,
        min_stable: &str,
    ) -> Result<String, JsValue> {
        let out = self
            .client()
            .map_err(js_err)?
            .v4_psm_buy(
                psm,
                currency,
                parse_amount(rev_amount)?,
                parse_amount(min_stable)?,
            )
            .await
            .map_err(js_err)?;
        to_json(serde_json::json!({"stableOut": out}))
    }

    /// Create a market from a typed JSON terms object. The wallet signs as sponsor.
    pub async fn v4_create_market(&self, terms_json: &str) -> Result<String, JsValue> {
        let terms: rcash_core::market::MarketTerms =
            serde_json::from_str(terms_json).map_err(js_err)?;
        let created = self
            .client()
            .map_err(js_err)?
            .v4_create_market(&terms)
            .await
            .map_err(js_err)?;
        to_json(serde_json::json!({
            "marketId": created.market_id, "pool": created.pool_uri,
            "lock": created.lock_uri, "termsHash": created.terms_hash,
        }))
    }

    /// A hub cross-rate with per-feed ages.
    pub async fn v4_price(&self, base: &str, quote: &str, max_age: i64) -> Result<String, JsValue> {
        let p = self
            .client()
            .map_err(js_err)?
            .v4_price(base, quote, max_age)
            .await
            .map_err(js_err)?;
        to_json(serde_json::json!({
            "rate": p.rate, "fresh": p.fresh,
            "basePrice": p.base_price, "quotePrice": p.quote_price,
            "baseAge": p.base_age, "quoteAge": p.quote_age,
        }))
    }

    /// A scheduled governor action.
    pub async fn v4_pending(&self, domain: &str, nonce: i64) -> Result<String, JsValue> {
        match self
            .client()
            .map_err(js_err)?
            .v4_pending(domain, nonce)
            .await
            .map_err(js_err)?
        {
            Some(p) => to_json(serde_json::json!({
                "action": p.action, "argsHash": p.args_hash,
                "args": rho_json(&p.args), "readyAt": p.ready_at,
            })),
            None => to_json(serde_json::json!(null)),
        }
    }
}

fn rho_json(value: &RhoValue) -> serde_json::Value {
    match value {
        RhoValue::Int(n) => serde_json::json!(n),
        RhoValue::Bool(b) => serde_json::json!(b),
        RhoValue::Str(s) => serde_json::json!(s),
        RhoValue::Uri(u) => serde_json::json!(u),
        RhoValue::Bytes(h) => serde_json::json!(h),
        RhoValue::List(items)
        | RhoValue::Set(items)
        | RhoValue::Par(items)
        | RhoValue::Tuple(items) => {
            serde_json::json!(items.iter().map(rho_json).collect::<Vec<_>>())
        }
        RhoValue::Map(map) => serde_json::json!(map
            .iter()
            .map(|(k, v)| (k.clone(), rho_json(v)))
            .collect::<serde_json::Map<String, serde_json::Value>>(
        )),
        RhoValue::Unforg { kind, hex } => {
            serde_json::json!({"unforgeable": kind, "hex": hex})
        }
    }
}

fn js_err(error: impl std::fmt::Display) -> JsValue {
    JsValue::from_str(&error.to_string())
}

fn to_json(value: serde_json::Value) -> Result<String, JsValue> {
    serde_json::to_string(&value).map_err(js_err)
}

fn parse_amount(value: &str) -> Result<i64, JsValue> {
    Amount::parse(value)
        .map(|amount| amount.value())
        .map_err(js_err)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MANIFEST: &str = r#"{
        "directory_uri": "rho:id:abc",
        "account_factory_uri": "rho:id:def",
        "oracle_uri": "rho:id:ghi",
        "zone_ngn_uri": "rho:id:jkl",
        "zone_kes_uri": "rho:id:mno",
        "components_uri": "rho:id:pqr",
        "pool_installed": true
    }"#;

    #[test]
    fn nodes_accept_json_and_csv() {
        let mut wallet = Rcash::new("http://seed:40403", MANIFEST).unwrap();
        wallet
            .set_nodes(r#"["http://a:40403","http://b:40403"]"#)
            .unwrap();
        assert_eq!(wallet.nodes, vec!["http://a:40403", "http://b:40403"]);
        wallet.set_nodes("http://c:40403, http://d:40403").unwrap();
        assert_eq!(wallet.nodes, vec!["http://c:40403", "http://d:40403"]);
    }

    #[test]
    fn the_hostlist_switch_reaches_the_pool() {
        use rcash_chain::node::pool::DiscoveryMode;
        let mut wallet = Rcash::new("http://seed:40403", MANIFEST).unwrap();
        assert_eq!(wallet.build_node().discovery_mode(), DiscoveryMode::Enabled);
        wallet.set_hostlist(false);
        assert_eq!(
            wallet.build_node().discovery_mode(),
            DiscoveryMode::Disabled
        );
        wallet.set_hostlist(true);
        assert_eq!(wallet.build_node().discovery_mode(), DiscoveryMode::Enabled);
    }

    fn domain(wallet: &Rcash) -> serde_json::Value {
        serde_json::from_str(&wallet.signing_domain()).unwrap()
    }

    #[test]
    fn set_genesis_refuses_malformed_input_and_keeps_no_pin() {
        let mut wallet = Rcash::new("http://seed:40403", MANIFEST).unwrap();
        assert!(wallet.pin_genesis("not-hex").is_err());
        assert!(domain(&wallet)["genesisHash"].is_null());
    }

    #[test]
    fn set_network_identity_refuses_a_malformed_genesis() {
        let mut wallet = Rcash::new("http://seed:40403", MANIFEST).unwrap();
        let error = wallet.pin_network_identity("/root".into(), "testnet".into(), "zz", 1, 1);
        assert!(error.is_err());
        assert!(domain(&wallet)["genesisHash"].is_null());
    }

    #[test]
    fn set_network_refuses_an_empty_shard_and_keeps_the_previous_pin() {
        let mut wallet = Rcash::new("http://seed:40403", MANIFEST).unwrap();
        wallet.pin_genesis(&"ab".repeat(32)).unwrap();
        assert!(wallet.configure_network(String::new(), 1, 1).is_err());
        assert_eq!(wallet.shard_id, "/root");
        let expected = "ab".repeat(32);
        assert_eq!(
            domain(&wallet)["genesisHash"].as_str(),
            Some(expected.as_str())
        );
    }

    #[test]
    fn a_pin_is_dropped_when_the_shard_changes() {
        let mut wallet = Rcash::new("http://seed:40403", MANIFEST).unwrap();
        wallet.pin_genesis(&"ab".repeat(32)).unwrap();
        wallet.configure_network("/testnet".into(), 1, 1).unwrap();
        assert_eq!(wallet.shard_id, "/testnet");
        assert!(domain(&wallet)["genesisHash"].is_null());
    }

    #[test]
    fn signs_the_r0a_fixture_identically() {
        let result = parity_sign(&"01".repeat(32), "Nil").expect("sign");
        assert!(
            result.contains("304402207ed03cacd3cb987a3fe4b5b4ce359ca4ce1b012e7e8b0521511ba44451283d1702201995f7c15b9ea260c2746d32950992c03089b07a50cf7c61fb374a91c9ffbce9"),
            "signature: {result}"
        );
        assert!(
            result.contains("1111pjC8LgoBQApxaJeuGBJWhC4rAQDbVbkSMLaXjGdfiUynCXef9"),
            "address: {result}"
        );
    }
}
