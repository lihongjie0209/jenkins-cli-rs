# Real Jenkins E2E matrix

`scripts/lts_matrix.py` uses only Python's standard library. Requirements:
Docker, Python 3.10+, Java 21+ (the official comparison CLI only), and OpenSSL
for TLS fixtures. The Rust executable itself does not need Java.

```sh
# Discover cargo's actual target_directory, build, and freeze a binary snapshot.
python3 scripts/lts_matrix.py
# Explicitly fetch the four default images first, including 2.479.3-lts-jdk17.
python3 scripts/lts_matrix.py --pull
# Local/offline runs never implicitly download images.
python3 scripts/lts_matrix.py --image jenkins/jenkins:2.426.3-lts-jdk17 \
  --binary /path/to/jenkins --transport websocket \
  --scenario '*/build/*' --scenario 'proxy/*' \
  --output /tmp/opencode/e2e.json --junit /tmp/opencode/e2e.xml
python3 scripts/lts_matrix.py --list
python3 -m unittest discover -s tests/e2e -p 'test_*.py' -v
```

Default images: `2.375.4-jdk17`, `2.426.3-lts-jdk17`,
`2.479.3-lts-jdk17`, and moving `lts-jdk21`. Every report records the *observed*
Jenkins version, image ID, repository digests, Java version, and frozen binary
SHA256. A moving image tag is not treated as evidence of a fixed version.
`--image`, `--transport`, and `--scenario` are repeatable; scenario filters use
shell globs. No matched cases is an error, not a green run.

## Isolation, reporting, and safety

Each image gets a fresh authenticated Jenkins with one admin and a genuinely
read-only account. Only `127.0.0.1` is published. Old versions must **never** be
published on public interfaces. The runner removes only its own uniquely named
container and anonymous volumes, in `finally`; it never prunes Docker resources.
Use normal SIGINT to interrupt (SIGKILL cannot execute cleanup). A frozen binary
copy makes concurrent production rebuilds irrelevant.

JSON and JUnit are updated after each case and image. Every listed scenario is
one case, regardless of how many assertions or CLI invocations it contains;
these are scenario counts, **not** individual assertion counts. Assertion
failures continue to later cases/images and result in exit 1. Exit 130 means
interruption. Startup failures are failures, with selected cases explicitly
skipped. Missing/inapplicable capabilities use explicit skip reasons.
`complete` stays false until all requested images finish; a live/partial report
must never satisfy a release gate. Reports also record requested images, selected
scenario names, and Git commit/dirty state under `metadata` (null when unavailable,
not a fabricated clean tree). A development run before committing is not release
evidence, even when its tests pass. CI release runs should let the runner build
from the clean checkout rather than supply an unrelated `--binary`.

Artifacts default to `tests/e2e/results/latest.{json,xml}` (gitignored).
Private run directories under `/tmp/opencode/jenkins-e2e-*` preserve the binary,
Java jar, fixture files, failure traces, and redacted Jenkins logs for diagnosis.
Token files are mode 0600 and deleted on teardown; token and Basic-auth values
are redacted from reports/logs. Do not publish raw run directories. TLS private
keys are disposable but retained mode 0600. No credentials are passed literally
on process command lines. Successful startup does not count as a test.

## Coverage and honest boundaries

* WebSocket, HTTP duplex, auto: official Java stdout/stderr/exit parity for
  help, identity, argument/command/object errors; server-side ACL denials;
  invalid/anonymous authentication; Unicode job XML CRUD/copy/disable/reload;
  node XML CRUD/disconnect/offline/online and expected inbound-connect failure
  parity (there is no live agent process); view CRUD/membership;
  parameterized successful/failed builds, console/tail/delete; timeout 124;
  real SIGINT 130 with `-s` aborting versus `-f` continuing.
* Binary stdin/stdout/stderr, 1 MiB extension echo, large Unicode XML,
  context paths and server version discovery. The safe-help catalog scenario
  records every advertised command and byte-compares up to twelve core/extension
  `help COMMAND` samples, never executing the potentially destructive commands.
  This remains **one** scenario, not twelve inflated case counts.
* Real `CLICommand` extension registered during disposable init, exercised and
  compared with Java. This is a test extension, **not** a claim that every
  third-party plugin or installation/restart workflow has been tested.
* A byte-preserving loopback reverse proxy forwards to real Jenkins: rejects
  Upgrade with each supported fallback status; forbids fallback on 401/403;
  drops a WebSocket only after server output proves a side effect executed;
  checks one START, no HTTP replay, and a server-side execution counter.
* TLS terminator uses a fresh SAN certificate: untrusted rejection, explicit
  custom CA, warning-producing `--insecure`, and required-client-certificate
  mTLS rejection/acceptance, for all selected transports.
* Restricted loopback CONNECT forward proxy with TLS-wrapped real Jenkins:
  explicit `--proxy` tunneling and `--no-proxy` bypass of proxy environment.
* Profiles: real server identity with two permissions, switching/default/
  previous/environment/explicit precedence, isolated configs, unknown profile
  rejection, secret references and Unix permissions.

Minimal official images have no SSH server plugin. The real SSH case explicitly
**skips**, never passes, until a compatible sshd plugin and real key/known-host
fixture are provisioned. Arbitrary plugins, LDAP/OIDC/bearer auth acceptance,
reverse-proxy auth, authenticated/SOCKS forward proxies, Windows signal behavior,
Remoting, and every Jenkins weekly release are not covered by this suite.
Planned or newly written cases are not evidence until actually executed; use
the JSON/JUnit file and binary hash to distinguish baseline failures from
post-fix regressions.
