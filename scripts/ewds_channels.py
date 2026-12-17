#!/usr/bin/env python3
"""Configure the GSY channels on the DDHub client gateway from the channel sheet.

The "GSY" tab of the shared "EWDS CGW Channel Configurations" workbook defines the channels;
the repo keeps a copy of only that tab, scripts/ewds_channels.xlsx. The tab has one row per
topic: a row without a Namespace continues the channel above it.

Each channel is restricted to the DIDs of the partners in its Restrictions. They come from
scripts/ewds_dids.json, which maps each partner name to its DIDs, as in the "DID Assignments"
tab of the shared workbook. The file is in .gitignore, so DIDs never enter the repo.

    ewds_channels.py --show       print the channel table (needs no DIDs)
    ewds_channels.py --dry-run    print what a run would change
    ewds_channels.py              create missing topics, create or update the channels, and
                                  name the partners' DIDs in the gateway's address book

Environment: BASE_URL (default http://localhost:3009/api/v2), EWDS_TOPIC_OWNER, MAX_ATTEMPTS
(default 6) and CHANNEL_PAUSE_SECS (default 5). Requires openpyxl (scripts/requirements.txt).
Exit code: 0 on success, 1 on errors, 2 on usage errors.
"""

import argparse
import json
import os
import re
import sys
import time
import urllib.error
import urllib.parse
import urllib.request
import warnings
from dataclasses import dataclass, field
from pathlib import Path

import openpyxl

warnings.filterwarnings("ignore", category=UserWarning, module="openpyxl")

DEFAULT_SHEET = Path(__file__).resolve().parent / "ewds_channels.xlsx"
DIDS_FILE = Path(__file__).resolve().parent / "ewds_dids.json"
TAB, SELF = "GSY", "GSY"
COLUMNS = {
    "fqcn": "Namespace (FQCN)",
    "type": "Type",
    "sender": "Sender/s",
    "recipient": "Recipient/s",
    "restrictions": "Restrictions",
    "topics": "Topics",
    "version": "Version",
}
TYPES = {"Publish": "pub", "Subscribe": "sub"}
FQCN_RE = re.compile(r"[a-z0-9.]+\.(pub|sub)")
TOPIC_RE = re.compile(r"[a-z]+([A-Z][a-z]+)*")
NON_QUERY_REQUESTS = {"facilitiesValidate"}  # request topics without the Query suffix
TEST_PAIR = ("gsy.test.pub", "gsy.test.sub")
RETRY_DELAY, MAX_RETRY_DELAY = 2.0, 30.0
HTTP_TIMEOUT = 300  # creating a channel can wait for the gateway's own broker login
TOPICS_PAGE = 100
ABBREVIATE = re.compile(
    r"(0x[0-9a-fA-F]{4})[0-9a-fA-F]+([0-9a-fA-F]{4})"
)  # DIDs that the mapping doesn't name


@dataclass
class Channel:
    fqcn: str
    type: str | None  # "pub", "sub", or None for an unknown Type
    cell: str  # where the channel starts, for messages
    topics: dict = field(default_factory=dict)  # topic name -> version, in sheet order
    senders: list = field(default_factory=list)
    recipients: list = field(default_factory=list)
    restrictions: list = field(default_factory=list)
    dids: list = field(default_factory=list)  # from scripts/ewds_dids.json


def text(value):
    return "" if value is None else str(value).strip()


def add_names(target, value):
    """Add the partner names of a cell (comma- or newline-separated) that `target` lacks."""
    target += [
        name for name in (n.strip() for n in re.split(r"[,\n]", text(value))) if name and name not in target
    ]


def open_tab(path, tab, headers, errors):
    """The tab and the column of each header, found by its text in row 1."""
    with open(path, "rb") as file:  # openpyxl leaves a file it opens itself open
        wb = openpyxl.load_workbook(file, data_only=True)
    if tab not in wb.sheetnames:
        errors.append(f"{path}: no '{tab}' tab")
        return None, {}
    ws = wb[tab]
    found = {}
    for cell in ws[1]:
        found.setdefault(text(cell.value), cell.column)
    missing = [header for header in headers.values() if header not in found]
    errors += [f"{tab}: no column with the header '{header}' in row 1" for header in missing]
    return None if missing else ws, {key: found[header] for key, header in headers.items() if header in found}


