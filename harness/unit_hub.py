#!/usr/bin/env python3
"""Exercise OracleRegistry + OracleHub with two live feeds.

Deploys and binds AAA and BBB feeds, then checks routing, pair rate and the
missing-feed refusal through OracleHub.

Usage:
    python3 harness/unit_hub.py
"""

from __future__ import annotations

import json
import os
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT / "tools"))
sys.path.insert(0, str(ROOT / "harness"))

import netconfig  # noqa: E402

import deploy as node  # noqa: E402
import sign_payload  # noqa: E402
from install_v3 import render  # noqa: E402
from unit_feed import blake2b256, canonical, deploy_feed  # noqa: E402
from unit_v3 import call, check, one  # noqa: E402
import unit_v3 as uv  # noqa: E402

KEYS = netconfig.KEYS_PATH
STATE = netconfig.STATE_PATH
# One policy source. A feed's policy is immutable, so a suite that binds REV
# with a different maxAge makes the later mesh install adopt a policy the
# product did not configure. Load the product policy here instead.
FEED_DEFAULTS = json.loads((ROOT / "configs" / "mesh.json").read_text())["feedDefaults"]
POLICY_FIELDS = ("quorum", "maxAgeBlocks", "maxSpreadBps", "minPrice",
                 "maxPrice", "trialBlocks", "trialMinSubmits")


def setup_feed(keys: dict, root: str, registry: str, currency: str, prices: list[int]):
    sponsor = keys["sponsor"]["public"]
    reporters = [keys[n]["public"] for n in ("reporter1", "reporter2", "reporter3")]
    feed_id = f"{currency}-hub-test-1"
    policy_values = [
        currency, reporters[0], reporters[1], reporters[2], sponsor,
        *(str(FEED_DEFAULTS[field]) for field in POLICY_FIELDS),
    ]
    policy_hash = blake2b256(canonical("rcash:oracle-policy:v3", policy_values))
    reporters_rholang = "[" + ", ".join(f'"{k}"' for k in reporters) + "]"
    term = render("31_feed", {
        "__ROOT_URI__": root,
        "__CURRENCY__": currency,
        "__FEED_ID__": feed_id,
        "__REPORTERS__": reporters_rholang,
        "__SPONSOR_PUB__": sponsor,
        "__POLICY_HASH__": policy_hash,
        "__QUORUM__": str(FEED_DEFAULTS["quorum"]),
        "__MAX_AGE__": str(FEED_DEFAULTS["maxAgeBlocks"]),
        "__MAX_SPREAD__": str(FEED_DEFAULTS["maxSpreadBps"]),
        "__MIN_PRICE__": str(FEED_DEFAULTS["minPrice"]),
        "__MAX_PRICE__": str(FEED_DEFAULTS["maxPrice"]),
        "__TRIAL_BLOCKS__": str(FEED_DEFAULTS["trialBlocks"]),
        "__TRIAL_MIN_SUBMITS__": str(FEED_DEFAULTS["trialMinSubmits"]),
    })
    feed = deploy_feed(term, keys["deployer"]["secret"])
    uri, att_reply = feed
    attest = att_reply[1]
    check(f"{currency} feed attestation", attest.get("feedId"), feed_id)

    height = node.height()
    for index, price in enumerate(prices):
        payload = sign_payload.oracle_submit_payload(feed_id, currency, index, price, height)
        sig = sign_payload.sign_payload(keys[f"reporter{index + 1}"]["secret"],
                                        payload)["signature"]
        body = (
            f'OracleFeed!("submit", {index}, {price}, {height}, '
            f'"{reporters[index]}", "{sig}".hexToBytes(), *r) |\n'
            "  for (@x <- r) {\n"
            "    match x {\n"
            '      (true, Nil) => deployId!("ok")\n'
            "      (false, why) => deployId!(why)\n"
            "    }\n"
            "  }"
        )
        check(f"{currency} submit {index}",
              one(call(uri, "OracleFeed", body), keys["deployer"]["secret"]), "ok")

    activation = one(call(
        uri, "OracleFeed",
        'OracleFeed!("activate", *r) |\n'
        "  for (@x <- r) {\n"
        "    match x {\n"
        '      (true, Nil) => deployId!("ok")\n'
        "      (false, why) => deployId!(why)\n"
        "    }\n"
        "  }"), keys["deployer"]["secret"])
    check(f"{currency} activate", activation, "ok")

    bind_payload = sign_payload.feed_bind_payload(
        currency, feed_id, uri, policy_hash, sponsor)
    bind_sig = sign_payload.sign_payload(keys["sponsor"]["secret"],
                                         bind_payload)["signature"]
    bind_term = (
        "new rl(`rho:registry:lookup`), ch, r, "
        "deployerId(`rho:rchain:deployerId`), deployId(`rho:rchain:deployId`) in {\n"
        f"  rl!(`{registry}`, *ch) |\n"
        "  for (Registry <- ch) {\n"
        f'    Registry!("registerFeed", "{currency}", "{uri}", "{feed_id}", '
        f'"{policy_hash}", "{sponsor}", "{bind_sig}".hexToBytes(), *deployerId, *r) |\n'
        "    for (@x <- r) {\n"
        "      match x {\n"
        '        (true, Nil) => deployId!("ok")\n'
        "        (false, why) => deployId!(why)\n"
        "      }\n"
        "    }\n"
        "  }\n"
        "}"
    )
    check(f"{currency} bind",
          one(bind_term, keys["sponsor"]["secret"]), "ok")
    return uri, feed_id



