use crate::config::{CacheConfig, Protocol};
use bytes::Bytes;
use lru::LruCache;
use std::sync::Mutex;
use std::time::{Duration, Instant};

#[derive(Clone, Debug)]
pub struct CachedResponse {
    pub body: Bytes,
    pub content_type: String,
}

#[derive(Debug)]
struct Entry {
    response: CachedResponse,
    expires_at: Instant,
    bytes: usize,
}

#[derive(Debug)]
struct Inner {
    entries: LruCache<blake3::Hash, Entry>,
    bytes: usize,
    hits: u64,
    misses: u64,
}

/// A deliberately small exact-response cache. Prompts never touch disk and
/// streaming responses are never admitted.
#[derive(Debug)]
pub struct ResponseCache {
    inner: Mutex<Inner>,
    max_bytes: usize,
    max_entry_bytes: usize,
    ttl: Duration,
}

impl ResponseCache {
    pub fn new(config: &CacheConfig) -> Self {
        Self {
            inner: Mutex::new(Inner {
                // The budget is bytes, not entry count. An unbounded LRU avoids
                // preallocating max_bytes hash-table slots at process startup;
                // put() still enforces the hard byte ceiling on every insert.
                entries: LruCache::unbounded(),
                bytes: 0,
                hits: 0,
                misses: 0,
            }),
            max_bytes: config.max_bytes,
            max_entry_bytes: config.max_entry_bytes,
            ttl: Duration::from_secs(config.ttl_secs),
        }
    }

    pub fn key(protocol: Protocol, alias: &str, caller: &str, body: &[u8]) -> blake3::Hash {
        let mut hasher = blake3::Hasher::new();
        hasher.update(protocol.as_str().as_bytes());
        hasher.update(&[0]);
        hasher.update(alias.as_bytes());
        hasher.update(&[0]);
        hasher.update(caller.as_bytes());
        hasher.update(&[0]);
        hasher.update(body);
        hasher.finalize()
    }

    pub fn get(&self, key: blake3::Hash) -> Option<CachedResponse> {
        let mut inner = self.inner.lock().ok()?;
        let expired = inner
            .entries
            .get(&key)
            .is_some_and(|entry| entry.expires_at <= Instant::now());
        if expired {
            self.remove_locked(&mut inner, key);
        }
        let response = inner.entries.get(&key).map(|entry| entry.response.clone());
        if response.is_some() {
            inner.hits = inner.hits.saturating_add(1);
            return response;
        }
        inner.misses = inner.misses.saturating_add(1);
        None
    }

    pub fn put(&self, key: blake3::Hash, response: CachedResponse) -> bool {
        let bytes = response
            .body
            .len()
            .saturating_add(response.content_type.len());
        if bytes > self.max_entry_bytes || bytes > self.max_bytes || self.max_bytes == 0 {
            return false;
        }
        let Ok(mut inner) = self.inner.lock() else {
            return false;
        };
        self.remove_locked(&mut inner, key);
        while inner.bytes.saturating_add(bytes) > self.max_bytes {
            let Some((_, old)) = inner.entries.pop_lru() else {
                break;
            };
            inner.bytes = inner.bytes.saturating_sub(old.bytes);
        }
        inner.bytes = inner.bytes.saturating_add(bytes);
        inner.entries.put(
            key,
            Entry {
                response,
                expires_at: Instant::now() + self.ttl,
                bytes,
            },
        );
        true
    }

    pub fn clear(&self) {
        if let Ok(mut inner) = self.inner.lock() {
            inner.entries.clear();
            inner.bytes = 0;
        }
    }

    pub fn stats(&self) -> CacheStats {
        let Ok(mut inner) = self.inner.lock() else {
            return CacheStats::default();
        };
        let now = Instant::now();
        let expired: Vec<blake3::Hash> = inner
            .entries
            .iter()
            .filter(|(_, entry)| entry.expires_at <= now)
            .map(|(key, _)| *key)
            .collect();
        for key in expired {
            self.remove_locked(&mut inner, key);
        }
        CacheStats {
            entries: inner.entries.len(),
            bytes: inner.bytes,
            max_bytes: self.max_bytes,
            hits: inner.hits,
            misses: inner.misses,
        }
    }

    fn remove_locked(&self, inner: &mut Inner, key: blake3::Hash) {
        if let Some(old) = inner.entries.pop(&key) {
            inner.bytes = inner.bytes.saturating_sub(old.bytes);
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct CacheStats {
    pub entries: usize,
    pub bytes: usize,
    pub max_bytes: usize,
    pub hits: u64,
    pub misses: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn response(size: usize) -> CachedResponse {
        CachedResponse {
            body: Bytes::from(vec![b'x'; size]),
            content_type: "application/json".into(),
        }
    }

    fn key(value: u8) -> blake3::Hash {
        blake3::hash(&[value])
    }

    #[test]
    fn enforces_byte_budget_with_lru_eviction() {
        let cache = ResponseCache::new(&CacheConfig {
            enabled: true,
            max_bytes: 100,
            max_entry_bytes: 60,
            ttl_secs: 60,
        });
        assert!(cache.put(key(1), response(25)));
        assert!(cache.put(key(2), response(25)));
        assert!(cache.put(key(3), response(25)));
        assert_eq!(cache.stats().entries, 2);
        assert!(cache.get(key(1)).is_none());
        assert!(cache.get(key(2)).is_some());
        assert!(cache.get(key(3)).is_some());
    }

    #[test]
    fn rejects_oversized_entries() {
        let cache = ResponseCache::new(&CacheConfig {
            enabled: true,
            max_bytes: 100,
            max_entry_bytes: 20,
            ttl_secs: 60,
        });
        assert!(!cache.put(key(1), response(30)));
        assert_eq!(cache.stats().entries, 0);
    }

    #[test]
    fn expires_entries() {
        let cache = ResponseCache::new(&CacheConfig {
            enabled: true,
            max_bytes: 100,
            max_entry_bytes: 50,
            ttl_secs: 1,
        });
        assert!(cache.put(key(1), response(1)));
        let key = key(1);
        if let Ok(mut inner) = cache.inner.lock() {
            if let Some(entry) = inner.entries.get_mut(&key) {
                entry.expires_at = Instant::now() - Duration::from_secs(1);
            }
        }
        assert!(cache.get(key).is_none());
    }
}
