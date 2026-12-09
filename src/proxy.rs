//! Shared HTTP/WebSocket proxy selection and bounded HTTP CONNECT negotiation.

use std::net::IpAddr;

use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use url::Url;

pub trait Io: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Io for T {}
pub type Stream = Box<dyn Io>;

pub fn parse(value: &str) -> Result<Url> {
    // Never retain URL parser errors: their input may contain proxy credentials.
    let proxy = Url::parse(value).map_err(|_| anyhow::anyhow!("invalid proxy URL"))?;
    ensure!(
        matches!(proxy.scheme(), "http" | "https") && proxy.host_str().is_some(),
        "proxy must be an HTTP(S) URL with a host"
    );
    ensure!(
        proxy.query().is_none() && proxy.fragment().is_none() && proxy.path() == "/",
        "proxy URL must not contain a path, query or fragment"
    );
    Ok(proxy)
}

pub fn select(target: &Url, explicit: Option<&str>, disabled: bool) -> Result<Option<Url>> {
    if disabled {
        return Ok(None);
    }
    if let Some(value) = explicit {
        return parse(value).map(Some);
    }
    let bypass = env("no_proxy").or_else(|| env("NO_PROXY"));
    if bypass.as_deref().is_some_and(|list| bypasses(target, list)) {
        return Ok(None);
    }
    let variable = if target.scheme() == "https" {
        "https_proxy"
    } else {
        "http_proxy"
    };
    let value = env(variable)
        .or_else(|| env(&variable.to_ascii_uppercase()))
        .or_else(|| env("all_proxy"))
        .or_else(|| env("ALL_PROXY"));
    value.as_deref().map(parse).transpose()
}

fn env(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .filter(|value| !value.trim().is_empty())
}

fn bypasses(target: &Url, list: &str) -> bool {
    let host = target
        .host_str()
        .unwrap_or("")
        .trim_matches(['[', ']'])
        .trim_end_matches('.')
        .to_ascii_lowercase();
    list.split(',')
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .any(|entry| {
            if entry == "*" {
                return true;
            }
            if let Ok(network) = entry.parse::<ipnet::IpNet>() {
                return host
                    .parse::<IpAddr>()
                    .is_ok_and(|address| network.contains(&address));
            }
            if entry.trim_matches(['[', ']']).eq_ignore_ascii_case(&host) {
                return true;
            }
            let authority = format!("http://{entry}");
            let Ok(url) = Url::parse(&authority) else {
                return false;
            };
            if url
                .port()
                .is_some_and(|port| Some(port) != target.port_or_known_default())
            {
                return false;
            }
            let pattern = url
                .host_str()
                .unwrap_or("")
                .trim_matches(['[', ']'])
                .trim_start_matches('.')
                .trim_end_matches('.')
                .to_ascii_lowercase();
            !pattern.is_empty() && (host == pattern || host.ends_with(&format!(".{pattern}")))
        })
}

pub async fn connect(
    target: &Url,
    proxy: Option<&Url>,
    tls: &native_tls::TlsConnector,
) -> Result<Stream> {
    let endpoint = proxy.unwrap_or(target);
    let host = endpoint
        .host_str()
        .context("connection endpoint is missing a host")?
        .trim_matches(['[', ']']);
    let port = endpoint
        .port_or_known_default()
        .context("connection endpoint is missing a port")?;
    let socket = tokio::net::TcpStream::connect((host, port))
        .await
        .context("cannot connect to endpoint")?;
    socket.set_nodelay(true)?;
    let mut stream: Stream = Box::new(socket);
    if let Some(proxy) = proxy {
        if proxy.scheme() == "https" {
            stream = Box::new(
                tokio_native_tls::TlsConnector::from(tls.clone())
                    .connect(host, stream)
                    .await
                    .context("TLS connection to proxy failed")?,
            );
        }
        tunnel(&mut stream, target, proxy).await?;
    }
    Ok(stream)
}

async fn tunnel(stream: &mut Stream, target: &Url, proxy: &Url) -> Result<()> {
    let host = target.host_str().context("target URL is missing a host")?;
    let port = target
        .port_or_known_default()
        .context("target URL is missing a port")?;
    let authority = format!("{host}:{port}");
    let mut request = format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n");
    if !proxy.username().is_empty() || proxy.password().is_some() {
        let user = decode(proxy.username())?;
        let password = decode(proxy.password().unwrap_or(""))?;
        request.push_str(&format!(
            "Proxy-Authorization: Basic {}\r\n",
            STANDARD.encode(format!("{user}:{password}"))
        ));
    }
    request.push_str("\r\n");
    stream.write_all(request.as_bytes()).await?;
    stream.flush().await?;
    // Read exactly the HTTP header; never consume tunneled TLS/WebSocket bytes.
    let mut response = Vec::new();
    while !response.ends_with(b"\r\n\r\n") {
        ensure!(
            response.len() < 32768,
            "proxy CONNECT response headers exceed 32 KiB"
        );
        response.push(
            stream
                .read_u8()
                .await
                .context("proxy closed during CONNECT")?,
        );
    }
    let status = std::str::from_utf8(&response)
        .ok()
        .and_then(|text| text.lines().next())
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|value| value.parse::<u16>().ok());
    ensure!(
        status == Some(200),
        "proxy CONNECT rejected (HTTP {})",
        status.map_or("invalid".into(), |value| value.to_string())
    );
    Ok(())
}

fn decode(value: &str) -> Result<String> {
    // URL userinfo is not form data: literal '+' and '&' must remain unchanged.
    percent_encoding::percent_decode_str(value)
        .decode_utf8()
        .context("proxy credentials must be valid UTF-8")
        .map(|value| value.into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_proxy_matches_domains_ports_and_networks_without_suffix_confusion() {
        let target = Url::parse("https://ci.example.com:8443/").unwrap();
        assert!(bypasses(&target, ".example.com"));
        assert!(bypasses(&target, "ci.example.com:8443"));
        assert!(!bypasses(&target, "ci.example.com:443"));
        assert!(!bypasses(&target, "ample.com"));
        assert!(bypasses(
            &Url::parse("http://127.0.0.2").unwrap(),
            "127.0.0.0/8"
        ));
        assert!(bypasses(
            &Url::parse("https://[::1]/").unwrap(),
            "[::1]:443"
        ));
        assert!(bypasses(
            &Url::parse("https://ci.example.com./").unwrap(),
            ".example.com"
        ));
    }

    #[test]
    fn credentials_are_not_in_proxy_validation_errors() {
        let error = parse("socks5://user:secret@localhost:1080").unwrap_err();
        assert!(!error.to_string().contains("secret"));
    }

    #[test]
    fn proxy_passwords_preserve_literal_plus() {
        assert_eq!(decode("a+b%3Ac&d").unwrap(), "a+b:c&d");
    }
}
