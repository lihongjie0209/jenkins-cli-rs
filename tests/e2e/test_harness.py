"""Fast tests of the E2E runner itself; these are not Jenkins compatibility evidence."""
import json
from pathlib import Path
import sys
import subprocess
import tempfile
import unittest
from unittest import mock
import xml.etree.ElementTree as ET

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "scripts"))
from e2e.fixtures import Jenkins, websocket_frames
from e2e.matrix import source_identity, write_results
from e2e.scenarios import scenarios


class HarnessTests(unittest.TestCase):
    def test_missing_git_metadata_is_not_a_clean_checkout(self):
        failure = subprocess.CompletedProcess(["git"], 128, stdout="", stderr="not a repository")
        with mock.patch("e2e.matrix.subprocess.run", return_value=failure):
            self.assertEqual(source_identity(), {"git_commit": None, "git_dirty": None})

    def test_cli_listing_filters_without_docker(self):
        entry = Path(__file__).resolve().parents[2] / "scripts/lts_matrix.py"
        result = subprocess.run([sys.executable, str(entry), "--list", "--transport", "http",
                                 "--scenario", "http/tls/*"], capture_output=True, text=True)
        self.assertEqual(result.returncode, 0, result.stderr)
        names = result.stdout.splitlines()
        self.assertEqual(len(names), 5)
        self.assertTrue(all(name.startswith("http/tls/") for name in names))

    def test_no_matched_cases_is_an_error(self):
        entry = Path(__file__).resolve().parents[2] / "scripts/lts_matrix.py"
        result = subprocess.run([sys.executable, str(entry), "--list",
                                 "--scenario", "this-case-does-not-exist"],
                                capture_output=True, text=True)
        self.assertEqual(result.returncode, 2)
        self.assertIn("matched no cases", result.stderr)

    def test_scenario_names_are_unique_and_cover_all_transports(self):
        names = [name for name, _ in scenarios(["websocket", "http", "auto"])]
        self.assertEqual(len(names), len(set(names)))
        for transport in ("websocket", "http", "auto"):
            self.assertTrue(any(name.startswith(transport + "/") for name in names))

    def test_masked_fragmented_websocket_start_observation(self):
        # START protocol payload 0x03 inside a masked binary WebSocket frame.
        buffer = bytearray(b"\x82\x81abcd")
        self.assertEqual(list(websocket_frames(buffer)), [])
        buffer.extend(bytes([3 ^ ord("a")]))
        self.assertEqual(list(websocket_frames(buffer)), [b"\x03"])
        self.assertEqual(buffer, b"")

    def test_extended_websocket_payload_and_multiple_frames(self):
        payload = b"\x07" + bytes(range(256))
        buffer = bytearray(b"\x82\x7e" + len(payload).to_bytes(2, "big") + payload
                           + b"\x82\x01\x03")
        self.assertEqual(list(websocket_frames(buffer)), [payload, b"\x03"])
        self.assertEqual(buffer, b"")

    def test_json_and_junit_have_real_counts_and_reasons(self):
        with tempfile.TemporaryDirectory() as directory:
            output, junit = Path(directory) / "a.json", Path(directory) / "a.xml"
            report = {"images": [{"image": "jenkins:test", "cases": [
                {"name": "a", "status": "passed", "reason": "", "seconds": 0.1},
                {"name": "b", "status": "failed", "reason": "<failure>&", "seconds": 0.2},
                {"name": "c", "status": "skipped", "reason": "no SSH plugin", "seconds": 0},
            ]}]}
            write_results(report, output, junit)
            self.assertEqual(json.loads(output.read_text())["summary"],
                             {"tests": 3, "passed": 1, "failed": 1, "skipped": 1})
            root = ET.parse(junit).getroot()
            self.assertEqual(len(root.findall(".//testcase")), 3)
            self.assertEqual(root.find(".//failure").text, "<failure>&")
            self.assertEqual(root.find(".//skipped").text, "no SSH plugin")

    def test_redaction_removes_token_and_basic_auth(self):
        server = Jenkins("unused", Path("/unused"), Path("/unused"))
        server.secrets = ["the-secret", "dXNlcjp0aGUtc2VjcmV0"]
        text = server.redact("token=the-secret Authorization: Basic dXNlcjp0aGUtc2VjcmV0")
        self.assertNotIn("the-secret", text)
        self.assertNotIn("dXNlcjp0aGUtc2VjcmV0", text)


if __name__ == "__main__":
    unittest.main()
