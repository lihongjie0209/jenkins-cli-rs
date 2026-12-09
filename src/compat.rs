//! Version policies guide transport selection; server command discovery remains authoritative.

use anyhow::{Context, Result, ensure};
use serde::Serialize;
use url::Url;

use crate::connection::Settings;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct Version {
    pub major: u32,
    pub minor: u32,
    pub patch: u32,
}

impl Version {
    pub fn parse(text: &str) -> Option<Self> {
        let numbers = text.split_once('-').map_or(text, |(version, _)| version);
        let mut parts = numbers.split('.');
        Some(Self {
            major: parts.next()?.parse().ok()?,
            minor: parts.next()?.parse().ok()?,
            patch: parts.next().unwrap_or("0").parse().ok()?,
        })
    }

    pub fn websocket_supported(self) -> bool {
        self >= Self {
            major: 2,
            minor: 217,
            patch: 0,
        }
    }

    pub fn websocket_handshake_exit(self) -> i32 {
        // Weekly 2.475 adds CLI.java's DeploymentHandshakeException handler.
        if self
            < (Self {
                major: 2,
                minor: 475,
                patch: 0,
            })
        {
            255
        } else {
            15
        }
    }
}

#[derive(Serialize)]
pub struct ServerInfo {
    pub url: String,
    pub version: Option<String>,
    pub parsed_version: Option<Version>,
    pub websocket_expected: bool,
    pub compatibility: &'static str,
    pub command_discovery: &'static str,
    pub ssh_endpoint: Option<String>,
}

impl ServerInfo {
    pub fn unknown(url: &Url) -> Self {
        Self {
            url: url.to_string(),
            version: None,
            parsed_version: None,
            websocket_expected: true,
            compatibility: "unknown-version-capability-probing",
            command_discovery: "jenkins server commands (live core and plugin commands)",
            ssh_endpoint: None,
        }
    }
}

/// Resolve redirects before command execution. Never forward credentials to another origin.
pub async fn probe(
    settings: &Settings,
    client: &reqwest::Client,
    strict: bool,
) -> Result<(Url, ServerInfo)> {
    let mut url = settings.url.join("login")?;
    let mut base = settings.url.clone();
    for _ in 0..6 {
        let response = client
            .get(url.clone())
            .timeout(settings.connect_timeout)
            .send()
            .await
            .map_err(|error| {
                crate::failure::error(255, format!("cannot discover Jenkins server: {error}"))
            })?;
        if response.status().is_redirection() {
            let location = response
                .headers()
                .get(reqwest::header::LOCATION)
                .context("redirect is missing Location")?
                .to_str()?;
            let next = url.join(location)?;
            ensure!(
                next.origin() == settings.url.origin(),
                "refusing cross-origin redirect; configure the final Jenkins URL explicitly"
            );
            if next.path().ends_with('/') {
                base = next.clone();
            } else if let Some(prefix) = next.path().strip_suffix("/login") {
                base.set_path(&format!("{prefix}/"));
            }
            url = next;
            continue;
        }
        let version = response
            .headers()
            .get("X-Jenkins")
            .and_then(|h| h.to_str().ok())
            .map(str::to_owned);
        let is_jenkins = version.is_some() || response.headers().contains_key("X-Hudson");
        if strict && !is_jenkins {
            return Err(crate::failure::error(
                3,
                format!(
                    "server did not identify itself as Jenkins (HTTP {})",
                    response.status()
                ),
            ));
        }
        let parsed_version = version.as_deref().and_then(Version::parse);
        let websocket_expected = parsed_version.is_none_or(Version::websocket_supported);
        let compatibility = match parsed_version {
            Some(v)
                if v < (Version {
                    major: 2,
                    minor: 375,
                    patch: 2,
                }) =>
            {
                "older-than-2023-target"
            }
            Some(_) => "2023-and-later-plain-cli",
            None => "unknown-version-capability-probing",
        };
        return Ok((
            base.clone(),
            ServerInfo {
                url: base.to_string(),
                version,
                parsed_version,
                websocket_expected,
                compatibility,
                command_discovery: "jenkins server commands (live core and plugin commands)",
                ssh_endpoint: response
                    .headers()
                    .get("X-SSH-Endpoint")
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_owned),
            },
        ));
    }
    anyhow::bail!("too many redirects discovering Jenkins")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_lts_weekly_and_snapshot_versions() {
        for version in ["2.375.4", "2.426.3", "2.479.3", "2.555", "2.555-SNAPSHOT"] {
            assert!(Version::parse(version).is_some(), "{version}");
        }
    }

    #[test]
    fn websocket_policy_switches_at_official_introduction() {
        assert!(!Version::parse("2.216").unwrap().websocket_supported());
        assert!(Version::parse("2.217").unwrap().websocket_supported());
    }

    #[test]
    fn handshake_exit_policy_matches_the_official_client_change_in_2475() {
        assert_eq!(
            Version::parse("2.426.3")
                .unwrap()
                .websocket_handshake_exit(),
            255
        );
        assert_eq!(
            Version::parse("2.474").unwrap().websocket_handshake_exit(),
            255
        );
        assert_eq!(
            Version::parse("2.475").unwrap().websocket_handshake_exit(),
            15
        );
        assert_eq!(
            Version::parse("2.479.3")
                .unwrap()
                .websocket_handshake_exit(),
            15
        );
    }
}
