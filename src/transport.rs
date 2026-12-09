use std::{io, process::Stdio, time::Duration};

use anyhow::{Context, Result, bail, ensure};
use bytes::Bytes;
use futures_util::{SinkExt, StreamExt, TryStreamExt};
use tokio::{io::AsyncReadExt, sync::mpsc, task::JoinHandle};
use tokio_stream::wrappers::ReceiverStream;
use tokio_tungstenite::tungstenite::{self, Message, client::IntoClientRequest};
use tokio_util::io::StreamReader;
use url::Url;

use crate::{
    compat::{ServerInfo, Version},
    config::Transport,
    connection::Settings,
    failure, protocol, proxy,
};

pub struct Session {
    pub outgoing: mpsc::Sender<Vec<u8>>,
    pub incoming: mpsc::Receiver<Result<Vec<u8>>>,
    driver: JoinHandle<()>,
    pub http: bool,
}

impl Drop for Session {
    fn drop(&mut self) {
        // Also cancels a streaming HTTP upload or a blocked WebSocket reader.
        self.driver.abort();
    }
}

impl Session {
    pub async fn connect(
        settings: &Settings,
        client: &reqwest::Client,
        base: &Url,
        info: &ServerInfo,
    ) -> Result<Self> {
        match settings.transport {
            Transport::Ssh => bail!("SSH is not a PlainCLIProtocol transport"),
            Transport::Http => Self::http(settings, client, base).await,
            Transport::Websocket => Self::websocket(settings, base, info.parsed_version)
                .await
                .map_err(|failure| failure.error),
            Transport::Auto => {
                if !info.websocket_expected {
                    return Self::http(settings, client, base).await;
                }
                match Self::websocket(settings, base, info.parsed_version).await {
                    Ok(session) => Ok(session),
                    Err(failure) if failure.can_fallback => {
                        eprintln!(
                            "WebSocket unavailable before command execution; using HTTP duplex"
                        );
                        Self::http(settings, client, base).await
                    }
                    Err(failure) => Err(failure.error),
                }
            }
        }
    }

    async fn websocket(
        settings: &Settings,
        base: &Url,
        version: Option<Version>,
    ) -> Result<Self, HandshakeFailure> {
        let socket = tokio::time::timeout(
            settings.connect_timeout,
            open_websocket(settings, base, version),
        )
        .await
        .map_err(|_| {
            HandshakeFailure::fatal(anyhow::anyhow!("WebSocket connection timed out"))
        })??;
        let (outgoing, mut outbound) = mpsc::channel::<Vec<u8>>(16);
        let (inbound, incoming) = mpsc::channel(16);
        let driver = tokio::spawn(async move {
            let (mut writer, mut reader) = socket.split();
            let write = async {
                while let Some(frame) = outbound.recv().await {
                    writer
                        .send(Message::Binary(frame.into()))
                        .await
                        .map_err(|error| {
                            failure::error(
                                255,
                                format!(
                                    "WebSocket write failed; command outcome is unknown: {error}"
                                ),
                            )
                        })?;
                }
                Ok::<(), anyhow::Error>(())
            };
            let read = async {
                loop {
                    match reader.next().await {
                        Some(Ok(Message::Binary(frame))) => {
                            ensure!(
                                frame.len() <= protocol::MAX_FRAME,
                                "protocol frame exceeds size limit"
                            );
                            if inbound.send(Ok(frame.to_vec())).await.is_err() {
                                return Ok(());
                            }
                        }
                        Some(Ok(Message::Ping(_))) => {}
                        Some(Ok(Message::Close(_))) | None => {
                            return Err(failure::error(
                                255,
                                "connection closed without an EXIT frame; command outcome is unknown",
                            ));
                        }
                        Some(Ok(Message::Pong(_))) => {}
                        Some(Ok(_)) => bail!("unexpected nonbinary WebSocket message"),
                        Some(Err(error)) => {
                            return Err(failure::error(
                                255,
                                format!(
                                    "WebSocket stream failed; command outcome is unknown: {error}"
                                ),
                            ));
                        }
                    }
                }
            };
            let result: Result<()> = tokio::select! {
                result = read => result,
                result = write => result,
            };
            if let Err(error) = result {
                let _ = inbound.send(Err(error)).await;
            }
        });
        Ok(Self {
            outgoing,
            incoming,
            driver,
            http: false,
        })
    }

