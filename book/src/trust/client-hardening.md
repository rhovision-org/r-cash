# Client write safety and test discipline

The contracts decide what a write means, but the client decides what the user is told. A
client that calls a processed deploy "done", forgets a signature after a lost response, or
signs for the wrong chain turns a correct protocol into a bad experience and, sometimes,
into lost money. This chapter distils the write-safety lessons from three rhogov
browser-client hardening pull requests and applies them to R-Cash's own clients: the Rust
SDK, the CLI, the WASM wallet and the web app.

**Status, 2026-12-09.** The rhogov pull requests `#143` (genesis-bound signing), `#144`
(receipt until finality) and `#145` (pinned release acceptance) are **open and unmerged**.
This chapter adapts their lessons; it does not describe released rhogov code and makes no
claim about those pull requests. The R-Cash changes are conformance fixes to clauses the
specification already marks implemented: SPEC-CLI-04 (success requires finality and absence
from `rejectedDeploys`) and SPEC-WEB-05 (a web write journals before submit and reconciles
pending entries). The client was claiming less in code than in the spec.

## A write is a receipt before it is a request

If the process dies, the tab reloads or the response is lost *after* the node accepted the
write, the client must still know what it sent. The receipt has to be durable **before** the
request leaves the process. The rule is a conjunction: write the receipt, and only then
send; if the receipt cannot be written, send nothing.

| Surface | Durable artifact | Written | Fail-closed rule |
|---|---|---|---|
| Native SDK `deploy_term_cached` | signed body, deploy id, node, scheme and genesis | before the POST | a cache write error means no POST |
| Native SDK `deploy_term` / `submit_term` | none | n/a | documented caller responsibility; use the cache or an op id |
| Web send / claim / refund | journal entry with opId and chain identity | before the WASM call | a refused IndexedDB commit means no WASM call |
| Browser wallet key | encrypted keystore in IndexedDB | on create/unlock | no secret is ever journaled |

The browser signs and submits in one WASM call, so it cannot persist the signature before
the POST the way the native cache does. The on-chain operation id is therefore the
idempotency anchor: a repeated send with the same opId returns the stored transfer or a
`pending` marker instead of creating a second escrow. A two-phase prepare-then-submit WASM
API would close the gap completely; it is future work, not this build.

## Only finality on the signed chain clears a receipt

A deploy status is the node's **provisional** claim. None of the following is success:

- HTTP 200 from `POST /api/v1/deploy`;
- `ProcessedWithSuccess` in `deploy-status`;
- a result in a block that is not final;
- a timeout, a 503, a 429, or an ambiguous reply.

A receipt is cleared only when a **finalized** block on the **signed genesis** lists the
deploy id in its `deploys` and does not list it in `rejectedDeploys`. The Rust client now
reads `GET /api/v1/block/{hash}` from the node the write was bound to, cross-checks the
block hash and height against the status, requires positive deploy membership, waits for
finality on that same node, and re-checks the terminal network, shard and genesis. The Python
reference in `harness/chainclient.py::wait_included` already required finality and absence
from `rejectedDeploys`; the Rust check is deliberately stricter because it also requires the
block to list the deploy at all.

`DeployOutcome::is_success` therefore has a narrow meaning: the node said success **and** the
verified inclusion is non-errored. A caller that needs an effect must use it; a raw
`DeployStatus` must not.

## Never guess the chain

Two shards or two networks can use the same name. The genesis hash is the identity. A
client refuses before signing when it cannot prove which chain it is about to write to.

| Path | Trusted input | Replay scope |
|---|---|---|
| Pinned `ChainIdentity` | a reviewed network profile | none; a mismatch refuses before signing |
| D-1 discovery | the node's `/api/v1/shards` at plan time, re-read at the terminal check | replays only within the same operation; a reset is refused |
| `--legacy-signing` | no genesis | explicit pre-D-1 only; never replay-safe across chains |
| Web devnet without a pin | a discovered genesis; the receipt records `genesisHash: null` | record the residual honestly and recommend a pin for testnet |

The WASM wallet now stores a validated `GenesisHash`, not a string. A malformed pin is
refused by `setGenesis` / `setNetworkIdentity` and leaves no pin behind, so it can never
silently downgrade to discovery. Switching shard drops the pin because a pin belongs to
exactly one shard.

## Deterministic vectors pin the crypto

The D-1 preimage is length-framed and kind-tagged:
`u16be(tag length) || tag || kind || [genesis] || protobuf`. The canonical vector in
`tests/parity/deploy-signing-d1.json` is reproduced by the Rust signer, the CLI parity
fixture and the independent TypeScript signer (`make signing-parity`). Property tests assert
the framing for arbitrary deploys and that changing one genesis bit changes the deploy id. If
a refactor changes the framing, these fail before a node does.

## Test isolation, fixtures and pacing

Most flaky client tests are contaminated state, not flaky code.

- Give every test its own keys, state and operation cache. A shared temp directory lets one
  test's cached deploy answer another test's retry.
- Assert chain preconditions **from the chain** before driving the UI. A shared fixture key
  may already own the name or balance a test assumes is free.
