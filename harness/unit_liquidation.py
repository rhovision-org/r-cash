#!/usr/bin/env python3
"""Exercise liquidation and bad-debt write-off on the multi-term issuer.

Deploys an isolated five-term currency system (V5T), provisions T2's five
facets, mints near the MCR against REV, then moves the REV oracle down through a
partial liquidation and a fully underwater write-off. Checks the close factor,
the bonus seizure, the bad-debt accounting and the capability refusal on the
direct VaultBook arm.

Usage:
    python3 harness/unit_liquidation.py
"""

from __future__ import annotations

import json
import os
import sys
import time
import urllib.error
import urllib.request
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT / "tools"))
sys.path.insert(0, str(ROOT / "harness"))

import netconfig  # noqa: E402

import deploy as node  # noqa: E402
import sign_payload  # noqa: E402
from feed_refresh import feed_uri, set_price, qualified_fresh_call  # noqa: E402
from install_v3 import render  # noqa: E402
import stablecoin_support  # noqa: E402
from stablecoin_support import deploy_currency_system  # noqa: E402
from unit_feed import blake2b256, canonical  # noqa: E402
from minify_rho import minify  # noqa: E402
from unit_v3 import call, check, faucet_top_up, one  # noqa: E402

# `stablecoin_support` (issuer-core) is the five-term deployment helper. The
# interface this suite codes against is:
#   deploy_currency_system(keys, state, currency:, params:, params_hash:,
#                          sponsor_sig:) -> dict with sc_uri, custody_uri,
#       params_uri, vault_uri, liq_uri, savings_uri, psm_uri, buffer_uri,
#       vault_consumer_uri, liquidation_auth_ledger_uri
#   provision_facets(keys, state, consumer, consumer_uri, kinds) -> dict
#       mapping each kind to True on acceptance.
# The T2 term receives five kinds (mint, burn, settle, custody, buffer). The
# helper renders T2 with both pinned shops: __ISSUER_SHOP_URI__ verifies the
# four issuer facets and __BUFFER_SHOP_URI__ verifies the buffer operator. T4
# two and T3 one are provisioned by the helper in its own deploys.

KEYS = netconfig.KEYS_PATH
STATE = netconfig.STATE_PATH
SCENARIOS = ROOT / "harness" / "scenarios"
PHLO = 100_000_000
CURRENCY = "V5T" + os.environ.get("RCASH_TEST_SUFFIX", "")
QUOTE_PRICE = 66_666
REV_HIGH = 5_000_000
REV_MID = 3_000_000
REV_LOW = 50_000
COLLATERAL = 10_000_000
MINT = 370_000_000


def render_scenario(name: str, values: dict) -> str:
    text = (SCENARIOS / name).read_text()
    for key, value in values.items():
        text = text.replace(key, value)
    return minify(text)


def vault_view(keys: dict, vault_uri: str, owner_id: str) -> dict:
    reply = one(call(vault_uri, "VaultBook",
                     f'VaultBook!("vault", "{owner_id}", *r) | '
                     "for (@x <- r) { deployId!(x) }"), keys["deployer"]["secret"])
    if not (isinstance(reply, tuple) and reply and reply[0] is True):
        print("vault_view refusal", reply, "owner", owner_id)
    return reply[1]


def totals(keys: dict, vault_uri: str) -> dict:
    return one(call(vault_uri, "VaultBook",
                    'VaultBook!("totals", *r) | '
                    "for (@x <- r) { deployId!(x) }"), keys["deployer"]["secret"])[1]


def buffer_info(keys: dict, buffer_uri: str) -> dict:
    return one(call(buffer_uri, "SurplusBuffer",
                    'SurplusBuffer!("info", *r) | for (@x <- r) { deployId!(x) }'),
               keys["deployer"]["secret"])[1]


def wait_height(blocks: int) -> None:
    import urllib.request
    target = time_height() + blocks
    deadline = time.time() + 900
    while time.time() < deadline:
        if time_height() >= target:
            return
        try:
            urllib.request.urlopen(urllib.request.Request(
                "http://localhost:40405/api/v1/propose", data=b"{}",
                headers={"content-type": "application/json"}, method="POST"), timeout=5)
        except Exception:
            pass
        time.sleep(0.2)
    raise AssertionError(f"height did not reach {target}")


def time_height() -> int:
    import deploy as node
    return node.height()


def supply(keys: dict, sc_uri: str) -> int:
    return one(call(sc_uri, "Stablecoin",
                    'Stablecoin!("supply", *r) | for (@x <- r) { deployId!(x) }'),
               keys["deployer"]["secret"])[1]


