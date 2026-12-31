"""Refresh a bound oracle feed through its three reporters.

Feeds go stale after maxAge blocks, so issuer tests that span several deploys
must re-submit a price before each phase. The feed id and reporter set match the
one `unit_hub.setup_feed` binds.
"""

from __future__ import annotations

import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT / "tools"))
sys.path.insert(0, str(ROOT / "harness"))

import deploy as node  # noqa: E402
import sign_payload  # noqa: E402
from unit_hub import setup_feed  # noqa: E402
from unit_v3 import call, check, one  # noqa: E402


def feed_uri(keys: dict, root: str, registry: str, currency: str,
             prices: list[int]) -> tuple[str, str]:
    """Return (uri, feedId) for the bound feed, binding one when absent.

    The feed id is state, not a convention: another installer may have bound
    the code (the mesh binds `REV-mesh-1`). A signature over a guessed id is
    refused by the feed contract, so read the id back from the registry.
    """
    entry = one(call(registry, "OracleRegistry",
                     f'OracleRegistry!("feedEntry", "{currency}", *r) | '
                     "for (@x <- r) { deployId!(x) }"), keys["deployer"]["secret"])
    if entry[0] is False:
        return setup_feed(keys, root, registry, currency, prices)
    return entry[1]["uri"], entry[1]["feedId"]


def submit_price(keys: dict, feed_ref: tuple[str, str], currency: str,
                 index: int, price: int) -> str:
    feed, feed_id = feed_ref
    height = node.height()
    reporter = keys[f"reporter{index + 1}"]
    payload = sign_payload.oracle_submit_payload(feed_id, currency, index, price, height)
    sig = sign_payload.sign_payload(reporter["secret"], payload)["signature"]
    body = (
        f'OracleFeed!("submit", {index}, {price}, {height}, "{reporter["public"]}", '
        f'"{sig}".hexToBytes(), *r) |\n'
        "  for (@x <- r) {\n"
        "    match x {\n"
        '      (true, Nil) => deployId!("ok")\n'
        "      (false, why) => deployId!(why)\n"
        "    }\n"
        "  }"
    )
    return one(call(feed, "OracleFeed", body), keys["deployer"]["secret"])


def set_price(keys: dict, feed_ref: tuple[str, str], currency: str, price: int) -> None:
    for index in range(3):
        check(f"{currency} submit {index}",
              submit_price(keys, feed_ref, currency, index, price), "ok")