def read_sheet(path):
    """The channels of the GSY tab, with the errors and warnings of its rows."""
    errors, warns, channels = [], [], []
    ws, columns = open_tab(path, TAB, COLUMNS, errors)
    for row in range(2, ws.max_row + 1) if ws else []:
        cells = {key: ws.cell(row, column) for key, column in columns.items()}
        value = {key: cell.value for key, cell in cells.items()}
        ref = {key: f"{TAB}!{cell.coordinate}" for key, cell in cells.items()}
        fqcn, type_text = text(value["fqcn"]), text(value["type"])
        if fqcn:
            channels.append(Channel(fqcn, TYPES.get(type_text), ref["fqcn"]))
            if not FQCN_RE.fullmatch(fqcn):
                errors.append(
                    f"{ref['fqcn']}: channel name '{fqcn}' must use only [a-z0-9.] and end in .pub or .sub"
                )
            if channels[-1].type is None:
                errors.append(f"{ref['type']}: Type '{type_text}' must be Publish or Subscribe")
            elif not fqcn.endswith("." + channels[-1].type):
                errors.append(f"{ref['fqcn']}: a {type_text} channel's name must end in .{channels[-1].type}")
        elif not any(text(v) for v in value.values()):
            continue
        elif type_text:
            errors.append(f"{ref['type']}: a row with a Type needs a Namespace")
            continue
        elif not channels:
            errors.append(
                f"{ref['fqcn']}: a row without a Namespace continues the channel above, but there is none"
            )
            continue

        channel = channels[-1]
        add_names(channel.senders, value["sender"])
        add_names(channel.recipients, value["recipient"])
        add_names(channel.restrictions, value["restrictions"])
        version = text(value["version"]) or "1.0.0"
        for line in str(value["topics"] or "").splitlines():
            topic = line.strip()
            if not topic:
                continue
            if topic != line:
                warns.append(f"{ref['topics']}: trimmed the whitespace around topic '{topic}'")
            if not TOPIC_RE.fullmatch(topic):
                problem = "contains a space" if re.search(r"\s", topic) else "must be lowerCamelCase"
                errors.append(f"{ref['topics']}: topic '{topic}' {problem}")
            if topic in channel.topics:
                errors.append(f"{ref['topics']}: topic '{topic}' appears twice on {channel.fqcn}")
            channel.topics[topic] = version
    return channels, errors, warns


def lint(channels):
    """Errors of the rules that look at whole channels and at several channels."""
    errors, by_fqcn, versions = [], {}, {}
    for channel in channels:
        if channel.fqcn in by_fqcn:
            errors.append(
                f"{channel.cell}: channel {channel.fqcn} appears twice (also at {by_fqcn[channel.fqcn].cell})"
            )
        by_fqcn.setdefault(channel.fqcn, channel)
        for topic, version in channel.topics.items():
            first_version, first = versions.setdefault(topic, (version, channel))
            if version != first_version:
                errors.append(
                    f"{channel.cell}: topic {topic} has version {version} on {channel.fqcn} "
                    f"but {first_version} on {first.fqcn}"
                )
        if channel.type is None:
            continue
        sides = [(channel.senders, "Sender/s"), (channel.recipients, "Recipient/s")]
        (ours, our_column), (theirs, their_column) = sides if channel.type == "pub" else sides[::-1]
        if ours != [SELF]:
            found = ", ".join(ours) or "empty"
            errors.append(f"{channel.cell}: {our_column} of {channel.fqcn} must be {SELF}, not {found}")
        if not channel.restrictions:
            errors.append(f"{channel.cell}: {channel.fqcn} has no partner in Restrictions")
        elif set(theirs) != set(channel.restrictions):
            restrictions = ", ".join(channel.restrictions)
            errors.append(
                f"{channel.cell}: {their_column} of {channel.fqcn} "
                f"must equal its Restrictions ({restrictions})"
            )

    for channel in by_fqcn.values():
        if channel.type != "sub":
            continue
        pub_fqcn = channel.fqcn.removesuffix(".sub") + ".pub"
        pub = by_fqcn.get(pub_fqcn)
        for topic in channel.topics:
            is_request = topic.endswith("Query") or topic in NON_QUERY_REQUESTS
            if is_request and topic + "Response" not in (pub.topics if pub else {}):
                errors.append(
                    f"{channel.cell}: request {topic} on {channel.fqcn} needs {topic}Response on {pub_fqcn}"
                )
        if (
            pub
            and set(channel.restrictions) == {SELF} == set(pub.restrictions)
            and set(channel.topics) != set(pub.topics)
        ):
            only_pub = ", ".join(t for t in pub.topics if t not in channel.topics) or "-"
            only_sub = ", ".join(t for t in channel.topics if t not in pub.topics) or "-"
            difference = f"only on {pub_fqcn}: {only_pub}; only on {channel.fqcn}: {only_sub}"
            errors.append(
                f"{channel.cell}: the {SELF}-only pair {pub_fqcn} / {channel.fqcn} "
                f"must carry the same topics ({difference})"
            )
    return errors


