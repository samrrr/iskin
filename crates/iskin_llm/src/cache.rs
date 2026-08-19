//! iskin_llm::cache -- transparent LLM call cache, SQLite-backed.
//!
//! Wraps any [`LlmCaller`](iskin_types::traits::LlmCaller). On cache hit
//! returns the cached response immediately (0 tokens) and bumps the entry's
//! hit counter. On cache miss calls the inner caller and inserts the result
//! into the SQLite database.
//!
//! Cache key: SHA-256 over all request parameters (serialised as
//! deterministic JSON) + the prompt text. Two identical calls produce the
//! same key and hit the cache. A change in any parameter (model,
//! temperature, etc.) produces a different key -- a cache miss.
//!
//! Storage: a single SQLite database file (or in-memory for tests).
//! SQLite handles concurrent access from multiple connections to the same
//! file, so several `CacheLayer` instances (one per LLM caller) can share
//! one database. Lookups are indexed by primary key -- no full-file parsing
//! regardless of cache size.

use async_trait::async_trait;

use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;

use rusqlite::{Connection, OptionalExtension};
use sha2::{Digest, Sha256};

use iskin_logger::ExpectLog;
use iskin_types::traits::{IskinError, LlmCaller, LlmRequest, LlmResponse};

/// How long a connection waits on a locked database before giving up.
/// Multiple `CacheLayer` connections may write to one file concurrently.
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// Rough characters-per-token estimate used for `response_tokens`.
/// Good enough for "tokens saved" analytics; not used for billing.
const CHARS_PER_TOKEN_ESTIMATE: usize = 4;

/// Transparent LLM call cache. Wraps any `LlmCaller` implementation.
///
/// # Thread safety
///
/// The SQLite connection is protected by a `Mutex`. Multiple implementation sessions
/// may call through the same cache layer simultaneously; multiple layers
/// may share one database file (SQLite serialises writers).
pub struct CacheLayer {
    inner: Box<dyn LlmCaller + Send + Sync>,
    /// Canonical request parameters for this layer (model, temperature,
    /// etc.). Part of the cache key so calls with different parameters do
    /// not collide.
    params: LlmRequest,
    conn: Mutex<Connection>,
}

/// Aggregate cache statistics for analytics and startup logging.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CacheStats {
    /// Number of distinct cached entries.
    pub entries: u64,
    /// Total lookups served from the cache (excludes the initial misses).
    pub hits: u64,
    /// Estimated completion tokens saved by cache hits.
    pub tokens_saved: u64,
}

impl CacheLayer {
    /// Wraps `inner` with a caching layer.
    ///
    /// `params` contains the canonical request parameters for this layer
    /// (model, temperature, etc.). They are used in the cache key so calls
    /// with different parameters do not collide.
    ///
    /// When `db_path` is `Some`, the SQLite database at that path is opened
    /// (created if missing). When `None`, an in-memory database is used --
    /// caching works for the lifetime of the layer only (tests).
    pub fn new(
        inner: Box<dyn LlmCaller + Send + Sync>,
        params: LlmRequest,
        db_path: Option<PathBuf>,
    ) -> Result<Self, IskinError> {
        let conn = match db_path {
            Some(path) => Connection::open(&path).map_err(|error| {
                IskinError::Storage(format!(
                    "cannot open cache database '{}': {error}",
                    path.display()
                ))
            })?,
            None => Connection::open_in_memory().map_err(|error| {
                IskinError::Storage(format!("cannot open in-memory cache database: {error}"))
            })?,
        };

        conn.busy_timeout(BUSY_TIMEOUT)
            .map_err(|error| IskinError::Storage(format!("cache busy_timeout: {error}")))?;

        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS cache (
                key TEXT PRIMARY KEY,
                system_prompt TEXT NOT NULL,
                user_prompt TEXT NOT NULL,
                params_json TEXT NOT NULL,
                response TEXT NOT NULL,
                response_tokens INTEGER,
                timestamp INTEGER NOT NULL,
                hit_count INTEGER NOT NULL DEFAULT 1
            );
            CREATE INDEX IF NOT EXISTS idx_timestamp ON cache(timestamp);",
        )
        .map_err(|error| IskinError::Storage(format!("cache schema init: {error}")))?;

