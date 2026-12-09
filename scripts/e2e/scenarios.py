"""Independent real-server scenarios; every yielded entry is one reported case."""
import contextlib
import base64
import hashlib
import json
import os
import re
import signal
import subprocess
import time
import uuid
import xml.etree.ElementTree as ET
from urllib.parse import quote

from .fixtures import JOB, ConnectProxy, Proxy, tls_context


def unique(prefix="job"):
    return "e2e-" + prefix + "-" + uuid.uuid4().hex[:10]


@contextlib.contextmanager
def job(server, transport, xml=JOB):
    name = unique("中文-😀")
    server.rust("job", "create", name, data=xml.encode(), transport=transport)
    try:
        yield name
    finally:
        # Cleanup must not replace the original assertion with a missing-job error.
        server.rust("job", "delete", name, transport=transport, code=None)


def equal(actual, expected):
    assert actual.returncode == expected.returncode, (
        f"exit differs: Rust={actual.returncode}, Java={expected.returncode}; "
        f"Rust stderr={actual.stderr[-1200:]!r}; Java stderr={expected.stderr[-1200:]!r}")
    assert actual.stdout == expected.stdout, (
        f"stdout differs from official Java CLI: Rust={actual.stdout[:1400]!r}; Java={expected.stdout[:1400]!r}")
    assert actual.stderr == expected.stderr, (
        f"stderr differs from official Java CLI: Rust={actual.stderr[:1400]!r}; Java={expected.stderr[:1400]!r}")


def parity(server, skip, transport, args, code):
    java_transport = "websocket" if transport == "auto" else transport
    actual = server.rust("run", "--", *args, transport=transport, code=code)
    expected = server.java(*args, transport=java_transport, code=code)
    try:
        equal(actual, expected)
    except AssertionError:
        prefix = server.work / ("parity-" + transport + "-" + args[0])
        for label, result in (("rust", actual), ("java", expected)):
            for stream in ("stdout", "stderr"):
                content = getattr(result, stream).decode("utf-8", errors="backslashreplace")
                prefix.with_name(prefix.name + f"-{label}.{stream}").write_text(server.redact(content))
        raise


def metadata(server, skip):
    info = json.loads(server.rust("server", "info", "--json").stdout)
    assert info["version"] == server.version, info
    assert "/jenkins/" in server.url


def command_catalog(server, skip):
    listing = server.rust("server", "commands")
    text = (listing.stdout + listing.stderr).decode("utf-8")
    names = re.findall(r"^  ([a-zA-Z0-9][\w-]*)$", text, re.MULTILINE)
    assert len(names) >= 20 and "e2e-echo" in names, names
    preferred = ["help", "who-am-i", "build", "console", "create-job", "get-job",
                 "create-node", "get-node", "create-view", "get-view", "stop-builds", "e2e-echo"]
    samples = [name for name in preferred if name in names]
    catalog = {"jenkins_version": server.version, "commands": names, "help_samples": []}
    server.command_catalog = catalog
    try:
        for name in samples:
            actual = server.rust("run", "--", "help", name)
            expected = server.java("help", name)
            equal(actual, expected)
            catalog["help_samples"].append({"command": name, "status": "passed"})
    finally:
        (server.work / "command-catalog.json").write_text(json.dumps(catalog, ensure_ascii=False, indent=2) + "\n")


def profiles(server, skip):
    config = server.work / "profiles.toml"
    other = server.work / "isolated.toml"
    def local(*args, **kwargs):
        return server.rust(*args, config=config, connect=False, **kwargs)
    local("profile", "add", "admin", "--url", server.url, "--auth-file",
          str(server.work / "cli-test.auth"), "--default")
    local("profile", "add", "reader", "--url", server.url, "--auth-file",
          str(server.work / "reader.auth"), "--activate")
    assert b"reader" in local("who-am-i").stdout
    local("profile", "use", "admin")
    assert b"cli-test" in local("who-am-i").stdout
    local("profile", "use", "-")
    assert b"reader" in local("who-am-i").stdout
    assert b"cli-test" in local("--profile", "admin", "who-am-i",
                                env={"JENKINS_PROFILE": "reader"}).stdout
    assert b"reader" in local("who-am-i").stdout, "explicit override changed active profile"
    assert b"cli-test" in local("who-am-i", env={"JENKINS_PROFILE": "admin"}).stdout
    local("profile", "unset-current")
    assert b"cli-test" in local("who-am-i").stdout
    result = local("--profile", "missing", "who-am-i", code=None)
    assert result.returncode != 0, "unknown profile silently fell back"
    assert json.loads(server.rust("profile", "list", "--json", config=other, connect=False).stdout) == []
    shown = local("profile", "show", "admin").stdout.decode()
    assert all(secret not in shown and secret not in config.read_text() for secret in server.secrets)
    assert config.stat().st_mode & 0o777 == 0o600