def load_dids(path):
    """Partner name -> DIDs, from the JSON file, and the errors."""
    try:
        with open(path) as file:
            dids = json.load(file)
    except FileNotFoundError:
        return {}, [
            f"{path} is missing: write the DIDs from the shared workbook into it (docs/setup/docker.md)"
        ]
    except json.JSONDecodeError as error:
        return {}, [f"{path}: {error}"]
    if not isinstance(dids, dict) or not all(
        isinstance(values, list) and all(isinstance(did, str) for did in values) for values in dids.values()
    ):
        return {}, [f'{path} must map each partner name to a list of DIDs: {{"TUM": ["did:ethr:ewc:0x…"]}}']
    # The names become address book contacts, which the gateway accepts with 3 to 255 characters.
    errors = [
        f"{path}: partner name '{name}' must have 3 to 255 characters"
        for name in dids
        if not 3 <= len(name) <= 255
    ]
    return dids, errors


def resolve_dids(channels, dids):
    """Set each channel's DIDs from its Restrictions; returns the errors."""
    errors = []
    for channel in channels:
        channel.dids = []
        for name in channel.restrictions:
            if not dids.get(name):
                problem = "has no DID" if name in dids else "is missing"
                errors.append(f"{channel.cell}: partner '{name}' {problem} in {DIDS_FILE.name}")
            channel.dids += [did for did in dids.get(name) or [] if did not in channel.dids]
    return errors


def test_name(topic):
    """ordersQuery -> ordersQueryTest, ordersQueryResponse -> ordersQueryTestResponse."""
    return topic.removesuffix("Response") + "TestResponse" if topic.endswith("Response") else topic + "Test"


def test_pair(channels):
    """The GSY-only e2e pair, carrying the test variant of every topic of `channels`."""
    topics = {}
    for channel in channels:
        for topic, version in channel.topics.items():
            topics.setdefault(test_name(topic), version)
    return [
        Channel(fqcn, kind, "--test-channels", dict(topics), [SELF], [SELF], [SELF])
        for fqcn, kind in zip(TEST_PAIR, ("pub", "sub"))
    ]


def show(channels):
    print("| Channel | Type | Restrictions | Topics (version) |\n|---|---|---|---|")
    for channel in channels:
        topics = (
            ", ".join(f"{topic} ({version})" for topic, version in channel.topics.items())
            or "none (not created)"
        )
        print(f"| {channel.fqcn} | {channel.type} | {', '.join(channel.restrictions)} | {topics} |")


class GatewayError(Exception):
    pass


