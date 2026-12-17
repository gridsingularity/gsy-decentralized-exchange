#!/usr/bin/env python3
"""Opt-in test of the deployed EWDS receive cursor. Use only dedicated replay topics."""

import argparse
from datetime import datetime, timezone
from http.client import HTTPException
import json
import multiprocessing
import sys
import time
from urllib.parse import urlencode, urlsplit
from urllib.request import Request, urlopen
from uuid import uuid4


def request(args, query=None, body=None):
    url = args.gateway.rstrip("/") + "/api/v2/messages"
    if query is not None:
        url += "?" + urlencode(query)
    data = json.dumps(body).encode() if body is not None else None
    with urlopen(Request(url, data=data, headers={"Content-Type": "application/json"}), timeout=90) as response:
        return json.load(response)


def publish(args, topic, event_id):
    result = request(args, body={
        "fqcn": args.publish_channel, "topicName": topic, "topicOwner": args.owner,
        "topicVersion": args.version, "transactionId": event_id, "anonymousRecipient": [],
        "payload": json.dumps({"eventId": event_id}),
    })
    recipients = result["recipients"]
    if not (recipients["sent"] == recipients["total"] > 0 and recipients["failed"] == 0):
        raise ValueError(f"Delivery to replay topic {topic} was not confirmed: {recipients}")


def poll(args, cursor, amount=2, since=None):
    query = {"fqcn": args.subscribe_channel, "clientId": cursor, "amount": amount}
    if since is not None:
        query["from"] = since
    batch = request(args, query=query)
    if not isinstance(batch, list):
        raise ValueError("Gateway did not return a message list")
    pairs = []
    for msg in batch:
        if msg["topicOwner"] != args.owner or msg["topicName"] not in args.topics:
            raise ValueError("Unexpected topic or owner; use a dedicated replay channel")
        pairs.append((msg["topicName"], json.loads(msg["payload"])["eventId"]))
    return pairs


def polls(args, cursor, **kwargs):
    deadline = time.monotonic() + args.wait_seconds
    while time.monotonic() < deadline:
        yield poll(args, cursor, **kwargs)
        time.sleep(2)


def discard_batch(args, cursor, expected):
    # This process is the test observer, not a durable consumer. Only its exit
    # status crosses the fault boundary; the recovery GET never receives the body.
    for batch in polls(args, cursor):
        if batch:
            if len(batch) != 2 or set(batch) != expected:
                raise ValueError("Initial GET did not contain both probe events in one full batch")
            return
    raise ValueError("Initial GET did not observe the probe events")


def observe_recovery(batches, expected, control):
    seen = set()
    control_seen = False
    for batch in batches:
        seen.update(expected.intersection(batch))
        control_seen |= control in batch
        if control_seen and seen == expected:
            break
    return seen, control_seen


def run(args):
    cursor = "gsyreplayprobe" + uuid4().hex
    expected = {(topic, str(uuid4())) for topic in args.topics}
    # A fresh cursor may see retained messages from earlier runs. Drain it
    # before publishing, then keep this exact cursor through the restart.
    if not any(not batch for batch in polls(args, cursor, amount=100)):
        raise ValueError("Replay channel did not become idle")
    since = datetime.now(timezone.utc).isoformat(timespec="milliseconds").replace("+00:00", "Z")
    for topic, event_id in sorted(expected):
        publish(args, topic, event_id)
    time.sleep(args.settle_seconds)
    observer = multiprocessing.get_context("spawn").Process(target=discard_batch, args=(args, cursor, expected))
    observer.start()
    observer.join()
    if observer.exitcode != 0:
        raise ValueError("Lost-batch precondition not established; no replay conclusion")

    control = (args.topics[0], str(uuid4()))
    publish(args, *control)
    replay_from = since if args.mode == "from" else None
    seen, control_seen = observe_recovery(polls(args, cursor, since=replay_from), expected, control)
    outcome = ("inconclusive" if not control_seen else
               "both_redelivered" if seen == expected else "incomplete_replay")
    print(json.dumps({"result": outcome, "mode": args.mode, "clientId": cursor, "from": replay_from,
                      "waitSeconds": args.wait_seconds, "expected": sorted(expected),
                      "redelivered": sorted(seen), "controlSeen": control_seen}, indent=2))
    return {"both_redelivered": 0, "incomplete_replay": 1, "inconclusive": 2}[outcome]


def parse_args(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--mode", choices=("ordinary", "from"), required=True)
    parser.add_argument("--gateway", default="http://localhost:3009")
    parser.add_argument("--publish-channel", default="gsy.intelligent.replay.pub")
    parser.add_argument("--subscribe-channel", default="gsy.intelligent.replay.sub")
    parser.add_argument("--topics", nargs=2, default=["replayPrimaryTest", "replaySecondaryTest"])
    parser.add_argument("--owner", default="integration.apps.intelligent.auth.ewc")
    parser.add_argument("--version", default="1.0.0")
    parser.add_argument("--wait-seconds", type=int, default=60, help="Poll observation window per phase")
    parser.add_argument("--settle-seconds", type=int, default=5, help="Wait for both publications before polling")
    args = parser.parse_args(argv)
    gateway = urlsplit(args.gateway)
    if (gateway.scheme not in ("http", "https") or gateway.hostname not in ("localhost", "127.0.0.1", "::1")
            or gateway.path not in ("", "/") or gateway.query or gateway.fragment or gateway.username):
        parser.error("Use a local gateway origin, e.g. http://localhost:3009")
    names = [args.publish_channel, args.subscribe_channel, *args.topics]
    if len(set(names)) != 4 or any("replay" not in name.lower() for name in names):
        parser.error("Use distinct, dedicated channels and topics with 'replay' in each name")
    if args.wait_seconds <= 0 or args.settle_seconds < 0:
        parser.error("wait-seconds must be positive and settle-seconds nonnegative")
    return args


if __name__ == "__main__":
    try:
        sys.exit(run(parse_args()))
    except (OSError, HTTPException, KeyError, ValueError, TypeError) as error:
        print(f"Inconclusive: {error}", file=sys.stderr)
        sys.exit(2)
