"""Scenario runner with real per-case accounting and persistent JSON/JUnit."""
import argparse
import fnmatch
import hashlib
import json
from pathlib import Path
import shutil
import subprocess
import tempfile
import time
import traceback
import xml.etree.ElementTree as ET

from .fixtures import DEFAULT_IMAGES, ROOT, Jenkins, checked, freeze_binary
from .scenarios import scenarios


class Skip(Exception):
    pass


def counts(cases):
    return {status: sum(case["status"] == status for case in cases)
            for status in ("passed", "skipped", "failed")}


def source_identity():
    """Absent Git metadata is unknown, never misrepresented as a clean tree."""
    commit = subprocess.run(["git", "rev-parse", "HEAD"], cwd=ROOT,
                            capture_output=True, text=True)
    status = subprocess.run(["git", "status", "--porcelain", "--untracked-files=normal"],
                            cwd=ROOT, capture_output=True, text=True)
    return {"git_commit": commit.stdout.strip() if commit.returncode == 0 else None,
            "git_dirty": bool(status.stdout.strip()) if status.returncode == 0 else None}


def write_results(report, output, junit):
    all_cases = [case for image in report["images"] for case in image["cases"]]
    report["summary"] = {"tests": len(all_cases), **counts(all_cases)}
    output.parent.mkdir(parents=True, exist_ok=True)
    output.write_text(json.dumps(report, ensure_ascii=False, indent=2) + "\n")
    root = ET.Element("testsuites", tests=str(len(all_cases)),
                      failures=str(report["summary"]["failed"]),
                      skipped=str(report["summary"]["skipped"]))
    for image in report["images"]:
        cases = image["cases"]
        suite = ET.SubElement(root, "testsuite", name=image["image"], tests=str(len(cases)),
                              failures=str(counts(cases)["failed"]), skipped=str(counts(cases)["skipped"]),
                              time=f"{sum(c['seconds'] for c in cases):.3f}")
        properties = ET.SubElement(suite, "properties")
        for key in ("jenkins_version", "digest", "image_id", "work"):
            ET.SubElement(properties, "property", name=key, value=str(image.get(key, "")))
        for case in cases:
            node = ET.SubElement(suite, "testcase", name=case["name"], classname=image["image"],
                                 time=f"{case['seconds']:.3f}")
            if case["status"] != "passed":
                tag = "skipped" if case["status"] == "skipped" else "failure"
                ET.SubElement(node, tag, message=case["reason"][:1000]).text = case["reason"]
    junit.parent.mkdir(parents=True, exist_ok=True)
    ET.indent(root)
    ET.ElementTree(root).write(junit, encoding="utf-8", xml_declaration=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--image", action="append", dest="images", help="repeatable exact Docker image tag")
    parser.add_argument("--scenario", action="append", default=[], help="repeatable shell glob, e.g. '*tls*'")
    parser.add_argument("--transport", action="append", choices=("websocket", "http", "auto"))
    parser.add_argument("--binary", type=Path, help="existing binary; copied to an immutable run snapshot")
    parser.add_argument("--output", type=Path, default=ROOT / "tests/e2e/results/latest.json")
    parser.add_argument("--junit", type=Path)
    parser.add_argument("--work-dir", type=Path, help="parent of newly created private run directory")
    parser.add_argument("--pull", action="store_true", help="explicitly pull images (otherwise local images only)")
    parser.add_argument("--list", action="store_true", help="list selected cases without starting Docker")
    args = parser.parse_args()
    selected = [(name, function) for name, function in scenarios(args.transport or ["websocket", "http", "auto"])
                if not args.scenario or any(fnmatch.fnmatchcase(name, glob) for glob in args.scenario)]
    if not selected:
        parser.error("scenario filter matched no cases")
    if args.list:
        print("\n".join(name for name, _ in selected))
        return 0
    if not shutil.which("docker") or not shutil.which("java"):
        parser.error("Docker and Java 21+ are required (Java is only the reference CLI)")
    parent = args.work_dir or Path("/tmp/opencode")
    parent.mkdir(parents=True, exist_ok=True)
    work = Path(tempfile.mkdtemp(prefix="jenkins-e2e-", dir=parent))
    work.chmod(0o755)  # Docker must traverse it; credentials remain mode 0600.
    if args.binary:
        source = args.binary.resolve()
    else:
        checked(["cargo", "build", "--locked"], cwd=ROOT)
        metadata = json.loads(checked(["cargo", "metadata", "--no-deps", "--format-version", "1"], cwd=ROOT))
        source = Path(metadata["target_directory"]) / "debug/jenkins"
    binary = work / "jenkins"
    sha256 = freeze_binary(source, binary)
    requested_images = args.images or DEFAULT_IMAGES
    report = {"schema_version": 1, "complete": False,
              "requested_images": requested_images, "selected_scenarios": [name for name, _ in selected],
              "metadata": {"binary_sha256": sha256, **source_identity()},
              "binary_sha256": sha256, "binary_source": str(source),
              "suite_sha256": {path.name: hashlib.sha256(path.read_bytes()).hexdigest()
                               for path in Path(__file__).parent.glob("*.py")},
              "java_version": subprocess.run(["java", "-version"], capture_output=True, text=True).stderr.strip(),
              "started_utc": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
              "images": [], "work": str(work)}
    junit = args.junit or args.output.with_suffix(".xml")
    print(f"Fixed binary SHA256 {sha256}; artifacts: {work}", flush=True)
    interrupted = False
    for index, image in enumerate(requested_images):
        image_work = work / str(index)
        image_work.mkdir(mode=0o755)
        server = Jenkins(image, binary, image_work)
        server.enable_ssh = any(name == "ssh/real-jenkins" for name, _ in selected)
        server.enable_pipeline = any(name.startswith("golden/") for name, _ in selected)
        result = {"image": image, "work": str(image_work), "cases": []}
        report["images"].append(result)
        print(f"\nIMAGE {image}", flush=True)
        try:
            if args.pull:
                checked(["docker", "pull", image])
            server.start()
            result.update(jenkins_version=server.version, digest=server.digest, image_id=server.image_id)
            if hasattr(server, "ssh_plugins"):
                result["ssh_plugins"] = server.ssh_plugins
            if hasattr(server, "fixture_plugins"):
                result["fixture_plugins"] = server.fixture_plugins
            for name, function in selected:
                started = time.monotonic()
                case = {"name": name, "status": "passed", "reason": ""}
                try:
                    function(server, Skip)
                except Skip as error:
                    case.update(status="skipped", reason=str(error))
                except Exception:
                    case.update(status="failed", reason=server.redact(traceback.format_exc()))
                case["seconds"] = round(time.monotonic() - started, 3)
                result["cases"].append(case)
                if hasattr(server, "command_catalog"):
                    result["command_catalog"] = server.command_catalog
                if hasattr(server, "reference_failures"):
                    result["reference_failures"] = server.reference_failures
                print(f"{case['status'].upper():7} {name}"
                      + (f": {case['reason'].splitlines()[-1]}" if case["reason"] else ""), flush=True)
                write_results(report, args.output, junit)
        except KeyboardInterrupt:
            interrupted = True
            result["cases"].append({"name": "infrastructure", "status": "failed",
                                    "reason": "Run interrupted; selected remaining cases did not execute", "seconds": 0})
        except Exception:
            reason = server.redact(traceback.format_exc())
            result["cases"].append({"name": "infrastructure", "status": "failed", "reason": reason, "seconds": 0})
            # A startup failure must not silently erase planned coverage.
            for name, _ in selected:
                result["cases"].append({"name": name, "status": "skipped",
                                       "reason": "Jenkins fixture unavailable; see infrastructure failure", "seconds": 0})
            print(reason, flush=True)
        finally:
            try:
                if any(case["status"] == "failed" for case in result["cases"]):
                    server.save_logs()
                    log = server.work / "jenkins.log"
                    if log.exists():
                        args.output.parent.mkdir(parents=True, exist_ok=True)
                        destination = args.output.parent / f"{args.output.stem}-image-{index}.log"
                        shutil.copy2(log, destination)
                        result["failure_log"] = str(destination)
                diagnostics = (list(server.work.glob("parity-*"))
                               + list(server.work.glob("auth-*-reference.log"))
                               + list(server.work.glob("reference-npe-*"))
                               + list(server.work.glob("golden-*.xml"))
                               + list(server.work.glob("java-ssh-client-logging.log")))
                if diagnostics:
                    destination = args.output.parent / f"{args.output.stem}-image-{index}-diagnostics"
                    destination.mkdir(parents=True, exist_ok=True)
                    result["diagnostics"] = []
                    for source in diagnostics:
                        target = destination / source.name
                        target.write_text(server.redact(source.read_text()))
                        result["diagnostics"].append(str(target))
                        for reference in result.get("reference_failures", []):
                            if reference["artifact"] == str(source):
                                reference["artifact"] = str(target)
            finally:
                server.close()
                write_results(report, args.output, junit)
        if interrupted:
            break
    print(json.dumps(report["summary"]), flush=True)
    report["complete"] = not interrupted and len(report["images"]) == len(requested_images)
    report["finished_utc"] = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())
    write_results(report, args.output, junit)
    print(f"JSON: {args.output}\nJUnit: {junit}", flush=True)
    return 130 if interrupted else (1 if report["summary"]["failed"] else 0)
