use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::io::Write;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use url::Url;

const DEFAULT_TOKEN_ENV: &str = "NEXGATE_TOKEN";

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub server: ServerConfig,
    pub cache: CacheConfig,
    pub providers: BTreeMap<String, Provider>,
    pub models: BTreeMap<String, Model>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct ServerConfig {
    pub host: String,
    pub port: u16,
    pub token_env: String,
    pub max_body_bytes: usize,
    pub max_response_bytes: usize,
    pub request_timeout_secs: u64,
    pub connect_timeout_secs: u64,
    pub max_concurrent_requests: usize,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            host: "127.0.0.1".into(),
            port: 4000,
            token_env: DEFAULT_TOKEN_ENV.into(),
            max_body_bytes: 2 * 1024 * 1024,
            max_response_bytes: 8 * 1024 * 1024,
            request_timeout_secs: 120,
            connect_timeout_secs: 10,
            max_concurrent_requests: 64,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct CacheConfig {
    pub enabled: bool,
    pub max_bytes: usize,
    pub max_entry_bytes: usize,
    pub ttl_secs: u64,
}

impl Default for CacheConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            max_bytes: 64 * 1024 * 1024,
            max_entry_bytes: 1024 * 1024,
            ttl_secs: 300,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Provider {
    pub enabled: bool,
    pub protocol: Protocol,
    pub base_url: String,
    pub api_key_env: String,
}

impl Default for Provider {
    fn default() -> Self {
        Self {
            enabled: true,
            protocol: Protocol::OpenAi,
            base_url: String::new(),
            api_key_env: String::new(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Model {
    pub enabled: bool,
    pub protocol: Protocol,
    pub strategy: RouterStrategy,
    pub cache: bool,
    pub targets: Vec<String>,
}

impl Default for Model {
    fn default() -> Self {
        Self {
            enabled: true,
            protocol: Protocol::OpenAi,
            strategy: RouterStrategy::Priority,
            cache: true,
            targets: Vec::new(),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Protocol {
    #[default]
    #[serde(alias = "openai")]
    OpenAi,
    #[serde(alias = "anthropic")]
    Anthropic,
}

impl Protocol {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::OpenAi => "openai",
            Self::Anthropic => "anthropic",
        }
    }

    pub fn upstream_path(self) -> &'static str {
        match self {
            Self::OpenAi => "/chat/completions",
            Self::Anthropic => "/messages",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RouterStrategy {
    #[default]
    Priority,
    RoundRobin,
    LeastLatency,
}

impl RouterStrategy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Priority => "priority",
            Self::RoundRobin => "round_robin",
            Self::LeastLatency => "least_latency",
        }
    }

    pub fn next(self) -> Self {
        match self {
            Self::Priority => Self::RoundRobin,
            Self::RoundRobin => Self::LeastLatency,
            Self::LeastLatency => Self::Priority,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Target {
    pub provider: String,
    pub model: String,
}

impl Target {
    pub fn parse(value: &str) -> Result<Self> {
        let (provider, model) = value
            .split_once('/')
            .context("target must use provider/model syntax")?;
        validate_name(provider, "provider")?;
        if model.is_empty() || model.len() > 256 || model.chars().any(char::is_control) {
            bail!("target model must be 1..=256 printable characters");
        }
        Ok(Self {
            provider: provider.to_owned(),
            model: model.to_owned(),
        })
    }

    pub fn id(&self) -> String {
        format!("{}/{}", self.provider, self.model)
    }
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let text = fs::read_to_string(path)
            .with_context(|| format!("cannot read config {}", path.display()))?;
        let config: Self = toml::from_str(&text)
            .with_context(|| format!("cannot parse config {}", path.display()))?;
        config.validate()?;
        Ok(config)
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        self.validate()?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("cannot create {}", parent.display()))?;
        }
        let data = toml::to_string_pretty(self).context("cannot serialize config")?;
        let tmp = temporary_path(path);
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options
            .open(&tmp)
            .with_context(|| format!("cannot create {}", tmp.display()))?;
        file.write_all(data.as_bytes())?;
        file.sync_all()?;
        fs::rename(&tmp, path).with_context(|| format!("cannot replace {}", path.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
        }
        Ok(())
    }

    pub fn validate(&self) -> Result<()> {
        if self.server.host.is_empty() || self.server.port == 0 {
            bail!("server host must be set and port must be non-zero");
        }
        validate_env_name(&self.server.token_env, "server token_env")?;
        if self.server.max_body_bytes < 1024 || self.server.max_body_bytes > 64 * 1024 * 1024 {
            bail!("max_body_bytes must be between 1 KiB and 64 MiB");
        }
        if self.server.max_response_bytes < 1024
            || self.server.max_response_bytes > 256 * 1024 * 1024
        {
            bail!("max_response_bytes must be between 1 KiB and 256 MiB");
        }
        if !(1..=3600).contains(&self.server.request_timeout_secs)
            || !(1..=120).contains(&self.server.connect_timeout_secs)
            || !(1..=4096).contains(&self.server.max_concurrent_requests)
        {
            bail!("request/connect timeouts or concurrency limit are outside their safe ranges");
        }
        if self.cache.max_entry_bytes > self.cache.max_bytes {
            bail!("cache max_entry_bytes cannot exceed max_bytes");
        }
        if self.cache.ttl_secs == 0 || self.cache.ttl_secs > 86_400 {
            bail!("cache ttl_secs must be between 1 and 86400");
        }
        for (name, provider) in &self.providers {
            validate_name(name, "provider")?;
            validate_env_name(&provider.api_key_env, "provider api_key_env")?;
            validate_base_url(&provider.base_url)?;
        }
        for (alias, model) in &self.models {
            validate_name(alias, "model alias")?;
            if model.targets.is_empty() {
                bail!("model {alias} has no targets");
            }
            if model.targets.len() > 32 {
                bail!("model {alias} has more than 32 targets");
            }
            for raw in &model.targets {
                let target = Target::parse(raw)?;
                let provider = self.providers.get(&target.provider).with_context(|| {
                    format!(
                        "model {alias} references unknown provider {}",
                        target.provider
                    )
                })?;
                if provider.protocol != model.protocol {
                    bail!(
                        "model {alias} is {} but target {} is {}",
                        model.protocol.as_str(),
                        target.id(),
                        provider.protocol.as_str()
                    );
                }
            }
        }
        Ok(())
    }

    pub fn listen_addr(&self) -> Result<std::net::SocketAddr> {
        let ip: IpAddr = self.server.host.parse().with_context(|| {
            format!(
                "server.host must be an IP address, got {}",
                self.server.host
            )
        })?;
        Ok(std::net::SocketAddr::new(ip, self.server.port))
    }

    pub fn inbound_token(&self) -> Result<Option<String>> {
        match env::var(&self.server.token_env) {
            Ok(value) if value.len() >= 16 => Ok(Some(value)),
            Ok(_) => bail!(
                "{} must contain at least 16 characters",
                self.server.token_env
            ),
            Err(env::VarError::NotUnicode(_)) => {
                bail!("{} is not valid Unicode", self.server.token_env)
            }
            Err(env::VarError::NotPresent) => {
                let addr = self.listen_addr()?;
                if addr.ip().is_loopback() {
                    Ok(None)
                } else {
                    bail!(
                        "{} is required when binding a non-loopback address",
                        self.server.token_env
                    )
                }
            }
        }
    }
}

pub fn default_config_path() -> PathBuf {
    if let Some(path) = env::var_os("NEXGATE_CONFIG") {
        return PathBuf::from(path);
    }
    if let Some(home) = env::var_os("HOME") {
        return PathBuf::from(home)
            .join(".config")
            .join("nexgate")
            .join("config.toml");
    }
    PathBuf::from("nexgate.toml")
}

fn temporary_path(path: &Path) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".tmp.{}", std::process::id()));
    path.with_file_name(name)
}

fn validate_name(value: &str, kind: &str) -> Result<()> {
    if value.is_empty()
        || value.len() > 64
        || !value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
    {
        bail!("{kind} must use 1..=64 ASCII letters, digits, '.', '_' or '-'");
    }
    Ok(())
}

fn validate_env_name(value: &str, kind: &str) -> Result<()> {
    if value.is_empty()
        || value.len() > 128
        || !value
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
    {
        bail!("{kind} must be an uppercase environment variable name");
    }
    Ok(())
}

fn validate_base_url(value: &str) -> Result<()> {
    let url = Url::parse(value).context("provider base_url must be an absolute URL")?;
    if url.username() != ""
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        bail!("provider base_url cannot contain credentials, query or fragment");
    }
    match url.scheme() {
        "https" => {}
        "http" => {
            let local = match url.host() {
                Some(url::Host::Domain(host)) => host.eq_ignore_ascii_case("localhost"),
                Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
                Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
                None => false,
            };
            if !local {
                bail!("plain HTTP is allowed only for loopback providers");
            }
        }
        _ => bail!("provider base_url must use HTTPS or loopback HTTP"),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid_config() -> Result<Config> {
        let mut config = Config::default();
        config.providers.insert(
            "local".into(),
            Provider {
                base_url: "http://127.0.0.1:11434/v1".into(),
                api_key_env: "LOCAL_KEY".into(),
                ..Provider::default()
            },
        );
        config.models.insert(
            "auto".into(),
            Model {
                targets: vec!["local/test-model".into()],
                ..Model::default()
            },
        );
        Ok(config)
    }

    #[test]
    fn accepts_loopback_provider_and_round_trips() -> Result<()> {
        let config = valid_config()?;
        config.validate()?;
        let encoded = toml::to_string(&config)?;
        let decoded: Config = toml::from_str(&encoded)?;
        decoded.validate()?;
        Ok(())
    }

    #[test]
    fn rejects_remote_plain_http() -> Result<()> {
        let mut config = valid_config()?;
        if let Some(provider) = config.providers.get_mut("local") {
            provider.base_url = "http://example.com/v1".into();
        }
        assert!(config.validate().is_err());
        Ok(())
    }

    #[test]
    fn rejects_cross_protocol_targets() -> Result<()> {
        let mut config = valid_config()?;
        if let Some(model) = config.models.get_mut("auto") {
            model.protocol = Protocol::Anthropic;
        }
        assert!(config.validate().is_err());
        Ok(())
    }

    #[test]
    fn save_uses_private_permissions() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("config.toml");
        valid_config()?.save(&path)?;
        let loaded = Config::load(&path)?;
        loaded.validate()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(path)?.permissions().mode() & 0o777, 0o600);
        }
        Ok(())
    }
}