def refresh_pair(keys, hub, aaa, bbb):
    """Submit the same signed observations, then read the pair in that block.

    Serial ACKs avoid the feed revision CAS racing concurrent writers. No
    age limit or price is changed: the seven original actions are composed
    into one finalized deploy so runner scheduling cannot age the fixture.
    """
    height = node.height()
    submissions = []
    for binding, (uri, feed_id), currency, prices in (
        ("BaseFeed", aaa, "AAA", (100, 101, 99)),
        ("QuoteFeed", bbb, "BBB", (1, 1, 1)),
    ):
        for index, price in enumerate(prices):
            reporter = keys[f"reporter{index + 1}"]
            payload = sign_payload.oracle_submit_payload(feed_id, currency, index, price, height)
            sig = sign_payload.sign_payload(reporter["secret"], payload)["signature"]
            submissions.append((binding, index, price, reporter["public"], sig))

    body = 'Hub!("getPair", "AAA", "BBB", 50, *pairCh) | for (@pair <- pairCh) { deployId!(pair) }'
    for n in reversed(range(len(submissions))):
        binding, index, price, pubkey, sig = submissions[n]
        body = (
            f'{binding}!("submit", {index}, {price}, {height}, "{pubkey}", "{sig}".hexToBytes(), *ack{n}) | '
            f'for (@ack <- ack{n}) {{ match ack {{ (true, Nil) => {{ {body} }} '
            f'_ => {{ deployId!((false, "refresh submission {n}", ack)) }} }} }}'
        )
    channels = ', '.join(f'ack{n}' for n in range(len(submissions)))
    term = (
        f'new rl(`rho:registry:lookup`), bCh, qCh, hCh, pairCh, {channels}, '
        'deployId(`rho:rchain:deployId`) in { '
        f'rl!(`{aaa[0]}`, *bCh) | rl!(`{bbb[0]}`, *qCh) | rl!(`{hub}`, *hCh) | '
        f'for (BaseFeed <- bCh; QuoteFeed <- qCh; Hub <- hCh) {{ {body} }} }}'
    )
    budget = uv.PHLO
    try:
        uv.PHLO = budget * (len(submissions) + 1)
        result = one(term, keys["deployer"]["secret"])
    finally:
        uv.PHLO = budget
    if not isinstance(result, tuple) or len(result) != 2 or result[0] is not True:
        raise AssertionError(f"pair refresh failed: {result!r}")
    return result[1]


def main() -> int:
    keys = json.loads(KEYS.read_text())
    state = json.loads(STATE.read_text())
    root = state["root_uri"]
    registry = state["oracle_registry_uri"]
    hub = state["oracle_hub_uri"]

    aaa = setup_feed(keys, root, registry, "AAA", [100, 101, 99])
    bbb = setup_feed(keys, root, registry, "BBB", [1, 1, 1])
    print(f"AAA feed: {aaa}")
    print(f"BBB feed: {bbb}")

    reading = one(call(hub, "OracleHub",
                       'OracleHub!("get", "AAA", *r) | '
                       "for (@x <- r) { deployId!(x) }"), keys["deployer"]["secret"])[1]
    check("hub get fresh", reading.get("fresh"), True)
    check("hub get price", reading.get("price"), 100)

    status = one(call(hub, "OracleHub",
                      'OracleHub!("feedStatus", "AAA", *r) | '
                      "for (@x <- r) { deployId!(x) }"), keys["deployer"]["secret"])[1]
    check("hub status active", status.get("active"), True)

    pair = one(call(hub, "OracleHub",
                    'OracleHub!("getPair", "AAA", "BBB", 50, *r) | '
                    "for (@x <- r) { deployId!(x) }"), keys["deployer"]["secret"])[1]
    if os.environ.get("RCASH_REQUIRE_VERIFIED_RECEIPT") == "1":
        print("initial pair witness", pair)
        check("initial pair base price", pair.get("basePrice"), 100)
        check("initial pair quote price", pair.get("quotePrice"), 1)
        check("initial pair rate", pair.get("rate"), 100 * 100000000)
        ages = (pair.get("baseAge"), pair.get("quoteAge"))
        if any(type(age) is not int or age < 0 for age in ages):
            raise AssertionError(f"malformed pair ages: {pair!r}")
        if max(ages) > 50:
            check("hub rejects stale pair at unchanged age 50", pair.get("fresh"), False)
            check("stale pair retains correct rate", pair.get("rate"), 100 * 100000000)
            pair = refresh_pair(keys, hub, aaa, bbb)
            print("refreshed pair witness", pair)
            check("refreshed pair base price", pair.get("basePrice"), 100)
            check("refreshed pair quote price", pair.get("quotePrice"), 1)
            ages = (pair.get("baseAge"), pair.get("quoteAge"))
            if any(type(age) is not int or not 0 <= age <= 50 for age in ages):
                raise AssertionError(f"refreshed pair exceeds unchanged age 50: {pair!r}")
        else:
            check("hub pair fresh within unchanged age 50", pair.get("fresh"), True)
    check("hub pair fresh", pair.get("fresh"), True)
    check("hub pair rate", pair.get("rate"), 100 * 100000000)

    missing = one(call(hub, "OracleHub",
                       'OracleHub!("getPair", "AAA", "ZZZ", 50, *r) | '
                       "for (@x <- r) { deployId!(x) }"), keys["deployer"]["secret"])
    check("hub missing feed", missing, (False, "no feed"))

    print("unit_hub: all checks passed")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
