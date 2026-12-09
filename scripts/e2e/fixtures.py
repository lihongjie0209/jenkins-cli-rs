"""Real Jenkins fixture and a deliberately small, byte-preserving reverse proxy."""
import base64
import contextlib
import hashlib
import json
import os
from pathlib import Path
import select
import shutil
import socket
import socketserver
import ssl
import subprocess
import threading
import time
import urllib.error
import urllib.request
import uuid

ROOT = Path(__file__).resolve().parents[2]
DEFAULT_IMAGES = [
    "jenkins/jenkins:2.375.4-jdk17",
    "jenkins/jenkins:2.426.3-lts-jdk17",
    "jenkins/jenkins:2.479.3-lts-jdk17",
    "jenkins/jenkins:lts-jdk21",
]

INIT = r"""
import jenkins.model.Jenkins
import hudson.security.*
import jenkins.security.ApiTokenProperty
import hudson.cli.CLICommand
import org.springframework.security.core.Authentication

class E2EAuthorization extends AuthorizationStrategy {
  ACL getRootACL() {
    return new ACL() {
      boolean hasPermission2(Authentication a, Permission p) {
        if (a.name == 'SYSTEM' || a.name == 'cli-test') return true
        return a.name == 'reader' && (p == Jenkins.READ || p == hudson.model.Item.READ)
      }
    }
  }
  Collection<String> getGroups() { return [] }
}
// Register a genuine CLICommand extension, without update-center/network dependencies.
class E2EEcho extends CLICommand {
  String getName() { 'e2e-echo' }
  String getShortDescription() { 'Disposable E2E binary stdin/stdout extension' }
  protected int run() {
    Jenkins.get().checkPermission(Jenkins.ADMINISTER)
    stdin.transferTo(stdout)
    stderr.print('extension-stderr\n')
    return 0
  }
}
def j = Jenkins.get()
def realm = new HudsonPrivateSecurityRealm(false)
['cli-test', 'reader'].each { name ->
  def user = realm.createAccount(name, UUID.randomUUID().toString())
  def token = user.getProperty(ApiTokenProperty).tokenStore.generateNewToken('e2e')
  new File(j.rootDir, name + '-token').text = token.plainValue
}
j.setSecurityRealm(realm)
j.setAuthorizationStrategy(new E2EAuthorization())
j.setNumExecutors(1)
j.setSlaveAgentPort(-1)
jenkins.model.JenkinsLocationConfiguration.get().setUrl(System.getenv('CLI_TEST_ROOT_URL'))
j.getExtensionList(CLICommand.class).add(new E2EEcho())
j.save()
new File(j.rootDir, 'e2e-ready').text = 'ready'
"""

JOB = """<project><description>E2E 中文 😀</description><keepDependencies>false</keepDependencies>
<properties><hudson.model.ParametersDefinitionProperty><parameterDefinitions>
<hudson.model.StringParameterDefinition><name>MESSAGE</name><defaultValue>ok</defaultValue>
</hudson.model.StringParameterDefinition></parameterDefinitions></hudson.model.ParametersDefinitionProperty></properties>
<scm class="hudson.scm.NullSCM"/><canRoam>true</canRoam><disabled>false</disabled>
<blockBuildWhenDownstreamBuilding>false</blockBuildWhenDownstreamBuilding>
<blockBuildWhenUpstreamBuilding>false</blockBuildWhenUpstreamBuilding><triggers/>
<concurrentBuild>false</concurrentBuild><builders><hudson.tasks.Shell>
<command>echo "$MESSAGE"</command></hudson.tasks.Shell></builders><publishers/><buildWrappers/></project>"""


def checked(args, **kwargs):
    result = subprocess.run(args, capture_output=True, text=True, timeout=180, **kwargs)
    if result.returncode:
        # Do not include arguments: some callers handle credential material.
        raise RuntimeError(f"{args[0]} exited {result.returncode}: {result.stderr[-4000:]}")
    return result.stdout.strip()


def clean_env():
    return {k: v for k, v in os.environ.items()
            if not k.startswith(("JENKINS_", "HUDSON_"))
            and k.lower() not in ("http_proxy", "https_proxy", "all_proxy", "no_proxy")}


def port():
    with socket.socket() as reservation:
        reservation.bind(("127.0.0.1", 0))
        return reservation.getsockname()[1]


