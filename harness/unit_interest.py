#!/usr/bin/env python3
"""Cross-block interest split and the extended S3 identity.

Mints a stablecoin in one block, waits, repays part of the debt in a later block,
and checks that the principal burn, the unpaid-interest ledger and the PSM debt
balance:

    totalDebt + sin + psmDebt == supply + totalAccruedInterest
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
from feed_refresh import feed_uri, set_price  # noqa: E402
from minify_rho import minify  # noqa: E402
from unit_v3 import call, faucet_top_up, one  # noqa: E402
import unit_v3 as uv  # noqa: E402
uv.PHLO = 2_000_000

KEYS = netconfig.KEYS_PATH
STATE = netconfig.STATE_PATH
SCENARIOS = ROOT / "harness" / "scenarios"
MINT = 100_000_000
REPAY = 99_000_000


def render(name: str, values: dict[str, str]) -> str:
    text = (SCENARIOS / f"{name}.rho").read_text()
    for key, value in values.items():
        text = text.replace(key, value)
    return minify(text)


def identity(totals: dict, psm_debt: int, supply: int) -> bool:
    return (
        totals["totalDebt"] + totals["sin"] + psm_debt
        == supply + totals["totalAccruedInterest"]
    )


def main() -> int:
    keys = json.loads(KEYS.read_text())
    state = json.loads(STATE.read_text())
    root = state["root_uri"]
    registry = state["currency_registry_uri"]
    oracle = state["oracle_registry_uri"]
    secret = keys["deployer"]["secret"]

    set_price(keys, feed_uri(keys, root, oracle, "REV", [5_000_000] * 3), "REV", 5_000_000)
    set_price(keys, feed_uri(keys, root, oracle, "V4T", [66_666] * 3), "V4T", 66_666)

    entry = one(
        call(
            registry,
            "CurrencyRegistry",
            'CurrencyRegistry!("currency", "V4T", *r) | for (@x <- r) { deployId!(x) }',
        ),
        secret,
    )[1]
    vault = entry["vaultUri"]
    stablecoin = entry["stablecoinUri"]
    psm = entry["psmUri"]
    name = os.environ.get("INTEREST_KEY", "key16")
    owner = keys[name]
    owner["name"] = name
    faucet_top_up(owner["address"])

    mint = render(
        "stablecoin_mint_hold",
        {
            "__ROOT_URI__": root,
            "__VAULT_URI__": vault, "__CURRENCY__": "V4T",
            "__PUBKEY__": owner["public"],
            "__FUND__": "20000000",
            "__COLLATERAL__": "10000000",
            "__MINT__": str(MINT),
            "__ASSET__": "V4T",
        },
    )
    debt = one(mint, owner["secret"])[2]
    assert debt == MINT, debt

    start = node.height()
    if os.environ.get("RCASH_REQUIRE_VERIFIED_RECEIPT") == "1":
        for _ in range(24):
            if node.height() >= start + 12:
                break
            node.tick()
        if node.height() < start + 12:
            raise AssertionError("verified local ticks did not advance height")
    else:
        while node.height() < start + 12:
            time.sleep(1)

    repay = render(
        "stablecoin_repay_hold",
        {
            "__ROOT_URI__": root,
            "__VAULT_URI__": vault, "__CURRENCY__": "V4T",
            "__PUBKEY__": owner["public"],
            "__AMOUNT__": str(REPAY),
            "__ASSET__": "V4T",
        },
    )
    def info(uri, binding):
        return one(call(uri, binding, f'{binding}!("info", *r) | for (@x <- r) {{ deployId!(x) }}'), secret)[1]

    strict = os.environ.get("RCASH_REQUIRE_VERIFIED_RECEIPT") == "1"
    if strict:
        buffer_before = info(entry["bufferUri"], "SurplusBuffer")
        savings_before = info(entry["savingsUri"], "SavingsPool")
        assert savings_before["totalShares"] == 0, savings_before
    repaid = one(repay, owner["secret"])[0]
    if strict:
        buffer_after = info(entry["bufferUri"], "SurplusBuffer")
        savings_after = info(entry["savingsUri"], "SavingsPool")
        retained = buffer_before["surplus"] + repaid["interestPaid"] - repaid["cancelled"]
        assert repaid["interestPaid"] > 0 and retained * buffer_before["savingsShareBps"] // 10000 > 0
        assert repaid["savingsPaid"] == 0 and buffer_after["surplus"] == retained
        assert savings_after["totalShares"] == 0 and savings_after["totalAssets"] == savings_before["totalAssets"]
        print("ok no-shares rollback: nonzero attempted interest share retained, zero savings paid")
    assert repaid["debt"] > 1_000_000, repaid
    assert repaid["repaid"] == REPAY, repaid

    totals = one(
        call(
            vault,
            "VaultBook",
            'VaultBook!("totals", *r) | for (@x <- r) { deployId!(x) }',
        ),
        secret,
    )[1]
    supply = one(
        call(
            stablecoin,
            "Stablecoin",
            'Stablecoin!("supply", *r) | for (@x <- r) { deployId!(x) }',
        ),
        secret,
    )[1]
    psm_debt = one(
        call(
            psm,
            "PegStabilityModule",
            'PegStabilityModule!("debt", *r) | for (@x <- r) { deployId!(x) }',
        ),
        secret,
    )[1]

    print("totals", totals)
    print("supply", supply, "psmDebt", psm_debt)
    if not identity(totals, psm_debt, supply):
        raise SystemExit("extended S3 identity failed")
    print("unit_interest: all checks passed")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
