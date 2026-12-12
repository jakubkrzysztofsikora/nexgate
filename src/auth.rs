//! Virtual-key authentication backed by the LiteLLM verification-token table.

use sha2::{Digest, Sha256};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime};
use tokio_postgres::NoTls;
use zeroize::Zeroizing;

#[derive(Clone, Debug)]
pub struct KeyRecord {
    pub token_hash: String,
    pub key_name: Option<String>,
    pub models: Option<Vec<String>>,
    pub blocked: bool,
    pub expires: Option<SystemTime>,
    pub spend: f64,
    pub max_budget: Option<f64>,
}

impl KeyRecord {
    pub fn is_expired(&self) -> bool {
        self.expires.is_some_and(|when| SystemTime::now() >= when)
    }

    pub fn budget_exhausted(&self) -> bool {
        self.max_budget.is_some_and(|limit| self.spend >= limit)
    }

    pub fn allows_model(&self, alias: &str, resolved: &str) -> bool {
        match &self.models {
            None => true,
            Some(models) if models.is_empty() => true,
            Some(models) => models
                .iter()
                .any(|model| model == alias || model == resolved),
        }
    }
}

#[derive(Clone, Debug)]
pub struct SpendRecord {
    pub call_type: String,
    pub api_key: String,
    pub prompt_tokens: i32,
    pub completion_tokens: i32,
    pub total_tokens: i32,
    pub started: SystemTime,
    pub ended: SystemTime,
    pub model: String,
    pub model_group: String,
    pub provider: String,
    pub api_base: String,
    pub status: String,
    pub duration_ms: i32,
    pub cache_hit: String,
    pub cost: f64,
}