def check_invariant(label: str, keys: dict, sc_uri: str, vault_uri: str) -> dict:
    tot = totals(keys, vault_uri)
    check(f"{label}: debt + sin == supply + interest",
          tot["totalDebt"] + tot["sin"],
          supply(keys, sc_uri) + tot["totalAccruedInterest"])
    return tot


def rotate_liquidation_auth(keys: dict, ledger_uri: str) -> list:
    """Governor-authorized rotation of T2's liquidation auth.

    The signed preimage is
    rcash:admin:v1|auth:<currency>:liquidation|<nonce>|rotateLiquidationAuth|liquidation.
    The engine reads the cell per call, so liquidation keeps working afterwards.
    """
    nonce = node.height()
    payload = sign_payload.admin_canonical_payload(
        f"auth:{CURRENCY}:liquidation", nonce, "rotateLiquidationAuth",
        "liquidation")
    sigs = ", ".join(
        f'"{sign_payload.sign_payload(keys[n]["secret"], payload)["signature"]}".hexToBytes()'
        for n in ("admin1", "admin2"))
    body = (f'LiquidationAuthLedger!("rotate", {nonce}, [{sigs}], *r) | '
            "for (@x <- r) { deployId!(x) }")
    return one(call(ledger_uri, "LiquidationAuthLedger", body),
               keys["deployer"]["secret"])


def liquidate(keys: dict, holder: str, liq_uri: str, vault_uri: str,
              owner_id: str, amount: int, min_collateral: int = 0) -> list:
    term = render_scenario("stablecoin_liquidate.rho", {
        "__HOLDER_URI__": holder,
        "__LIQ_URI__": liq_uri,
        "__VAULT_URI__": vault_uri, "__CURRENCY__": CURRENCY,
        "__OWNER_ID__": owner_id,
        "__AMOUNT__": str(amount),
        "__MIN_COLLATERAL__": str(min_collateral),
    })
    reply = one(term, keys["deployer"]["secret"])
    if not (isinstance(reply, tuple) and len(reply) == 3):
        print("liquidate refusal:", reply)
    return reply


