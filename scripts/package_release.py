#!/usr/bin/env python3
"""Package an already built Rust binary with notices, or generate SHA256SUMS."""

import argparse
import hashlib
from pathlib import Path
import re
import tarfile
import zipfile

ROOT = Path(__file__).resolve().parents[1]
DOCUMENTS = ["README.md", "LICENSE", "THIRD_PARTY_NOTICES.md"]


def checksums(directory):
    archives = sorted([*directory.glob("*.tar.gz"), *directory.glob("*.zip")])
    if not archives:
        raise ValueError("no release archives found")
    lines = []
    for archive in archives:
        with archive.open("rb") as stream:
            digest = hashlib.file_digest(stream, "sha256").hexdigest()
        lines.append(f"{digest}  {archive.name}\n")
    output = directory / "SHA256SUMS"
    output.write_text("".join(lines), encoding="utf-8")
    return output


def package(binary, target, version, output):
    if not re.fullmatch(r"\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?", version):
        raise ValueError("invalid version")
    if not re.fullmatch(r"[A-Za-z0-9_-]+", target):
        raise ValueError("invalid target")
    if not binary.is_file():
        raise ValueError("release binary does not exist")
    output.mkdir(parents=True, exist_ok=True)
    windows = "windows" in target
    name = f"jenkins-cli-rs-{version}-{target}"
    archive = output / (name + (".zip" if windows else ".tar.gz"))
    files = [(binary, "jenkins.exe" if windows else "jenkins")]
    files.extend((ROOT / document, document) for document in DOCUMENTS)
    if windows:
        with zipfile.ZipFile(archive, "w", compression=zipfile.ZIP_DEFLATED) as handle:
            for source, destination in files:
                handle.write(source, destination)
    else:
        with tarfile.open(archive, "w:gz") as handle:
            for source, destination in files:
                info = handle.gettarinfo(str(source), arcname=destination)
                info.uid = info.gid = 0
                info.uname = info.gname = ""
                info.mode = 0o755 if destination == "jenkins" else 0o644
                with source.open("rb") as stream:
                    handle.addfile(info, stream)
    return archive


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path)
    parser.add_argument("--target")
    parser.add_argument("--version")
    parser.add_argument("--output", type=Path, default=ROOT / "dist")
    parser.add_argument("--checksums-only", action="store_true")
    args = parser.parse_args()
    try:
        if args.checksums_only:
            print(checksums(args.output))
        else:
            if not all([args.binary, args.target, args.version]):
                parser.error("--binary, --target and --version are required")
            print(package(args.binary, args.target, args.version, args.output))
    except (ValueError, OSError) as error:
        parser.exit(1, f"error: {error}\n")


if __name__ == "__main__":
    main()