class Jenkins:
    def __init__(self, image, binary, work):
        self.image, self.binary, self.work = image, binary, work
        self.name = "jenkins-cli-e2e-" + uuid.uuid4().hex[:12]
        self.url = f"http://127.0.0.1:{port()}/jenkins/"
        self.env = clean_env()
        self.config = work / "config.toml"
        self.secrets = []
        self.version = None
        self.digest = []
        self.started = False
        self.enable_ssh = False
        self.enable_pipeline = False

    def start(self):
        inspect = json.loads(checked(["docker", "image", "inspect", self.image]))[0]
        self.digest = inspect.get("RepoDigests", [])
        self.image_id = inspect["Id"]
        extra_args, extra_init = [], ""
        if self.enable_ssh or self.enable_pipeline:
            from .ssh_fixture import prepare
            extra_args, extra_init = prepare(self, inspect)
        init = self.work / "init.groovy"
        init.write_text(INIT.replace("j.save()\nnew File(j.rootDir, 'e2e-ready')",
                                     extra_init + "j.save()\nnew File(j.rootDir, 'e2e-ready')"))
        init.chmod(0o644)
        host_port = self.url.split(":")[2].split("/")[0]
        checked(["docker", "run", "-d", "--rm", "--name", self.name,
                 "--memory", "1200m", "-p", f"127.0.0.1:{host_port}:8080",
                 "-e", "JAVA_OPTS=-Djenkins.install.runSetupWizard=false "
                 "-Dhudson.remoting.ClassFilter=E2EAuthorization -Xmx512m",
                 "-e", "CLI_TEST_ROOT_URL=" + self.url,
                 "-v", f"{init}:/usr/share/jenkins/ref/init.groovy.d/e2e.groovy:ro",
                 *extra_args, self.image, "--prefix=/jenkins"])
        self.started = True
        deadline = time.monotonic() + 240
        opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
        while time.monotonic() < deadline:
            try:
                with opener.open(self.url + "login", timeout=3) as response:
                    self.version = response.headers.get("X-Jenkins")
                ready = subprocess.run(["docker", "exec", self.name, "test", "-f",
                                        "/var/jenkins_home/e2e-ready"], capture_output=True, timeout=10)
                if self.version and ready.returncode == 0:
                    break
            except (OSError, urllib.error.URLError, subprocess.TimeoutExpired):
                pass
            time.sleep(1)
        else:
            raise RuntimeError("Jenkins/init script did not become ready in 240s")
        for user in ("cli-test", "reader"):
            token = checked(["docker", "exec", self.name, "cat", f"/var/jenkins_home/{user}-token"])
            self.secrets.extend([token, base64.b64encode(f"{user}:{token}".encode()).decode()])
            auth = self.work / (user + ".auth")
            auth.write_text(user + ":" + token)
            auth.chmod(0o600)
        self.jar = self.work / "jenkins-cli.jar"
        with opener.open(self.url + "jnlpJars/jenkins-cli.jar", timeout=30) as response:
            self.jar.write_bytes(response.read())

    def redact(self, text):
        for secret in self.secrets:
            text = text.replace(secret, "[REDACTED]")
        return text

    def rust(self, *args, data=None, code=0, transport="websocket", url=None,
             auth="cli-test", extra=(), env=None, timeout=65, config=None, connect=True):
        command = [str(self.binary), "--config", str(config or self.config)]
        if connect:
            command += ["--url", url or self.url, "--transport", transport]
            if auth is not None:
                command += ["--auth", "@" + str(self.work / (auth + ".auth"))]
        command += list(extra) + list(args)
        result = subprocess.run(command, input=data, capture_output=True,
                                env={**self.env, **(env or {})}, timeout=timeout)
        self.check(result, code, "Rust " + " ".join(args[:3]))
        return result

    def java(self, *args, data=None, code=0, transport="websocket", auth="cli-test", url=None):
        command = ["java", "-jar", str(self.jar), "-s", url or self.url,
                   "-webSocket" if transport == "websocket" else "-http"]
        if auth is not None:
            command += ["-auth", "@" + str(self.work / (auth + ".auth"))]
        for attempt in range(1, 6):
            result = subprocess.run(command + list(args), input=data, capture_output=True,
                                    env=self.env, timeout=65)
            reference_npe = (result.returncode == 255
                             and args[0] in ("who-am-i", "list-jobs", "help")
                             and b"DeploymentException: Handshake error" in result.stderr
                             and b"java.lang.NullPointerException" in result.stderr
                             and b"upgradeRequest" in result.stderr
                             and b"org.glassfish.tyrus" in result.stderr)
            if not reference_npe:
                break
            artifact = self.work / f"reference-npe-{uuid.uuid4().hex}.log"
            artifact.write_text(self.redact(result.stderr.decode(errors="backslashreplace")))
            if not hasattr(self, "reference_failures"):
                self.reference_failures = []
            self.reference_failures.append({"kind": "Tyrus UpgradeRequest NPE", "attempt": attempt,
                                            "command": args[0], "exit": result.returncode,
                                            "artifact": str(artifact)})
            if attempt == 5:
                raise AssertionError(f"official Java CLI reference infrastructure failed: "
                                     f"Tyrus UpgradeRequest NPE persisted for all 5 attempts; {artifact}")
        self.check(result, code, "Java " + " ".join(args[:3]))
        return result

    def check(self, result, code, label):
        if code is not None and result.returncode != code:
            raise AssertionError(self.redact(
                f"{label}: expected exit {code}, got {result.returncode}; "
                f"stdout={result.stdout[-1500:]!r}; stderr={result.stderr[-2500:]!r}"))

    def groovy(self, script, **kwargs):
        return self.rust("run", "--", "groovy", "=",
                         data=("import jenkins.model.Jenkins\n" + script).encode(), **kwargs).stdout

    def api(self, path):
        auth = (self.work / "cli-test.auth").read_bytes()
        request = urllib.request.Request(self.url + path, headers={
            "Authorization": "Basic " + base64.b64encode(auth).decode()})
        opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
        with opener.open(request, timeout=10) as response:
            return json.load(response)

    def save_logs(self):
        if self.started:
            result = subprocess.run(["docker", "logs", "--tail", "350", self.name],
                                    capture_output=True, text=True, timeout=20)
            (self.work / "jenkins.log").write_text(self.redact(result.stdout + result.stderr))

    def close(self):
        if self.started:
            subprocess.run(["docker", "rm", "-f", "-v", self.name],
                           capture_output=True, timeout=45)
        for user in ("cli-test", "reader"):
            (self.work / (user + ".auth")).unlink(missing_ok=True)
        for key in getattr(self, "ssh_keys", {}).values():
            key.unlink(missing_ok=True)