def explicit_auth_env(server, skip):
    result = server.rust("who-am-i", env={"JENKINS_USER_ID": "bad-user", "JENKINS_API_TOKEN": "bad-token"})
    assert b"cli-test" in result.stdout


def hudson_url(server, skip):
    result = server.rust("who-am-i", connect=False,
                         extra=("--auth", "@" + str(server.work / "cli-test.auth")),
                         env={"HUDSON_URL": server.url})
    assert b"cli-test" in result.stdout


def permission(server, skip, transport):
    with job(server, transport) as name:
        # Read succeeds while a write is denied by a genuine server ACL.
        assert name.encode() in server.rust("job", "list", auth="reader", transport=transport).stdout
        actual = server.rust("job", "disable", name, auth="reader", transport=transport, code=6)
        expected = server.java("disable-job", name, auth="reader",
                               transport="http" if transport == "http" else "websocket", code=6)
        equal(actual, expected)
        assert ET.fromstring(server.rust("job", "get", name, transport=transport).stdout).findtext("disabled") == "false"


def authentication(server, skip, transport, anonymous=False):
    if anonymous:
        auth = None
    else:
        auth = "invalid"
        path = server.work / "invalid.auth"
        path.write_text("cli-test:not-a-token")
        path.chmod(0o600)
    command = "list-jobs" if anonymous else "who-am-i"
    actual = server.rust(command, auth=auth, transport=transport, code=None)
    expected = server.java(command, auth=auth,
                           transport="http" if transport == "http" else "websocket", code=None)
    if actual.returncode != expected.returncode:
        (server.work / f"auth-{transport}-reference.log").write_text(server.redact(
            f"Rust exit={actual.returncode}\n" + actual.stderr.decode(errors="replace")
            + f"\nJava exit={expected.returncode}\n" + expected.stderr.decode(errors="replace")))
    assert expected.returncode != 0, "fixture unexpectedly permits unauthenticated access"
    assert actual.returncode == expected.returncode, (
        f"authentication exit differs: Rust={actual.returncode}, official Java={expected.returncode}; "
        f"official stderr={expected.stderr[-1600:]!r}")


def job_lifecycle(server, skip, transport):
    with job(server, transport) as name:
        get = lambda: ET.fromstring(server.rust("job", "get", name, transport=transport).stdout)
        assert get().findtext("description") == "E2E 中文 😀"
        assert name.encode() in server.rust("job", "list", transport=transport).stdout
        server.rust("job", "update", name, data=JOB.replace("E2E 中文 😀", "updated=世界").encode(), transport=transport)
        assert get().findtext("description") == "updated=世界"
        server.rust("job", "disable", name, transport=transport)
        assert get().findtext("disabled") == "true"
        server.rust("job", "enable", name, transport=transport)
        assert get().findtext("disabled") == "false"
        copy = unique("copy")
        try:
            server.rust("job", "copy", name, copy, transport=transport)
            assert ET.fromstring(server.rust("job", "get", copy, transport=transport).stdout).findtext("description") == "updated=世界"
        finally:
            server.rust("job", "delete", copy, transport=transport, code=None)
    server.rust("job", "get", name, code=3, transport=transport)


def job_reload(server, skip, transport):
    with job(server, transport) as name:
        server.rust("job", "reload", name, transport=transport)
        server.rust("job", "get", name, transport=transport)