    async fn http(settings: &Settings, client: &reqwest::Client, base: &Url) -> Result<Self> {
        let target = base.join("cli?remoting=false")?;
        let id = uuid::Uuid::new_v4().to_string();
        let response = client
            .post(target.clone())
            .header("Session", &id)
            .header("Side", "download")
            .body(Vec::new())
            .send();
        let response = tokio::time::timeout(settings.connect_timeout, response)
            .await
            .map_err(|_| failure::error(255, "HTTP duplex download handshake timed out"))?
            .map_err(|error| {
                failure::error(255, format!("HTTP duplex connection failed: {error}"))
            })?
            .error_for_status()
            .map_err(|error| {
                failure::error(255, format!("HTTP duplex download rejected: {error}"))
            })?;
        if !response.headers().contains_key("Hudson-Duplex") {
            return Err(failure::error(
                3,
                "server is not serving Jenkins HTTP duplex (missing Hudson-Duplex header)",
            ));
        }
        let (outgoing, outbound) = mpsc::channel::<Vec<u8>>(16);
        let body_stream = ReceiverStream::new(outbound).map(|frame| {
            protocol::http_frame(&frame)
                .map(Bytes::from)
                .map_err(io::Error::other)
        });
        let upload = client
            .post(target)
            .header("Session", &id)
            .header("Side", "upload")
            .header(reqwest::header::CONTENT_TYPE, "application/octet-stream")
            .body(reqwest::Body::wrap_stream(body_stream))
            .send();
        let (inbound, incoming) = mpsc::channel(16);
        let driver = tokio::spawn(async move {
            let download = async {
                let stream = response.bytes_stream().map_err(io::Error::other);
                let mut reader = StreamReader::new(stream);
                let handshake = reader.read_u8().await.map_err(|error| {
                    failure::error(255, format!("HTTP duplex handshake failed: {error}"))
                })?;
                if handshake != 0 {
                    return Err(failure::error(
                        255,
                        "invalid HTTP duplex initial handshake byte",
                    ));
                }
                loop {
                    let frame = protocol::read_http_frame(&mut reader).await.map_err(|error|
                        failure::error(255, format!("HTTP duplex closed without EXIT; command outcome is unknown: {error}")))?;
                    if inbound.send(Ok(frame)).await.is_err() {
                        return Ok::<(), anyhow::Error>(());
                    }
                }
            };
            let upload = async {
                let response = upload.await.map_err(|error| {
                    failure::error(
                        255,
                        format!("HTTP duplex upload failed; command outcome is unknown: {error}"),
                    )
                })?;
                if !response.status().is_success() {
                    return Err(failure::error(
                        255,
                        format!("HTTP duplex upload rejected (HTTP {})", response.status()),
                    ));
                }
                // Successful upload completion is not command completion: EXIT can still be in flight.
                std::future::pending::<Result<()>>().await
            };
            let result = tokio::select! {
                biased;
                result = download => result,
                result = upload => result,
            };
            if let Err(error) = result {
                let _ = inbound.send(Err(error)).await;
            }
        });
        Ok(Self {
            outgoing,
            incoming,
            driver,
            http: true,
        })
    }
}

async fn open_websocket(
    settings: &Settings,
    base: &Url,
    known_version: Option<Version>,
) -> Result<
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<proxy::Stream>>,
    HandshakeFailure,