class Proxy:
    """Raw duplex reverse proxy; no credentials/bodies retained in request logs.

    WebSocket START/output frame observation is intentionally framing-aware (not a
    byte substring search), so the no-replay test proves execution began.
    """
    def __init__(self, backend, reject_ws=None, drop_output=False, tls=None, hide_login=False):
        from urllib.parse import urlsplit
        parsed = urlsplit(backend)
        self.backend = (parsed.hostname, parsed.port)
        self.origin = f"http://{parsed.netloc}"
        self.reject_ws, self.drop_output = reject_ws, drop_output
        self.hide_login = hide_login
        self.requests = []
        self.starts = 0
        self.outputs = 0
        self.lock = threading.Lock()
        self.connections = set()
        fixture = self

        class Handler(socketserver.BaseRequestHandler):
            def handle(self):
                client = self.request
                upstream = None
                try:
                    if tls:
                        client = tls.wrap_socket(client, server_side=True)
                    client.settimeout(10)
                    with fixture.lock:
                        fixture.connections.add(client)
                    header = bytearray()
                    while not header.endswith(b"\r\n\r\n"):
                        block = client.recv(1)
                        if not block or len(header) > 65536:
                            return
                        header.extend(block)
                    lines = bytes(header).split(b"\r\n")
                    request = lines[0].decode("ascii")
                    with fixture.lock:
                        fixture.requests.append(request)
                    ws = b"/cli/ws " in lines[0]
                    status = fixture.reject_ws if ws else None
                    if fixture.hide_login and b"/login " in lines[0]:
                        status = 404
                    if status:
                        client.sendall(f"HTTP/1.1 {status} Fixture\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".encode())
                        return
                    # A correctly configured TLS terminating proxy rewrites Origin.
                    lines = [b"Origin: " + fixture.origin.encode() if line.lower().startswith(b"origin:")
                             else line for line in lines]
                    lines = [f"Host: {fixture.backend[0]}:{fixture.backend[1]}".encode()
                             if line.lower().startswith(b"host:") else line for line in lines]
                    if not ws:
                        # Keep each observed HTTP request on its own connection;
                        # otherwise a reused metadata GET socket hides later POSTs.
                        lines = [line for line in lines if not line.lower().startswith(b"connection:")]
                        lines.insert(1, b"Connection: close")
                    upstream = socket.create_connection(fixture.backend, timeout=10)
                    upstream.sendall(b"\r\n".join(lines))
                    upstream.settimeout(None)
                    client.settimeout(None)
                    with fixture.lock:
                        fixture.connections.add(upstream)
                    buffers = {client: bytearray(), upstream: bytearray()}
                    response_header = bytearray()
                    upgraded = False
                    while True:
                        ready, _, _ = select.select([client, upstream], [], [], 1)
                        if fixture.stopping:
                            return
                        for source in ready:
                            data = source.recv(65536)
                            if not data:
                                return
                            target = upstream if source is client else client
                            target.sendall(data)
                            if not ws:
                                continue
                            if source is upstream and not upgraded:
                                response_header.extend(data)
                                if b"\r\n\r\n" not in response_header:
                                    continue
                                head, data = response_header.split(b"\r\n\r\n", 1)
                                if not head.startswith(b"HTTP/1.1 101"):
                                    return
                                upgraded = True
                            if source is client or upgraded:
                                buffer = buffers[source]
                                buffer.extend(data)
                                for payload in websocket_frames(buffer):
                                    if source is client and payload == b"\x03":
                                        with fixture.lock:
                                            fixture.starts += 1
                                    if source is upstream and payload[:1] == b"\x07":
                                        with fixture.lock:
                                            fixture.outputs += 1
                                        if fixture.drop_output:
                                            return
                except (OSError, ValueError):
                    pass
                finally:
                    for connection in (client, upstream):
                        if connection:
                            with fixture.lock:
                                fixture.connections.discard(connection)
                            with contextlib.suppress(OSError):
                                connection.shutdown(socket.SHUT_RDWR)
                            connection.close()

        class Server(socketserver.ThreadingTCPServer):
            allow_reuse_address = True
            daemon_threads = True

        self.server = Server(("127.0.0.1", 0), Handler)
        self.url = f"{'https' if tls else 'http'}://127.0.0.1:{self.server.server_address[1]}/jenkins/"
        self.stopping = False
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()

    def __enter__(self):
        return self

    def __exit__(self, *_):
        self.stopping = True
        self.server.shutdown()
        with self.lock:
            connections = list(self.connections)
        for connection in connections:
            with contextlib.suppress(OSError):
                connection.shutdown(socket.SHUT_RDWR)
        self.server.server_close()
        self.thread.join(timeout=3)

    @property
    def posts(self):
        return sum(request.startswith("POST ") for request in self.requests)


