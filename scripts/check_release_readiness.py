#!/usr/bin/env python3
"""Fail-closed release gate: version, source identity and real E2E evidence."""

import argparse
from collections import Counter
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tomllib

ROOT = Path(__file__).resolve().parents[1]
REQUIRED_VERSIONS = ("2.375.4", "2.426.3", "2.479.3", "2.580.3")


def validate_version(tag, manifest=ROOT / "Cargo.toml"):
    if not re.fullmatch(r"v(?:0|[1-9]\d*)\.(?:0|[1-9]\d*)\.(?:0|[1-9]\d*)", tag or ""):
        raise ValueError("release tag must be a stable semantic version, such as v0.1.0")
    version = tomllib.loads(manifest.read_text(encoding="utf-8"))["package"]["version"]
    if tag[1:] != version:
        raise ValueError("release tag does not match Cargo.toml")
    return version


def validate_report(report, commit=None, required_versions=REQUIRED_VERSIONS, required_scenarios=None):
    if not isinstance(report, dict):
        raise ValueError("legacy aggregate reports are not sufficient release evidence")
    if report.get("schema_version") != 1 or report.get("complete") is not True:
        raise ValueError("E2E evidence must be a complete, supported report")
    metadata = report.get("metadata", {})
    actual_commit = metadata.get("git_commit") or report.get("git_commit") or report.get("commit")
    if commit and actual_commit != commit:
        raise ValueError("E2E report does not identify the verified source commit")
    if metadata.get("git_dirty") is not False:
        raise ValueError("E2E must run from a clean, committed source tree")
    binary_sha256 = metadata.get("binary_sha256", "")
    if not re.fullmatch(r"[0-9a-f]{64}", binary_sha256):
        raise ValueError("E2E report is missing the tested binary SHA256")
    images = report.get("images", [])
    cases = []
    selected = report.get("selected_scenarios", [])
    if not isinstance(selected, list) or not selected or len(set(selected)) != len(selected):
        raise ValueError("E2E report is missing its complete scenario inventory")
    if required_scenarios is None:
        scripts = str(ROOT / "scripts")
        if scripts not in sys.path:
            sys.path.insert(0, scripts)
        from e2e.scenarios import scenarios
        required_scenarios = [name for name, _ in scenarios(["websocket", "http", "auto"])]
    if set(selected) != set(required_scenarios):
        raise ValueError("filtered E2E reports cannot authorize a release")
    requested = report.get("requested_images", [])
    if not requested or sorted(requested) != sorted(image.get("image", "") for image in images):
        raise ValueError("not every requested Jenkins image has finished")
    for image in images:
        version = image.get("jenkins_version") or image.get("version")
        entries = image.get("cases", [])
        if sorted(case.get("name", "") for case in entries) != sorted(selected):
            raise ValueError("Jenkins image does not contain every selected E2E scenario")
        cases.extend({**case, "version": version} for case in entries)
    if not isinstance(cases, list) or not cases:
        raise ValueError("E2E report contains no individual test cases")
    counts = Counter()
    versions = set()
    names = set()
    for case in cases:
        if not isinstance(case, dict):
            raise ValueError("malformed E2E case")
        status = case.get("status")
        if status not in ("passed", "failed", "skipped"):
            raise ValueError("E2E case has an unknown status")
        name = case.get("name") or case.get("id")
        version = case.get("version") or case.get("jenkins_version")
        if not isinstance(name, str) or not name or not isinstance(version, str) or not version:
            raise ValueError("every E2E case must identify its name and server version")
        identity = (version, name)
        if identity in names:
            raise ValueError("E2E report contains duplicate case identities")
        names.add(identity)
        versions.add(version)
        counts[status] += 1
    if counts["failed"] or counts["skipped"]:
        raise ValueError(f"release blocked: {counts['failed']} failed, {counts['skipped']} skipped E2E cases")
    missing = set(required_versions) - versions
    if missing:
        raise ValueError("required Jenkins versions were not tested: " + ", ".join(sorted(missing)))
    summary = report.get("summary", {})
    for status in ("passed", "failed", "skipped"):
        if summary.get(status) != counts[status]:
            raise ValueError("E2E summary does not match the individual results")
    proven_versions = set()
    for image in images:
        version = image.get("version") or image.get("jenkins_version")
        digests = image.get("digest") or image.get("digests") or []
        if isinstance(digests, str):
            digests = [digests]
        if any(re.search(r"sha256:[0-9a-f]{64}$", value) for value in digests):
            proven_versions.add(version)
    if not set(required_versions).issubset(proven_versions):
        raise ValueError("required Jenkins versions are missing immutable image digests")
    return counts


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--check-version", action="store_true")
    parser.add_argument("--report", type=Path)
    parser.add_argument("--commit")
    parser.add_argument("--require-version", action="append")
    args = parser.parse_args()
    try:
        if args.check_version:
            tag = os.environ.get("RELEASE_TAG", "")
            version = validate_version(tag)
            commit = subprocess.run(["git", "rev-parse", "HEAD"], cwd=ROOT, check=True,
                                    capture_output=True, text=True).stdout.strip()
            if not re.fullmatch(r"[0-9a-f]{40}", commit):
                raise ValueError("cannot identify release source commit")
            output = f"tag={tag}\nversion={version}\ncommit={commit}\n"
            if os.environ.get("GITHUB_OUTPUT"):
                with open(os.environ["GITHUB_OUTPUT"], "a", encoding="utf-8") as handle:
                    handle.write(output)
            print(output, end="")
        else:
            if not args.report:
                parser.error("--report is required")
            report = json.loads(args.report.read_text(encoding="utf-8"))
            counts = validate_report(report, args.commit, args.require_version or REQUIRED_VERSIONS)
            print(f"Release evidence accepted: {counts['passed']} passed, 0 failed, 0 skipped")
    except (ValueError, OSError, KeyError, subprocess.SubprocessError) as error:
        print(f"release blocked: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