class Gateway:
    def __init__(self, base_url, owner, attempts):
        self.base_url, self.owner, self.attempts = base_url.rstrip("/"), owner, attempts

    def call(self, method, path, body=None, missing_ok=False):
        """The JSON answer, or None for a missing channel when missing_ok.

        Retries 429s (also the broker's 429 wrapped in a 400), 5xx and connection errors with
        backoff; any other failure raises GatewayError.
        """
        delay = RETRY_DELAY
        data = None if body is None else json.dumps(body).encode()
        headers = {"accept": "application/json", "Content-Type": "application/json"}
        for attempt in range(1, self.attempts + 1):
            try:
                request = urllib.request.Request(self.base_url + path, data, headers, method=method)
                with urllib.request.urlopen(request, timeout=HTTP_TIMEOUT) as response:
                    answer = response.read().decode()
                return json.loads(answer) if answer.strip() else None
            except urllib.error.HTTPError as error:
                status, answer = error.code, error.read().decode("utf-8", "replace")
            except OSError as error:  # connection errors and timeouts
                status, answer = None, str(error)
            if missing_ok and "CHANNEL::NOT_FOUND" in answer:
                return None
            retryable = (
                status is None or status == 429 or status >= 500 or "status code 429" in answer.lower()
            )
            if not retryable or attempt == self.attempts:
                raise GatewayError(
                    f"{method} {path} -> HTTP {status or 'error'} after {attempt} attempt(s): {answer[:500]}"
                )
            retry = f"retry {attempt}/{self.attempts - 1} in {delay:g}s"
            print(f"  {method} {path} -> HTTP {status or 'error'}, {retry}", file=sys.stderr)
            time.sleep(delay)
            delay = min(delay * 2, MAX_RETRY_DELAY)

    def topics(self):
        """Name -> version of each of the owner's topics."""
        topics, page = {}, 1
        while True:
            query = urllib.parse.urlencode({"owner": self.owner, "limit": TOPICS_PAGE, "page": page})
            answer = self.call("GET", f"/topics?{query}")
            records = answer.get("records", []) if isinstance(answer, dict) else answer or []
            known = len(topics)
            for record in records:
                topics.setdefault(record.get("name"), record.get("version"))
            if not isinstance(answer, dict) or len(records) < TOPICS_PAGE or len(topics) == known:
                return topics
            page += 1

    def channel(self, fqcn):
        return self.call("GET", f"/channels/{urllib.parse.quote(fqcn, safe='')}", missing_ok=True)


def create_topics(gateway, channels, dry_run):
    """Create the sheet's topics that the gateway lacks."""
    wanted = {}
    for channel in channels:
        for topic, version in channel.topics.items():
            wanted.setdefault(topic, version)
    existing = gateway.topics() if wanted else {}
    for topic, version in wanted.items():
        if topic not in existing:
            print(f"create topic {topic} {version}")
            if not dry_run:
                topic_body = {
                    "name": topic,
                    "schemaType": "JSD7",
                    "schema": "{}",
                    "version": version,
                    "owner": gateway.owner,
                    "tags": [],
                }
                gateway.call("POST", "/topics", topic_body)
        elif existing[topic] not in (None, version):
            message = f"topic {topic} has version {existing[topic]} on the gateway, the sheet says {version}"
            print(f"warning: {message}", file=sys.stderr)


def desired_config(channel, owner):
    """The channel as the sheet and the DID mapping define it."""
    return {
        "type": channel.type,
        "payloadEncryption": False,
        "conditions": {
            "dids": channel.dids,
            "roles": [],
            "topics": [{"topicName": topic, "owner": owner} for topic in channel.topics],
            "responseTopics": [],
        },
    }


def changes(current, desired, labels):
    """What changes from the gateway's channel to the desired one, as readable lines."""
    lines = []
    for name in ("type", "payloadEncryption"):
        if current and current.get(name) != desired[name]:
            lines.append(f"{name}: {json.dumps(current.get(name))} -> {json.dumps(desired[name])}")
    before, after = (current or {}).get("conditions") or {}, desired["conditions"]
    for name, key, shown in (
        ("dids", str.lower, lambda did: labels.get(did.lower()) or ABBREVIATE.sub(r"\1…\2", did)),
        ("roles", str, str),
        (
            "topics",
            lambda topic: (topic.get("topicName"), topic.get("owner")),
            lambda topic: topic.get("topicName"),
        ),
        ("responseTopics", json.dumps, json.dumps),
    ):
        old, new = before.get(name) or [], after[name]
        for sign, items, other in (("+", new, old), ("-", old, new)):
            other_keys = {key(item) for item in other}
            listed = [shown(item) for item in items if key(item) not in other_keys]
            if listed:
                lines.append(f"{sign} {name}: {', '.join(listed)}")
    return lines