def websocket_frames(buffer):
    while len(buffer) >= 2:
        length = buffer[1] & 127
        offset = 2
        if length in (126, 127):
            size = 2 if length == 126 else 8
            if len(buffer) < offset + size:
                return
            length = int.from_bytes(buffer[offset:offset + size], "big")
            offset += size
        masked = buffer[1] & 128
        mask = buffer[offset:offset + 4] if masked else b""
        offset += 4 if masked else 0
        if len(buffer) < offset + length:
            return
        payload = bytes(buffer[offset:offset + length])
        if masked:
            payload = bytes(value ^ mask[index % 4] for index, value in enumerate(payload))
        del buffer[:offset + length]
        yield payload


class ConnectProxy:
    """Loopback CONNECT-only forward proxy restricted to one fixture endpoint."""
    def __init__(self, target):
        from urllib.parse import urlsplit
        parsed = urlsplit(target)
        self.target = f"{parsed.hostname}:{parsed.port}"
        self.requests = []
        fixture = self

        class Handler(socketserver.BaseRequestHandler):
            def handle(self):
                client = self.request
                client.settimeout(15)
                upstream = None
                try:
                    header = bytearray()
                    while not header.endswith(b"\r\n\r\n"):
                        data = client.recv(1)
                        if not data or len(header) > 65536:
                            return
                        header.extend(data)
                    request = bytes(header).split(b"\r\n", 1)[0].decode("ascii")
                    fixture.requests.append(request)
                    method, target, _ = request.split(" ")
                    if method != "CONNECT" or target != fixture.target:
                        client.sendall(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n")
                        return
                    upstream = socket.create_connection((parsed.hostname, parsed.port), timeout=10)
                    client.sendall(b"HTTP/1.1 200 Connection established\r\n\r\n")
                    client.settimeout(None)
                    upstream.settimeout(None)
                    while not fixture.stopping:
                        ready, _, _ = select.select([client, upstream], [], [], 0.5)
                        for source in ready:
                            data = source.recv(65536)
                            if not data:
                                return
                            (upstream if source is client else client).sendall(data)
                except OSError:
                    pass
                finally:
                    if upstream:
                        upstream.close()

        class Server(socketserver.ThreadingTCPServer):
            allow_reuse_address = True
            daemon_threads = True

        self.server = Server(("127.0.0.1", 0), Handler)
        self.url = f"http://127.0.0.1:{self.server.server_address[1]}"
        self.stopping = False
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()

    def __enter__(self):
        return self

    def __exit__(self, *_):
        self.stopping = True
        self.server.shutdown()
        self.server.server_close()
        self.thread.join(timeout=3)


def tls_context(work):
    key, cert = work / "tls.key", work / "tls.crt"
    checked(["openssl", "req", "-x509", "-newkey", "rsa:2048", "-nodes",
             "-keyout", str(key), "-out", str(cert), "-days", "2",
             "-subj", "/CN=localhost", "-addext", "subjectAltName=IP:127.0.0.1,DNS:localhost",
             "-addext", "basicConstraints=critical,CA:TRUE"])
    key.chmod(0o600)
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    context.load_cert_chain(cert, key)
    return context, cert


def freeze_binary(source, destination):
    shutil.copy2(source, destination)
    destination.chmod(0o755)
    return hashlib.sha256(destination.read_bytes()).hexdigest()