> {
    let tls = settings.tls_connector().map_err(HandshakeFailure::fatal)?;
    let proxy_tls = settings
        .proxy_tls_connector()
        .map_err(HandshakeFailure::fatal)?;
    let mut endpoint = base
        .join("cli/ws")
        .map_err(|error| HandshakeFailure::fatal(error.into()))?;
    for _ in 0..6 {
        let mut websocket = endpoint.clone();
        let scheme = if endpoint.scheme() == "https" {
            "wss"
        } else {
            "ws"
        };
        websocket
            .set_scheme(scheme)
            .map_err(|()| HandshakeFailure::fatal(anyhow::anyhow!("invalid WebSocket scheme")))?;
        let mut request = websocket
            .as_str()
            .into_client_request()
            .map_err(|error| HandshakeFailure::fatal(error.into()))?;
        request.headers_mut().insert(
            reqwest::header::ORIGIN,
            base.origin()
                .ascii_serialization()
                .parse()
                .map_err(|error| HandshakeFailure::fatal(anyhow::Error::from(error)))?,
        );
        if let Some(auth) = &settings.authorization {
            request
                .headers_mut()
                .insert(reqwest::header::AUTHORIZATION, auth.clone());
        }
        let stream = proxy::connect(&endpoint, settings.proxy.as_ref(), &proxy_tls)
            .await
            .map_err(HandshakeFailure::fatal)?;
        let config = tungstenite::protocol::WebSocketConfig::default()
            .max_message_size(Some(protocol::MAX_FRAME))
            .max_frame_size(Some(protocol::MAX_FRAME));
        match tokio_tungstenite::client_async_tls_with_config(
            request,
            stream,
            Some(config),
            Some(tokio_tungstenite::Connector::NativeTls(tls.clone())),
        )
        .await
        {
            Ok((socket, _)) => return Ok(socket),
            Err(tungstenite::Error::Http(response)) => {
                let status = response.status();
                if status.is_redirection() {
                    let location = response
                        .headers()
                        .get(reqwest::header::LOCATION)
                        .and_then(|value| value.to_str().ok())
                        .ok_or_else(|| {
                            HandshakeFailure::fatal(failure::error(
                                15,
                                "WebSocket redirect is missing Location",
                            ))
                        })?;
                    let mut next = endpoint.join(location).map_err(|_| {
                        HandshakeFailure::fatal(failure::error(
                            15,
                            "invalid WebSocket redirect URL",
                        ))
                    })?;
                    if matches!(next.scheme(), "ws" | "wss") {
                        let scheme = if next.scheme() == "wss" {
                            "https"
                        } else {
                            "http"
                        };
                        next.set_scheme(scheme).map_err(|()| {
                            HandshakeFailure::fatal(failure::error(15, "invalid redirect scheme"))
                        })?;
                    }
                    if next.origin() != base.origin()
                        || !next.username().is_empty()
                        || next.password().is_some()
                    {
                        return Err(HandshakeFailure::fatal(failure::error(
                            15,
                            "refusing cross-origin WebSocket redirect; configure the final Jenkins URL explicitly",
                        )));
                    }
                    endpoint = next;
                    continue;
                }
                let explanation = response
                    .headers()
                    .get("X-CLI-Error")
                    .and_then(|value| value.to_str().ok())
                    .unwrap_or(
                        "check permissions, proxy Upgrade support, and the configured Jenkins URL",
                    );
                let response_version = response
                    .headers()
                    .get("X-Jenkins")
                    .and_then(|value| value.to_str().ok())
                    .and_then(Version::parse);
                let mut version = response_version.or(known_version);
                if version.is_none() {
                    version = anonymous_version(settings, base).await;
                }
                return Err(HandshakeFailure {
                    can_fallback: matches!(status.as_u16(), 400 | 404 | 405 | 426 | 501),
                    error: failure::error(
                        version.map_or(15, Version::websocket_handshake_exit),
                        format!("WebSocket handshake failed (HTTP {status}): {explanation}"),
                    ),
                });
            }
            Err(error) => {
                return Err(HandshakeFailure::fatal(anyhow::anyhow!(
                    "WebSocket connection failed: {error}"
                )));
            }
        }
    }
    Err(HandshakeFailure::fatal(failure::error(
        15,
        "too many WebSocket redirects",
    )))
}

async fn anonymous_version(settings: &Settings, base: &Url) -> Option<Version> {
    // Invalid Basic credentials may be rejected before Jenkins adds version headers.
    // This is a bounded read-only lookup, never a command retry or credential downgrade.
    let mut anonymous = settings.clone();
    anonymous.authorization = None;
    let client = anonymous.http_client().ok()?;
    let response = client
        .get(base.join("login").ok()?)
        .timeout(settings.connect_timeout.min(Duration::from_secs(3)))
        .send()
        .await
        .ok()?;
    response
        .headers()
        .get("X-Jenkins")?
        .to_str()
        .ok()
        .and_then(Version::parse)
}

struct HandshakeFailure {
    can_fallback: bool,
    error: anyhow::Error,
}

impl HandshakeFailure {
    fn fatal(error: anyhow::Error) -> Self {
        let error = if error.downcast_ref::<failure::Failure>().is_some() {
            error
        } else {
            failure::error(255, error.to_string())
        };
        Self {
            can_fallback: false,
            error,
        }
    }
}

