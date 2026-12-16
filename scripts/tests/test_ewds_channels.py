"""Offline tests for scripts/ewds_channels.py.

The workbooks are built in the tests, the DIDs are made up, and the gateway is an in-memory
stub on localhost.
"""

import contextlib
import importlib.util
import io
import json
import os
import tempfile
import threading
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from unittest.mock import patch
from urllib.parse import parse_qs, unquote, urlparse

import openpyxl

spec = importlib.util.spec_from_file_location(
    "ewds", Path(__file__).resolve().parents[1] / "ewds_channels.py"
)
ewds = importlib.util.module_from_spec(spec)
spec.loader.exec_module(ewds)

OWNER = "integration.apps.intelligent.auth.ewc"
TUM_DID, HSLU_DID, HSLU_ALT_DID, GV_DID, GSY_DID, OTHER_DID = (f"did:ethr:ewc:0x{d * 40}" for d in "123456")
DIDS = {"TUM": [TUM_DID], "HSLU": [HSLU_DID, HSLU_ALT_DID], "GREENVOLT": [GV_DID], "GSY": [GSY_DID]}
CONTACTS = {did: name for name, values in DIDS.items() for did in values}  # the address book, DID -> alias
HEADER = [
    "Namespace (FQCN)",
    "Mode",
    "Type",
    "Sender/s",
    "Recipient/s",
    "Restrictions",
    "Topics",
    "Version",
    "Comments",
]
COLUMNS = ["fqcn", "mode", "type", "sender", "recipient", "restrictions", "topics", "version", "comments"]


def channel_rows(fqcn, partner, topics, version="1.0.0"):
    """One row per topic; the Namespace, Mode and Type only on the first, as in the shared workbook."""
    publish = fqcn.endswith(".pub")
    sender, recipient = ("GSY", partner) if publish else (partner, "GSY")
    rows = []
    for i, topic in enumerate(topics or [None]):
        first = [fqcn, "Messaging", "Publish" if publish else "Subscribe"] if i == 0 else [None] * 3
        rows.append(first + [sender, recipient, partner, topic, version if topic else None, None])
    return rows


# Sheet rows 2-12.
ROWS = [
    *channel_rows("fos.pub", "TUM", ["orderEvent", "ordersQueryResponse"]),  # 2-3
    *channel_rows("fos.sub", "TUM", ["newOrdersEvent", "ordersQuery"]),  # 4-5
    *channel_rows("hslu.pub", "HSLU", []),  # 6
    *channel_rows("hslu.sub", "HSLU", ["communityEvent"]),  # 7
    *channel_rows("greenvolt.sub", "GREENVOLT", ["communityEvent"]),  # 8
    *channel_rows("gsy.pub", "GSY", ["idsQuery", "idsQueryResponse"]),  # 9-10
    *channel_rows("gsy.sub", "GSY", ["idsQuery", "idsQueryResponse"]),  # 11-12
]
ALL_TOPICS = [
    "orderEvent",
    "ordersQueryResponse",
    "newOrdersEvent",
    "ordersQuery",
    "communityEvent",
    "idsQuery",
    "idsQueryResponse",
]


def edit(sheet_row, rows=ROWS, **values):
    """`rows` with some cells of one sheet row replaced."""
    rows = [list(r) for r in rows]
    for column, value in values.items():
        rows[sheet_row - 2][COLUMNS.index(column)] = value
    return rows


def write_workbook(path, tabs):
    wb = openpyxl.Workbook()
    wb.remove(wb.active)
    for title, rows in tabs.items():
        ws = wb.create_sheet(title)
        for values in rows:
            ws.append(values)
    wb.save(path)
    return str(path)


def desired(fqcn, dids, topics):
    conditions = {"dids": dids, "roles": [], "topics": [{"topicName": t, "owner": OWNER} for t in topics]}
    kind = fqcn.rsplit(".", 1)[1]
    return {
        "fqcn": fqcn,
        "type": kind,
        "payloadEncryption": False,
        "conditions": conditions | {"responseTopics": []},
    }


