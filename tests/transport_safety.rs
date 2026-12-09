use std::{
    process::Output,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use futures_util::{SinkExt, StreamExt};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::Notify,
    task::JoinHandle,
};
use tokio_tungstenite::{
    WebSocketStream,
    tungstenite::{Message, handshake::derive_accept_key, protocol::Role},
};

#[derive(Clone, Copy)]
enum Mode {
    Fallback,
    Forbidden,
    Unauthorized,
    ModernUnauthorized,
    CloseAfterStart,
    Binary,
    Slow,
    CrossOriginRedirect,
    OldServer,
    HiddenMetadata,
    WsRedirect,
    WsCrossOriginRedirect,
    UploadCompleted,
}

struct Mock {
    url: String,
    requests: Arc<Mutex<Vec<String>>>,
    starts: Arc<AtomicUsize>,
    task: JoinHandle<()>,
}

impl Drop for Mock {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Mock {
    async fn new(mode: Mode) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/jenkins/", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let starts = Arc::new(AtomicUsize::new(0));
        let seen = requests.clone();
        let executions = starts.clone();
        let http_start = Arc::new(Notify::new());
        let task = tokio::spawn(async move {
            loop {
                let Ok((socket, _)) = listener.accept().await else {
                    return;
                };
                let seen = seen.clone();
                let executions = executions.clone();
                let http_start = http_start.clone();
                tokio::spawn(async move {
                    serve(socket, mode, seen, executions, http_start).await;
                });
            }
        });
        Self {
            url,
            requests,
            starts,
            task,
        }
    }

    async fn cli(&self, extra: &[&str]) -> Output {
        self.cli_env(extra, &[]).await
    }

    async fn cli_env(&self, extra: &[&str], environment: &[(&str, &str)]) -> Output {
        let dir = tempfile::tempdir().unwrap();
        let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_jenkins"));
        for name in [
            "JENKINS_URL",
            "JENKINS_PROFILE",
            "JENKINS_USER_ID",
            "JENKINS_API_TOKEN",
            "JENKINS_CLI_CONFIG",
            "HUDSON_URL",
        ] {
            command.env_remove(name);
        }
        command.envs(environment.iter().copied());
        command.arg("--config").arg(dir.path().join("config.toml"));
        if !environment.iter().any(|(name, _)| *name == "HUDSON_URL") {
            command.arg("--url").arg(&self.url);
        }
        command.args(extra).arg("who-am-i");
        tokio::time::timeout(Duration::from_secs(10), command.output())
            .await
            .unwrap()
            .unwrap()
    }
}