def node_lifecycle(server, skip, transport):
    name = unique("agent")
    xml = f"""<slave><name>{name}</name><description>agent 中文</description><remoteFS>/tmp/e2e-agent</remoteFS>
<numExecutors>1</numExecutors><mode>EXCLUSIVE</mode><retentionStrategy class="hudson.slaves.RetentionStrategy$Always"/>
<launcher class="hudson.slaves.JNLPLauncher"/><label>e2e</label><nodeProperties/></slave>"""
    server.rust("node", "create", name, data=xml.encode(), transport=transport)
    try:
        tree = ET.fromstring(server.rust("node", "get", name, transport=transport).stdout)
        assert tree.findtext("description") == "agent 中文"
        server.rust("node", "update", name, data=xml.replace("agent 中文", "updated").encode(), transport=transport)
        assert ET.fromstring(server.rust("node", "get", name, transport=transport).stdout).findtext("description") == "updated"
        server.rust("node", "offline", name, "--message", "维护", transport=transport)
        assert server.api(f"computer/{name}/api/json")["temporarilyOffline"]
        server.rust("node", "online", name, transport=transport)
        assert not server.api(f"computer/{name}/api/json")["temporarilyOffline"]
        # This is an inbound node with no agent process, so failure is correct.
        actual = server.rust("node", "connect", name, "--force", transport=transport, code=None)
        expected = server.java("connect-node", name, "-f",
                               transport="http" if transport == "http" else "websocket", code=None)
        assert actual.returncode == expected.returncode == 1, (
            f"inbound connect without agent: Rust={actual.returncode}, Java={expected.returncode}")
        assert b"Agent failed to connect" in actual.stderr
        server.rust("node", "disconnect", name, "--message", "done", transport=transport)
    finally:
        server.rust("node", "delete", name, transport=transport, code=None)
    server.rust("node", "get", name, transport=transport, code=3)


def view_lifecycle(server, skip, transport):
    name = unique("view")
    xml = f"""<hudson.model.ListView><name>{name}</name><description>视图</description>
<filterExecutors>false</filterExecutors><filterQueue>false</filterQueue><properties class="hudson.model.View$PropertyList"/>
<jobNames><comparator class="hudson.util.CaseInsensitiveComparator"/></jobNames><jobFilters/><columns/></hudson.model.ListView>"""
    with job(server, transport) as job_name:
        server.rust("view", "create", name, data=xml.encode(), transport=transport)
        try:
            assert ET.fromstring(server.rust("view", "get", name, transport=transport).stdout).findtext("description") == "视图"
            server.rust("view", "update", name, data=xml.replace("视图", "changed").encode(), transport=transport)
            assert ET.fromstring(server.rust("view", "get", name, transport=transport).stdout).findtext("description") == "changed"
            server.rust("view", "add-jobs", name, job_name, transport=transport)
            assert job_name in [item["name"] for item in server.api(f"view/{name}/api/json")["jobs"]]
            server.rust("view", "remove-jobs", name, job_name, transport=transport)
            assert not server.api(f"view/{name}/api/json")["jobs"]
        finally:
            server.rust("view", "delete", name, transport=transport, code=None)
        server.rust("view", "get", name, transport=transport, code=3)


def build_success(server, skip, transport):
    with job(server, transport) as name:
        result = server.rust("build", "run", name, "--wait", "--console", "-p",
                             "MESSAGE=hello=世界😀", transport=transport)
        assert "hello=世界😀".encode() in result.stdout
        assert server.api(f"job/{quote(name)}/lastBuild/api/json")["result"] == "SUCCESS"
        equal(server.rust("build", "log", name, transport=transport),
              server.java("console", name, transport="http" if transport == "http" else "websocket"))
        tail = server.rust("build", "log", name, "--tail", "2", transport=transport).stdout
        assert b"Finished: SUCCESS" in tail
        server.rust("build", "delete", name, "1", transport=transport)
        assert server.api(f"job/{quote(name)}/api/json")["lastBuild"] is None


def build_failure(server, skip, transport):
    with job(server, transport, JOB.replace('echo "$MESSAGE"', "echo intentional-failure; exit 1")) as name:
        result = server.rust("build", "run", name, "--wait", "--console", transport=transport, code=None)
        expected = server.java("build", name, "-s", "-v",
                               transport="http" if transport == "http" else "websocket", code=None)
        assert result.returncode == expected.returncode == 2, (
            f"FAILURE ordinal: Rust={result.returncode}, Java={expected.returncode}")
        assert b"intentional-failure" in result.stdout and b"FAILURE" in result.stdout