def apply_contacts(gateway, dids, dry_run):
    """Name each DID of the mapping after its partner in the gateway's address book, which the
    gateway UI shows; prints only the contacts that change. Contacts of other DIDs are left
    alone, and nothing is deleted."""
    contacts = {contact["did"].lower(): contact for contact in gateway.call("GET", "/contacts") or []}
    for name, values in dids.items():
        for did in values:
            contact = contacts.get(did.lower())
            if contact is None:
                print(f"create contact {name}")
                if not dry_run:
                    gateway.call("POST", "/contacts", {"did": did, "alias": name})
            elif contact.get("alias") != name:
                print(f"rename contact {contact.get('alias')} -> {name}")
                if not dry_run:
                    path = f"/contacts/{urllib.parse.quote(contact['did'], safe='')}"
                    gateway.call("PUT", path, {"alias": name})


def apply(gateway, channels, dry_run, pause, labels):
    """Create missing topics, then create or update the channels; prints each change."""
    create_topics(gateway, channels, dry_run)
    wrote = False
    for channel in channels:
        current = gateway.channel(channel.fqcn)
        if not channel.topics:
            state = "left as it is on the gateway" if current else "not created"
            print(f"skip {channel.fqcn}: no topics in the sheet, {state}")
            continue
        desired = desired_config(channel, gateway.owner)
        lines = changes(current, desired, labels)
        if current is not None and not lines:
            print(f"unchanged {channel.fqcn}")
            continue
        action = f"update {channel.fqcn}" if current else f"create {channel.fqcn} ({channel.type})"
        print(action + "".join(f"\n    {line}" for line in lines))
        if dry_run:
            continue
        if wrote:
            time.sleep(pause)  # spread the writes, against 429s
        wrote = True
        if current:
            gateway.call("PUT", f"/channels/{urllib.parse.quote(channel.fqcn, safe='')}", desired)
        else:
            gateway.call("POST", "/channels", {"fqcn": channel.fqcn, **desired})


def main(argv=None):
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    parser.add_argument(
        "--sheet", type=Path, default=DEFAULT_SHEET, help="channel sheet (default: the repo copy)"
    )
    parser.add_argument("--show", action="store_true", help="print the channel table and stop")
    parser.add_argument("--dry-run", action="store_true", help="print the changes without making them")
    parser.add_argument("--channel", action="append", default=[], metavar="FQCN", help="only this channel")
    parser.add_argument(
        "--test-channels", action="store_true", help="add the pair gsy.test.pub / gsy.test.sub"
    )
    args = parser.parse_args(argv)
    try:
        attempts = int(os.environ.get("MAX_ATTEMPTS") or 6)
        pause = float(os.environ.get("CHANNEL_PAUSE_SECS") or 5)
    except ValueError:
        parser.error("MAX_ATTEMPTS and CHANNEL_PAUSE_SECS must be numbers")

    dids, labels = {}, {}
    try:
        channels, errors, warns = read_sheet(args.sheet)
        errors += lint(channels)
        if args.test_channels:
            channels += test_pair(channels)
        if not args.show:  # only the gateway needs the DIDs
            dids, dids_errors = load_dids(DIDS_FILE)
            errors += dids_errors or resolve_dids(channels, dids)
            labels = {did.lower(): name for name, values in dids.items() for did in values}
    except (OSError, ValueError) as error:
        print(f"error: {error}", file=sys.stderr)
        return 1
    for message in [f"warning: {w}" for w in warns] + [f"error: {e}" for e in errors]:
        print(message, file=sys.stderr)
    if errors:
        print(f"{len(errors)} error(s); nothing was changed on the gateway.", file=sys.stderr)
        return 1

    unknown = [fqcn for fqcn in args.channel if fqcn not in {channel.fqcn for channel in channels}]
    if unknown:
        parser.error(f"unknown channel(s): {', '.join(unknown)}")
    selected = [channel for channel in channels if not args.channel or channel.fqcn in args.channel]
    if args.show:
        show(selected)
        return 0

    base_url = os.environ.get("BASE_URL") or "http://localhost:3009/api/v2"
    owner = os.environ.get("EWDS_TOPIC_OWNER") or "integration.apps.intelligent.auth.ewc"
    gateway = Gateway(base_url, owner, attempts)
    try:
        if args.dry_run:
            print("Dry run: nothing is changed on the gateway.")
        apply_contacts(gateway, dids, args.dry_run)
        apply(gateway, selected, args.dry_run, pause, labels)
    except GatewayError as error:
        print(f"error: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
