use std::{path::PathBuf, time::Duration};

use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use reqwest::header::{AUTHORIZATION, HeaderValue};
use url::Url;

use crate::{
    cli::Cli,
    config::{Config, Profile, Transport, normalize_url, secret_env, secret_file},
};

#[derive(Clone)]
pub struct Settings {
    pub url: Url,
    pub transport: Transport,
    pub authorization: Option<HeaderValue>,
    pub insecure: bool,
    pub ca_cert: Option<PathBuf>,
    pub client_cert: Option<PathBuf>,
    pub client_key: Option<PathBuf>,
    pub proxy: Option<Url>,
    pub connect_timeout: Duration,
    pub ssh_user: Option<String>,
    pub identity: Vec<PathBuf>,
    pub strict_host_key: bool,
    pub no_key_auth: bool,
    pub known_hosts: Option<PathBuf>,
    pub ssh_config: Option<PathBuf>,
}

impl Settings {
    pub fn resolve(cli: &Cli, config: &Config) -> Result<Self> {
        let profile = config
            .select(cli.profile.as_deref())?
            .map(|(_, profile)| profile);
        let legacy_url = std::env::var("HUDSON_URL")
            .ok()
            .filter(|value| !value.is_empty());
        let url = cli
            .url
            .as_deref()
            .or_else(|| profile.map(|p| p.url.as_str()))
            .or(legacy_url.as_deref())
            .context("no Jenkins URL; add/activate a profile or pass --url")?;
        let transport = cli
            .transport
            .or_else(|| profile.map(|p| p.transport))
            .unwrap_or_default();
        let url = normalize_url(url)?;
        let proxy = crate::proxy::select(
            &url,
            cli.proxy
                .as_deref()
                .or_else(|| profile.and_then(|p| p.proxy.as_deref())),
            cli.no_proxy || (cli.proxy.is_none() && profile.is_some_and(|p| p.no_proxy)),
        )?;
        let (client_cert, client_key) = if cli.client_cert.is_some() || cli.client_key.is_some() {
            (cli.client_cert.clone(), cli.client_key.clone())
        } else {
            (
                profile.and_then(|p| p.client_cert.clone()),
                profile.and_then(|p| p.client_key.clone()),
            )
        };
        Ok(Self {
            url,
            transport,
            authorization: if transport == Transport::Ssh {
                None
            } else {
                authorization(cli, profile)?
            },
            insecure: cli.insecure,
            ca_cert: cli
                .ca_cert
                .clone()
                .or_else(|| profile.and_then(|p| p.ca_cert.clone())),
            client_cert,
            client_key,
            proxy,
            connect_timeout: Duration::from_secs(cli.connect_timeout),
            ssh_user: cli
                .ssh_user
                .clone()
                .or_else(|| profile.and_then(|p| p.ssh_user.clone())),
            identity: if cli.no_key_auth {
                Vec::new()
            } else if cli.identity.is_empty() {
                profile.map(|p| p.identity.clone()).unwrap_or_default()
            } else {
                cli.identity.clone()
            },
            strict_host_key: cli.strict_host_key,
            no_key_auth: cli.no_key_auth,
            known_hosts: cli
                .known_hosts
                .clone()
                .or_else(|| profile.and_then(|p| p.known_hosts.clone())),
            ssh_config: cli
                .ssh_config
                .clone()
                .or_else(|| profile.and_then(|p| p.ssh_config.clone())),
        })
    }

