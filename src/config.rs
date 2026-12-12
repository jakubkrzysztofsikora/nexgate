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
    pub auth: AuthConfig,
    pub providers: BTreeMap<String, Provider>,
    pub models: BTreeMap<String, Model>,
    pub aliases: BTreeMap<String, String>,
    pub pricing: BTreeMap<String, Pricing>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct AuthConfig {
    pub database_url_env: Option<String>,
    pub key_cache_ttl_secs: u64,
}

impl Default for AuthConfig {
    fn default() -> Self {
        Self {
            database_url_env: None,
            key_cache_ttl_secs: 5,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct ServerConfig {
    pub host: String,
    pub extra_hosts: Vec<String>,
    pub port: u16,
    pub token_env: String,
    pub max_body_bytes: usize,
    pub max_response_bytes: usize,
    pub request_timeout_secs: u64,
    pub stream_timeout_secs: u64,
    pub connect_timeout_secs: u64,
    pub max_concurrent_requests: usize,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            host: "127.0.0.1".into(),
            extra_hosts: Vec::new(),
            port: 4000,
            token_env: DEFAULT_TOKEN_ENV.into(),
            max_body_bytes: 2 * 1024 * 1024,
            max_response_bytes: 8 * 1024 * 1024,
            request_timeout_secs: 120,
            stream_timeout_secs: 1800,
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
    pub header_env: BTreeMap<String, String>,
    pub auth_file: Option<String>,
}

impl Default for Provider {
    fn default() -> Self {
        Self {
            enabled: true,
            protocol: Protocol::OpenAi,
            base_url: String::new(),
            api_key_env: String::new(),
            header_env: BTreeMap::new(),
            auth_file: None,
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ModelInfo {
    pub mode: Option<String>,
    pub max_input_tokens: Option<u64>,
    pub max_output_tokens: Option<u64>,
    pub supports_reasoning: Option<bool>,
    pub supports_vision: Option<bool>,
    pub supports_function_calling: Option<bool>,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Pricing {
    pub input_cost_per_token: f64,
    pub output_cost_per_token: f64,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct TierBoundaries {
    pub simple_medium: f64,
    pub medium_complex: f64,
    pub complex_reasoning: f64,
}

impl Default for TierBoundaries {
    fn default() -> Self {
        Self {
            simple_medium: 0.15,
            medium_complex: 0.35,
            complex_reasoning: 0.60,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct KeywordTierRule {
    pub keywords: Vec<String>,
    pub tier: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ComplexityRouter {
    pub tiers: BTreeMap<String, Vec<String>>,
    pub default_model: Option<String>,
    pub keyword_rules: Vec<KeywordTierRule>,
    pub custom_technical_keywords: Vec<String>,
    pub reasoning_effort: BTreeMap<String, String>,
    pub boundaries: TierBoundaries,
    pub session_affinity_ttl_secs: Option<u64>,
}

impl ComplexityRouter {
    pub const TIERS: [&'static str; 4] = ["SIMPLE", "MEDIUM", "COMPLEX", "REASONING"];

    fn validate(&self, alias: &str, config: &Config) -> Result<()> {
        let boundaries = &self.boundaries;
        if !boundaries.simple_medium.is_finite()
            || !boundaries.medium_complex.is_finite()
            || !boundaries.complex_reasoning.is_finite()
            || boundaries.simple_medium > boundaries.medium_complex
            || boundaries.medium_complex > boundaries.complex_reasoning
        {
            bail!("model {alias} complexity_router boundaries must be finite and ascending");
        }
        if self.tiers.is_empty() && self.default_model.is_none() {
            bail!("model {alias} complexity_router has neither tiers nor default_model");
        }
        for (tier, models) in &self.tiers {
            if !Self::TIERS.contains(&tier.as_str()) {
                bail!("model {alias} complexity_router has unknown tier {tier}");
            }
            if models.is_empty() {
                bail!("model {alias} complexity_router tier {tier} has no models");
            }
            for candidate in models {
                if config.resolve_alias(candidate).is_none() {
                    bail!(
                        "model {alias} complexity_router tier {tier} references unknown model {candidate}"
                    );
                }
            }
        }
        if let Some(default_model) = &self.default_model {
            if config.resolve_alias(default_model).is_none() {
                bail!(
                    "model {alias} complexity_router default_model references unknown model {default_model}"
                );
            }
        }
        for rule in &self.keyword_rules {
            if !Self::TIERS.contains(&rule.tier.as_str()) {
                bail!(
                    "model {alias} complexity_router keyword rule names unknown tier {}",
                    rule.tier
                );
            }
            if rule.keywords.is_empty() {
                bail!("model {alias} complexity_router has a keyword rule without keywords");
            }
        }
        for (candidate, effort) in &self.reasoning_effort {
            if config.resolve_alias(candidate).is_none() {
                bail!(
                    "model {alias} complexity_router reasoning_effort references unknown model {candidate}"
                );
            }
            if !matches!(
                effort.as_str(),
                "none" | "minimal" | "low" | "medium" | "high" | "xhigh"
            ) {
                bail!("model {alias} complexity_router reasoning_effort {effort} is not supported");
            }
        }
        Ok(())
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
    pub fallback_statuses: Vec<u16>,
    pub info: ModelInfo,
    pub complexity_router: Option<ComplexityRouter>,
}

impl Default for Model {
    fn default() -> Self {
        Self {
            enabled: true,
            protocol: Protocol::OpenAi,
            strategy: RouterStrategy::Priority,
            cache: true,
            targets: Vec::new(),
            fallback_statuses: Vec::new(),
            info: ModelInfo::default(),
            complexity_router: None,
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
    #[serde(alias = "chatgpt")]
    ChatGpt,
}

impl Protocol {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::OpenAi => "openai",
            Self::Anthropic => "anthropic",
            Self::ChatGpt => "chatgpt",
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
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
        }
        file.sync_all()?;
        fs::rename(&tmp, path).with_context(|| format!("cannot replace {}", path.display()))?;
        Ok(())
    }

    pub fn validate(&self) -> Result<()> {
        if self.server.host.is_empty() || self.server.port == 0 {
            bail!("server host must be set and port must be non-zero");
        }
        validate_env_name(&self.server.token_env, "server token_env")?;
        if let Some(env_name) = &self.auth.database_url_env {
            validate_env_name(env_name, "auth database_url_env")?;
        }
        if !(1..=300).contains(&self.auth.key_cache_ttl_secs) {
            bail!("auth key_cache_ttl_secs must be between 1 and 300");
        }
        if self.server.max_body_bytes < 1024 || self.server.max_body_bytes > 64 * 1024 * 1024 {
            bail!("max_body_bytes must be between 1 KiB and 64 MiB");
        }
        if self.server.max_response_bytes < 1024
            || self.server.max_response_bytes > 256 * 1024 * 1024
        {
            bail!("max_response_bytes must be between 1 KiB and 256 MiB");
        }
        if !(1..=3600).contains(&self.server.request_timeout_secs)
            || !(1..=86_400).contains(&self.server.stream_timeout_secs)
            || !(1..=120).contains(&self.server.connect_timeout_secs)
            || !(1..=4096).contains(&self.server.max_concurrent_requests)
        {
            bail!("request/stream/connect timeouts or concurrency limit are outside their safe ranges");
        }
        self.listen_addrs()?;
        if self.cache.max_entry_bytes > self.cache.max_bytes {
            bail!("cache max_entry_bytes cannot exceed max_bytes");
        }
        if self.cache.ttl_secs == 0 || self.cache.ttl_secs > 86_400 {
            bail!("cache ttl_secs must be between 1 and 86400");
        }
        for (name, provider) in &self.providers {
            validate_name(name, "provider")?;
            if provider.protocol != Protocol::ChatGpt {
                validate_env_name(&provider.api_key_env, "provider api_key_env")?;
            }
            validate_base_url(&provider.base_url)?;
            for (header, env_name) in &provider.header_env {
                validate_header_name(header)?;
                validate_env_name(env_name, "provider header_env value")?;
            }
            if provider.protocol == Protocol::ChatGpt {
                let auth_file = provider
                    .auth_file
                    .as_deref()
                    .ok_or_else(|| anyhow::anyhow!("chatgpt provider {name} requires auth_file"))?;
                if !auth_file.starts_with('/') {
                    bail!("chatgpt provider {name} auth_file must be an absolute path");
                }
            }
        }
        for (alias, model) in &self.models {
            validate_alias(alias)?;
            if model
                .fallback_statuses
                .iter()
                .any(|status| !(100..=599).contains(status))
            {
                bail!("model {alias} has a fallback status outside 100..=599");
            }
            if model.targets.is_empty() && model.complexity_router.is_none() {
                bail!("model {alias} has no targets");
            }
            if let Some(router) = &model.complexity_router {
                router.validate(alias, self)?;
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
        for (alias, target) in &self.aliases {
            validate_alias(alias)?;
            if self.models.contains_key(alias) {
                bail!("alias {alias} duplicates a model alias");
            }
            if !self.models.contains_key(target) {
                bail!("alias {alias} points at unknown model {target}");
            }
            if self.aliases.contains_key(target) {
                bail!("alias {alias} points at another alias {target}");
            }
        }
        for (name, pricing) in &self.pricing {
            if name.is_empty() || name.len() > 256 {
                bail!("pricing entry name must be 1..=256 characters");
            }
            if !pricing.input_cost_per_token.is_finite()
                || !pricing.output_cost_per_token.is_finite()
                || pricing.input_cost_per_token < 0.0
                || pricing.output_cost_per_token < 0.0
            {
                bail!("pricing entry {name} must be finite and non-negative");
            }
        }
        Ok(())
    }

    pub fn resolve_alias<'a>(&'a self, alias: &'a str) -> Option<(&'a str, &'a Model)> {
        if let Some(model) = self.models.get(alias) {
            return Some((alias, model));
        }
        let target = self.aliases.get(alias)?;
        self.models
            .get(target.as_str())
            .map(move |model| (target.as_str(), model))
    }

    pub fn listen_addrs(&self) -> Result<Vec<std::net::SocketAddr>> {
        let mut hosts = Vec::with_capacity(1 + self.server.extra_hosts.len());
        hosts.push(self.server.host.as_str());
        hosts.extend(self.server.extra_hosts.iter().map(String::as_str));
        let mut addrs: Vec<std::net::SocketAddr> = Vec::with_capacity(hosts.len());
        for host in hosts {
            let ip: IpAddr = host
                .parse()
                .with_context(|| format!("server host must be an IP address, got {host}"))?;
            let addr = std::net::SocketAddr::new(ip, self.server.port);
            if !addrs.contains(&addr) {
                addrs.push(addr);
            }
        }
        Ok(addrs)
    }

    pub fn inbound_token(&self) -> Result<String> {
        match env::var(&self.server.token_env) {
            Ok(value) if value.len() >= 16 => Ok(value),
            Ok(_) => bail!(
                "{} must contain at least 16 characters",
                self.server.token_env
            ),
            Err(env::VarError::NotUnicode(_)) => {
                bail!("{} is not valid Unicode", self.server.token_env)
            }
            Err(env::VarError::NotPresent) => {
                bail!("{} is required", self.server.token_env)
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
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '[' | ']'))
    {
        bail!("{kind} must use 1..=64 ASCII letters, digits, '.', '_', '-', '[' or ']'");
    }
    Ok(())
}

fn validate_alias(value: &str) -> Result<()> {
    if value.is_empty()
        || value.len() > 128
        || !value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '[' | ']' | '/'))
    {
        bail!("model alias must use 1..=128 ASCII letters, digits, '.', '_', '-', '[', ']' or '/'");
    }
    Ok(())
}

fn validate_header_name(value: &str) -> Result<()> {
    if value.is_empty()
        || value.len() > 128
        || !value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
    {
        bail!("provider header name must use 1..=128 ASCII letters, digits, '-' or '_'");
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

    #[cfg(unix)]
    #[test]
    fn save_replaces_symlink_destination_without_following_it() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let decoy = dir.path().join("decoy.toml");
        fs::write(&decoy, "decoy")?;
        let path = dir.path().join("config.toml");
        std::os::unix::fs::symlink(&decoy, &path)?;
        valid_config()?.save(&path)?;
        let meta = fs::symlink_metadata(&path)?;
        assert!(
            meta.file_type().is_file(),
            "destination must be a regular file, not a symlink"
        );
        assert_eq!(fs::read(&decoy)?, b"decoy");
        Ok(())
    }

    #[test]
    fn accepts_bracket_aliases_and_deduplicates_extra_hosts() -> Result<()> {
        let mut config = valid_config()?;
        config.models.insert(
            "claude-opus-4-8[1m]".into(),
            Model {
                targets: vec!["local/test-model".into()],
                ..Model::default()
            },
        );
        config.server.extra_hosts = vec!["100.116.31.6".into(), "127.0.0.1".into()];
        config.validate()?;
        let addrs = config.listen_addrs()?;
        assert_eq!(
            addrs.iter().map(ToString::to_string).collect::<Vec<_>>(),
            vec!["127.0.0.1:4000", "100.116.31.6:4000"]
        );
        Ok(())
    }

    #[test]
    fn accepts_slash_aliases_used_by_live_model_names() -> Result<()> {
        let mut config = valid_config()?;
        for alias in [
            "cf/llama-3.1-8b",
            "mistral/glm-5.2",
            "chatgpt/gpt-5.6-terra",
        ] {
            config.models.insert(
                alias.into(),
                Model {
                    targets: vec!["local/test-model".into()],
                    ..Model::default()
                },
            );
        }
        config.validate()?;
        Ok(())
    }

    #[test]
    fn resolves_aliases_and_rejects_bad_targets() -> Result<()> {
        let mut config = valid_config()?;
        config.aliases.insert("opus[1m]".into(), "auto".into());
        config.validate()?;
        let (resolved, model) = config
            .resolve_alias("opus[1m]")
            .context("alias must resolve")?;
        assert_eq!(resolved, "auto");
        assert_eq!(model.targets, vec!["local/test-model".to_string()]);
        assert!(config.resolve_alias("missing").is_none());

        let mut unknown_target = valid_config()?;
        unknown_target.aliases.insert("x".into(), "nope".into());
        assert!(unknown_target.validate().is_err());

        let mut duplicate = valid_config()?;
        duplicate.aliases.insert("auto".into(), "auto".into());
        assert!(duplicate.validate().is_err());
        Ok(())
    }

    #[test]
    fn rejects_invalid_header_env_and_fallback_status() -> Result<()> {
        let mut bad_header = valid_config()?;
        if let Some(provider) = bad_header.providers.get_mut("local") {
            provider
                .header_env
                .insert("Bad Header".into(), "NEXGATE_TEST".into());
        }
        assert!(bad_header.validate().is_err());

        let mut bad_status = valid_config()?;
        if let Some(model) = bad_status.models.get_mut("auto") {
            model.fallback_statuses.push(99);
        }
        assert!(bad_status.validate().is_err());
        Ok(())
    }

    #[test]
    fn rejects_non_ip_extra_host() -> Result<()> {
        let mut config = valid_config()?;
        config.server.extra_hosts = vec!["not-an-ip".into()];
        assert!(config.validate().is_err());
        Ok(())
    }

    #[test]
    fn rejects_out_of_range_stream_timeout() -> Result<()> {
        let mut config = valid_config()?;
        config.server.stream_timeout_secs = 0;
        assert!(config.validate().is_err());
        Ok(())
    }
}
