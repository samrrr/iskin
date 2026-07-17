//! iskin_llm::cache — transparent LLM call cache.
//!
//! Wraps any [`LlmCaller`](iskin_types::traits::LlmCaller). On cache hit
//! returns the cached response immediately (0 tokens). On cache miss calls
//! the inner caller, saves the result in memory and optionally to a
//! JSON Lines file.
//!
//! Cache key: SHA-256 over all request parameters (serialised as
//! deterministic JSON) + the prompt text. Two identical calls produce the
//! same key and hit the cache. A change in any parameter (model,
//! temperature, etc.) produces a different key — a cache miss.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::sync::Mutex;

use sha2::{Digest, Sha256};

use iskin_types::traits::{IskinError, LlmCaller, LlmRequest, LlmResponse};

/// Transparent LLM call cache. Wraps any `LlmCaller` implementation.
///
/// # Thread safety
///
/// The in-memory cache (`HashMap<String, String>`) is protected by a
/// `Mutex`. Multiple Impl streams may call through the same cache layer
/// simultaneously.
///
/// # File format
///
/// When a `cache_file` is configured, entries are appended in JSON Lines
/// format. At startup the file is loaded into the in-memory cache so
/// previously cached responses are available immediately.
pub struct CacheLayer {
    inner: Box<dyn LlmCaller + Send + Sync>,
    params: LlmRequest,
    cache: Mutex<HashMap<String, String>>,
    cache_file: Option<std::path::PathBuf>,
}

/// One entry in the cache file — all the data needed to reconstruct a
/// cached response and validate that the hit is genuine.
#[derive(serde::Serialize, serde::Deserialize)]
struct CacheEntry {
    key: String,
    prompt: String,
    params: LlmRequest,
    response: String,
    timestamp: u64,
}

impl CacheLayer {
    /// Wraps `inner` with a caching layer.
    ///
    /// `params` contains the canonical request parameters for this layer
    /// (model, temperature, etc.). They are used in the cache key so calls
    /// with different parameters do not collide.
    ///
    /// When `cache_file` is `Some`, entries are persisted to the file on
    /// every cache miss and the file is loaded at construction time.
    pub fn new(
        inner: Box<dyn LlmCaller + Send + Sync>,
        params: LlmRequest,
        cache_file: Option<std::path::PathBuf>,
    ) -> Self {
        let cache = if let Some(ref path) = cache_file {
            Self::load_from_file(path)
        } else {
            HashMap::new()
        };
        Self {
            inner,
            params,
            cache: Mutex::new(cache),
            cache_file,
        }
    }

    // ── cache key ──────────────────────────────────────────────────────

    /// Compute a deterministic SHA-256 hex key from the canonical params
    /// and the prompt text.
    fn make_key(params: &LlmRequest, prompt: &str) -> String {
        let mut hasher = Sha256::new();

        // Serialise all params deterministically. serde_json sorts map
        // keys, so the output is stable across runs.
        let params_json =
            serde_json::to_string(params).expect("LlmRequest serialisation must not fail");
        hasher.update(params_json.as_bytes());
        hasher.update(b"\0");
        hasher.update(prompt.as_bytes());

        hex::encode(hasher.finalize())
    }

    // ── file persistence ───────────────────────────────────────────────

    /// Load all entries from the cache file into the in-memory map.
    /// Returns an empty map when the file does not exist or is malformed.
    fn load_from_file(path: &Path) -> HashMap<String, String> {
        let file = match File::open(path) {
            Ok(f) => f,
            Err(_) => return HashMap::new(),
        };
        let mut cache = HashMap::new();
        for line in BufReader::new(file).lines().map_while(Result::ok) {
            if let Ok(entry) = serde_json::from_str::<CacheEntry>(&line) {
                cache.insert(entry.key, entry.response);
            }
        }
        cache
    }

    /// Append a cache entry to the file. On any IO error the error is
    /// logged to stderr but the cache layer continues — a failed write
    /// does not affect the in-memory cache.
    fn write_entry(&self, key: &str, prompt: &str, response: &str) {
        let Some(ref cache_file) = self.cache_file else {
            return;
        };

        let entry = CacheEntry {
            key: key.to_string(),
            prompt: prompt.to_string(),
            params: self.params.clone(),
            response: response.to_string(),
            timestamp: current_unix_timestamp(),
        };

        let line = match serde_json::to_string(&entry) {
            Ok(line) => line,
            Err(err) => {
                eprintln!("[cache] failed to serialise cache entry: {err}");
                return;
            }
        };

        match OpenOptions::new()
            .create(true)
            .append(true)
            .open(cache_file)
        {
            Ok(mut file) => {
                if let Err(err) = writeln!(file, "{line}") {
                    eprintln!("[cache] failed to write cache entry: {err}");
                }
            }
            Err(err) => {
                eprintln!("[cache] failed to open cache file: {err}");
            }
        }
    }
}

