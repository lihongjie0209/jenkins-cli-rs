"""Provision and exercise the real Jenkins SSH-server plugin (no mock SSH server)."""

import base64
import hashlib
import json
from pathlib import Path
import re
import shutil
import socket
import subprocess
import time
import urllib.request
import zipfile

CACHE = Path("/tmp/opencode/jenkins-cli-plugin-cache")
PLUGINS = {
    "legacy": "3.275.v9e17c10f2571",  # Jenkins >= 2.361.4
    "modern": "3.384.vc89b_5e138cf9",  # Jenkins >= 2.479.3
}


def _version(value):
    numbers = value.split("-", 1)[0].split(".")[:3]
    return tuple(int(part) if part.isdigit() else 0 for part in numbers) + (0,) * (3 - len(numbers))


def _manifest(path):
    with zipfile.ZipFile(path) as archive:
        text = archive.read("META-INF/MANIFEST.MF").decode("utf-8").replace("\r\n ", "")
    result = {}
    for line in text.splitlines():
        key, separator, value = line.partition(": ")
        if separator:
            result[key] = value
    return result


def _plugin(name, version):
    CACHE.mkdir(parents=True, exist_ok=True)
    destination = CACHE / f"{name}-{version}.jpi"
    if not destination.exists():
        url = f"https://updates.jenkins.io/download/plugins/{name}/{version}/{name}.hpi"
        temporary = destination.with_suffix(".part")
        with urllib.request.urlopen(url, timeout=120) as response, temporary.open("wb") as output:
            shutil.copyfileobj(response, output)
        temporary.replace(destination)
    manifest = _manifest(destination)
    if manifest.get("Short-Name") != name or manifest.get("Plugin-Version") != version:
        raise RuntimeError(f"plugin cache identity mismatch for {name}")
    return destination, manifest


def prepare(server, image_inspect):
    """Return Docker mount/port arguments and an init-script extension."""
    if not shutil.which("ssh") or not shutil.which("ssh-keygen") or not shutil.which("ssh-keyscan"):
        raise RuntimeError("OpenSSH client, ssh-keygen and ssh-keyscan are required for release E2E")
    environment = dict(item.split("=", 1) for item in image_inspect["Config"]["Env"] if "=" in item)
    core = environment.get("JENKINS_VERSION", "")
    if not core:
        raise RuntimeError("cannot select SSH fixture without an image Jenkins version")
    sshd = PLUGINS["modern" if _version(core) >= (2, 479, 3) else "legacy"]
    plugins = server.work / "ssh-plugins"
    plugins.mkdir(mode=0o755)
    pending = [("sshd", sshd)]
    installed = {}
    provenance = []
    while pending:
        name, version = pending.pop(0)
        if name in installed:
            if installed[name] != version:
                raise RuntimeError(f"conflicting pinned dependency versions for {name}")
            continue
        source, manifest = _plugin(name, version)
        if _version(manifest.get("Jenkins-Version", "0")) > _version(core):
            raise RuntimeError(f"SSH fixture dependency {name} requires a newer Jenkins than {core}")
        installed[name] = version
        target = plugins / (name + ".jpi")
        shutil.copyfile(source, target)
        target.chmod(0o644)
        provenance.append({"name": name, "version": version,
                           "sha256": hashlib.sha256(target.read_bytes()).hexdigest()})
        for dependency in manifest.get("Plugin-Dependencies", "").split(","):
            if not dependency or ";resolution:=optional" in dependency:
                continue
            dependency = dependency.split(";", 1)[0]
            dependency_name, dependency_version = dependency.split(":", 1)
            pending.append((dependency_name, dependency_version))
    server.ssh_plugins = provenance
    with socket.socket() as reservation:
        reservation.bind(("127.0.0.1", 0))
        server.ssh_port = reservation.getsockname()[1]
    server.ssh_keys = {}
    script = []
    for user in ("cli-test", "reader"):
        key = server.work / (user + "-ssh-key")
        subprocess.run(["ssh-keygen", "-q", "-t", "rsa", "-b", "2048", "-m", "PEM",
                        "-N", "", "-C", "disposable-e2e", "-f", str(key)],
                       check=True, capture_output=True, timeout=30)
        key.chmod(0o600)
        server.ssh_keys[user] = key
        public = key.with_suffix(key.suffix + ".pub").read_text().strip()
        script.append(
            f"hudson.model.User.getById('{user}', false).addProperty("
            "j.pluginManager.uberClassLoader.loadClass("
            "'org.jenkinsci.main.modules.cli.auth.ssh.UserPropertyImpl')"
            f".getConstructor(String.class).newInstance({json.dumps(public)}))")
    script.append(
        "j.pluginManager.uberClassLoader.loadClass('org.jenkinsci.main.modules.sshd.SSHD')"
        f".getMethod('get').invoke(null).setPort({server.ssh_port})")
    return [
        "-v", f"{plugins}:/usr/share/jenkins/ref/plugins:ro",
        "-p", f"127.0.0.1:{server.ssh_port}:{server.ssh_port}",
    ], "\n".join(script) + "\n"