pub fn hash_token(token: &str) -> String {
    Sha256::digest(token.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn spend_request_id() -> String {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    let seed = format!(
        "{}-{nanos}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    );
    blake3::hash(seed.as_bytes()).to_hex().to_string()
}

const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const QUERY_TIMEOUT: Duration = Duration::from_secs(3);
const PING_TIMEOUT: Duration = Duration::from_millis(1500);
const KEY_CACHE_CAPACITY: usize = 4096;
// A credential that was valid before the key store went away keeps working for
// this long, so an in-flight agent run is not killed by a database blip. A key
// revoked, expired or over budget during the outage stays accepted until the
// grace expires.
const STALE_GRACE: Duration = Duration::from_secs(60);
static STALE_LOG_SECOND: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn log_stale_grant(reason: &str) {
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or_default();
    if STALE_LOG_SECOND.swap(now, Ordering::Relaxed) != now {
        eprintln!("key store unavailable; serving cached credential within grace: {reason}");
    }
}

#[derive(Debug)]
pub struct KeyStore {
    url: Option<Zeroizing<String>>,
    client: tokio::sync::Mutex<Option<std::sync::Arc<tokio_postgres::Client>>>,
    // Bounded: every distinct unknown credential would otherwise add an entry
    // that only ever expires on read.
    cache: tokio::sync::Mutex<lru::LruCache<String, (Option<KeyRecord>, Instant)>>,
    ttl: Duration,
}

impl KeyStore {
    pub fn new(url: Option<String>, ttl_secs: u64) -> Self {
        Self {
            url: url.map(Zeroizing::new),
            client: tokio::sync::Mutex::new(None),
            cache: tokio::sync::Mutex::new(lru::LruCache::new(
                std::num::NonZeroUsize::new(KEY_CACHE_CAPACITY)
                    .unwrap_or(std::num::NonZeroUsize::MIN),
            )),
            ttl: Duration::from_secs(ttl_secs.max(1)),
        }
    }

    pub fn enabled(&self) -> bool {
        self.url.is_some()
    }

    async fn client(&self) -> Result<std::sync::Arc<tokio_postgres::Client>, String> {
        let mut guard = self.client.lock().await;
        if let Some(client) = guard.as_ref() {
            if !client.is_closed() {
                return Ok(std::sync::Arc::clone(client));
            }
        }
        let url = self
            .url
            .as_ref()
            .ok_or_else(|| "key store is not configured".to_string())?;
        let (client, connection) = tokio::time::timeout(
            CONNECT_TIMEOUT,
            tokio_postgres::connect(url.as_str(), NoTls),
        )
        .await
        .map_err(|_| "key store connect timed out".to_string())?
        .map_err(|error| format!("key store connect failed: {error}"))?;
        tokio::spawn(async move {
            let _ = connection.await;
        });
        let client = std::sync::Arc::new(client);
        *guard = Some(std::sync::Arc::clone(&client));
        Ok(client)
    }

    pub async fn lookup(&self, token: &str) -> Result<Option<KeyRecord>, String> {
        if !self.enabled() {
            return Ok(None);
        }
        let token_hash = hash_token(token);
        let cached = self.cache.lock().await.get(&token_hash).cloned();
        if let Some((record, at)) = &cached {
            if at.elapsed() < self.ttl {
                return Ok(record.clone());
            }
        }
        let record = match self.query(&token_hash).await {
            Ok(record) => record,
            Err(first) => {
                // A timeout means the query was slow, not that the connection
                // died; reconnecting there would amplify load on a struggling
                // database. Only connection-level failures get a fresh client.
                if first.starts_with("key lookup timed out") {
                    return self.stale_or_error(cached, first);
                }
                self.reset_client().await;
                match self.query(&token_hash).await {
                    Ok(record) => record,
                    Err(second) => {
                        return self.stale_or_error(cached, format!("{first}; retry: {second}"))
                    }
                }
            }
        };
        // Misses are cached too: an unknown credential must not cost one query
        // per attempt.
        self.cache
            .lock()
            .await
            .put(token_hash, (record.clone(), Instant::now()));
        Ok(record)
    }

    async fn query(&self, token_hash: &str) -> Result<Option<KeyRecord>, String> {
        let client = self.client().await?;
        let row = tokio::time::timeout(
            QUERY_TIMEOUT,
            client.query_opt(
                "SELECT token, key_name, models, blocked, \"expires\", spend, max_budget \
                 FROM \"LiteLLM_VerificationToken\" WHERE token = $1",
                &[&token_hash],
            ),
        )
        .await
        .map_err(|_| "key lookup timed out".to_string())?
        .map_err(|error| format!("key lookup failed: {error}"))?;
        Ok(row.map(|row| KeyRecord {
            token_hash: row.get::<_, String>(0),
            key_name: row.get::<_, Option<String>>(1),
            models: row.get::<_, Option<Vec<String>>>(2),
            blocked: row.get::<_, Option<bool>>(3).unwrap_or(false),
            expires: row.get::<_, Option<SystemTime>>(4),
            spend: row.get::<_, f64>(5),
            max_budget: row.get::<_, Option<f64>>(6),
        }))
    }

    async fn reset_client(&self) {
        *self.client.lock().await = None;
    }

    // A credential that was valid before the key store went away keeps working
    // briefly, but only while the frozen snapshot itself is still admissible.
    fn stale_or_error(
        &self,
        cached: Option<(Option<KeyRecord>, Instant)>,
        reason: String,
    ) -> Result<Option<KeyRecord>, String> {
        if let Some((Some(record), at)) = cached {
            if at.elapsed() < STALE_GRACE
                && !record.blocked
                && !record.is_expired()
                && !record.budget_exhausted()
            {
                log_stale_grant(&reason);
                return Ok(Some(record));
            }
        }
        Err(reason)
    }

    pub async fn ping(&self) -> Result<(), String> {
        if !self.enabled() {
            return Ok(());
        }
        let client = self.client().await?;
        let result = tokio::time::timeout(PING_TIMEOUT, client.query_one("SELECT 1", &[]))
            .await
            .map_err(|_| "key store ping timed out".to_string())?
            .map(|_| ())
            .map_err(|error| format!("key store ping failed: {error}"));
        if result.is_err() {
            // A half-dead connection is not reported closed, so nothing else
            // would ever replace it.
            self.reset_client().await;
        }
        result
    }

    pub async fn record_spend(&self, record: SpendRecord) -> Result<(), String> {
        if !self.enabled() {
            return Ok(());
        }
        let client = self.client().await?;
        let request_id = spend_request_id();
        let cost = if record.status == "success" {
            record.cost.max(0.0)
        } else {
            0.0
        };
        client
            .execute(
                "INSERT INTO \"LiteLLM_SpendLogs\" (\
                    request_id, call_type, api_key, spend, \
                    total_tokens, prompt_tokens, completion_tokens, \
                    \"startTime\", \"endTime\", \"completionStartTime\", \
                    model, model_group, custom_llm_provider, api_base, \
                    status, request_duration_ms, cache_hit\
                 ) VALUES (\
                    $1, $2, $3, $16, \
                    $4, $5, $6, \
                    $7, $8, $7, \
                    $9, $10, $11, $12, \
                    $13, $14, $15\
                 )",
                &[
                    &request_id,
                    &record.call_type,
                    &record.api_key,
                    &record.total_tokens,
                    &record.prompt_tokens,
                    &record.completion_tokens,
                    &record.started,
                    &record.ended,
                    &record.model,
                    &record.model_group,
                    &record.provider,
                    &record.api_base,
                    &record.status,
                    &record.duration_ms,
                    &record.cache_hit,
                    &cost,
                ],
            )
            .await
            .map_err(|error| format!("spend insert failed: {error}"))?;
        if cost > 0.0 {
            self.cache.lock().await.pop(&record.api_key);
            client
                .execute(
                    "UPDATE \"LiteLLM_VerificationToken\" SET spend = spend + $1 WHERE token = $2",
                    &[&cost, &record.api_key],
                )
                .await
                .map_err(|error| format!("key spend update failed: {error}"))?;
            self.cache.lock().await.pop(&record.api_key);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hashes_like_litellm_sha256() {
        assert_eq!(
            hash_token("abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[tokio::test]
    async fn key_cache_stays_bounded_under_unknown_credentials() {
        let store = KeyStore::new(None, 5);
        let mut cache = store.cache.lock().await;
        for index in 0..(KEY_CACHE_CAPACITY * 2) {
            cache.put(format!("hash-{index}"), (None, Instant::now()));
        }
        assert_eq!(cache.len(), KEY_CACHE_CAPACITY);
    }

    #[test]
    fn scope_expiry_and_budget_checks() {
        let mut record = KeyRecord {
            token_hash: hash_token("k"),
            key_name: None,
            models: Some(vec!["glm-5.3".to_string()]),
            blocked: false,
            expires: None,
            spend: 0.0,
            max_budget: Some(5.0),
        };
        assert!(record.allows_model("glm-5.3", "glm-5.3"));
        assert!(record.allows_model("alias", "glm-5.3"));
        assert!(!record.allows_model("gemma", "gemma"));
        record.models = Some(Vec::new());
        assert!(record.allows_model("gemma", "gemma"));
        record.models = None;
        assert!(record.allows_model("gemma", "gemma"));
        assert!(!record.budget_exhausted());
        record.spend = 5.0;
        assert!(record.budget_exhausted());
        record.expires = Some(SystemTime::UNIX_EPOCH);
        assert!(record.is_expired());
    }
}
