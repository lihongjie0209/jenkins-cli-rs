use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail, ensure};
use clap::ValueEnum;
use directories::ProjectDirs;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Default, Deserialize, Serialize, ValueEnum, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum Transport {
    #[default]
    Auto,
    Websocket,
    Http,
    Ssh,
}

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Profile {
    pub url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token_env: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token_file: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auth_file: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bearer_env: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bearer_file: Option<PathBuf>,
    pub transport: Transport,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ca_cert: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_cert: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_key: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub no_proxy: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ssh_user: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub identity: Vec<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub known_hosts: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssh_config: Option<PathBuf>,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub version: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_profile: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub previous_profile: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_profile: Option<String>,
    pub profiles: BTreeMap<String, Profile>,
}

impl Config {
    pub fn select<'a>(
        &'a self,
        explicit: Option<&'a str>,
    ) -> Result<Option<(&'a str, &'a Profile)>> {
        let name = explicit
            .or(self.current_profile.as_deref())
            .or(self.default_profile.as_deref());
        name.map(|name| {
            self.profiles
                .get(name)
                .map(|p| (name, p))
                .with_context(|| format!("profile '{name}' does not exist"))
        })
        .transpose()
    }

    pub fn require(&self, name: &str) -> Result<&Profile> {
        self.profiles
            .get(name)
            .with_context(|| format!("profile '{name}' does not exist"))
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.version <= 1,
            "unsupported config version {}",
            self.version
        );
        for name in [
            &self.current_profile,
            &self.default_profile,
            &self.previous_profile,
        ]
        .into_iter()
        .flatten()
        {
            self.require(name)?;
        }
        for (name, profile) in &self.profiles {
            validate_name(name)?;
            profile
                .validate()
                .with_context(|| format!("invalid profile '{name}'"))?;
        }
        Ok(())
    }
}

impl Profile {
    pub fn validate(&self) -> Result<()> {
        normalize_url(&self.url)?;
        let token_sources =
            usize::from(self.token_env.is_some()) + usize::from(self.token_file.is_some());
        ensure!(
            token_sources <= 1,
            "choose only one of token-env and token-file"
        );
        let sources = usize::from(token_sources > 0)
            + usize::from(self.auth_file.is_some())
            + usize::from(self.bearer_env.is_some())
            + usize::from(self.bearer_file.is_some());
        ensure!(
            sources <= 1,
            "authentication sources are mutually exclusive"
        );
        ensure!(
            token_sources == 0 || self.user.is_some(),
            "token authentication requires --user"
        );
        ensure!(
            self.client_cert.is_some() == self.client_key.is_some(),
            "client-cert and client-key must be configured together"
        );
        ensure!(
            !(self.proxy.is_some() && self.no_proxy),
            "proxy and no-proxy are mutually exclusive"
        );
        if let Some(proxy) = &self.proxy {
            let proxy = crate::proxy::parse(proxy)?;
            ensure!(
                proxy.username().is_empty() && proxy.password().is_none(),
                "do not store proxy credentials in profiles; use a proxy environment variable"
            );
        }
        Ok(())
    }
}

pub fn normalize_url(value: &str) -> Result<url::Url> {
    let mut url = url::Url::parse(value).context("invalid Jenkins URL")?;
    ensure!(
        matches!(url.scheme(), "http" | "https"),
        "Jenkins URL must use http or https"
    );
    ensure!(url.host_str().is_some(), "Jenkins URL needs a host");
    ensure!(
        url.username().is_empty() && url.password().is_none(),
        "credentials in URLs are not supported; use --auth or a profile credential reference"
    );
    ensure!(
        url.query().is_none() && url.fragment().is_none(),
        "Jenkins base URL cannot contain a query or fragment"
    );
    if !url.path().ends_with('/') {
        url.set_path(&format!("{}/", url.path()));
    }
    Ok(url)
}

pub fn validate_name(name: &str) -> Result<()> {
    ensure!(
        !name.is_empty()
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')),
        "profile names may contain only ASCII letters, digits, '.', '_' and '-'"
    );
    Ok(())
}

pub fn config_path(explicit: Option<PathBuf>) -> Result<PathBuf> {
    if let Some(path) = explicit {
        return Ok(path);
    }
    let dirs = ProjectDirs::from("", "", "jenkins-cli")
        .context("cannot locate configuration directory; pass --config")?;
    Ok(dirs.config_dir().join("config.toml"))
}

