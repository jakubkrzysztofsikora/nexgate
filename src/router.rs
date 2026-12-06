use crate::config::{Config, Model, Provider, RouterStrategy, Target};
use anyhow::{Context, Result};
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

#[derive(Clone, Debug)]
pub struct PlannedTarget {
    pub provider_name: String,
    pub provider: Provider,
    pub model: String,
}

impl PlannedTarget {
    pub fn id(&self) -> String {
        format!("{}/{}", self.provider_name, self.model)
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct TargetHealth {
    cooldown_until: Option<Instant>,
    ewma_latency_ms: Option<f64>,
}

#[derive(Debug, Default)]
pub struct SmartRouter {
    health: Mutex<HashMap<String, TargetHealth>>,
    round_robin: Mutex<HashMap<String, usize>>,
}

impl SmartRouter {
    pub fn plan(&self, config: &Config, alias: &str, model: &Model) -> Result<Vec<PlannedTarget>> {
        let mut targets = Vec::with_capacity(model.targets.len());
        for raw in &model.targets {
            let target = Target::parse(raw)?;
            let provider = config
                .providers
                .get(&target.provider)
                .with_context(|| format!("unknown provider {}", target.provider))?;
            if provider.enabled {
                targets.push(PlannedTarget {
                    provider_name: target.provider,
                    provider: provider.clone(),
                    model: target.model,
                });
            }
        }
        if targets.is_empty() {
            anyhow::bail!("model {alias} has no enabled targets");
        }

        let health = self
            .health
            .lock()
            .map_err(|_| anyhow::anyhow!("router lock poisoned"))?;
        let now = Instant::now();
        let mut available = Vec::new();
        let mut cooling = Vec::new();
        for target in targets {
            let state = health.get(&target.id()).copied().unwrap_or_default();
            if state.cooldown_until.is_some_and(|until| until > now) {
                cooling.push(target);
            } else {
                available.push(target);
            }
        }
        drop(health);

        match model.strategy {
            RouterStrategy::Priority => {}
            RouterStrategy::RoundRobin => {
                let mut cursors = self
                    .round_robin
                    .lock()
                    .map_err(|_| anyhow::anyhow!("router cursor lock poisoned"))?;
                let cursor = cursors.entry(alias.to_owned()).or_default();
                if !available.is_empty() {
                    let offset = *cursor % available.len();
                    available.rotate_left(offset);
                    *cursor = cursor.saturating_add(1);
                }
            }
            RouterStrategy::LeastLatency => {
                let health = self
                    .health
                    .lock()
                    .map_err(|_| anyhow::anyhow!("router lock poisoned"))?;
                available.sort_by(|a, b| {
                    let a_latency = health
                        .get(&a.id())
                        .and_then(|state| state.ewma_latency_ms)
                        .unwrap_or(0.0);
                    let b_latency = health
                        .get(&b.id())
                        .and_then(|state| state.ewma_latency_ms)
                        .unwrap_or(0.0);
                    a_latency.total_cmp(&b_latency)
                });
            }
        }

        // Cooling targets remain a last resort. This prevents a permanent
        // denial of service after every provider has failed once.
        available.extend(cooling);
        Ok(available)
    }

    pub fn record_success(&self, target: &PlannedTarget, latency: Duration) {
        if let Ok(mut health) = self.health.lock() {
            let state = health.entry(target.id()).or_default();
            state.cooldown_until = None;
            let sample = latency.as_secs_f64() * 1000.0;
            state.ewma_latency_ms = Some(match state.ewma_latency_ms {
                Some(previous) => previous * 0.8 + sample * 0.2,
                None => sample,
            });
        }
    }

    pub fn record_failure(
        &self,
        target: &PlannedTarget,
        status: Option<u16>,
        retry_after: Option<u64>,
    ) {
        let seconds = retry_after.unwrap_or(match status {
            Some(429) => 30,
            Some(500..=599) => 5,
            _ => 2,
        });
        if let Ok(mut health) = self.health.lock() {
            health.entry(target.id()).or_default().cooldown_until =
                Some(Instant::now() + Duration::from_secs(seconds.min(300)));
        }
    }

    pub fn cooldowns(&self) -> usize {
        let now = Instant::now();
        self.health
            .lock()
            .map(|health| {
                health
                    .values()
                    .filter(|state| state.cooldown_until.is_some_and(|until| until > now))
                    .count()
            })
            .unwrap_or(0)
    }

    pub fn latency_ms(&self, target: &str) -> Option<f64> {
        self.health.lock().ok()?.get(target)?.ewma_latency_ms
    }
}

pub fn is_retryable_status(status: u16) -> bool {
    matches!(status, 408 | 425 | 429 | 500 | 502 | 503 | 504)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Protocol, Provider};
    use std::collections::BTreeMap;

    fn config(strategy: RouterStrategy) -> Config {
        let mut providers = BTreeMap::new();
        for name in ["a", "b"] {
            providers.insert(
                name.into(),
                Provider {
                    protocol: Protocol::OpenAi,
                    base_url: "https://example.com/v1".into(),
                    api_key_env: "TEST_KEY".into(),
                    ..Provider::default()
                },
            );
        }
        let mut models = BTreeMap::new();
        models.insert(
            "auto".into(),
            Model {
                strategy,
                targets: vec!["a/one".into(), "b/two".into()],
                ..Model::default()
            },
        );
        Config {
            providers,
            models,
            ..Config::default()
        }
    }

    #[test]
    fn priority_skips_cooling_target() -> Result<()> {
        let config = config(RouterStrategy::Priority);
        let router = SmartRouter::default();
        let model = config.models.get("auto").context("missing model")?;
        let first = router.plan(&config, "auto", model)?;
        router.record_failure(&first[0], Some(429), None);
        let next = router.plan(&config, "auto", model)?;
        assert_eq!(next[0].provider_name, "b");
        Ok(())
    }

    #[test]
    fn round_robin_rotates_healthy_targets() -> Result<()> {
        let config = config(RouterStrategy::RoundRobin);
        let router = SmartRouter::default();
        let model = config.models.get("auto").context("missing model")?;
        let first = router.plan(&config, "auto", model)?;
        let second = router.plan(&config, "auto", model)?;
        assert_eq!(first[0].provider_name, "a");
        assert_eq!(second[0].provider_name, "b");
        Ok(())
    }

    #[test]
    fn latency_strategy_learns_from_successes() -> Result<()> {
        let config = config(RouterStrategy::LeastLatency);
        let router = SmartRouter::default();
        let model = config.models.get("auto").context("missing model")?;
        let plan = router.plan(&config, "auto", model)?;
        router.record_success(&plan[0], Duration::from_millis(200));
        router.record_success(&plan[1], Duration::from_millis(20));
        let next = router.plan(&config, "auto", model)?;
        assert_eq!(next[0].provider_name, "b");
        Ok(())
    }

    #[test]
    fn auth_and_client_errors_do_not_trigger_fallback() {
        assert!(!is_retryable_status(400));
        assert!(!is_retryable_status(401));
        assert!(!is_retryable_status(403));
        assert!(is_retryable_status(429));
        assert!(is_retryable_status(503));
    }
}