def large_stream(server, skip, transport):
    text = ("中文😀<&>" * 20000).replace("&", "&amp;").replace("<", "&lt;").replace(">", "&gt;")
    xml = JOB.replace("E2E 中文 😀", text)
    with job(server, transport, xml) as name:
        description = ET.fromstring(server.rust("job", "get", name, transport=transport).stdout).findtext("description")
        assert description == "中文😀<&>" * 20000


def binary_stream(server, skip, transport):
    script = "stdout.write(((0..255).collect { it as byte }) as byte[]); stderr.write([0, -1, 10] as byte[])"
    result = server.rust("run", "--", "groovy", "=", data=script.encode(), transport=transport)
    assert result.stdout == bytes(range(256))
    assert result.stderr == b"\x00\xff\n"


def extension(server, skip, transport):
    commands = server.rust("server", "commands", transport=transport)
    assert b"e2e-echo" in commands.stdout + commands.stderr, "test CLICommand extension not advertised"
    payload = bytes(range(256)) * 4096
    actual = server.rust("run", "--", "e2e-echo", data=payload, transport=transport)
    expected = server.java("e2e-echo", data=payload, transport="http" if transport == "http" else "websocket")
    equal(actual, expected)
    assert hashlib.sha256(actual.stdout).digest() == hashlib.sha256(payload).digest()
    assert actual.stderr == b"extension-stderr\n"


def timeout(server, skip, transport):
    before = time.monotonic()
    server.rust("run", "--", "groovy", "=", data=b"Thread.sleep(20000)",
                extra=("--timeout", "1"), transport=transport, code=124, timeout=12)
    assert time.monotonic() - before < 10


def poll_build(server, name, predicate, seconds=20):
    deadline = time.monotonic() + seconds
    last = None
    while time.monotonic() < deadline:
        data = server.api(f"job/{quote(name)}/api/json")
        if data["lastBuild"]:
            last = server.api(f"job/{quote(name)}/lastBuild/api/json")
            if predicate(last):
                return last
        time.sleep(0.2)
    raise AssertionError(f"build state did not converge: {last}")


def interrupt_build(server, skip, transport, follow):
    if os.name != "posix":
        raise skip("SIGINT lifecycle requires POSIX")
    with job(server, transport, JOB.replace('echo "$MESSAGE"', "echo started; sleep 30")) as name:
        command = [str(server.binary), "--config", str(server.config), "--url", server.url,
                   "--auth", "@" + str(server.work / "cli-test.auth"), "--transport", transport,
                   "build", "run", name, "--follow" if follow else "--wait"]
        process = subprocess.Popen(command, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                                   stderr=subprocess.PIPE, env=server.env, start_new_session=True)
        try:
            poll_build(server, name, lambda build: build["building"])
            # Jenkins must enter the synchronous wait before the signal arrives.
            time.sleep(0.5)
            process.send_signal(signal.SIGINT)
            out, err = process.communicate(timeout=12)
            assert process.returncode == 130, f"SIGINT exit={process.returncode}, {err!r}"
            if follow:
                time.sleep(1)
                assert server.api(f"job/{quote(name)}/lastBuild/api/json")["building"], "-f canceled build"
            else:
                build = poll_build(server, name, lambda build: not build["building"])
                assert build["result"] == "ABORTED", build
        finally:
            if process.poll() is None:
                process.kill()
                process.communicate()
            server.groovy(f"Jenkins.instance.getItemByFullName('{name}').builds.each {{ if(it.building) it.doStop() }}")
            poll_build(server, name, lambda build: not build["building"])


def fallback(server, skip, status):
    with Proxy(server.url, reject_ws=status) as proxy:
        result = server.rust("who-am-i", transport="auto", url=proxy.url)
        assert b"cli-test" in result.stdout
        assert proxy.posts == 2, f"expected one duplex HTTP execution, got {proxy.requests}"
        assert sum("/cli/ws " in request for request in proxy.requests) == 1


def no_auth_fallback(server, skip, status):
    with Proxy(server.url, reject_ws=status) as proxy:
        result = server.rust("who-am-i", transport="auto", url=proxy.url, code=None)
        assert result.returncode != 0
        assert proxy.posts == 0, f"authentication failure replayed via HTTP: {proxy.requests}"