SHEET_CHANNELS = [
    desired("fos.pub", [TUM_DID], ["orderEvent", "ordersQueryResponse"]),
    desired("fos.sub", [TUM_DID], ["newOrdersEvent", "ordersQuery"]),
    desired("hslu.sub", [HSLU_DID, HSLU_ALT_DID], ["communityEvent"]),
    desired("greenvolt.sub", [GV_DID], ["communityEvent"]),
    desired("gsy.pub", [GSY_DID], ["idsQuery", "idsQueryResponse"]),
    desired("gsy.sub", [GSY_DID], ["idsQuery", "idsQueryResponse"]),
]


def put(channel):
    """The request that makes the gateway's channel equal `channel`."""
    return ("PUT", f"/api/v2/channels/{channel['fqcn']}", {k: v for k, v in channel.items() if k != "fqcn"})


class WorkbookCase(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.dir = Path(tmp.name)

    def sheet(self, rows=ROWS, header=HEADER):
        return write_workbook(self.dir / "sheet.xlsx", {"GSY": [header, *rows]})

    def dids(self, dids=DIDS):
        path = self.dir / "ewds_dids.json"
        path.write_text(json.dumps(dids))
        return path

    def read(self, rows=ROWS, dids=DIDS, header=HEADER):
        """The channels by name, and every error with the DIDs resolved."""
        channels, errors, _ = ewds.read_sheet(self.sheet(rows, header))
        found, dids_errors = ewds.load_dids(self.dids(dids))
        errors += ewds.lint(channels) + (dids_errors or ewds.resolve_dids(channels, found))
        return {channel.fqcn: channel for channel in channels}, errors


class SheetTests(WorkbookCase):
    def test_reads_one_row_per_topic(self):
        channels, errors = self.read()
        self.assertEqual(errors, [])
        self.assertEqual(
            list(channels),
            ["fos.pub", "fos.sub", "hslu.pub", "hslu.sub", "greenvolt.sub", "gsy.pub", "gsy.sub"],
        )
        fos_pub = channels["fos.pub"]
        self.assertEqual((fos_pub.type, fos_pub.cell, fos_pub.restrictions), ("pub", "GSY!A2", ["TUM"]))
        self.assertEqual(fos_pub.topics, {"orderEvent": "1.0.0", "ordersQueryResponse": "1.0.0"})
        self.assertEqual(channels["hslu.pub"].topics, {})

    def test_each_row_has_its_version(self):
        channels, errors = self.read(edit(3, version="2.0.0"))
        self.assertEqual(channels["fos.pub"].topics, {"orderEvent": "1.0.0", "ordersQueryResponse": "2.0.0"})

    def test_several_topics_in_one_cell_share_its_version(self):
        rows = edit(2, topics="orderEvent\nordersQueryResponse ", version="2.0.0")
        channels, errors = self.read(rows[:1] + rows[2:])
        self.assertEqual(channels["fos.pub"].topics, {"orderEvent": "2.0.0", "ordersQueryResponse": "2.0.0"})

    def test_empty_version_means_1_0_0(self):
        self.assertEqual(self.read(edit(7, version=None))[0]["hslu.sub"].topics, {"communityEvent": "1.0.0"})

    def test_trims_topics_with_a_warning(self):
        channels, errors, warns = ewds.read_sheet(self.sheet(edit(5, topics=" ordersQuery\n\n")))
        self.assertEqual((errors, list(channels[1].topics)), ([], ["newOrdersEvent", "ordersQuery"]))
        self.assertEqual(warns, ["GSY!G5: trimmed the whitespace around topic 'ordersQuery'"])

    def test_finds_columns_by_their_header_text(self):
        order = [8, 6, 0, 5, 2, 4, 3, 7, 1]
        rows = [[r[i] for i in order] + ["1s"] for r in ROWS]
        channels, errors, _ = ewds.read_sheet(
            self.sheet(rows, [HEADER[i] for i in order] + ["Fetching Interval"])
        )
        self.assertEqual(errors, [])
        self.assertEqual(
            {c.fqcn: c.topics for c in channels}, {k: c.topics for k, c in self.read()[0].items()}
        )

    def test_skips_empty_and_comment_only_rows(self):
        rows = [*ROWS[:1], [None] * 8 + ["a remark"], [None] * 9, *ROWS[1:]]
        self.assertEqual(self.read(rows)[0]["fos.pub"].topics, self.read()[0]["fos.pub"].topics)

    def test_continuation_rows_add_restrictions(self):
        rows = [*ROWS[:2], [None, None, None, None, "HSLU", "HSLU", None, None, None], *ROWS[2:]]
        channels, errors = self.read(rows)
        self.assertEqual(errors, [])
        self.assertEqual(channels["fos.pub"].restrictions, ["TUM", "HSLU"])
        self.assertEqual(channels["fos.pub"].dids, [TUM_DID, HSLU_DID, HSLU_ALT_DID])


class LintTests(WorkbookCase):
    def assert_error(self, fragment, **sheet):
        errors = self.read(**sheet)[1]
        self.assertTrue(any(fragment in error for error in errors), f"no {fragment!r} in {errors}")

    def test_sheet_rules(self):
        pair = edit(10, topics="marketsQuery")
        twice = [*ROWS, *channel_rows("fos.pub", "TUM", ["tradeEvent"])]
        cases = [
            (edit(6, type="Publishing"), "GSY!C6: Type 'Publishing' must be Publish or Subscribe"),
            (edit(6, type="Subscribe"), "GSY!A6: a Subscribe channel's name must end in .sub"),
            (edit(6, fqcn="HSLU.pub"), "GSY!A6: channel name 'HSLU.pub' must use only [a-z0-9.]"),
            (edit(7, topics="community Event"), "GSY!G7: topic 'community Event' contains a space"),
            (edit(7, topics="community_event"), "GSY!G7: topic 'community_event' must be lowerCamelCase"),
            (edit(3, topics="orderEvent"), "GSY!G3: topic 'orderEvent' appears twice on fos.pub"),
            (edit(3, type="Publish"), "GSY!C3: a row with a Type needs a Namespace"),
            (ROWS[1:], "GSY!A2: a row without a Namespace continues the channel above, but there is none"),
            (edit(3, sender="TUM"), "GSY!A2: Sender/s of fos.pub must be GSY, not GSY, TUM"),
            (edit(4, recipient="TUM"), "GSY!A4: Recipient/s of fos.sub must be GSY, not TUM, GSY"),
            (edit(2, recipient="R2M"), "GSY!A2: Recipient/s of fos.pub must equal its Restrictions (TUM)"),
            (edit(6, restrictions=None, recipient=None), "GSY!A6: hslu.pub has no partner in Restrictions"),
            (
                edit(3, topics=None),
                "GSY!A4: request ordersQuery on fos.sub needs ordersQueryResponse on fos.pub",
            ),
            (ROWS[2:], "GSY!A2: request ordersQuery on fos.sub needs ordersQueryResponse on fos.pub"),
            (edit(7, topics="facilitiesValidate"), "needs facilitiesValidateResponse on hslu.pub"),
            (pair, "gsy.pub / gsy.sub must carry the same topics (only on gsy.pub: marketsQuery; "),
            (twice, "GSY!A13: channel fos.pub appears twice (also at GSY!A2)"),
            (
                edit(8, version="2.0.0"),
                "communityEvent has version 2.0.0 on greenvolt.sub but 1.0.0 on hslu.sub",
            ),
            (
                edit(7, restrictions="CELL", sender="CELL"),
                "GSY!A7: partner 'CELL' is missing in ewds_dids.json",
            ),
        ]
        for rows, fragment in cases:
            with self.subTest(fragment):
                self.assert_error(fragment, rows=rows)

    def test_missing_header(self):
        header = [h if h != "Topics" else "Topic" for h in HEADER]
        self.assert_error("GSY: no column with the header 'Topics' in row 1", header=header)

    def test_did_rules(self):
        no_did = {**DIDS, "HSLU": []}
        self.assert_error("GSY!A6: partner 'HSLU' has no DID in ewds_dids.json", dids=no_did)
        cases = [
            (["did:ethr:ewc:0x1"], "must map each partner name to a list of DIDs"),
            ({"TUM": TUM_DID}, "must map each partner name to a list of DIDs"),
        ]
        for dids, fragment in cases:
            with self.subTest(dids):
                self.assertIn(fragment, ewds.load_dids(self.dids(dids))[1][0])
        self.assertIn("absent.json is missing", ewds.load_dids(self.dir / "absent.json")[1][0])
        short = ewds.load_dids(self.dids({**DIDS, "UG": [OTHER_DID]}))[1]
        self.assertEqual(
            short, [f"{self.dir / 'ewds_dids.json'}: partner name 'UG' must have 3 to 255 characters"]
        )
        (self.dir / "broken.json").write_text("{")
        self.assertIn("broken.json: Expecting property name", ewds.load_dids(self.dir / "broken.json")[1][0])


class TestChannelTests(WorkbookCase):
    def test_test_names(self):
        names = {
            "ordersQuery": "ordersQueryTest",
            "ordersQueryResponse": "ordersQueryTestResponse",
            "orderEvent": "orderEventTest",
            "facilitiesValidateResponse": "facilitiesValidateTestResponse",
        }
        self.assertEqual({name: ewds.test_name(name) for name in names}, names)

    def test_pair_carries_the_test_variant_of_every_topic(self):
        pub, sub = ewds.test_pair(list(self.read()[0].values()))
        topics = [ewds.test_name(t) for t in ALL_TOPICS]
        self.assertEqual(
            [(c.fqcn, c.type, list(c.topics)) for c in (pub, sub)],
            [
                ("gsy.test.pub", "pub", topics),
                ("gsy.test.sub", "sub", topics),
            ],
        )
        self.assertEqual((pub.restrictions, sub.restrictions), (["GSY"], ["GSY"]))


class StubGateway:
    """In-memory client gateway on localhost that records every request."""

    def __init__(self, channels=(), topics=(), failures=(), contacts=CONTACTS):
        self.channels, self.topics, self.requests = {}, {name: "1.0.0" for name in topics}, []
        self.contacts = dict(contacts)  # by default already as the DID mapping names them
        self.failures = list(failures)  # (status, body) answers to the next requests
        for channel in channels:
            self.store(channel)
        stub = self

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, *args):
                pass

            def do_GET(self):
                stub.handle(self)

            do_POST = do_PUT = do_GET

        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        threading.Thread(target=self.server.serve_forever, daemon=True).start()
        self.base_url = f"http://127.0.0.1:{self.server.server_address[1]}/api/v2"

    def close(self):
        self.server.shutdown()
        self.server.server_close()

    def writes(self):
        return [(method, path, body) for method, path, body in self.requests if method != "GET"]

    def store(self, channel):
        """Keep a channel the way the gateway returns it: extra fields, no empty dids."""
        conditions = dict(channel["conditions"])
        conditions["topics"] = [{**t, "topicId": "id", "schemaType": "JSD7"} for t in conditions["topics"]]
        if not conditions.get("dids"):
            conditions.pop("dids", None)
        self.channels[channel["fqcn"]] = {**channel, "conditions": conditions, "messageForms": False}

    def handle(self, handler):
        method, url = handler.command, urlparse(handler.path)
        length = int(handler.headers.get("Content-Length") or 0)
        body = json.loads(handler.rfile.read(length)) if length else None
        self.requests.append((method, unquote(url.path), body))
        path = unquote(url.path).removeprefix("/api/v2")
        if self.failures:
            status, answer = self.failures.pop(0)
        elif path == "/contacts" and method == "GET":
            status, answer = 200, [{"did": did, "alias": alias} for did, alias in self.contacts.items()]
        elif path == "/contacts":
            self.contacts[body["did"]] = body["alias"]
            status, answer = 201, None
        elif path.startswith("/contacts/"):
            self.contacts[path.removeprefix("/contacts/")] = body["alias"]
            status, answer = 200, None
        elif path == "/topics" and method == "GET":
            query = parse_qs(url.query)
            limit, page = int(query["limit"][0]), int(query["page"][0])
            records = [
                {"name": n, "version": self.topics[n]}
                for n in sorted(self.topics)[(page - 1) * limit :][:limit]
            ]
            status, answer = 200, {"limit": limit, "count": len(records), "page": page, "records": records}
        elif path == "/topics":
            self.topics[body["name"]] = body["version"]
            status, answer = 201, body
        elif path == "/channels":
            self.store(body)
            status, answer = 201, body
        elif path.removeprefix("/channels/") not in self.channels:
            status, answer = 400, {"err": {"code": "CHANNEL::NOT_FOUND", "reason": "Channel not found"}}
        else:
            fqcn = path.removeprefix("/channels/")
            if method == "PUT":
                self.store({"fqcn": fqcn, **body})
            status, answer = 200, self.channels[fqcn]
        data = json.dumps(answer).encode()
        handler.send_response(status)
        handler.send_header("Content-Length", str(len(data)))
        handler.end_headers()
        handler.wfile.write(data)