def main() -> int:
    keys = json.loads(KEYS.read_text())
    state = json.loads(STATE.read_text())
    root = state["root_uri"]
    registry = state["oracle_registry_uri"]
    secret = keys["deployer"]["secret"]
    for name in ("key13", "key20"):
        faucet_top_up(keys[name]["address"])
    # OCAP-11: the listing is submitted by the sponsor key, so it must be funded.
    faucet_top_up(keys["sponsor"]["address"])
    sponsor = keys["sponsor"]["public"]
    params, _values, params_hash = stablecoin_support.params_for(CURRENCY)
    # Deploy the five terms (T1 issuer, T5 params, T3 buffer/savings, T4 PSM,
    # T2 vault) through the shared helper, then provision all five T2 facets.
    system = stablecoin_support.deploy_currency_system(
        keys, state, CURRENCY, params=params, params_hash=params_hash,
        sponsor_sig=None, sponsor_key="sponsor",
        kinds=stablecoin_support.T2_KINDS)
    sc_uri = system["sc_uri"]
    custody_uri = system["custody_uri"]
    params_uri = system["params_uri"]
    vault_uri = system["vault_uri"]
    liq_uri = system["liq_uri"]
    savings_uri = system["savings_uri"]
    psm_uri = system["psm_uri"]
    buffer_uri = system["buffer_uri"]

    # The helper provisions all five T2 facets into write-once bare-name slots
    # through the two pinned shops; no facet is returned.
    provisioned = system["provisioned"]
    check("vault facets provisioned",
          sorted(kind for kind, ok in provisioned.items() if ok),
          ["buffer", "burn", "custody", "mint", "settle"])

    vault_att = one(call(vault_uri, "VaultBook",
                         'VaultBook!("attest", *r) | for (@x <- r) { deployId!(x) }'),
                    secret)[1]
    check("vault attestation kind", vault_att.get("kind"), "vault")

    # Rotate T2's liquidation auth. The engine reads the cell per call, so the
    # liquidations below exercise the post-rotation cell.
    rotated = rotate_liquidation_auth(keys, system["liquidation_auth_ledger_uri"])
    check("liquidation auth rotation", isinstance(rotated, tuple) and rotated[0] is True, True)
    print(f"stablecoin: {sc_uri}")
    print(f"vault book: {vault_uri}")
    print(f"liquidation engine: {liq_uri}")

    rev_feed = feed_uri(keys, root, registry, "REV", [REV_HIGH, REV_HIGH, REV_HIGH])
    quote_feed = feed_uri(keys, root, registry, CURRENCY, [QUOTE_PRICE] * 3)
    set_price(keys, quote_feed, CURRENCY, QUOTE_PRICE)
    set_price(keys, rev_feed, "REV", REV_HIGH)

    # The account resolves an asset through CurrencyRegistry, so the isolated
    # system must be listed before its stablecoin can be held in an account.
    # The preimage is canonical v4, the ABI takes the deployer id last (after
    # the signature), and the deploy is submitted with the sponsor key (OCAP-11).
    registry_uri = state["currency_registry_uri"]
    faucet_top_up(keys["sponsor"]["address"])
    listing_args = (CURRENCY, sc_uri, custody_uri, params_uri, vault_uri,
                    liq_uri, savings_uri, psm_uri, buffer_uri, params_hash,
                    sponsor)
    listing_sig = stablecoin_support.listing_signature(
        keys["sponsor"]["secret"],
        *stablecoin_support.listing_values(*listing_args))
    listed = one(stablecoin_support.full_register_term(
        registry_uri, *listing_args, signature=listing_sig),
        keys["sponsor"]["secret"])
    if listed[0] is not True:
        print(f"{CURRENCY} register refused (reused chain):", listed)
    check(f"{CURRENCY} listed", listed[0] is True or "exist" in str(listed[1]).lower(), True)

    owner_key = keys["key13"]["public"]
    mint_term = render_scenario("stablecoin_mint_hold.rho", {
        "__ROOT_URI__": root,
        "__SC_URI__": sc_uri,
        "__VAULT_URI__": vault_uri, "__CURRENCY__": CURRENCY,
        "__PUBKEY__": owner_key,
        "__FUND__": "20000000",
        "__COLLATERAL__": str(COLLATERAL),
        "__MINT__": str(MINT),
        "__ASSET__": CURRENCY,
    })
    holder, owner_id, _ = one(mint_term, keys["key13"]["secret"])
    view = vault_view(keys, vault_uri, owner_id)
    check("minted debt", view["debt"] >= MINT, True)
    check("collateral", view["collateral"], COLLATERAL)
    check("healthy at mint", view["health"], True)

    # A second, healthy vault stays open through the write-off so the mint halt and
    # the buffer waterfall can be exercised without creating more debt.
    recap = keys["key20"]
    recap_mint = render_scenario("stablecoin_mint_hold.rho", {
        "__ROOT_URI__": root,
        "__VAULT_URI__": vault_uri, "__CURRENCY__": CURRENCY,
        "__PUBKEY__": recap["public"],
        "__FUND__": "20000000",
        "__COLLATERAL__": "10000000",
        "__MINT__": "1000000",
        "__ASSET__": CURRENCY,
    })
    _, recap_owner, _ = one(recap_mint, recap["secret"])

    # Partial liquidation: REV falls enough to break the MCR, but the vault still
    # covers the repay plus the 8% bonus.
    set_price(keys, quote_feed, CURRENCY, QUOTE_PRICE)
    set_price(keys, rev_feed, "REV", REV_MID)
    view = vault_view(keys, vault_uri, owner_id)
    check("unhealthy after drop", view["health"], False)

    repay1 = 185_000_000
    summary1, after1, totals1 = liquidate(keys, holder, liq_uri, vault_uri, owner_id, repay1)
    after1, totals1 = after1[1], totals1[1]
    check("partial: repaid", summary1["repaid"], repay1)
    check("partial: bad debt", summary1["badDebt"], 0)
    check("partial: seized", summary1["seized"] > 0 and summary1["seized"] < COLLATERAL, True)
    check("partial: collateral falls", after1["collateral"], COLLATERAL - summary1["seized"])
    check("partial: debt falls", after1["debt"] < MINT, True)
    check("partial: totals bad debt", totals1["badDebt"], 0)
    check_invariant("partial", keys, sc_uri, vault_uri)

    # Deep drop and write-off: the collateral cannot cover the close-factor slice,
    # so the vault is cleared at collateral value and the residual becomes bad debt.
    set_price(keys, quote_feed, CURRENCY, QUOTE_PRICE)
    set_price(keys, rev_feed, "REV", REV_LOW)
    view = vault_view(keys, vault_uri, owner_id)
    check("unhealthy after deep drop", view["health"], False)
    repay2 = (view["debt"] + 1) // 2

    summary2, after2, totals2 = liquidate(keys, holder, liq_uri, vault_uri, owner_id, repay2)
    after2, totals2 = after2[1], totals2[1]
    check("write-off: repaid", summary2["repaid"], repay2)
    check("write-off: bad debt", summary2["badDebt"] > 0, True)
    check("write-off: collateral seized", after2["collateral"], 0)
    check("write-off: debt cleared", after2["debt"], 0)
    check("write-off: bad debt booked", totals2["badDebt"] >= summary2["badDebt"], True)
    print("write-off totals", totals2, "summary", summary2)
    check("write-off: sin outstanding", totals2["sin"] > 0, True)
    check_invariant("write-off", keys, sc_uri, vault_uri)

    # Mint halt: a healthy vault cannot create debt while sin > surplus.
    faucet_top_up(recap["address"])
    halt_term = render_scenario("stablecoin_mint_extra.rho", {
        "__ROOT_URI__": root,
        "__VAULT_URI__": vault_uri, "__CURRENCY__": CURRENCY,
        "__PUBKEY__": recap["public"],
        "__MINT__": "1000000",
        "__ASSET__": CURRENCY,
    })
    if os.environ.get("RCASH_REQUIRE_VERIFIED_RECEIPT") == "1":
        # Actual product ordering requires fresh/risk-valid inputs before the
        # solvency guard. Keep the deep-drop prices and exact halt assertion.
        uncovered = buffer_info(keys, buffer_uri)
        check("halt fixture sin exceeds surplus", uncovered["sin"] > uncovered["surplus"], True)
        prospect = vault_view(keys, vault_uri, recap_owner)
        rate = REV_LOW * 100_000_000 // QUOTE_PRICE
        # The mint itself checks exact current accrued debt and MCR at the same
        # block before it can return recapitalise; this is an additional margin check.
        check("halt fixture prospective collateral margin",
              prospect["collateral"] * rate // 100_000_000 * 10000 >=
              (prospect["debt"] + 1000000) * params["mcrBps"], True)
        halt = qualified_fresh_call(keys, state["oracle_hub_uri"],
            ((rev_feed, "REV", REV_LOW), (quote_feed, CURRENCY, QUOTE_PRICE)),
            halt_term, recap["secret"], params["maxOracleAge"])
    else:
        halt = one(halt_term, recap["secret"])
    check("mint halted on uncovered bad debt", halt[0], (False, "recapitalise"))

    before_buf = buffer_info(keys, buffer_uri)
    check("buffer sin outstanding", before_buf["sin"] > 0, True)
    wait_height(12)
    recap_view = vault_view(keys, vault_uri, recap_owner)
    interest_due = recap_view["accruedInterest"]
    check("recap vault has accrued interest", interest_due > 0, True)
    repay_reply = one(render_scenario("stablecoin_repay_hold.rho", {
        "__ROOT_URI__": root,
        "__VAULT_URI__": vault_uri, "__CURRENCY__": CURRENCY,
        "__PUBKEY__": recap["public"],
        "__AMOUNT__": str(interest_due),
        "__ASSET__": CURRENCY,
    }), recap["secret"])[0]
    if not isinstance(repay_reply, dict):
        raise AssertionError(f"repay refused: {repay_reply}")
    repaid = repay_reply
    check("interest-only repay has no principal", repaid["principalPaid"], 0)
    check("interest-only repay pays interest", repaid["interestPaid"], interest_due)
    check("cover cancels the interest", repaid["cancelled"], interest_due)
    after_buf = buffer_info(keys, buffer_uri)
    check("sin falls by the cancelled amount",
          before_buf["sin"] - after_buf["sin"], repaid["cancelled"])
    check("solvency before yield leaves the buffer flat",
          after_buf["surplus"], before_buf["surplus"])
    check("savers received nothing while sin was covered", repaid["savingsPaid"], 0)
    check_invariant("post-cover", keys, sc_uri, vault_uri)

    # Direct VaultBook access without the liquidation cap must be refused.
    refusal = render_scenario("stablecoin_auth_refusal.rho", {
        "__HOLDER_URI__": holder,
        "__VAULT_URI__": vault_uri, "__CURRENCY__": CURRENCY,
        "__OWNER_ID__": owner_id,
        "__AMOUNT__": "1",
    })
    check("liquidation authority refusal", one(refusal, secret), "refused")

    print(json.dumps({"stablecoin_uri": sc_uri, "liquidation_uri": liq_uri,
                      "vault_uri": vault_uri, "owner": owner_id,
                      "partial": summary1, "writeOff": summary2,
                      "totals": totals2}, indent=2))
    print("unit_liquidation: all checks passed")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
