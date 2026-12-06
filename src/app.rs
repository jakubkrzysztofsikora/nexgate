use crate::cache::ResponseCache;
use crate::config::Config;
use crate::router::SmartRouter;
use anyhow::{Context, Result};
use reqwest::redirect::Policy;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, RwLock};
use std::time::{Duration, Instant};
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
    pub inbound_token: Option<Zeroizing<String>>,
    pub started: Instant,
}

impl AppState {
    pub fn new(config: Config, config_path: PathBuf) -> Result<Self> {
        config.validate()?;
        let token = config.inbound_token()?.map(Zeroizing::new);
        let client = reqwest::Client::builder()
            .redirect(Policy::none())
            .connect_timeout(Duration::from_secs(config.server.connect_timeout_secs))
            .pool_max_idle_per_host(16)
            .user_agent(concat!("nexgate/", env!("CARGO_PKG_VERSION")))
            .build()
            .context("cannot build upstream HTTP client")?;
        let cache = ResponseCache::new(&config.cache);
        Ok(Self {
            config: RwLock::new(config),
            config_path,
            cache,
            router: SmartRouter::default(),
            metrics: Metrics::default(),
            events: Mutex::new(VecDeque::with_capacity(200)),
            client,
            inbound_token: token,
            started: Instant::now(),
        })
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