pub async fn ssh(settings: &Settings, info: &ServerInfo, args: &[String]) -> Result<i32> {
    let endpoint = info
        .ssh_endpoint
        .as_deref()
        .context("Jenkins did not advertise X-SSH-Endpoint; SSH CLI may be disabled")?;
    let (host, port) = endpoint
        .rsplit_once(':')
        .context("invalid Jenkins SSH endpoint")?;
    let port: u16 = port.parse().context("invalid Jenkins SSH port")?;
    let host = host.trim_start_matches('[').trim_end_matches(']');
    ensure!(
        !host.is_empty() && !host.starts_with('-') && !host.chars().any(char::is_whitespace),
        "invalid Jenkins SSH hostname"
    );
    let user = settings
        .ssh_user
        .as_deref()
        .context("SSH transport requires --ssh-user or profile ssh-user")?;
    let mut command = tokio::process::Command::new("ssh");
    if let Some(path) = &settings.ssh_config {
        command.arg("-F").arg(path);
    }
    command
        .arg("-T")
        .arg("-p")
        .arg(port.to_string())
        .arg("-l")
        .arg(user)
        .arg("-o")
        .arg(format!(
            "ConnectTimeout={}",
            settings.connect_timeout.as_secs()
        ))
        .arg("-o")
        .arg(if settings.strict_host_key {
            "StrictHostKeyChecking=yes"
        } else {
            "StrictHostKeyChecking=accept-new"
        });
    if settings.no_key_auth {
        command.arg("-o").arg("PubkeyAuthentication=no");
    }
    if let Some(path) = &settings.known_hosts {
        ensure!(
            !path.as_os_str().is_empty(),
            "known-hosts path cannot be empty"
        );
        let path = path
            .to_str()
            .context("known-hosts path must be valid Unicode")?;
        let quoted = path.replace('\\', "\\\\").replace('"', "\\\"");
        command
            .arg("-o")
            .arg(format!("UserKnownHostsFile=\"{quoted}\""));
        // A test/deployment-specific trust file must not silently fall back to system trust.
        command.arg("-o").arg("GlobalKnownHostsFile=none");
    }
    if !settings.identity.is_empty() {
        command.arg("-o").arg("IdentitiesOnly=yes");
    }
    for identity in &settings.identity {
        ensure!(
            identity.is_file(),
            "SSH identity file does not exist: {}",
            identity.display()
        );
        command.arg("-i").arg(identity);
    }
    let remote = args
        .iter()
        .map(|arg| quote_ssh(arg))
        .collect::<Vec<_>>()
        .join(" ");
    command
        .arg("--")
        .arg(host)
        .arg(remote)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .kill_on_drop(true);
    let status = command
        .status()
        .await
        .context("cannot execute OpenSSH client; install ssh for --transport ssh")?;
    Ok(status.code().unwrap_or(130))
}

fn quote_ssh(value: &str) -> String {
    // Jenkins SSH parses this with QuotedStringTokenizer, not a Unix shell.
    format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
}

pub async fn execute(
    session: &mut Session,
    args: &[String],
    locale: &str,
    encoding: &str,
) -> Result<i32> {
    use tokio::io::AsyncWriteExt;
    for frame in protocol::startup(args, locale, encoding)? {
        session.outgoing.send(frame).await?;
    }
    let mut stdin = tokio::io::stdin();
    let mut stdout = tokio::io::stdout();
    let mut stderr = tokio::io::stderr();
    let mut buffer = vec![0; 60_000];
    let mut stdin_done = false;
    let mut pending_input = None;
    let mut ping = tokio::time::interval(Duration::from_secs(3));
    ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    ping.tick().await;
    loop {
        tokio::select! {
            frame = session.incoming.recv() => {
                let frame = frame.context("transport stopped without EXIT; command outcome is unknown")??;
                match protocol::output(&frame)? {
                    protocol::Output::Stdout(data) => emit(&mut stdout, data).await?,
                    protocol::Output::Stderr(data) => emit(&mut stderr, data).await?,
                    protocol::Output::Exit(code) => {
                        stdout.flush().await.map_err(output_error)?;
                        stderr.flush().await.map_err(output_error)?;
                        return Ok(code);
                    }
                    protocol::Output::Unknown => {}
                }
            }
            length = stdin.read(&mut buffer), if !stdin_done && pending_input.is_none() => {
                let length = length?;
                let frame = if length == 0 {
                    stdin_done = true;
                    vec![protocol::END_STDIN]
                } else {
                    protocol::data(protocol::STDIN, &buffer[..length])
                };
                pending_input = Some(frame);
            }
            permit = session.outgoing.reserve(), if pending_input.is_some() => {
                if let Ok(permit) = permit {
                    if let Some(frame) = pending_input.take() { permit.send(frame); }
                } else {
                    pending_input = None;
                    stdin_done = true;
                }
            }
            _ = ping.tick(), if session.http && pending_input.is_none() => {
                pending_input = Some(protocol::text(protocol::ENCODING, encoding)?);
            }
        }
    }
}

async fn emit<W: tokio::io::AsyncWrite + Unpin>(writer: &mut W, bytes: &[u8]) -> Result<()> {
    use tokio::io::AsyncWriteExt;
    writer.write_all(bytes).await.map_err(output_error)?;
    writer.flush().await.map_err(output_error)?;
    Ok(())
}

fn output_error(error: io::Error) -> anyhow::Error {
    // A closed downstream pipe (e.g. `... | head`) is not a failed network write.
    if error.kind() == io::ErrorKind::BrokenPipe {
        failure::error(0, "output pipe closed")
    } else {
        error.into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ssh_quotes_preserve_spaces_and_escape_backslashes_and_quotes() {
        assert_eq!(quote_ssh("a b\\c\"d"), "\"a b\\\\c\\\"d\"");
    }
}