impl LlmCaller for CacheLayer {
    fn call(&self, request: LlmRequest) -> Result<LlmResponse, IskinError> {
        let prompt = request.prompt.clone();
        let key = Self::make_key(&self.params, &prompt);

        // Cache hit — return immediately, zero tokens.
        {
            let cache = self.cache.lock().expect("cache mutex must not be poisoned");
            if let Some(cached) = cache.get(&key) {
                return Ok(LlmResponse {
                    text: cached.clone(),
                });
            }
        }

        // Cache miss — call inner.
        let response = self.inner.call(request)?;

        // Store in memory.
        {
            let mut cache = self.cache.lock().expect("cache mutex must not be poisoned");
            cache.insert(key.clone(), response.text.clone());
        }

        // Persist to file (if configured).
        self.write_entry(&key, &prompt, &response.text);

        Ok(response)
    }
}

/// Current wall-clock time as a Unix timestamp in seconds.
fn current_unix_timestamp() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("system clock is set before the Unix epoch")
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

    impl LlmCaller for CountingMock {
        fn call(&self, _request: LlmRequest) -> Result<LlmResponse, IskinError> {
            self.call_count.fetch_add(1, Ordering::SeqCst);
            Ok(LlmResponse {
                text: self.response.clone(),
            })
        }
    }

    fn test_params() -> LlmRequest {
        LlmRequest::from_prompt(String::new())
    }

    fn test_params_with_model() -> LlmRequest {
        let mut params = LlmRequest::from_prompt(String::new());
        params.model = "deepseek-chat".to_string();
        params.temperature = 0.0;
        params
    }

    // ── basic cache behaviour ──────────────────────────────────────────

    #[test]
    fn same_call_twice_second_is_cached() {
        let count = Arc::new(AtomicUsize::new(0));
        let mock = CountingMock::new(Arc::clone(&count), "the answer");
        let layer = CacheLayer::new(Box::new(mock), test_params(), None);

        let req = LlmRequest::from_prompt("hello".to_string());
        let r1 = layer.call(req.clone()).expect("first call must succeed");
        assert_eq!(r1.text, "the answer");
        assert_eq!(count.load(Ordering::SeqCst), 1);

        let r2 = layer.call(req).expect("second call must succeed");
        assert_eq!(r2.text, "the answer");
        // Inner must NOT be called again.
        assert_eq!(count.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn different_prompts_are_separate_calls() {
        let count = Arc::new(AtomicUsize::new(0));
        let mock = CountingMock::new(Arc::clone(&count), "response");
        let layer = CacheLayer::new(Box::new(mock), test_params(), None);

        let r1 = layer
            .call(LlmRequest::from_prompt("hello".to_string()))
            .expect("first call");
        assert_eq!(r1.text, "response");

        let r2 = layer
            .call(LlmRequest::from_prompt("world".to_string()))
            .expect("second call");
        assert_eq!(r2.text, "response");

        // Different prompt → different key → two inner calls.
        assert_eq!(count.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn different_temperature_are_separate_calls() {
        let count = Arc::new(AtomicUsize::new(0));
        let mock = CountingMock::new(Arc::clone(&count), "response");

        let mut params = test_params();
        params.temperature = 0.0;
        let layer = CacheLayer::new(Box::new(mock), params, None);

        let count2 = Arc::new(AtomicUsize::new(0));
        let mock2 = CountingMock::new(Arc::clone(&count2), "response");

        let mut params2 = test_params();
        params2.temperature = 0.7;
        let layer2 = CacheLayer::new(Box::new(mock2), params2, None);

        let req = LlmRequest::from_prompt("hello".to_string());

        layer.call(req.clone()).expect("temp 0.0");
        layer2.call(req).expect("temp 0.7");

        // Different temperatures in params → different keys → two calls.
        assert_eq!(count.load(Ordering::SeqCst), 1);
        assert_eq!(count2.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn different_model_are_separate_calls() {
        let count = Arc::new(AtomicUsize::new(0));
        let mock = CountingMock::new(Arc::clone(&count), "response");

        let mut params_a = test_params();
        params_a.model = "deepseek-chat".to_string();
        let layer_a = CacheLayer::new(Box::new(mock), params_a, None);

        let count2 = Arc::new(AtomicUsize::new(0));
        let mock2 = CountingMock::new(Arc::clone(&count2), "response");

        let mut params_b = test_params();
        params_b.model = "deepseek-reasoner".to_string();
        let layer_b = CacheLayer::new(Box::new(mock2), params_b, None);

        let req = LlmRequest::from_prompt("hello".to_string());

        layer_a.call(req.clone()).expect("model A");
        layer_b.call(req).expect("model B");

        assert_eq!(count.load(Ordering::SeqCst), 1);
        assert_eq!(count2.load(Ordering::SeqCst), 1);
    }

    // ── file persistence ───────────────────────────────────────────────

    #[test]
    fn save_to_file_and_load_back() {
        let dir = tempfile::tempdir().expect("temp dir");
        let file = dir.path().join("cache.jsonl");

        let count = Arc::new(AtomicUsize::new(0));
        let mock = CountingMock::new(Arc::clone(&count), "saved response");
        let layer = CacheLayer::new(Box::new(mock), test_params(), Some(file.clone()));

        let req = LlmRequest::from_prompt("persist me".to_string());
        let response = layer.call(req).expect("call must succeed");
        assert_eq!(response.text, "saved response");
        assert_eq!(count.load(Ordering::SeqCst), 1);

        // Now create a NEW CacheLayer that loads from the same file.
        let count2 = Arc::new(AtomicUsize::new(0));
        let mock2 = CountingMock::new(Arc::clone(&count2), "should not be used");
        let layer2 = CacheLayer::new(Box::new(mock2), test_params(), Some(file));

        let req2 = LlmRequest::from_prompt("persist me".to_string());
        let response2 = layer2.call(req2).expect("cached call must succeed");
        assert_eq!(response2.text, "saved response");
        // Inner must NOT be called — hit from loaded file.
        assert_eq!(count2.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn load_from_file_hit_without_inner_call() {
        let dir = tempfile::tempdir().expect("temp dir");
        let file = dir.path().join("cache.jsonl");

        // Pre-populate the file manually.
        let params = test_params_with_model();
        let key = CacheLayer::make_key(&params, "preloaded prompt");
        let entry = CacheEntry {
            key: key.clone(),
            prompt: "preloaded prompt".to_string(),
            params: params.clone(),
            response: "preloaded answer".to_string(),
            timestamp: 1000,
        };
        let line = serde_json::to_string(&entry).expect("serialize");
        std::fs::write(&file, format!("{line}\n")).expect("write");

        let count = Arc::new(AtomicUsize::new(0));
        let mock = CountingMock::new(Arc::clone(&count), "should not be called");
        let layer = CacheLayer::new(Box::new(mock), params, Some(file));

        let req = LlmRequest::from_prompt("preloaded prompt".to_string());
        let response = layer.call(req).expect("cached call must succeed");

        assert_eq!(response.text, "preloaded answer");
        assert_eq!(count.load(Ordering::SeqCst), 0);
    }

    // ── edge cases ─────────────────────────────────────────────────────

    #[test]
    fn no_cache_file_still_caches_in_memory() {
        let count = Arc::new(AtomicUsize::new(0));
        let mock = CountingMock::new(Arc::clone(&count), "in-memory only");
        let layer = CacheLayer::new(Box::new(mock), test_params(), None);

        let req = LlmRequest::from_prompt("mem".to_string());
        layer.call(req.clone()).expect("first");
        layer.call(req).expect("second");

        // In-memory cache still works without a file.
        assert_eq!(count.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn returns_inner_error_on_cache_miss() {
        struct FailingMock;
        impl LlmCaller for FailingMock {
            fn call(&self, _request: LlmRequest) -> Result<LlmResponse, IskinError> {
                Err(IskinError::Llm("simulated failure".to_string()))
            }
        }

        let layer = CacheLayer::new(Box::new(FailingMock), test_params(), None);
        let result = layer.call(LlmRequest::from_prompt("fail".to_string()));
        match result {
            Err(IskinError::Llm(msg)) => assert!(msg.contains("simulated failure")),
            other => panic!("expected Llm error, got: {other:?}"),
        }
    }

    #[test]
    fn key_changes_when_params_change() {
        let mut params_a = test_params();
        params_a.temperature = 0.0;
        params_a.model = "m1".to_string();

        let mut params_b = test_params();
        params_b.temperature = 0.7;
        params_b.model = "m1".to_string();

        let key_a = CacheLayer::make_key(&params_a, "hello");
        let key_b = CacheLayer::make_key(&params_b, "hello");

        assert_ne!(
            key_a, key_b,
            "different temperature must produce different key"
        );
    }

    #[test]
    fn key_changes_when_prompt_changes() {
        let params = test_params_with_model();
        let key_hello = CacheLayer::make_key(&params, "hello");
        let key_world = CacheLayer::make_key(&params, "world");
        assert_ne!(key_hello, key_world);
    }

    #[test]
    fn key_is_stable_across_calls() {
        let params = test_params_with_model();
        let key1 = CacheLayer::make_key(&params, "stable prompt");
        let key2 = CacheLayer::make_key(&params, "stable prompt");
        assert_eq!(key1, key2, "same input must produce same key");
    }

    #[test]
    fn write_entry_error_does_not_panic() {
        // Pass a directory as the cache "file" — writing will fail.
        let dir = tempfile::tempdir().expect("temp dir");
        let count = Arc::new(AtomicUsize::new(0));
        let mock = CountingMock::new(Arc::clone(&count), "response");
        let layer = CacheLayer::new(
            Box::new(mock),
            test_params(),
            Some(dir.path().to_path_buf()),
        );

        // Must not panic — write failure is logged, caller succeeds.
        let result = layer.call(LlmRequest::from_prompt("ok".to_string()));
        assert!(result.is_ok());
    }
}