        Ok(Self {
            inner,
            params,
            conn: Mutex::new(conn),
        })
    }

    // ── cache key ──────────────────────────────────────────────────────

    /// Compute a deterministic SHA-256 hex key from the canonical params
    /// and the prompt text.
    fn make_key(params: &LlmRequest, prompt: &str) -> String {
        let mut hasher = Sha256::new();

        // Serialise all params deterministically. serde_json preserves
        // struct field order, so the output is stable across runs.
        let params_json =
            serde_json::to_string(params).expect_log("LlmRequest serialisation must not fail");
        hasher.update(params_json.as_bytes());
        hasher.update(b"\0");
        hasher.update(prompt.as_bytes());

        hex::encode(hasher.finalize())
    }

    // ── database operations ────────────────────────────────────────────

    /// Look up a cached response by key. On hit, increments the entry's
    /// hit counter. Database errors are logged to stderr and treated as a
    /// miss -- a broken cache must never break the LLM call itself.
    fn lookup(&self, key: &str) -> Option<String> {
        let conn = self.conn.lock().expect("cache mutex must not be poisoned");

        let cached: Option<String> = match conn
            .query_row("SELECT response FROM cache WHERE key = ?1", [key], |row| {
                row.get(0)
            })
            .optional()
        {
            Ok(value) => value,
            Err(error) => {
                iskin_logger::log!(iskin_logger::Level::Error, "[cache] lookup failed: {error}");
                return None;
            }
        };

        if cached.is_some() {
            if let Err(error) = conn.execute(
                "UPDATE cache SET hit_count = hit_count + 1 WHERE key = ?1",
                [key],
            ) {
                iskin_logger::log!(
                    iskin_logger::Level::Error,
                    "[cache] hit_count update failed: {error}"
                );
            }
        }

        cached
    }

    /// Insert a new cache entry. Database errors are logged to stderr but
    /// do not affect the caller -- a failed write does not lose the response.
    fn insert(&self, key: &str, prompt: &str, response: &str) {
        let params_json = match serde_json::to_string(&self.params) {
            Ok(json) => json,
            Err(error) => {
                iskin_logger::log!(
                    iskin_logger::Level::Error,
                    "[cache] failed to serialise cache params: {error}"
                );
                return;
            }
        };

        let response_tokens = (response.chars().count() / CHARS_PER_TOKEN_ESTIMATE) as i64;

        let conn = self.conn.lock().expect("cache mutex must not be poisoned");
        if let Err(error) = conn.execute(
            "INSERT OR REPLACE INTO cache
                (key, system_prompt, user_prompt, params_json, response,
                 response_tokens, timestamp, hit_count)
             VALUES (?1, '', ?2, ?3, ?4, ?5, ?6, 1)",
            rusqlite::params![
                key,
                prompt,
                params_json,
                response,
                response_tokens,
                current_unix_timestamp() as i64,
            ],
        ) {
            iskin_logger::log!(
                iskin_logger::Level::Error,
                "[cache] failed to write cache entry: {error}"
            );
        }
    }

    /// Aggregate cache statistics: entry count, total hits served from the
    /// cache, and estimated completion tokens saved by those hits.
    pub fn stats(&self) -> Result<CacheStats, IskinError> {
        let conn = self.conn.lock().expect("cache mutex must not be poisoned");
        conn.query_row(
            "SELECT COUNT(*),
                    COALESCE(SUM(hit_count - 1), 0),
                    COALESCE(SUM(COALESCE(response_tokens, 0) * (hit_count - 1)), 0)
             FROM cache",
            [],
            |row| {
                Ok(CacheStats {
                    entries: row.get::<_, i64>(0)? as u64,
                    hits: row.get::<_, i64>(1)? as u64,
                    tokens_saved: row.get::<_, i64>(2)? as u64,
                })
            },
        )
        .map_err(|error| IskinError::Storage(format!("cache stats: {error}")))
    }
}

#[async_trait]
impl LlmCaller for CacheLayer {
    async fn call(&self, request: LlmRequest) -> Result<LlmResponse, IskinError> {
        // Use serialized messages as cache key -- captures the full prompt content.
        let messages_json =
            serde_json::to_string(&request.messages).unwrap_or_else(|_| String::new());
        let key = Self::make_key(&self.params, &messages_json);

        // Cache hit -- return immediately, zero tokens.
        if let Some(cached) = self.lookup(&key) {
            return Ok(LlmResponse {
                text: cached,
                // Reasoning tokens are not cached; replay has none.
                thinking: None,
                tool_calls: Vec::new(),
            });
        }

        // Cache miss -- call inner, then persist.
        let response = self.inner.call(request).await?;
        self.insert(&key, &messages_json, &response.text);

        Ok(response)
    }
}

