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
from e2e.ssh_fixture import _plugin_version, resolve_plugins


class HarnessTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        # The agent harness pre-creates this directory; clean CI runners do not.
        Path("/tmp/opencode").mkdir(parents=True, exist_ok=True)

    def test_plugin_build_numbers_order_before_random_hash(self):
        self.assertGreater(_plugin_version("2.30.1.80-261.v00c0e2618ec3"),
                           _plugin_version("2.30.1.80-256.vf98926042a_9b_"))

    def test_plugin_minimum_dependency_versions_converge(self):
        def plugin(name, version):
            dependencies = {"a": "shared:1.0", "b": "shared:2.0"}
            return Path("/unused"), {"Jenkins-Version": "2.361.4",
                                      "Plugin-Dependencies": dependencies.get(name, "")}
        with mock.patch("e2e.ssh_fixture._plugin", side_effect=plugin):
            result = resolve_plugins([("a", "1"), ("b", "1")], "2.375.4")
        self.assertEqual(result["shared"][0], "2.0")

    def test_reference_npe_is_retained_and_retried_not_accepted(self):
        with tempfile.TemporaryDirectory(dir="/tmp/opencode") as directory:
            server = Jenkins("unused", Path("/unused"), Path(directory))
            server.jar = Path("/unused.jar")
            failure = subprocess.CompletedProcess([], 255, stdout=b"",
                stderr=b"DeploymentException: Handshake error org.glassfish.tyrus java.lang.NullPointerException upgradeRequest is null")
            stable = subprocess.CompletedProcess([], 15, stdout=b"", stderr=b"CLI handshake failed")
            with mock.patch("e2e.fixtures.subprocess.run", side_effect=[failure, stable]) as run:
                result = server.java("who-am-i", code=None)
            self.assertEqual(result.returncode, 15)
            self.assertEqual(run.call_count, 2)
            self.assertEqual(len(server.reference_failures), 1)
            self.assertTrue(Path(server.reference_failures[0]["artifact"]).exists())

    def test_persistent_reference_npe_is_failed_after_five_attempts(self):
        with tempfile.TemporaryDirectory(dir="/tmp/opencode") as directory:
            server = Jenkins("unused", Path("/unused"), Path(directory))
            server.jar = Path("/unused.jar")
            failure = subprocess.CompletedProcess([], 255, stdout=b"",
                stderr=b"DeploymentException: Handshake error org.glassfish.tyrus java.lang.NullPointerException upgradeRequest is null")
            with mock.patch("e2e.fixtures.subprocess.run", return_value=failure) as run:
                with self.assertRaisesRegex(AssertionError, "all 5 attempts"):
                    server.java("who-am-i", code=None)
            self.assertEqual(run.call_count, 5)
            self.assertEqual(len(server.reference_failures), 5)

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
