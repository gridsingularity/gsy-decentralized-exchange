import contextlib
from http.server import BaseHTTPRequestHandler, HTTPServer
import importlib.util
import io
import json
from pathlib import Path
import subprocess
import sys
from threading import Thread
import unittest
from unittest.mock import patch
from urllib.parse import parse_qs, urlsplit


SCRIPT = Path(__file__).resolve().parents[1] / "probe_ewds_replay.py"
spec = importlib.util.spec_from_file_location("probe", SCRIPT)
probe = importlib.util.module_from_spec(spec)
spec.loader.exec_module(probe)


class FixtureGateway(BaseHTTPRequestHandler):
    """Consumes returned messages; an explicit time replay starts a separate read position."""

    def reply(self, body):
        self.send_response(200)
        self.end_headers()
        self.wfile.write(json.dumps(body).encode())

    def do_POST(self):
        body = json.load(io.BytesIO(self.rfile.read(int(self.headers["Content-Length"]))))
        self.server.messages.append(body)
        self.reply({"recipients": {"sent": 1, "failed": 0, "total": 1}})

    def do_GET(self):
        query = parse_qs(urlsplit(self.path).query)
        self.server.polls.append(query)
        key = (query["clientId"][0], query.get("from", [""])[0])
        offset = self.server.offsets.get(key, 0)
        batch = self.server.messages[offset:offset + int(query["amount"][0])]
        self.server.offsets[key] = offset + len(batch)
        self.reply(batch)

    def log_message(self, *args):
        pass


class ReplayProbeTests(unittest.TestCase):
    def run_fixture(self, mode):
        with HTTPServer(("127.0.0.1", 0), FixtureGateway) as server:
            server.messages, server.offsets, server.polls = [], {}, []
            worker = Thread(target=server.serve_forever)
            worker.start()
            try:
                result = subprocess.run(
                    [sys.executable, str(SCRIPT), "--gateway", f"http://127.0.0.1:{server.server_port}",
                     "--mode", mode, "--settle-seconds", "0", "--wait-seconds", "4"],
                    capture_output=True, text=True, timeout=30,
                )
            finally:
                server.shutdown()
                worker.join()
        self.assertIn(result.returncode, (0, 1), result.stderr)
        report = json.loads(result.stdout)
        self.assertTrue(report["controlSeen"])
        self.assertEqual(len({msg["transactionId"] for msg in server.messages}), 3)
        self.assertEqual({q["clientId"][0] for q in server.polls}, {report["clientId"]})
        for query in server.polls:
            self.assertLessEqual(set(query), {"clientId", "amount", "fqcn", "from"})
        return result.returncode, report

    def test_ordinary_cursor_does_not_replay_consumed_pair(self):
        code, report = self.run_fixture("ordinary")
        self.assertEqual((code, report["result"], report["redelivered"]), (1, "incomplete_replay", []))

    def test_time_replay_recovers_exact_original_pair(self):
        code, report = self.run_fixture("from")
        self.assertEqual((code, report["result"]), (0, "both_redelivered"))
        self.assertEqual(report["redelivered"], report["expected"])

    def test_split_capture_is_inconclusive(self):
        pair = {("A", "1"), ("B", "2")}
        with patch.object(probe, "polls", return_value=[[("A", "1")], [("B", "2")]]):
            with self.assertRaisesRegex(ValueError, "one full batch"):
                probe.discard_batch(None, "cursor", pair)

    def test_repeated_id_or_wrong_topic_cannot_replace_the_second_original(self):
        pair, control = {("A", "1"), ("B", "2")}, ("A", "control")
        self.assertEqual(probe.observe_recovery([[("A", "1"), ("A", "1"), ("A", "2"), control]],
                                                pair, control), ({("A", "1")}, True))
        self.assertEqual(probe.observe_recovery([pair], pair, control), (pair, False))

    def test_rejects_normal_topics_and_channels_before_network_access(self):
        with contextlib.redirect_stderr(io.StringIO()):
            for override in (["--topics", "orderTest", "measurementsTest"],
                             ["--publish-channel", "gsy.intelligent.events.pub"]):
                with self.subTest(override=override), self.assertRaises(SystemExit):
                    probe.parse_args(["--mode", "ordinary", *override])
