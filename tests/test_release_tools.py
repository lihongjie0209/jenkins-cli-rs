"""Unit tests for release gating and archive contents; no network or Docker."""

import copy
import importlib.util
from pathlib import Path
import tarfile
import tempfile
import unittest
import zipfile

ROOT = Path(__file__).resolve().parents[1]


def load(name):
    spec = importlib.util.spec_from_file_location(name, ROOT / "scripts" / (name + ".py"))
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


gate = load("check_release_readiness")
packaging = load("package_release")

def validate(report, *args):
    return gate.validate_report(report, *args, required_scenarios=["parity"])


class ReleaseGateTests(unittest.TestCase):
    def setUp(self):
        self.report = {
            "schema_version": 1, "complete": True,
            "requested_images": list(gate.REQUIRED_VERSIONS),
            "selected_scenarios": ["parity"],
            "metadata": {"git_commit": "a" * 40, "git_dirty": False, "binary_sha256": "b" * 64},
            "summary": {"passed": 4, "failed": 0, "skipped": 0},
            "images": [{"image": version, "jenkins_version": version,
                        "digest": ["repo@sha256:" + "c" * 64],
                        "cases": [{"name": "parity", "status": "passed"}]}
                       for version in gate.REQUIRED_VERSIONS],
        }

    def test_accepts_complete_evidence_for_exact_commit(self):
        self.assertEqual(validate(self.report, "a" * 40)["passed"], 4)

    def test_rejects_legacy_aggregate_reports(self):
        with self.assertRaises(ValueError):
            validate([{"passed": ["something"]}])

    def test_rejects_skipped_cases(self):
        self.report["images"][0]["cases"][0]["status"] = "skipped"
        with self.assertRaises(ValueError):
            validate(self.report)

    def test_rejects_failed_cases(self):
        self.report["images"][0]["cases"][0]["status"] = "failed"
        with self.assertRaises(ValueError):
            validate(self.report)

    def test_rejects_stale_source_commit(self):
        with self.assertRaises(ValueError):
            validate(self.report, "d" * 40)

    def test_rejects_dirty_tree_and_missing_binary_identity(self):
        for key, value in [("git_dirty", True), ("binary_sha256", "")]:
            report = copy.deepcopy(self.report)
            report["metadata"][key] = value
            with self.subTest(key=key), self.assertRaises(ValueError):
                validate(report)

    def test_rejects_missing_version_or_image_digest(self):
        self.report["images"].pop()
        with self.assertRaises(ValueError):
            validate(self.report)

    def test_rejects_forged_totals_and_duplicate_cases(self):
        self.report["summary"]["passed"] = 999
        with self.assertRaises(ValueError):
            validate(self.report)
        self.report["summary"]["passed"] = 4
        self.report["images"][0]["cases"].append(self.report["images"][0]["cases"][0])
        with self.assertRaises(ValueError):
            validate(self.report)

    def test_rejects_partial_or_filtered_evidence(self):
        self.report["complete"] = False
        with self.assertRaises(ValueError):
            validate(self.report)
        self.report["complete"] = True
        self.report["selected_scenarios"].append("another-required-scenario")
        with self.assertRaises(ValueError):
            validate(self.report)

    def test_cli_gate_rejects_case_inventory_smaller_than_real_suite(self):
        with self.assertRaises(ValueError):
            gate.validate_report(self.report)

    def test_version_must_match_manifest_without_shell_metacharacters(self):
        self.assertEqual(gate.validate_version("v0.1.0"), "0.1.0")
        for tag in ["v0.2.0", "v0.1.0;echo injected", "../v0.1.0", "v0.1.0-rc.1"]:
            with self.subTest(tag=tag), self.assertRaises(ValueError):
                gate.validate_version(tag)


class PackageTests(unittest.TestCase):
    def test_archive_includes_binary_and_license_notices(self):
        with tempfile.TemporaryDirectory() as directory:
            directory = Path(directory)
            binary = directory / "binary"
            binary.write_bytes(b"test binary")
            tar = packaging.package(binary, "x86_64-unknown-linux-gnu", "0.1.0", directory)
            with tarfile.open(tar) as handle:
                self.assertEqual(set(handle.getnames()), {"jenkins", *packaging.DOCUMENTS})
                self.assertEqual(handle.getmember("jenkins").mode, 0o755)
            archive = packaging.package(binary, "x86_64-pc-windows-msvc", "0.1.0", directory)
            with zipfile.ZipFile(archive) as handle:
                self.assertEqual(set(handle.namelist()), {"jenkins.exe", *packaging.DOCUMENTS})
            checksums = packaging.checksums(directory).read_text()
            self.assertIn(tar.name, checksums)
            self.assertIn(archive.name, checksums)


if __name__ == "__main__":
    unittest.main()