pub fn load(path: &Path) -> Result<Config> {
    match fs::read_to_string(path) {
        Ok(text) => {
            let config: Config = toml::from_str(&text)
                .with_context(|| format!("cannot parse {}", path.display()))?;
            config.validate()?;
            Ok(config)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Config {
            version: 1,
            ..Config::default()
        }),
        Err(error) => Err(error).with_context(|| format!("cannot read {}", path.display())),
    }
}

pub fn update<T>(path: &Path, change: impl FnOnce(&mut Config) -> Result<T>) -> Result<T> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(parent)?;
    let lock_path = path.with_extension("toml.lock");
    let lock = private_open(&lock_path)?;
    fs2::FileExt::lock_exclusive(&lock)?;
    let mut config = load(path)?;
    let result = change(&mut config)?;
    config.version = 1;
    config.validate()?;
    let text = toml::to_string_pretty(&config)?;
    // Same-directory temporary file gives an atomic rename and 0600 mode on Unix.
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    temp.write_all(text.as_bytes())?;
    temp.as_file().sync_all()?;
    temp.persist(path).map_err(|error| error.error)?;
    #[cfg(unix)]
    File::open(parent)?.sync_all()?;
    Ok(result)
}

fn private_open(path: &Path) -> Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    Ok(options.open(path)?)
}

pub fn secret_file(path: &Path) -> Result<String> {
    let value = fs::read_to_string(path)
        .with_context(|| format!("cannot read credential file {}", path.display()))?;
    let value = value.trim().to_owned();
    if value.is_empty() {
        bail!("credential file {} is empty", path.display());
    }
    Ok(value)
}

pub fn secret_env(name: &str) -> Result<String> {
    let value = std::env::var(name)
        .with_context(|| format!("credential environment variable {name} is not set"))?;
    ensure!(
        !value.trim().is_empty(),
        "credential environment variable {name} is empty"
    );
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profiles() -> Config {
        Config {
            version: 1,
            current_profile: Some("dev".into()),
            previous_profile: None,
            default_profile: Some("prod".into()),
            profiles: ["dev", "prod"]
                .into_iter()
                .map(|name| {
                    (
                        name.into(),
                        Profile {
                            url: "https://ci.example/jenkins".into(),
                            ..Profile::default()
                        },
                    )
                })
                .collect(),
        }
    }

    #[test]
    fn explicit_profile_overrides_current() {
        assert_eq!(profiles().select(Some("prod")).unwrap().unwrap().0, "prod");
    }

    #[test]
    fn current_profile_overrides_default() {
        assert_eq!(profiles().select(None).unwrap().unwrap().0, "dev");
    }

    #[test]
    fn default_profile_is_used_without_current() {
        let mut config = profiles();
        config.current_profile = None;
        assert_eq!(config.select(None).unwrap().unwrap().0, "prod");
    }

    #[test]
    fn missing_explicit_profile_never_falls_back() {
        assert!(profiles().select(Some("typo")).is_err());
    }

    #[test]
    fn normalizing_url_preserves_context_path() {
        assert_eq!(
            normalize_url("https://ci.example/jenkins")
                .unwrap()
                .join("cli/ws")
                .unwrap()
                .as_str(),
            "https://ci.example/jenkins/cli/ws"
        );
    }

    #[test]
    fn credentials_in_url_are_rejected() {
        assert!(normalize_url("https://admin:secret@ci.example").is_err());
    }

    #[test]
    fn config_roundtrips_with_atomic_update() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        update(&path, |config| {
            *config = profiles();
            Ok(())
        })
        .unwrap();
        assert_eq!(load(&path).unwrap().profiles.len(), 2);
    }

    #[cfg(unix)]
    #[test]
    fn config_is_private_on_unix() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        update(&path, |_| Ok(())).unwrap();
        assert_eq!(
            fs::metadata(path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[test]
    fn failed_update_preserves_original_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        update(&path, |config| {
            *config = profiles();
            Ok(())
        })
        .unwrap();
        let before = fs::read(&path).unwrap();
        let _ = update(&path, |config| {
            config.current_profile = Some("missing".into());
            Ok(())
        });
        assert_eq!(fs::read(&path).unwrap(), before);
    }
}