class GatewayTests(WorkbookCase):
    def setUp(self):
        super().setUp()
        patchers = [patch.object(ewds, "RETRY_DELAY", 0), patch.dict(os.environ, {"no_proxy": "*"})]
        patchers.append(patch.object(ewds, "TOPICS_PAGE", 3))  # every run reads several pages
        for patcher in patchers:
            patcher.start()
            self.addCleanup(patcher.stop)

    def gateway(self, **kwargs):
        gateway = StubGateway(**kwargs)
        self.addCleanup(gateway.close)
        return gateway

    def run_script(self, gateway, *args, rows=ROWS, dids_file=None):
        env = {
            "BASE_URL": gateway.base_url,
            "EWDS_TOPIC_OWNER": OWNER,
            "MAX_ATTEMPTS": "3",
            "CHANNEL_PAUSE_SECS": "0",
        }
        out, err = io.StringIO(), io.StringIO()
        with (
            patch.dict(os.environ, env),
            patch.object(ewds, "DIDS_FILE", dids_file or self.dids()),
            contextlib.redirect_stdout(out),
            contextlib.redirect_stderr(err),
        ):
            try:
                code = ewds.main(["--sheet", self.sheet(rows), *args])
            except SystemExit as exit:
                code = exit.code
        return code, out.getvalue(), err.getvalue()

    def posts(self, gateway, path):
        return [body for method, request_path, body in gateway.writes() if request_path == path]

    def test_creates_topics_and_channels(self):
        gateway = self.gateway()
        code, out, err = self.run_script(gateway)
        self.assertEqual(code, 0, err)
        topics = self.posts(gateway, "/api/v2/topics")
        self.assertEqual([t["name"] for t in topics], ALL_TOPICS)
        topic = {
            "name": "orderEvent",
            "schemaType": "JSD7",
            "schema": "{}",
            "version": "1.0.0",
            "owner": OWNER,
        }
        self.assertEqual(topics[0], {**topic, "tags": []})
        self.assertEqual(self.posts(gateway, "/api/v2/channels"), SHEET_CHANNELS)
        self.assertIn(
            "create fos.pub (pub)\n    + dids: TUM\n    + topics: orderEvent, ordersQueryResponse\n", out
        )
        self.assertIn("skip hslu.pub: no topics in the sheet, not created", out)
        self.assertNotIn("did:", out + err)

    def test_updates_a_channel_to_the_sheet_and_the_dids(self):
        old = desired("fos.pub", [OTHER_DID], ["orderEvent", "community"])
        old["conditions"]["roles"], old["payloadEncryption"] = ["user.roles.x"], True
        gateway = self.gateway(channels=[old], topics=ALL_TOPICS)
        code, out, err = self.run_script(gateway, "--channel", "fos.pub")
        self.assertEqual(code, 0, err)
        self.assertEqual(gateway.writes(), [put(SHEET_CHANNELS[0])])
        self.assertEqual(
            out,
            "update fos.pub\n    payloadEncryption: true -> false\n    + dids: TUM\n"
            "    - dids: did:ethr:ewc:0x6666…6666\n    - roles: user.roles.x\n"
            "    + topics: ordersQueryResponse\n    - topics: community\n",
        )

    def test_unchanged_channels_are_not_written(self):
        gateway = self.gateway(channels=SHEET_CHANNELS, topics=ALL_TOPICS)
        code, out, err = self.run_script(gateway)
        self.assertEqual((code, gateway.writes()), (0, []), err)
        self.assertIn("unchanged fos.pub", out)

    def test_dry_run_only_reads(self):
        gateway = self.gateway()
        code, out, err = self.run_script(gateway, "--dry-run")
        self.assertEqual((code, gateway.writes()), (0, []), err)
        self.assertIn("create topic orderEvent 1.0.0", out)
        self.assertIn("create fos.pub (pub)\n    + dids: TUM\n", out)

    def test_names_the_dids_in_the_address_book(self):
        contacts = {TUM_DID: "FOS", OTHER_DID: "Someone"}
        gateway = self.gateway(channels=SHEET_CHANNELS, topics=ALL_TOPICS, contacts=contacts)
        code, out, err = self.run_script(gateway, "--dry-run")
        self.assertEqual((code, gateway.writes()), (0, []), err)
        code, out, err = self.run_script(gateway)
        self.assertEqual(code, 0, err)
        self.assertEqual(gateway.contacts, {**CONTACTS, OTHER_DID: "Someone"})
        self.assertEqual(gateway.writes()[0], ("PUT", f"/api/v2/contacts/{TUM_DID}", {"alias": "TUM"}))
        renames = "rename contact FOS -> TUM\ncreate contact HSLU\ncreate contact HSLU\n"
        self.assertTrue(out.startswith(renames + "create contact GREENVOLT\ncreate contact GSY\n"), out)
        self.assertNotIn("did:", out + err)

    def test_missing_dids_file_leaves_the_gateway_alone(self):
        gateway = self.gateway()
        code, out, err = self.run_script(gateway, dids_file=self.dir / "absent.json")
        self.assertEqual((code, gateway.requests), (1, []))
        self.assertIn("absent.json is missing", err)

    def test_retries_rate_limits(self):
        failures = [
            (429, {"message": "Too Many Requests"}),
            (400, {"message": "Request failed with status code 429"}),
        ]
        gateway = self.gateway(topics=ALL_TOPICS, failures=failures)
        code, out, err = self.run_script(gateway, "--channel", "fos.pub")
        self.assertEqual((code, err.count("retry")), (0, 2), err)
        self.assertEqual(gateway.writes(), [("POST", "/api/v2/channels", SHEET_CHANNELS[0])])

    def test_stops_on_other_errors(self):
        gateway = self.gateway(failures=[(403, {"message": "Forbidden"})])
        code, out, err = self.run_script(gateway)
        self.assertEqual((code, len(gateway.requests)), (1, 1))
        self.assertIn("HTTP 403 after 1 attempt(s)", err)

    def test_channel_option_limits_the_run(self):
        gateway = self.gateway()
        code, out, err = self.run_script(gateway, "--channel", "hslu.sub")
        self.assertEqual(code, 0, err)
        self.assertEqual([t["name"] for t in self.posts(gateway, "/api/v2/topics")], ["communityEvent"])
        self.assertEqual(self.posts(gateway, "/api/v2/channels"), [SHEET_CHANNELS[2]])

    def test_unknown_channel_is_a_usage_error(self):
        gateway = self.gateway()
        code, out, err = self.run_script(gateway, "--channel", "nope.sub")
        self.assertEqual((code, gateway.requests), (2, []))
        self.assertIn("unknown channel(s): nope.sub", err)

    def test_lint_errors_leave_the_gateway_alone(self):
        gateway = self.gateway()
        code, out, err = self.run_script(gateway, rows=edit(3, topics=None))
        self.assertEqual((code, gateway.requests), (1, []))
        self.assertIn("1 error(s); nothing was changed on the gateway.", err)

    def test_test_channels(self):
        gateway = self.gateway()
        code, out, err = self.run_script(
            gateway, "--test-channels", "--channel", "gsy.test.pub", "--channel", "gsy.test.sub"
        )
        self.assertEqual(code, 0, err)
        test_topics = [ewds.test_name(t) for t in ALL_TOPICS]
        expected = [desired(fqcn, [GSY_DID], test_topics) for fqcn in ewds.TEST_PAIR]
        self.assertEqual(self.posts(gateway, "/api/v2/channels"), expected)

    def test_show_needs_no_gateway_and_no_dids(self):
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            with patch.object(ewds, "DIDS_FILE", self.dir / "absent.json"):
                code = ewds.main(["--sheet", self.sheet(), "--show"])
        self.assertEqual(code, 0)
        self.assertIn(
            "| fos.pub | pub | TUM | orderEvent (1.0.0), ordersQueryResponse (1.0.0) |", out.getvalue()
        )
        self.assertIn("| hslu.pub | pub | HSLU | none (not created) |", out.getvalue())
        self.assertNotIn("did:", out.getvalue())


if __name__ == "__main__":
    unittest.main()