/// Current wall-clock time as a Unix timestamp in seconds.
fn current_unix_timestamp() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect_log("system clock is set before the Unix epoch")
        .as_secs()
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    use super::*;

    /// Mock LLM caller that counts invocations and returns a canned
    /// response. The counter is shared so tests can verify the inner was
    /// (or was not) called.
    struct CountingMock {
        call_count: Arc<AtomicUsize>,
        response: String,
    }

    impl CountingMock {
        fn new(call_count: Arc<AtomicUsize>, response: &str) -> Self {
            Self {
                call_count,
                response: response.to_string(),
            }
        }
    }

    #[async_trait]
    impl LlmCaller for CountingMock {
        async fn call(&self, _request: LlmRequest) -> Result<LlmResponse, IskinError> {
            self.call_count.fetch_add(1, Ordering::SeqCst);
            Ok(LlmResponse {
                text: self.response.clone(),
                thinking: None,
                tool_calls: Vec::new(),
            })
        }
    }

    fn test_params() -> LlmRequest {
        LlmRequest::from_prompt(String::new())
    }

    fn test_params_with_model() -> LlmRequest {
        let mut params = LlmRequest::from_prompt(String::new());
        params.model = "deepseek-chat".to_string();
        params.temperature = Some(0.0);
        params
    }

    /// In-memory cache layer around a counting mock.
    fn in_memory_layer(count: &Arc<AtomicUsize>, response: &str) -> CacheLayer {
        let mock = CountingMock::new(Arc::clone(count), response);
        CacheLayer::new(Box::new(mock), test_params(), None).expect("in-memory cache must open")
    }

    // ── basic cache behaviour ──────────────────────────────────────────

    #[tokio::test]
    async fn same_call_twice_second_is_cached() {
        let count = Arc::new(AtomicUsize::new(0));
        let layer = in_memory_layer(&count, "the answer");

        let req = LlmRequest::from_prompt("hello".to_string());
        let r1 = layer
            .call(req.clone())
            .await
            .expect("first call must succeed");
        assert_eq!(r1.text, "the answer");
        assert_eq!(count.load(Ordering::SeqCst), 1);

        let r2 = layer.call(req).await.expect("second call must succeed");
        assert_eq!(r2.text, "the answer");
        // Inner must NOT be called again.
        assert_eq!(count.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn different_prompts_are_separate_calls() {
        let count = Arc::new(AtomicUsize::new(0));
        let layer = in_memory_layer(&count, "response");

        let r1 = layer
            .call(LlmRequest::from_prompt("hello".to_string()))
            .await
            .expect("first call");
        assert_eq!(r1.text, "response");

        let r2 = layer
            .call(LlmRequest::from_prompt("world".to_string()))
            .await
            .expect("second call");
        assert_eq!(r2.text, "response");

        // Different prompt → different key → two inner calls.
        assert_eq!(count.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn different_temperature_are_separate_calls() {
        // Both layers share ONE database file -- only the params differ.
        let dir = tempfile::tempdir().expect("temp dir");
        let db = dir.path().join("cache.db");

        let count = Arc::new(AtomicUsize::new(0));
        let mock = CountingMock::new(Arc::clone(&count), "response");
        let mut params = test_params();
        params.temperature = Some(0.0);
        let layer = CacheLayer::new(Box::new(mock), params, Some(db.clone())).expect("open");

        let count2 = Arc::new(AtomicUsize::new(0));
        let mock2 = CountingMock::new(Arc::clone(&count2), "response");
        let mut params2 = test_params();
        params2.temperature = Some(0.7);
        let layer2 = CacheLayer::new(Box::new(mock2), params2, Some(db)).expect("open");

        let req = LlmRequest::from_prompt("hello".to_string());

        layer.call(req.clone()).await.expect("temp 0.0");
        layer2.call(req).await.expect("temp 0.7");

        // Different temperatures in params → different keys → two calls,
        // even though both layers share the same database.
        assert_eq!(count.load(Ordering::SeqCst), 1);
        assert_eq!(count2.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn different_model_are_separate_calls() {
        let dir = tempfile::tempdir().expect("temp dir");
        let db = dir.path().join("cache.db");

        let count = Arc::new(AtomicUsize::new(0));
        let mock = CountingMock::new(Arc::clone(&count), "response");
        let mut params_a = test_params();
        params_a.model = "deepseek-chat".to_string();
        let layer_a = CacheLayer::new(Box::new(mock), params_a, Some(db.clone())).expect("open");

        let count2 = Arc::new(AtomicUsize::new(0));
        let mock2 = CountingMock::new(Arc::clone(&count2), "response");
        let mut params_b = test_params();
        params_b.model = "deepseek-reasoner".to_string();
        let layer_b = CacheLayer::new(Box::new(mock2), params_b, Some(db)).expect("open");

        let req = LlmRequest::from_prompt("hello".to_string());

        layer_a.call(req.clone()).await.expect("model A");
        layer_b.call(req).await.expect("model B");

        assert_eq!(count.load(Ordering::SeqCst), 1);
        assert_eq!(count2.load(Ordering::SeqCst), 1);
    }

    // ── database persistence ───────────────────────────────────────────

    #[tokio::test]
    async fn save_to_db_and_load_back() {
        let dir = tempfile::tempdir().expect("temp dir");
        let db = dir.path().join("cache.db");

        let count = Arc::new(AtomicUsize::new(0));
        let mock = CountingMock::new(Arc::clone(&count), "saved response");
        let layer = CacheLayer::new(Box::new(mock), test_params(), Some(db.clone())).expect("open");

        let req = LlmRequest::from_prompt("persist me".to_string());
        let response = layer.call(req).await.expect("call must succeed");
        assert_eq!(response.text, "saved response");
        assert_eq!(count.load(Ordering::SeqCst), 1);
        drop(layer);

        // Now create a NEW CacheLayer over the same database.
        let count2 = Arc::new(AtomicUsize::new(0));
        let mock2 = CountingMock::new(Arc::clone(&count2), "should not be used");
        let layer2 = CacheLayer::new(Box::new(mock2), test_params(), Some(db)).expect("open");

        let req2 = LlmRequest::from_prompt("persist me".to_string());
        let response2 = layer2.call(req2).await.expect("cached call must succeed");
        assert_eq!(response2.text, "saved response");
        // Inner must NOT be called -- hit from the database.
        assert_eq!(count2.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn load_from_existing_db_hit_without_inner_call() {
        let dir = tempfile::tempdir().expect("temp dir");
        let db = dir.path().join("cache.db");

        // Build the request first so we can compute the correct cache key.
        let req = LlmRequest::from_prompt("preloaded prompt".to_string());
        let messages_json = serde_json::to_string(&req.messages).expect("serialize messages");

        // Pre-populate the database directly with the matching key.
        let params = test_params_with_model();
        let key = CacheLayer::make_key(&params, &messages_json);
        {
            let conn = Connection::open(&db).expect("open raw connection");
            conn.execute_batch(
                "CREATE TABLE IF NOT EXISTS cache (
                    key TEXT PRIMARY KEY,
                    system_prompt TEXT NOT NULL,
                    user_prompt TEXT NOT NULL,
                    params_json TEXT NOT NULL,
                    response TEXT NOT NULL,
                    response_tokens INTEGER,
                    timestamp INTEGER NOT NULL,
                    hit_count INTEGER NOT NULL DEFAULT 1
                );",
            )
            .expect("create table");
            conn.execute(
                "INSERT INTO cache
                    (key, system_prompt, user_prompt, params_json, response,
                     response_tokens, timestamp, hit_count)
                 VALUES (?1, '', ?2, ?3, ?4, ?5, ?6, 1)",
                rusqlite::params![
                    key,
                    messages_json,
                    serde_json::to_string(&params).expect("serialize"),
                    "preloaded answer",
                    4i64,
                    1000i64,
                ],
            )
            .expect("insert entry");
        }

        let count = Arc::new(AtomicUsize::new(0));
        let mock = CountingMock::new(Arc::clone(&count), "should not be called");
        let layer = CacheLayer::new(Box::new(mock), params, Some(db)).expect("open");

        let response = layer.call(req).await.expect("cached call must succeed");

        assert_eq!(response.text, "preloaded answer");
        assert_eq!(count.load(Ordering::SeqCst), 0);
    }

    // ── hit counting & stats ───────────────────────────────────────────

    #[tokio::test]
    async fn hit_count_increments_on_repeated_access() {
        let count = Arc::new(AtomicUsize::new(0));
        let layer = in_memory_layer(&count, "counted");

        let req = LlmRequest::from_prompt("count me".to_string());
        layer.call(req.clone()).await.expect("miss");
        layer.call(req.clone()).await.expect("hit 1");
        layer.call(req).await.expect("hit 2");

        let stats = layer.stats().expect("stats");
        assert_eq!(stats.entries, 1);
        assert_eq!(stats.hits, 2, "two cache hits after the initial miss");
        assert_eq!(count.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn stats_on_empty_cache_are_zero() {
        let count = Arc::new(AtomicUsize::new(0));
        let layer = in_memory_layer(&count, "unused");

        let stats = layer.stats().expect("stats");
        assert_eq!(
            stats,
            CacheStats {
                entries: 0,
                hits: 0,
                tokens_saved: 0
            }
        );
    }

    #[tokio::test]
    async fn stats_estimate_tokens_saved() {
        let count = Arc::new(AtomicUsize::new(0));
        // 40 chars → ~10 estimated tokens per hit.
        let layer = in_memory_layer(&count, &"x".repeat(40));

        let req = LlmRequest::from_prompt("tokens".to_string());
        layer.call(req.clone()).await.expect("miss");
        layer.call(req.clone()).await.expect("hit 1");
        layer.call(req).await.expect("hit 2");

        let stats = layer.stats().expect("stats");
        assert_eq!(stats.entries, 1);
        assert_eq!(stats.hits, 2);
        assert_eq!(stats.tokens_saved, 20, "10 tokens x 2 hits");
    }

    // ── edge cases ─────────────────────────────────────────────────────

    #[tokio::test]
    async fn no_db_path_still_caches_in_memory() {
        let count = Arc::new(AtomicUsize::new(0));
        let layer = in_memory_layer(&count, "in-memory only");

        let req = LlmRequest::from_prompt("mem".to_string());
        layer.call(req.clone()).await.expect("first");
        layer.call(req).await.expect("second");

        // In-memory database still caches without a file.
        assert_eq!(count.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn returns_inner_error_on_cache_miss() {
        struct FailingMock;
        #[async_trait]
        impl LlmCaller for FailingMock {
            async fn call(&self, _request: LlmRequest) -> Result<LlmResponse, IskinError> {
                Err(IskinError::Llm("simulated failure".to_string()))
            }
        }

        let layer =
            CacheLayer::new(Box::new(FailingMock), test_params(), None).expect("in-memory open");
        let result = layer
            .call(LlmRequest::from_prompt("fail".to_string()))
            .await;
        match result {
            Err(IskinError::Llm(msg)) => assert!(msg.contains("simulated failure")),
            other => panic!("expected Llm error, got: {other:?}"),
        }
    }

    #[tokio::test]
    async fn open_on_invalid_path_returns_storage_error() {
        // A directory is not a valid SQLite database path.
        let dir = tempfile::tempdir().expect("temp dir");
        let count = Arc::new(AtomicUsize::new(0));
        let mock = CountingMock::new(Arc::clone(&count), "response");

        let result = CacheLayer::new(
            Box::new(mock),
            test_params(),
            Some(dir.path().to_path_buf()),
        );
        match result {
            Err(IskinError::Storage(msg)) => {
                assert!(msg.contains("cannot open cache database"), "got: {msg}");
            }
            Ok(_) => panic!("opening a directory as a database must fail"),
            Err(other) => panic!("expected Storage error, got: {other:?}"),
        }
    }

    #[tokio::test]
    async fn key_changes_when_params_change() {
        let mut params_a = test_params();
        params_a.temperature = Some(0.0);
        params_a.model = "m1".to_string();

        let mut params_b = test_params();
        params_b.temperature = Some(0.7);
        params_b.model = "m1".to_string();

        let key_a = CacheLayer::make_key(&params_a, "hello");
        let key_b = CacheLayer::make_key(&params_b, "hello");

        assert_ne!(
            key_a, key_b,
            "different temperature must produce different key"
        );
    }

    #[tokio::test]
    async fn key_changes_when_prompt_changes() {
        let params = test_params_with_model();
        let key_hello = CacheLayer::make_key(&params, "hello");
        let key_world = CacheLayer::make_key(&params, "world");
        assert_ne!(key_hello, key_world);
    }

    #[tokio::test]
    async fn key_is_stable_across_calls() {
        let params = test_params_with_model();
        let key1 = CacheLayer::make_key(&params, "stable prompt");
        let key2 = CacheLayer::make_key(&params, "stable prompt");
        assert_eq!(key1, key2, "same input must produce same key");
    }
}