def no_replay(server, skip):
    marker = unique("marker").replace("-", "_")
    script = ("import jenkins.model.Jenkins\n"
              f"def f = new File(Jenkins.instance.rootDir, '{marker}'); "
              "f.text = ((f.exists() ? f.text.toInteger() : 0) + 1).toString(); "
              "println 'executed'; stdout.flush(); Thread.sleep(2000)")
    with Proxy(server.url, drop_output=True) as proxy:
        result = server.rust("run", "--", "groovy", "=", transport="auto",
                             url=proxy.url, data=script.encode(), code=None)
        assert result.returncode == 255, f"official connection-loss exit is 255, Rust={result.returncode}"
        assert proxy.starts == 1 and proxy.outputs >= 1, f"execution not observed: {proxy.starts}"
        assert proxy.posts == 0, "post-START failure replayed via HTTP"
    try:
        value = server.groovy(f"println new File(Jenkins.instance.rootDir, '{marker}').text").strip()
        assert value == b"1", f"expected exactly one completed side effect, got: {value!r}"
    finally:
        server.groovy(f"new File(Jenkins.instance.rootDir, '{marker}').delete()")


def missing_metadata(server, skip, transport):
    with Proxy(server.url, hide_login=True) as proxy:
        assert b"cli-test" in server.rust("who-am-i", url=proxy.url, transport=transport).stdout


def tls(server, skip, transport, mode):
    if not __import__("shutil").which("openssl"):
        raise skip("openssl executable unavailable for certificate fixture")
    context, cert = tls_context(server.work)
    with Proxy(server.url, tls=context) as proxy:
        if mode == "reject":
            result = server.rust("who-am-i", url=proxy.url, transport=transport, code=None)
            assert result.returncode != 0, "untrusted self-signed certificate accepted"
            assert not proxy.requests, "HTTP request sent before certificate validation"
        else:
            extra = ("--ca-cert", str(cert)) if mode == "ca" else ("--insecure",)
            result = server.rust("who-am-i", url=proxy.url, transport=transport, extra=extra)
            assert b"cli-test" in result.stdout
            if mode == "insecure":
                assert b"warn" in result.stderr.lower() or b"insecure" in result.stderr.lower()


def mtls(server, skip, transport, identity):
    if not __import__("shutil").which("openssl"):
        raise skip("openssl executable unavailable for mTLS fixture")
    import ssl
    context, cert = tls_context(server.work)
    context.load_verify_locations(cafile=str(cert))
    context.verify_mode = ssl.CERT_REQUIRED
    with Proxy(server.url, tls=context) as proxy:
        extra = ["--ca-cert", str(cert)]
        if identity:
            extra += ["--client-cert", str(cert), "--client-key", str(server.work / "tls.key")]
        result = server.rust("who-am-i", url=proxy.url, transport=transport, extra=extra,
                             code=0 if identity else None)
        if identity:
            assert b"cli-test" in result.stdout
        else:
            assert result.returncode != 0 and not proxy.requests, "mTLS accepted missing identity"


def connect_proxy(server, skip, transport, bypass):
    if not __import__("shutil").which("openssl"):
        raise skip("openssl executable unavailable for TLS/CONNECT fixture")
    context, cert = tls_context(server.work)
    with Proxy(server.url, tls=context) as terminator:
        with ConnectProxy(terminator.url) as forward:
            extra = ["--ca-cert", str(cert)]
            env = {}
            if bypass:
                extra += ["--no-proxy"]
                env = {"HTTPS_PROXY": forward.url, "HTTP_PROXY": forward.url, "ALL_PROXY": forward.url}
            else:
                extra += ["--proxy", forward.url]
            result = server.rust("who-am-i", url=terminator.url, transport=transport, extra=extra, env=env)
            assert b"cli-test" in result.stdout
            if bypass:
                assert not forward.requests, f"--no-proxy still used proxy: {forward.requests}"
            else:
                assert forward.requests and all(request.startswith("CONNECT ") for request in forward.requests)


def ssh(server, skip):
    from .ssh_fixture import exercise
    return exercise(server, skip)


def plugin_list(server, skip, transport):
    equal(server.rust("plugin", "list", transport=transport),
          server.java("list-plugins", transport="http" if transport == "http" else "websocket"))


