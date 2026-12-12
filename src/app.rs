use crate::cache::ResponseCache;
use crate::config::Config;
use crate::router::SmartRouter;
use anyhow::{Context, Result};
use reqwest::redirect::Policy;
use std::collections::HashMap;
use std::collections::VecDeque;
use std::env;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;
use zeroize::Zeroizing;

#[derive(Debug, Default)]
pub struct Metrics {
    pub requests: AtomicU64,
    pub successes: AtomicU64,
    pub upstream_errors: AtomicU64,
    pub fallbacks: AtomicU64,
}

impl Metrics {
    pub fn snapshot(&self) -> MetricsSnapshot {
        MetricsSnapshot {
            requests: self.requests.load(Ordering::Relaxed),
            successes: self.successes.load(Ordering::Relaxed),
            upstream_errors: self.upstream_errors.load(Ordering::Relaxed),
            fallbacks: self.fallbacks.load(Ordering::Relaxed),
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct MetricsSnapshot {
    pub requests: u64,
    pub successes: u64,
    pub upstream_errors: u64,
    pub fallbacks: u64,
}

#[derive(Clone, Copy, Debug)]
pub enum EventLevel {
    Info,
    Success,
    Warn,
    Error,
}

#[derive(Clone, Debug)]
pub struct Event {
    pub elapsed: Duration,
    pub level: EventLevel,
    pub text: String,
}

#[derive(Debug)]
pub struct AppState {
    pub config: RwLock<Config>,
    pub config_path: PathBuf,
    pub cache: ResponseCache,
    pub router: SmartRouter,
    pub metrics: Metrics,
    pub events: Mutex<VecDeque<Event>>,
    pub client: reqwest::Client,
    pub inbound_token: Zeroizing<String>,
    pub admission: Arc<Semaphore>,
    pub chatgpt_auth: tokio::sync::Mutex<HashMap<String, crate::chatgpt::Auth>>,
    pub keys: crate::auth::KeyStore,
    pub session_tiers: Mutex<HashMap<String, (String, Instant)>>,
    pub started: Instant,
}

const MAX_SESSION_KEY_BYTES: usize = 512;

impl AppState {
    pub fn new(config: Config, config_path: PathBuf) -> Result<Self> {
        config.validate()?;
        let token = Zeroizing::new(config.inbound_token()?);
        let client = reqwest::Client::builder()
            .redirect(Policy::none())
            .connect_timeout(Duration::from_secs(config.server.connect_timeout_secs))
            .read_timeout(Duration::from_secs(config.server.stream_timeout_secs))
            .pool_max_idle_per_host(16)
            .user_agent(concat!("nexgate/", env!("CARGO_PKG_VERSION")))
            .build()
            .context("cannot build upstream HTTP client")?;
        let cache = ResponseCache::new(&config.cache);
        let admission = Arc::new(Semaphore::new(config.server.max_concurrent_requests));
        let database_url = config
            .auth
            .database_url_env
            .as_deref()
            .and_then(|name| env::var(name).ok())
            .filter(|value| !value.is_empty());
        let keys = crate::auth::KeyStore::new(database_url, config.auth.key_cache_ttl_secs);
        Ok(Self {
            config: RwLock::new(config),
            config_path,
            cache,
            router: SmartRouter::default(),
            metrics: Metrics::default(),
            events: Mutex::new(VecDeque::with_capacity(200)),
            client,
            inbound_token: token,
            admission,
            chatgpt_auth: tokio::sync::Mutex::new(HashMap::new()),
            keys,
            session_tiers: Mutex::new(HashMap::new()),
            started: Instant::now(),
        })
    }

    pub fn pinned_tier(&self, key: &str, ttl: Duration) -> Option<String> {
        let mut store = self.session_tiers.lock().ok()?;
        match store.get(key) {
            Some((tier, at)) if at.elapsed() < ttl => Some(tier.clone()),
            Some(_) => {
                store.remove(key);
                None
            }
            None => None,
        }
    }

    pub fn pin_tier(&self, key: &str, tier: &str) {
        if key.len() > MAX_SESSION_KEY_BYTES {
            return;
        }
        if let Ok(mut store) = self.session_tiers.lock() {
            if store.len() >= 4096 {
                store.clear();
            }
            store.insert(key.to_string(), (tier.to_string(), Instant::now()));
        }
    }

    pub fn config_snapshot(&self) -> Config {
        self.config
            .read()
            .map(|config| config.clone())
            .unwrap_or_default()
    }

    pub fn event(&self, level: EventLevel, text: impl Into<String>) {
        if let Ok(mut events) = self.events.lock() {
            if events.len() == 200 {
                events.pop_front();
            }
            events.push_back(Event {
                elapsed: self.started.elapsed(),
                level,
                text: text.into(),
            });
        }
    }

    pub fn event_snapshot(&self) -> Vec<Event> {
        self.events
            .lock()
            .map(|events| events.iter().cloned().collect())
            .unwrap_or_default()
    }
}