def exercise(server, skip):
    """Compare SSH with the official Java SSH client, including trust/key failures."""
    if not hasattr(server, "ssh_keys"):
        raise AssertionError("real SSH fixture was not provisioned; release E2E cannot skip it")
    deadline = time.monotonic() + 30
    while time.monotonic() < deadline:
        try:
            with socket.create_connection(("127.0.0.1", server.ssh_port), timeout=1):
                break
        except OSError:
            time.sleep(0.2)
    else:
        raise AssertionError("real Jenkins SSH server did not start")
    home = server.work / "ssh-home"
    trust = home / ".ssh" / "known_hosts"
    trust.parent.mkdir(parents=True, mode=0o700)
    scanned = subprocess.run(["ssh-keyscan", "-T", "10", "-t", "rsa",
                              "-p", str(server.ssh_port), "127.0.0.1"],
                             capture_output=True, timeout=15)
    if scanned.returncode != 0 or not scanned.stdout.strip():
        raise AssertionError("could not retrieve host key from the owned loopback Jenkins SSH endpoint")
    trust.write_bytes(scanned.stdout)
    trust.chmod(0o600)
    config = server.work / "ssh-client-config"
    config.write_text("Host *\n  BatchMode yes\n  LogLevel ERROR\n")
    # Java SSH CLI has no --known-hosts flag; isolate its user.home instead.
    environment = {**server.env, "HOME": str(home)}

    def rust(arguments, data=None, user="cli-test", key=None, known_hosts=None, code=0):
        result = server.rust(
            "run", "--", *arguments, data=data, auth=None, transport="ssh", code=code,
            extra=("--ssh-user", user, "--identity", str(key or server.ssh_keys[user]),
                   "--known-hosts", str(known_hosts or trust), "--strict-host-key",
                   "--ssh-config", str(config)), env=environment)
        return result

    def java(arguments, data=None, user="cli-test", code=0):
        result = subprocess.run(
            ["java", "-Duser.home=" + str(home), "-jar", str(server.jar),
             "-s", server.url, "-ssh", "-user", user,
             "-i", str(server.ssh_keys[user]), "-strictHostKey", *arguments],
            input=data, capture_output=True, timeout=65, env=environment)
        server.check(result, code, "Java SSH")
        return result

    for arguments, code, user in [
        (["who-am-i"], 0, "cli-test"),
        (["help", "build"], 0, "cli-test"),
        (["get-job", "missing-ssh-e2e-job"], 3, "cli-test"),
        (["who-am-i"], 0, "reader"),
        (["create-job", "ssh-denied"], 6, "reader"),
    ]:
        actual = rust(arguments, user=user, code=code)
        expected = java(arguments, user=user, code=code)
        if (actual.returncode, actual.stdout, actual.stderr) != (expected.returncode, expected.stdout, expected.stderr):
            raise AssertionError(server.redact(
                f"SSH parity differs for {arguments[0]}: Rust={actual.returncode}, Java={expected.returncode}; "
                f"Rust stderr={actual.stderr[:1500]!r}; Java stderr={expected.stderr[:1500]!r}"))
    payload = bytes(range(256)) * 4096
    actual, expected = rust(["e2e-echo"], payload), java(["e2e-echo"], payload)
    if (actual.stdout, actual.stderr) != (payload, b"extension-stderr\n") or (
            actual.stdout, actual.stderr) != (expected.stdout, expected.stderr):
        raise AssertionError("SSH extension binary streams differ")
    argument = 'unicode 雪 spaces = & "quotes" \\\\ backslash'
    script = b"println args[0]"
    actual, expected = rust(["groovy", "=", argument], script), java(["groovy", "=", argument], script)
    if actual.stdout != expected.stdout or argument.encode() not in actual.stdout:
        raise AssertionError("SSH argument quoting differs from the official CLI")
    bad_trust = server.work / "wrong-known-hosts"
    public = server.ssh_keys["reader"].with_suffix(".pub").read_text().split()
    bad_trust.write_text(f"[127.0.0.1]:{server.ssh_port} {public[0]} {public[1]}\n")
    if rust(["who-am-i"], known_hosts=bad_trust, code=None).returncode != 255:
        raise AssertionError("changed SSH host key was accepted")
    if rust(["who-am-i"], user="cli-test", key=server.ssh_keys["reader"], code=None).returncode != 255:
        raise AssertionError("wrong user's explicit SSH identity was accepted")