def golden_lifecycle(server, skip, transport):
    """Actual Folder/Pipeline plugins, controller executor, archive and REST downloads."""
    root = unique("golden")
    folder = root + "/子目录 space"
    name = folder + "/流水线😀"
    payload = bytes(range(256)) * 64
    # Groovy 2.4 on the oldest Jenkins truncates supplementary-plane source
    # literals; keep artifact text BMP while binary content still covers 0..255.
    text = "pipeline artifact 中文\n".encode()
    script = ("node {\n"
              "  echo 'golden-start 中文'\n"
              f"  writeFile file: 'dist/data.bin', text: '{base64.b64encode(payload).decode()}', encoding: 'Base64'\n"
              "  writeFile file: 'dist/雪.txt', text: 'pipeline artifact 中文\\n', encoding: 'UTF-8'\n"
              "  archiveArtifacts artifacts: 'dist/**', fingerprint: true\n"
              "  echo 'golden-finished'\n}\n")
    source = server.work / ("Jenkinsfile-" + transport)
    source.write_text(script)
    kwargs = {"transport": transport}
    try:
        server.rust("folder", "create", folder, "--parents", **kwargs)
        assert "子目录 space".encode() in server.rust("folder", "list", root, **kwargs).stdout
        server.rust("pipeline", "create", name, "--file", str(source),
                     "--description", "preserve-description 中文", **kwargs)
        before_xml = server.rust("pipeline", "get", name, **kwargs).stdout
        (server.work / ("golden-before-" + transport + ".xml")).write_bytes(before_xml)
        before = ET.fromstring(before_xml)
        assert before.findtext("description") == "preserve-description 中文"
        assert before.findtext("definition/script") == script, "Pipeline creation changed Jenkinsfile text"
        result = server.rust("build", "run", name, "--wait", "--console", **kwargs, timeout=180)
        assert b"golden-finished" in result.stdout
        status = json.loads(server.rust("build", "status", name, "--json", **kwargs).stdout)
        assert status["number"] == 1 and status["result"] == "SUCCESS" and status["building"] is False
        assert b"golden-start" in server.rust("build", "log", name, "1", **kwargs).stdout
        inventory = json.loads(server.rust("artifact", "list", name, "--json", **kwargs).stdout)
        assert inventory["build"] == 1
        assert {item["relativePath"] for item in inventory["artifacts"]} == {"dist/data.bin", "dist/雪.txt"}
        output = server.work / ("download-" + transport)
        manifest = json.loads(server.rust("artifact", "download", name, "--output", str(output),
                                          "--json", **kwargs).stdout)
        assert manifest["build"] == 1 and len(manifest["files"]) == 2
        expected = {"dist/data.bin": payload, "dist/雪.txt": text}
        for item in manifest["files"]:
            relative = item["relative_path"]
            assert (output / relative).read_bytes() == expected[relative], f"artifact bytes differ: {relative}"
            assert item["sha256"] == hashlib.sha256(expected[relative]).hexdigest()
            assert item["bytes"] == len(expected[relative])
        duplicate = server.rust("artifact", "download", name, "--output", str(output), code=None, **kwargs)
        assert duplicate.returncode != 0, "artifact download unexpectedly overwrote existing files"
        assert (output / "dist/data.bin").read_bytes() == payload
        exact = server.work / ("exact-" + transport)
        server.rust("artifact", "download", name, "1", "--path", "dist/data.bin", "--output", str(exact), **kwargs)
        assert (exact / "dist/data.bin").read_bytes() == payload and not (exact / "dist/雪.txt").exists()
        included = server.work / ("included-" + transport)
        server.rust("artifact", "download", name, "1", "--include", "dist/*.txt", "--output", str(included), **kwargs)
        assert (included / "dist/雪.txt").read_bytes() == text and not (included / "dist/data.bin").exists()
        server.rust("job", "disable", name, **kwargs)
        disabled_xml = server.rust("pipeline", "get", name, **kwargs).stdout
        assert ET.fromstring(disabled_xml).findtext("disabled") == "true"
        source.write_text("node { echo 'golden-updated' }\n")
        server.rust("pipeline", "update", name, "--file", str(source), **kwargs)
        after_xml = server.rust("pipeline", "get", name, **kwargs).stdout
        (server.work / ("golden-after-" + transport + ".xml")).write_bytes(after_xml)
        after = ET.fromstring(after_xml)
        assert after.findtext("description") == before.findtext("description"), (
            f"update changed description: {before.findtext('description')!r} -> {after.findtext('description')!r}")
        assert after.findtext("disabled") == "true", "Pipeline update unexpectedly enabled a disabled job"
        server.rust("job", "enable", name, **kwargs)
        assert b"golden-updated" in server.rust("build", "run", name, "--wait", "--console", **kwargs, timeout=120).stdout
        assert json.loads(server.rust("build", "status", name, "2", "--json", **kwargs).stdout)["result"] == "SUCCESS"
        server.rust("pipeline", "delete", name, **kwargs)
        server.rust("pipeline", "get", name, code=3, **kwargs)
        server.rust("folder", "delete", folder, **kwargs)
    finally:
        server.rust("job", "delete", root, code=None, **kwargs)