- Pace reads to the fixture's admission budget. A single-slot FIFO for loopback
  `explore-deploy` is enough; never schedule a public node.
- Trace a failure to its cause instead of raising a timeout. A timeout that hides a shared
  fixture will fail again on the next machine.

## Two-phase teardown

Tear down in this order: stop the owners (unmount effects, abort in-flight queries, lock the
WASM client), drain work that is already running, then close resources (IndexedDB, browser
contexts) one by one. Keep request interceptors installed until disposal; a poll that slips
past a removed interceptor is exactly the flake the ordering prevents.

## One retry, evidence preserved

CI runs each test once. A manual retry is allowed to diagnose a failure, but a test that
passes only on retry is **flaky** and is never evidence for a release gate. The release
record keeps the first attempt's trace. R-Cash's CI has no retry action; the browser journey
is manual because it needs a devnet, and it is not advertised as PR-blocking.

## Product fix before test fix

When a test exposes a raw admission or 503 error, the fix is usually in the product, not the
test. A user on a busy node should see "the node is too busy", not a transport string. Retry
only a definite pre-acceptance refusal (429, 503, admission), only with the same opId, and
never automatically after a timeout. An ambiguous outcome is shown as `unknown`; it is never
reported as `failed`, because the write may have landed.

## Pinned fixtures

A green run is only evidence if it names what ran.

- Pin the rholo revision (`NODE_COMMIT`, checked against `Cargo.toml`), the node version,
  the SDK commit and, for a release candidate, the binary SHA-256 and frontend digest.
- Distinguish machine-checked fields from operator-attested ones. `RCASH_D1_NODE_DIGEST` is
  attested; the genesis, shard and network are read from the node.
- Record the result under `target/d1-qualification/`. A result without pins is not evidence.

## Test discipline checklist

| Rule | What it means | Where enforced |
|---|---|---|
| Receipt before request | A durable record exists before any value-moving call | `deploy_term_cached`, web journal tests |
| Finality clears | Only a finalized, non-rejected inclusion is success | `DeployOutcome::is_success`, inclusion tests |
| Never guess the chain | A mismatch refuses before signing and before POST | signing-domain tests, WASM pin tests |
| Vectors pin crypto | A genesis change changes the signature | parity vector, property tests |
| Isolation | Per-test keys, state and cache | temp-dir guards, test setup reset |
| Ordered teardown | stop, drain, close | web test setup |
| One retry | A retry-only pass is not evidence | CI has no retry action |
| Product fix | A raw busy error is a bug | error classifier and busy retry |
| Pinned fixtures | A green run names its artifacts | `NODE_COMMIT` test, D-1 records |

## Lesson to surface to enforcing test

| Lesson | R-Cash surface | Test |
|---|---|---|
| Receipt before request | `deploy_term_cached`, web journal | `a_lost_response_is_retried_from_the_persisted_receipt`, `a_refused_receipt_sends_nothing`, `writes_a_pending_receipt_with_the_chain_identity_before_the_call` |
| Finality clears | `NodeClient::verify_inclusion` | `success_requires_a_finalized_block`, `a_merge_rejected_deploy_is_not_success`, `a_deploy_missing_from_the_block_list_is_not_included` |
| Terminal genesis | `verify_identity_on` after finality | `a_genesis_change_after_finality_is_refused`, `a_terminal_network_mismatch_is_refused` |
| Never guess the chain | `plan_write_checked`, WASM pin | `a_wrong_pinned_genesis_is_refused_before_posting`, `set_genesis_refuses_malformed_input_and_keeps_no_pin` |
| Crypto vectors | `sign.rs`, `make signing-parity` | `the_d1_canonical_vector_matches_the_node`, `preimage_framing_is_exact_for_generated_deploys` |
| Isolation | test setup | `resetDb`, temp op-cache dirs |
| One retry | policy | not machine-enforced; stated here |
| Product fix | web error classifier | `classifies_a_busy_node_separately_from_a_refusal` |
| Pinned fixtures | D-1 qualification | `the_node_commit_matches_the_workspace_pin`, `node_digest()` guard |

## Status

Already present before this change: D-1 signing and its canonical vector, the independent
TypeScript signer, the Python `wait_included` reference, and the op-cache write-ahead record.

Added by this change: verified inclusion (block membership, `rejectedDeploys`, bound-node
finality, terminal identity) in the Rust client; `unknown` outcomes and fail-closed journal
writes in the web app; boot-time reconciliation; typed WASM genesis pins; property tests;
pinned D-1 records. `make d1-node-test` remains **BLOCKED** unless `RCASH_D1_*` and a
disposable node carrying the rholo HTTP admission fix are supplied. The browser journey
remains manual.

> **Where to go deeper.** The test layers are in [Testing and the acceptance
> campaign](testing.md); the threat model is in [Security model](security-model.md); the
> payment journal is in [Payments and claim links](../mechanisms/payments.md). The client
> requirements are in
> [`docs/SPEC.md`](https://github.com/rhovision-org/r-cash/blob/main/docs/SPEC.md) §15 and
> §16, and the Python inclusion reference is
> [`harness/chainclient.py`](https://github.com/rhovision-org/r-cash/blob/main/harness/chainclient.py).