def qualified_fresh_call(keys: dict, hub: str, feeds: tuple, term: str,
                         secret: str, max_age: int = 50):
    """Isolated-fixture operation with a same-block authenticated rate precondition.

    Retain the original operation and its returned result. If the pair is
    already fresh, submit nothing. Only an observed aged pair with both
    expected prices can trigger the existing six signed reports. All ACKs
    are serialized; a bad report or wrong rate fails before the operation.
    The original max age is never increased.
    """
    import os
    if os.environ.get("RCASH_REQUIRE_VERIFIED_RECEIPT") != "1":
        return one(term, secret)
    import unit_v3 as uv
    if netconfig_is_public():
        raise AssertionError("qualification fixture may only use loopback")
    if len(feeds) != 2 or max_age < 0:
        raise AssertionError("invalid feed fixture")
    height = node.height()
    (base_ref, base_code, base_price), (quote_ref, quote_code, quote_price) = feeds
    rate = base_price * 100_000_000 // quote_price
    pair_call = f'Hub!("getPair", "{base_code}", "{quote_code}", {max_age}, '

    def price_ok(binding):
        return (f'{binding}.get("basePrice") == {base_price} && '
                f'{binding}.get("quotePrice") == {quote_price} && '
                f'{binding}.get("rate") == {rate}')

    def fresh_ok(binding):
        return (f'{binding}.get("fresh") == true && '
                f'{binding}.get("baseAge") >= 0 && {binding}.get("baseAge") <= {max_age} && '
                f'{binding}.get("quoteAge") >= 0 && {binding}.get("quoteAge") <= {max_age}')

    def run(binding, before):
        return f'executeCh!(({binding}, {before}))'

    fail = 'deployId!({"fixtureFailure": "invalid pair or reporter acknowledgement"})'
    refreshed = (pair_call + '*afterCh) | for (@out <- afterCh) { match out { '
                 f'(true, m2) => {{ if ({price_ok("m2")} && {fresh_ok("m2")}) '
                 f'{{ {run("m2", "m")} }} else {{ {fail} }} }} _ => {{ {fail} }} }} }}')
    submissions = []
    for binding, ref, code, price in (("BaseFeed", base_ref, base_code, base_price),
                                       ("QuoteFeed", quote_ref, quote_code, quote_price)):
        for index in range(3):
            reporter = keys[f"reporter{index + 1}"]
            payload = sign_payload.oracle_submit_payload(ref[1], code, index, price, height)
            sig = sign_payload.sign_payload(reporter["secret"], payload)["signature"]
            submissions.append((binding, index, price, reporter["public"], sig))
    for n in reversed(range(len(submissions))):
        binding, index, price, pubkey, sig = submissions[n]
        refreshed = (
            f'{binding}!("submit", {index}, {price}, {height}, "{pubkey}", "{sig}".hexToBytes(), *ack{n}) | '
            f'for (@ack <- ack{n}) {{ match ack {{ (true, Nil) => {{ {refreshed} }} '
            f'_ => {{ deployId!({{"fixtureFailure": "report {n}", "reply": ack}}) }} }} }}'
        )
    stale = (f'm.get("fresh") == false && m.get("baseAge") >= 0 && m.get("quoteAge") >= 0 && '
             f'(m.get("baseAge") > {max_age} || m.get("quoteAge") > {max_age})')
    body = (pair_call + '*beforeCh) | for (@out <- beforeCh) { match out { '
            f'(true, m) => {{ if ({price_ok("m")}) {{ if ({fresh_ok("m")}) '
            f'{{ {run("m", "m")} }} else {{ if ({stale}) {{ {refreshed} }} '
            f'else {{ {fail} }} }} }} else {{ {fail} }} }} _ => {{ {fail} }} }} }}')
    channels = ', '.join(f'ack{n}' for n in range(6))
    wrapped = (
        f'new rl(`rho:registry:lookup`), bCh, qCh, hCh, beforeCh, afterCh, executeCh, {channels}, '
        'deployId(`rho:rchain:deployId`) in { '
        f'rl!(`{base_ref[0]}`, *bCh) | rl!(`{quote_ref[0]}`, *qCh) | rl!(`{hub}`, *hCh) | '
        f'for (BaseFeed <- bCh; QuoteFeed <- qCh; Hub <- hCh) {{ {body} }} | '
        'for (@(observed, initial) <- executeCh) { '
        f'deployId!({{"qualificationPairWitness": observed, "before": initial}}) | {term} }} }}'
    )
    budget = uv.PHLO
    try:
        # At most six report actions and two pair reads alongside the original
        # scenario; same per-action envelope as the previously verified hub test.
        uv.PHLO = budget + 8 * 10_000_000
        values = uv.deploy_call(wrapped, secret)
    finally:
        uv.PHLO = budget
    witnesses = [v for v in values if isinstance(v, dict) and "qualificationPairWitness" in v]
    original = [v for v in values if not (isinstance(v, dict) and "qualificationPairWitness" in v)]
    if len(witnesses) != 1 or len(original) != 1 or isinstance(original[0], dict) and "fixtureFailure" in original[0]:
        raise AssertionError(f"fresh-pair fixture failed: {values!r}")
    witness = witnesses[0]
    observed = witness["qualificationPairWitness"]
    initial = witness["before"]
    for pair in (initial, observed):
        check("same-block base price", pair["basePrice"], base_price)
        check("same-block quote price", pair["quotePrice"], quote_price)
        check("same-block exact pair rate", pair["rate"], rate)
        if any(type(pair[k]) is not int or pair[k] < 0 for k in ("baseAge", "quoteAge")):
            raise AssertionError(f"invalid observed pair ages: {pair!r}")
    if initial["fresh"] is True:
        if initial != observed or max(initial["baseAge"], initial["quoteAge"]) > max_age:
            raise AssertionError(f"inconsistent fresh precondition: {witness!r}")
    elif initial["fresh"] is not False or max(initial["baseAge"], initial["quoteAge"]) <= max_age:
        raise AssertionError(f"inconsistent stale precondition: {witness!r}")
    check("same-block pair fresh", observed["fresh"], True)
    check("same-block pair exact rate", observed["rate"], rate)
    if any(type(observed[k]) is not int or not 0 <= observed[k] <= max_age for k in ("baseAge", "quoteAge")):
        raise AssertionError(f"same-block price age exceeds {max_age}: {witness!r}")
    print(f"qualification pair {base_code}/{quote_code} {witness}")
    return original[0]


def netconfig_is_public() -> bool:
    import netconfig
    return netconfig.is_testnet() or netconfig.NODE_URL != "http://127.0.0.1:40403"