    pub fn http_client(&self) -> Result<reqwest::Client> {
        let mut headers = reqwest::header::HeaderMap::new();
        if let Some(auth) = &self.authorization {
            headers.insert(AUTHORIZATION, auth.clone());
        }
        let mut builder = reqwest::Client::builder()
            .cookie_store(true)
            .default_headers(headers)
            .user_agent(concat!("jenkins-cli-rs/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(self.connect_timeout)
            .danger_accept_invalid_certs(self.insecure)
            .danger_accept_invalid_hostnames(self.insecure)
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none());
        if let Some(proxy) = &self.proxy {
            builder = builder.proxy(reqwest::Proxy::all(proxy.as_str())?);
        }
        if let Some(path) = &self.ca_cert {
            let pem = std::fs::read(path)
                .with_context(|| format!("cannot read CA certificate {}", path.display()))?;
            let certificates = reqwest::Certificate::from_pem_bundle(&pem)?;
            ensure!(
                !certificates.is_empty(),
                "CA file does not contain a PEM certificate"
            );
            for cert in certificates {
                builder = builder.add_root_certificate(cert);
            }
        }
        if let Some((cert, key)) = self.client_identity_pem()? {
            builder = builder.identity(
                reqwest::Identity::from_pkcs8_pem(&cert, &key)
                    .context("invalid PEM client certificate or PKCS#8 key")?,
            );
        }
        Ok(builder.build()?)
    }

    pub fn tls_connector(&self) -> Result<native_tls::TlsConnector> {
        self.build_tls_connector(true)
    }

    pub fn proxy_tls_connector(&self) -> Result<native_tls::TlsConnector> {
        self.build_tls_connector(false)
    }

    fn build_tls_connector(&self, include_identity: bool) -> Result<native_tls::TlsConnector> {
        let mut builder = native_tls::TlsConnector::builder();
        builder.danger_accept_invalid_certs(self.insecure);
        builder.danger_accept_invalid_hostnames(self.insecure);
        if let Some(path) = &self.ca_cert {
            let pem = std::fs::read_to_string(path)?;
            let mut found = false;
            for part in pem.split_inclusive("-----END CERTIFICATE-----") {
                if part.contains("-----BEGIN CERTIFICATE-----") {
                    builder
                        .add_root_certificate(native_tls::Certificate::from_pem(part.as_bytes())?);
                    found = true;
                }
            }
            ensure!(found, "CA file does not contain a PEM certificate");
        }
        if include_identity && let Some((cert, key)) = self.client_identity_pem()? {
            builder.identity(
                native_tls::Identity::from_pkcs8(&cert, &key)
                    .context("invalid PEM client certificate or PKCS#8 key")?,
            );
        }
        Ok(builder.build()?)
    }

    fn client_identity_pem(&self) -> Result<Option<(Vec<u8>, Vec<u8>)>> {
        match (&self.client_cert, &self.client_key) {
            (Some(cert), Some(key)) => Ok(Some((
                std::fs::read(cert).context("cannot read client certificate")?,
                std::fs::read(key).context("cannot read client key")?,
            ))),
            (None, None) => Ok(None),
            _ => anyhow::bail!("client-cert and client-key must be configured together"),
        }
    }
}

fn indirect(value: &str) -> Result<String> {
    match value.strip_prefix('@') {
        Some(path) => secret_file(std::path::Path::new(path)),
        None => Ok(value.to_owned()),
    }
}

fn authorization(cli: &Cli, profile: Option<&Profile>) -> Result<Option<HeaderValue>> {
    let value = if let Some(auth) = &cli.auth {
        Some(basic(&indirect(auth)?)?)
    } else if let Some(bearer) = &cli.bearer {
        Some(format!("Bearer {}", indirect(bearer)?))
    } else if let Some(auth) = environment_auth(cli)? {
        Some(auth)
    } else if let Some(profile) = profile {
        if let Some(path) = &profile.auth_file {
            Some(basic(&secret_file(path)?)?)
        } else if let Some(name) = &profile.bearer_env {
            Some(format!("Bearer {}", secret_env(name)?))
        } else if let Some(path) = &profile.bearer_file {
            Some(format!("Bearer {}", secret_file(path)?))
        } else {
            let token = if let Some(name) = &profile.token_env {
                Some(secret_env(name)?)
            } else {
                profile
                    .token_file
                    .as_ref()
                    .map(|path| secret_file(path))
                    .transpose()?
            };
            match (&profile.user, token) {
                (Some(user), Some(token)) => Some(basic(&format!("{user}:{token}"))?),
                _ => None,
            }
        }
    } else {
        None
    };
    value
        .map(|value| {
            // Do not attach invalid header values as error sources: those could reveal credentials.
            let mut header = HeaderValue::from_str(&value).map_err(|_| {
                anyhow::anyhow!("credential contains invalid HTTP header characters")
            })?;
            header.set_sensitive(true);
            Ok(header)
        })
        .transpose()
}

fn environment_auth(cli: &Cli) -> Result<Option<String>> {
    let user = cli.user.clone().or_else(|| nonblank_env("JENKINS_USER_ID"));
    let token = cli
        .token
        .clone()
        .or_else(|| nonblank_env("JENKINS_API_TOKEN"));
    match (user, token) {
        (Some(user), Some(token)) => basic(&format!("{user}:{token}")).map(Some),
        (None, None) => Ok(None),
        _ => anyhow::bail!(
            "provide both a user and API token (--user/--token or JENKINS_USER_ID/JENKINS_API_TOKEN)"
        ),
    }
}

fn nonblank_env(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .filter(|value| !value.trim().is_empty())
}

fn basic(value: &str) -> Result<String> {
    let (user, token) = value
        .split_once(':')
        .context("basic authentication must be USER:TOKEN")?;
    ensure!(
        !user.is_empty() && !token.is_empty(),
        "basic authentication needs a nonempty user and token"
    );
    Ok(format!("Basic {}", STANDARD.encode(value)))
}