async fn serve(
    mut socket: TcpStream,
    mode: Mode,
    seen: Arc<Mutex<Vec<String>>>,
    starts: Arc<AtomicUsize>,
    http_start: Arc<Notify>,
) {
    let mut header = Vec::new();
    loop {
        let Ok(byte) = socket.read_u8().await else {
            return;
        };
        header.push(byte);
        if header.ends_with(b"\r\n\r\n") {
            break;
        }
        if header.len() > 65536 {
            return;
        }
    }
    let request = String::from_utf8_lossy(&header).to_string();
    seen.lock()
        .unwrap()
        .push(request.lines().next().unwrap().to_owned());
    if request.starts_with("GET /jenkins/login ") {
        if matches!(mode, Mode::Unauthorized | Mode::ModernUnauthorized)
            && !request
                .to_ascii_lowercase()
                .lines()
                .any(|line| line.starts_with("authorization:"))
        {
            seen.lock().unwrap().push("ANONYMOUS_METADATA".into());
        }
        if matches!(mode, Mode::CrossOriginRedirect) {
            let _ = socket.write_all(b"HTTP/1.1 302 Found\r\nLocation: http://localhost:9/stolen\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
        } else if matches!(mode, Mode::HiddenMetadata) {
            let _ = socket
                .write_all(
                    b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await;
        } else if matches!(mode, Mode::ModernUnauthorized) {
            let _ = socket.write_all(b"HTTP/1.1 200 OK\r\nX-Jenkins: 2.580.3\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
        } else if matches!(mode, Mode::OldServer) {
            let _ = socket.write_all(b"HTTP/1.1 200 OK\r\nX-Jenkins: 2.216\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
        } else {
            let _ = socket.write_all(b"HTTP/1.1 200 OK\r\nX-Jenkins: 2.426.3\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
        }
    } else if request.starts_with("GET /jenkins/cli/ws ")
        || request.starts_with("GET /jenkins/redirected-ws ")
    {
        let origin = request.lines().find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("origin").then(|| value.trim())
        });
        assert!(
            origin.is_some_and(
                |value| value.starts_with("http://127.0.0.1:") && !value.ends_with('/')
            )
        );
        if matches!(mode, Mode::WsRedirect | Mode::WsCrossOriginRedirect)
            && request.starts_with("GET /jenkins/cli/ws ")
        {
            let location = if matches!(mode, Mode::WsRedirect) {
                "/jenkins/redirected-ws"
            } else {
                "http://localhost:9/stolen"
            };
            let _ = socket.write_all(format!("HTTP/1.1 307 Temporary Redirect\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").as_bytes()).await;
            return;
        }
        if matches!(
            mode,
            Mode::Fallback
                | Mode::Forbidden
                | Mode::Unauthorized
                | Mode::ModernUnauthorized
                | Mode::UploadCompleted
        ) {
            let status = if matches!(mode, Mode::Forbidden) {
                "403 Forbidden"
            } else if matches!(mode, Mode::Unauthorized | Mode::ModernUnauthorized) {
                "401 Unauthorized"
            } else {
                "404 Not Found"
            };
            let _ = socket
                .write_all(
                    format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                        .as_bytes(),
                )
                .await;
            return;
        }
        let key = request
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("sec-websocket-key")
                    .then(|| value.trim())
            })
            .unwrap();
        let accept = derive_accept_key(key.as_bytes());
        let _ = socket.write_all(format!("HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n").as_bytes()).await;
        let mut ws = WebSocketStream::from_raw_socket(socket, Role::Server, None).await;
        while let Some(Ok(message)) = ws.next().await {
            if let Message::Binary(ref frame) = message
                && frame.first() == Some(&0)
            {
                seen.lock().unwrap().push("ARG".into());
            }
            if let Message::Binary(frame) = message
                && frame.as_ref() == [3]
            {
                starts.fetch_add(1, Ordering::SeqCst);
                match mode {
                    Mode::CloseAfterStart => {
                        let _ = ws.close(None).await;
                        return;
                    }
                    Mode::Binary | Mode::HiddenMetadata | Mode::WsRedirect => {
                        for frame in [
                            vec![7, 0, 255, 10],
                            vec![8, b'e', b'r', b'r'],
                            vec![4, 0, 0, 0, 6],
                        ] {
                            let _ = ws.send(Message::Binary(frame.into())).await;
                        }
                        // Dropping TCP with unread END_STDIN can issue a Windows RST
                        // and discard the EXIT bytes we just wrote. Drain the peer
                        // until it closes after receiving EXIT, like a real session.
                        let _ = ws.close(None).await;
                        let _ = tokio::time::timeout(Duration::from_secs(3), async {
                            while let Some(message) = ws.next().await {
                                if matches!(message, Ok(Message::Close(_)) | Err(_)) {
                                    break;
                                }
                            }
                        })
                        .await;
                        return;
                    }
                    Mode::Slow => {
                        // Wait for cancellation to close the connection.
                    }
                    _ => return,
                }
            }
        }
    } else if request.starts_with("POST /jenkins/cli?remoting=false ") {
        if request.to_ascii_lowercase().contains("side: download") {
            // Initial zero, STDOUT("ok"), EXIT(42), each HTTP frame length excludes opcode.
            let body = [0, 0, 0, 0, 2, 7, b'o', b'k', 0, 0, 0, 4, 4, 0, 0, 0, 42];
            let header = format!(
                "HTTP/1.1 200 OK\r\nHudson-Duplex: true\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = socket.write_all(header.as_bytes()).await;
            // Real Jenkins emits results only after START arrives on the upload.
            http_start.notified().await;
            let _ = socket.write_all(&body).await;
        } else {
            let mut buffer = [0; 8192];
            let mut received = Vec::new();
            while let Ok(length) = socket.read(&mut buffer).await {
                if length == 0 {
                    return;
                }
                received.extend_from_slice(&buffer[..length]);
                if received.windows(5).any(|bytes| bytes == [0, 0, 0, 0, 3]) {
                    if matches!(mode, Mode::UploadCompleted) {
                        let _ = socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
                        http_start.notify_one();
                        return;
                    }
                    http_start.notify_one();
                }
            }
        }
    }
}

#[tokio::test]
async fn websocket_failure_before_start_falls_back_to_http() {
    let mock = Mock::new(Mode::Fallback).await;
    let output = mock.cli(&[]).await;
    assert_eq!(
        output.status.code(),
        Some(42),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stdout, b"ok");
    assert!(
        mock.requests
            .lock()
            .unwrap()
            .iter()
            .any(|r| r.starts_with("POST "))
    );
}

#[tokio::test]
async fn permission_denied_never_triggers_transport_fallback() {
    let mock = Mock::new(Mode::Forbidden).await;
    let output = mock.cli(&[]).await;
    assert!(!output.status.success());
    assert_eq!(output.status.code(), Some(255));
    assert!(
        !mock
            .requests
            .lock()
            .unwrap()
            .iter()
            .any(|r| r.starts_with("POST "))
    );
}

#[tokio::test]
async fn invalid_authentication_matches_official_handshake_exit() {
    let mock = Mock::new(Mode::Unauthorized).await;
    let output = mock.cli(&["--auth", "user:invalid-token"]).await;
    assert_eq!(output.status.code(), Some(255));
    assert!(
        !mock
            .requests
            .lock()
            .unwrap()
            .iter()
            .any(|request| request.starts_with("POST "))
    );
}

#[tokio::test]
async fn modern_authentication_matches_new_official_handshake_exit() {
    let mock = Mock::new(Mode::ModernUnauthorized).await;
    let output = mock
        .cli(&["--transport", "websocket", "--auth", "user:invalid-token"])
        .await;
    assert_eq!(output.status.code(), Some(15));
    assert!(
        mock.requests
            .lock()
            .unwrap()
            .iter()
            .any(|request| request == "ANONYMOUS_METADATA")
    );
    assert_eq!(mock.starts.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn disconnection_after_start_never_replays_command() {
    let mock = Mock::new(Mode::CloseAfterStart).await;
    let output = mock.cli(&[]).await;
    assert!(!output.status.success());
    assert_eq!(output.status.code(), Some(255));
    assert_eq!(mock.starts.load(Ordering::SeqCst), 1);
    assert!(
        !mock
            .requests
            .lock()
            .unwrap()
            .iter()
            .any(|r| r.starts_with("POST "))
    );
}

#[tokio::test]
async fn binary_stdout_stderr_and_exit_status_are_preserved() {
    let mock = Mock::new(Mode::Binary).await;
    let output = mock.cli(&[]).await;
    assert_eq!(output.stdout, [0, 255, 10]);
    assert_eq!(output.stderr, b"err");
    assert_eq!(output.status.code(), Some(6));
}

#[tokio::test]
async fn command_timeout_closes_connection_without_retrying() {
    let mock = Mock::new(Mode::Slow).await;
    let output = mock.cli(&["--timeout", "1"]).await;
    assert_eq!(output.status.code(), Some(124));
    assert_eq!(mock.starts.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn discovery_refuses_cross_origin_redirects() {
    let mock = Mock::new(Mode::CrossOriginRedirect).await;
    let output = mock.cli(&["--auth", "user:secret"]).await;
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("cross-origin"));
    assert!(!String::from_utf8_lossy(&output.stderr).contains("secret"));
    assert_eq!(mock.requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn version_policy_uses_http_when_websocket_did_not_exist() {
    let mock = Mock::new(Mode::OldServer).await;
    let output = mock.cli(&[]).await;
    assert_eq!(output.status.code(), Some(42));
    assert!(
        !mock
            .requests
            .lock()
            .unwrap()
            .iter()
            .any(|r| r.contains("/cli/ws"))
    );
}

#[tokio::test]
async fn invalid_later_startup_field_sends_no_partial_command() {
    let mock = Mock::new(Mode::Slow).await;
    // More than 65535 modified-UTF8 bytes, but below Windows' 32767 UTF-16 argv limit.
    let locale = "\u{0800}".repeat(22000);
    let output = mock.cli(&["--locale", &locale]).await;
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("65535"));
    assert!(!mock.requests.lock().unwrap().iter().any(|r| r == "ARG"));
}

#[tokio::test]
async fn websocket_does_not_require_access_to_login_metadata() {
    let mock = Mock::new(Mode::HiddenMetadata).await;
    assert_eq!(mock.cli(&[]).await.status.code(), Some(6));
}

#[tokio::test]
async fn websocket_follows_same_origin_redirects_without_replaying_commands() {
    let mock = Mock::new(Mode::WsRedirect).await;
    assert_eq!(mock.cli(&[]).await.status.code(), Some(6));
    assert_eq!(mock.starts.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn websocket_rejects_cross_origin_redirects_before_sending_arguments() {
    let mock = Mock::new(Mode::WsCrossOriginRedirect).await;
    let output = mock.cli(&["--auth", "user:secret"]).await;
    assert_eq!(output.status.code(), Some(15));
    assert_eq!(mock.starts.load(Ordering::SeqCst), 0);
    assert!(!String::from_utf8_lossy(&output.stderr).contains("secret"));
    assert!(
        !mock
            .requests
            .lock()
            .unwrap()
            .iter()
            .any(|request| request.starts_with("POST "))
    );
}

#[tokio::test]
async fn explicit_auth_overrides_even_incomplete_ambient_credentials() {
    let mock = Mock::new(Mode::Binary).await;
    let output = mock
        .cli_env(
            &["--auth", "override:token"],
            &[("JENKINS_USER_ID", "leftover-user")],
        )
        .await;
    assert_eq!(
        output.status.code(),
        Some(6),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[tokio::test]
async fn legacy_hudson_url_environment_variable_remains_supported() {
    let mock = Mock::new(Mode::Binary).await;
    let output = mock.cli_env(&[], &[("HUDSON_URL", &mock.url)]).await;
    assert_eq!(
        output.status.code(),
        Some(6),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[tokio::test]
async fn incomplete_ambient_credentials_fail_without_an_explicit_override() {
    let mock = Mock::new(Mode::Binary).await;
    let output = mock
        .cli_env(&[], &[("JENKINS_USER_ID", "leftover-user")])
        .await;
    assert!(!output.status.success());
    assert!(mock.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn no_proxy_disables_even_an_invalid_ambient_proxy() {
    let mock = Mock::new(Mode::Binary).await;
    let output = mock
        .cli_env(
            &["--no-proxy"],
            &[
                ("http_proxy", "socks5://user:secret@proxy.invalid:1080"),
                ("NO_PROXY", ""),
                ("no_proxy", ""),
            ],
        )
        .await;
    assert_eq!(
        output.status.code(),
        Some(6),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!String::from_utf8_lossy(&output.stderr).contains("secret"));
}

#[tokio::test]
async fn successful_upload_completion_does_not_discard_server_exit() {
    let mock = Mock::new(Mode::UploadCompleted).await;
    let output = mock.cli(&["--transport", "http"]).await;
    assert_eq!(
        output.status.code(),
        Some(42),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[tokio::test]
async fn websocket_uses_http_connect_proxy_with_scoped_proxy_authentication() {
    let mock = Mock::new(Mode::Binary).await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy = format!(
        "http://proxy-user:proxy%2Bpassword@{}/",
        listener.local_addr().unwrap()
    );
    let connections = Arc::new(AtomicUsize::new(0));
    let observed = connections.clone();
    let target = url::Url::parse(&mock.url).unwrap();
    let origin = format!("{}:{}", target.host_str().unwrap(), target.port().unwrap());
    let proxy_task = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let origin = origin.clone();
            let observed = observed.clone();
            tokio::spawn(async move {
                let mut header = Vec::new();
                while !header.ends_with(b"\r\n\r\n") {
                    match socket.read_u8().await {
                        Ok(byte) => header.push(byte),
                        Err(_) => return,
                    }
                }
                let request = String::from_utf8(header).unwrap();
                if request.starts_with("CONNECT ") {
                    use base64::Engine;
                    let auth = base64::engine::general_purpose::STANDARD
                        .encode("proxy-user:proxy+password");
                    assert!(request.to_ascii_lowercase().contains(
                        &format!("proxy-authorization: basic {auth}").to_ascii_lowercase()
                    ));
                    // Jenkins credentials belong to the tunneled Upgrade request, not CONNECT.
                    assert!(
                        !request
                            .to_ascii_lowercase()
                            .lines()
                            .any(|line| line.starts_with("authorization:"))
                    );
                    observed.fetch_add(1, Ordering::SeqCst);
                    let mut upstream = TcpStream::connect(origin).await.unwrap();
                    socket
                        .write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")
                        .await
                        .unwrap();
                    let _ = tokio::io::copy_bidirectional(&mut socket, &mut upstream).await;
                } else {
                    // UI metadata is optional; the CLI transport still must connect through the proxy.
                    let _ = socket.write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
                }
            });
        }
    });
    let output = mock
        .cli(&["--proxy", &proxy, "--auth", "jenkins-user:jenkins-token"])
        .await;
    proxy_task.abort();
    assert_eq!(
        output.status.code(),
        Some(6),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(connections.load(Ordering::SeqCst), 1);
}
