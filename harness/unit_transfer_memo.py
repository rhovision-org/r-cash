#!/usr/bin/env python3
"""Payments v0.5: memo, opId idempotency and the native REV stipend.

Funds a sender, sends a transfer with a memo, opId and stipend, then:
  - proves the recipient's native REV balance grew by the stipend;
  - replays the same opId and gets the same transfer without a second escrow;
  - proves a memo over the bound is refused and the payment returns to the purse.

Usage:
    python3 harness/unit_transfer_memo.py
"""

from __future__ import annotations

import hashlib
import json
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
from minify_rho import minify  # noqa: E402
from unit_v3 import call, check, faucet_top_up, one  # noqa: E402

KEYS = netconfig.KEYS_PATH
STATE = netconfig.STATE_PATH
SCENARIOS = ROOT / "harness" / "scenarios"
FUND = 15_000_000
AMOUNT = 5_000_000
STIPEND = 1_000_000
SECRET = b"memo-transfer-secret"


def render(name: str, values: dict[str, str]) -> str:
    text = (SCENARIOS / f"{name}.rho").read_text()
    for key, value in values.items():
        text = text.replace(key, value)
    return minify(text)


def digest(secret: bytes) -> str:
    """Canonical claim commitment over opId, asset, amount and the secret.

    The opId is the caller-supplied "memo-op-1", not the allocated transfer id.
    """
    preimage = sign_payload.canonical(
        "rcash:claim:v1", ["memo-op-1", "REV", AMOUNT, secret.hex()])
    return hashlib.blake2b(preimage.encode(), digest_size=32).hexdigest()


def native_balance(pub: str, secret: str) -> int:
    term = render("native_rev_balance", {"__PUBKEY__": pub})
    return one(term, secret)[0]


def account_balance(pub: str, root: str, secret: str) -> int:
    term = render("account_balance", {
        "__ROOT_URI__": root, "__PUBKEY__": pub, "__ASSET__": "REV",
    })
    result = one(term, secret)
    if (not isinstance(result, list) or len(result) != 1
            or not isinstance(result[0], tuple) or len(result[0]) != 2
            or result[0][0] is not True or type(result[0][1]) is not int or result[0][1] < 0):
        raise AssertionError(f"expected successful scalar account balance: {result!r}")
    return result[0][1]


def main() -> int:
    keys = json.loads(KEYS.read_text())
    state = json.loads(STATE.read_text())
    root = state["root_uri"]
    sender = keys["key20"]
    recipient = keys["key21"]

    for name in ("key20", "key21"):
        faucet_top_up(keys[name]["address"])

    expiry = node.height() + 100
    recipient_native_before = native_balance(recipient["public"], keys["deployer"]["secret"])

    sent = one(render("transfer_send_memo", {
        "__ROOT_URI__": root,
        "__SENDER_PUB__": sender["public"],
        "__RECIPIENT_PUB__": recipient["public"],
        "__FUND__": str(FUND),
        "__AMOUNT__": str(AMOUNT),
        "__HASH__": digest(SECRET),
        "__EXPIRY__": str(expiry),
        "__MEMO__": "invoice-42",
        "__OP_ID__": "memo-op-1",
        "__STIPEND__": str(STIPEND),
    }), sender["secret"])
    sender_id, recipient_id, first_id, uri = sent
    check("sender address", sender_id, sender["address"])
    check("recipient address", recipient_id, recipient["address"])

    info = one(call(uri, "TransferContract",
                    'TransferContract!("info", *r) | for (@x <- r) { deployId!(x) }'),
               sender["secret"])[1]
    check("memo stored", info["memo"], "invoice-42")
    check("opId stored", info["opId"], "memo-op-1")
    check("stipend stored", info["stipend"], STIPEND)

    recipient_native_after = native_balance(recipient["public"], keys["deployer"]["secret"])
    check("stipend funded the claimer", recipient_native_after - recipient_native_before, STIPEND)

    balance_before = account_balance(sender["public"], root, sender["secret"])
    replay = one(render("transfer_send_only", {
        "__ROOT_URI__": root,
        "__SENDER_PUB__": sender["public"],
        "__RECIPIENT_PUB__": recipient["public"],
        "__AMOUNT__": str(AMOUNT),
        "__HASH__": digest(SECRET),
        "__EXPIRY__": str(expiry),
        "__MEMO__": "invoice-42",
        "__OP_ID__": "memo-op-1",
        "__STIPEND__": "0",
    }), sender["secret"])
    check("opId replay returns the same id", replay[1], first_id)
    check("opId replay returns the same uri", replay[2], uri)
    balance_after = account_balance(sender["public"], root, sender["secret"])
    check("opId replay moved no funds", balance_after, balance_before)

    long_memo = "x" * 129
    refused = one(render("transfer_send_only", {
        "__ROOT_URI__": root,
        "__SENDER_PUB__": sender["public"],
        "__RECIPIENT_PUB__": recipient["public"],
        "__AMOUNT__": str(AMOUNT),
        "__HASH__": digest(SECRET),
        "__EXPIRY__": str(expiry),
        "__MEMO__": long_memo,
        "__OP_ID__": "memo-op-2",
        "__STIPEND__": "0",
    }), sender["secret"])
    check("memo bound refused", refused[0], False)
    check("memo bound reason", refused[1], "memo")
    balance_after_refusal = account_balance(sender["public"], root, sender["secret"])
    check("refused payment returned to the purse", balance_after_refusal, balance_before)
    check("account refusal exposes no consumed payment", refused, (False, "memo"))

    claim = one(render("transfer_claim",
                       {"__ROOT_URI__": root,
                        "__RECIPIENT_PUB__": recipient["public"],
                        "__TRANSFER_URI__": uri,
                        "__SECRET__": SECRET.hex()}),
                recipient["secret"])
    check("claim accepted", claim[0][0], True)
    check("recipient balance covers the claim", claim[1][1] >= AMOUNT, True)

    # The same failed opId must not remain pending. Retry a business refusal
    # with a new valid expiry, after the original claim, and recheck custody.
    recipient_before_rejected_stipend = native_balance(recipient["public"], keys["deployer"]["secret"])
    refused_again = one(render("transfer_send_only", {
        "__ROOT_URI__": root,
        "__SENDER_PUB__": sender["public"],
        "__RECIPIENT_PUB__": recipient["public"],
        "__AMOUNT__": str(AMOUNT),
        "__HASH__": digest(SECRET),
        "__EXPIRY__": str(node.height() + 100),
        "__MEMO__": long_memo,
        "__OP_ID__": "memo-op-2",
        "__STIPEND__": str(STIPEND),
    }), sender["secret"])
    check("dropped opId can revalidate, never remains pending", refused_again, (False, "memo"))
    check("second rejected payment restored the same balance",
          account_balance(sender["public"], root, sender["secret"]), balance_before)

    check("refused retry sends no native stipend",
          native_balance(recipient["public"], keys["deployer"]["secret"]),
          recipient_before_rejected_stipend)

    print(f"transfer {uri} with memo and opId")
    print(f"recipient native REV {recipient_native_before} -> {recipient_native_after}")
    print("unit_transfer_memo: all checks passed")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