def scenarios(transports):
    yield "server/version-and-context-path", metadata
    yield "server/command-catalog-safe-help-sample", command_catalog
    yield "profile/isolation-switch-precedence-secret-permissions", profiles
    yield "profile/explicit-auth-overrides-residual-env", explicit_auth_env
    yield "profile/hudson-url-fallback", hudson_url
    for transport in transports:
        yield f"golden/{transport}/folder-pipeline-artifact-lifecycle", lambda s, k, t=transport: golden_lifecycle(s, k, t)
        for suffix, args, code in [
            ("identity", ["who-am-i"], 0),
            ("commands", ["help"], 0),
            ("command-help", ["help", "build"], 0),
            ("missing-job", ["get-job", "e2e-does-not-exist"], 3),
            ("missing-argument", ["get-job"], 2),
            ("unknown-command", ["e2e-no-such-command"], 2),
            ("invalid-option", ["get-job", "--e2e-invalid"], 2),
        ]:
            yield f"{transport}/parity/{suffix}", lambda s, k, t=transport, a=args, c=code: parity(s, k, t, a, c)
        for suffix, function in [
            ("acl/read-allowed-write-denied", permission),
            ("auth/invalid-token", authentication),
            ("job/lifecycle-unicode-xml", job_lifecycle),
            ("job/reload-wrapper", job_reload),
            ("node/lifecycle", node_lifecycle),
            ("view/lifecycle-membership", view_lifecycle),
            ("build/success-parameters-log-tail-delete", build_success),
            ("build/failure-exit-parity", build_failure),
            ("stream/large-unicode-xml", large_stream),
            ("stream/binary-stdout-stderr", binary_stream),
            ("extension/discovery-binary-stdin-1MiB", extension),
            ("execution/timeout-124", timeout),
            ("proxy/login-metadata-optional", missing_metadata),
            ("plugin/list-parity", plugin_list),
        ]:
            yield f"{transport}/{suffix}", lambda s, k, t=transport, f=function: f(s, k, t)
        yield f"{transport}/auth/anonymous", lambda s, k, t=transport: authentication(s, k, t, True)
        for follow in (False, True):
            yield f"{transport}/build/interrupt-{'f-keeps-running' if follow else 's-aborts'}", lambda s, k, t=transport, f=follow: interrupt_build(s, k, t, f)
        for mode in ("reject", "ca", "insecure"):
            yield f"{transport}/tls/{mode}", lambda s, k, t=transport, m=mode: tls(s, k, t, m)
        for identity in (False, True):
            yield f"{transport}/tls/mtls-{'identity' if identity else 'reject-anonymous'}", lambda s, k, t=transport, i=identity: mtls(s, k, t, i)
        for bypass in (False, True):
            yield f"{transport}/proxy/{'no-proxy-bypasses-env' if bypass else 'https-connect'}", lambda s, k, t=transport, b=bypass: connect_proxy(s, k, t, b)
    for status in (400, 404, 405, 426, 501):
        yield f"proxy/fallback-before-start-{status}", lambda s, k, c=status: fallback(s, k, c)
    for status in (401, 403):
        yield f"proxy/no-fallback-auth-{status}", lambda s, k, c=status: no_auth_fallback(s, k, c)
    yield "proxy/no-replay-after-start", no_replay
    yield "ssh/real-jenkins", ssh
