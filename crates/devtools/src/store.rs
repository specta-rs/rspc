use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    sync::{Mutex, PoisonError},
};

use rspc_procedure::{CallEvent, CallObserver, CallOutcome};
use serde_json::Value;

use crate::types::{
    kind_str, DevtoolsSchema, ProcedureStats, SourceLocation, TraceEntry, TraceFilter,
};

/// Default number of recent procedure calls retained in the devtools trace ring buffer.
pub const DEFAULT_TRACE_CAPACITY: usize = 500;

const DEFAULT_REDACT_KEYS: &[&str] = &[
    "password",
    "passwd",
    "secret",
    "token",
    "access_token",
    "refresh_token",
    "api_key",
    "apikey",
    "authorization",
    "cookie",
    "set-cookie",
    "private_key",
    "client_secret",
    "credit_card",
    "ssn",
];

/// Configuration for [`crate::Devtools`].
#[derive(Clone, Debug)]
pub struct DevtoolsConfig {
    pub(crate) capacity: usize,
    pub(crate) redact_keys: Vec<String>,
}

impl Default for DevtoolsConfig {
    fn default() -> Self {
        Self {
            capacity: DEFAULT_TRACE_CAPACITY,
            redact_keys: DEFAULT_REDACT_KEYS
                .iter()
                .map(|k| (*k).to_string())
                .collect(),
        }
    }
}

impl DevtoolsConfig {
    pub fn new() -> Self {
        Self::default()
    }

    /// Maximum number of recent traces retained in memory.
    ///
    /// # Panics
    ///
    /// Panics if `capacity` is zero.
    pub fn capacity(mut self, capacity: usize) -> Self {
        assert!(
            capacity > 0,
            "devtools trace capacity must be greater than zero"
        );
        self.capacity = capacity;
        self
    }

    /// Replace the list of case-insensitive field key substrings redacted in stored trace previews.
    /// Empty strings are ignored.
    pub fn redact_keys<I, S>(mut self, keys: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.redact_keys = keys
            .into_iter()
            .map(|k| k.into().to_ascii_lowercase())
            .filter(|k| !k.is_empty())
            .collect();
        self
    }

    /// Append an additional case-insensitive key substring to redact in stored trace previews.
    /// Empty strings are ignored.
    pub fn add_redact_key(mut self, key: impl Into<String>) -> Self {
        let lower = key.into().to_ascii_lowercase();
        if !lower.is_empty() {
            self.redact_keys.push(lower);
        }
        self
    }
}

struct StatsBucket {
    kind: String,
    count: u64,
    ok_count: u64,
    domain_error_count: u64,
    failure_count: u64,
    min_ms: f64,
    max_ms: f64,
    sum_ms: f64,
    samples: VecDeque<f64>,
    last_error: Option<String>,
}

impl StatsBucket {
    fn new(kind: String, sample_cap: usize) -> Self {
        Self {
            kind,
            count: 0,
            ok_count: 0,
            domain_error_count: 0,
            failure_count: 0,
            min_ms: f64::INFINITY,
            max_ms: 0.0,
            sum_ms: 0.0,
            samples: VecDeque::with_capacity(sample_cap.min(256)),
            last_error: None,
        }
    }

    fn record(&mut self, event: &CallEvent, duration_ms: f64, sample_cap: usize) {
        self.count = self.count.saturating_add(1);
        match event.outcome {
            CallOutcome::Ok => self.ok_count = self.ok_count.saturating_add(1),
            CallOutcome::DomainError => {
                self.domain_error_count = self.domain_error_count.saturating_add(1);
            }
            _ => {
                self.failure_count = self.failure_count.saturating_add(1);
                if let Some(detail) = &event.internal_error {
                    self.last_error = Some(detail.clone());
                } else {
                    self.last_error = Some(event.outcome.as_str().to_string());
                }
            }
        }
        if duration_ms < self.min_ms {
            self.min_ms = duration_ms;
        }
        if duration_ms > self.max_ms {
            self.max_ms = duration_ms;
        }
        self.sum_ms += duration_ms;
        if self.samples.len() >= sample_cap {
            self.samples.pop_front();
        }
        self.samples.push_back(duration_ms);
    }

    fn snapshot(&self, key: &str) -> ProcedureStats {
        let mut sorted: Vec<f64> = self.samples.iter().copied().collect();
        sorted.sort_by(f64::total_cmp);
        let avg_ms = if self.count == 0 {
            0.0
        } else {
            self.sum_ms / (self.count as f64)
        };
        ProcedureStats {
            key: key.to_string(),
            kind: self.kind.clone(),
            count: self.count,
            ok_count: self.ok_count,
            domain_error_count: self.domain_error_count,
            failure_count: self.failure_count,
            min_ms: if self.min_ms.is_finite() {
                self.min_ms
            } else {
                0.0
            },
            avg_ms,
            p50_ms: percentile(&sorted, 0.50),
            p95_ms: percentile(&sorted, 0.95),
            p99_ms: percentile(&sorted, 0.99),
            max_ms: self.max_ms,
            last_error: self.last_error.clone(),
        }
    }
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((sorted.len() - 1) as f64 * p).round() as usize;
    sorted.get(idx).copied().unwrap_or(0.0)
}

struct StoreInner {
    traces: VecDeque<TraceEntry>,
    stats: BTreeMap<String, StatsBucket>,
}

/// Thread-safe, bounded ring-buffer [`CallObserver`] storing redacted traces and latency stats.
pub struct DevtoolsStore {
    config: DevtoolsConfig,
    sources: HashMap<String, SourceLocation>,
    inner: Mutex<StoreInner>,
}

impl DevtoolsStore {
    pub fn new(config: DevtoolsConfig, schema: &DevtoolsSchema) -> Self {
        let sources = schema
            .procedures
            .iter()
            .map(|p| (p.key.clone(), p.source.clone()))
            .collect();
        Self {
            inner: Mutex::new(StoreInner {
                traces: VecDeque::with_capacity(config.capacity.min(256)),
                stats: BTreeMap::new(),
            }),
            config,
            sources,
        }
    }

    pub fn config(&self) -> &DevtoolsConfig {
        &self.config
    }

    /// Return recent traces matching `filter`, ordered newest first.
    pub fn traces(&self, filter: &TraceFilter) -> Vec<TraceEntry> {
        let guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        let limit = filter.limit.unwrap_or(50);
        guard
            .traces
            .iter()
            .rev()
            .filter(|entry| {
                if let Some(id) = filter.trace_id {
                    if entry.trace_id != id {
                        return false;
                    }
                }
                if let Some(prefix) = &filter.key_prefix {
                    if !entry.key.starts_with(prefix.as_str()) {
                        return false;
                    }
                }
                if let Some(outcome) = &filter.outcome {
                    if entry.outcome != *outcome {
                        return false;
                    }
                }
                if filter.errors_only == Some(true) && entry.outcome == CallOutcome::Ok.as_str() {
                    return false;
                }
                if let Some(min_ms) = filter.min_duration_ms {
                    if entry.duration_ms < min_ms {
                        return false;
                    }
                }
                true
            })
            .take(limit)
            .cloned()
            .collect()
    }

    /// Return per-procedure rolling call counts and latency percentiles.
    pub fn stats(&self) -> Vec<ProcedureStats> {
        let guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        guard.stats.iter().map(|(k, b)| b.snapshot(k)).collect()
    }

    /// Clear all recorded traces and rolling stats.
    pub fn clear(&self) {
        let mut guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        guard.traces.clear();
        guard.stats.clear();
    }

    fn parse_and_redact(&self, raw: Option<&str>) -> Option<Value> {
        let text = raw?;
        match serde_json::from_str::<Value>(text) {
            Ok(mut val) => {
                redact_json_value(&mut val, &self.config.redact_keys);
                Some(val)
            }
            Err(_) => {
                // Truncated or non-JSON preview: if it contains any redacted key substring,
                // withhold the entire raw text so partial JSON can never leak secrets.
                let lower = text.to_ascii_lowercase();
                if self
                    .config
                    .redact_keys
                    .iter()
                    .any(|needle| lower.contains(needle))
                {
                    Some(Value::String(
                        "[REDACTED: truncated payload containing sensitive key]".to_string(),
                    ))
                } else {
                    Some(Value::String(text.to_string()))
                }
            }
        }
    }
}

impl CallObserver for DevtoolsStore {
    fn on_call(&self, event: CallEvent) {
        // Avoid polluting application traces with devtools introspection reads.
        if event.key.starts_with("~rspc.devtools.") {
            return;
        }

        let duration_ms = event.duration.as_secs_f64() * 1000.0;
        let entry = TraceEntry {
            trace_id: event.trace_id,
            key: event.key.to_string(),
            kind: kind_str(event.kind).to_string(),
            http_status: event.http_status,
            duration_ms,
            items_emitted: event.items_emitted,
            outcome: event.outcome.as_str().to_string(),
            input: self.parse_and_redact(event.input_json.as_deref()),
            output: self.parse_and_redact(event.output_json.as_deref()),
            internal_error: event.internal_error.clone(),
            source: self.sources.get(event.key.as_ref()).cloned(),
        };

        let mut guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        if guard.traces.len() >= self.config.capacity {
            guard.traces.pop_front();
        }
        guard.traces.push_back(entry);

        let bucket = guard.stats.entry(event.key.to_string()).or_insert_with(|| {
            StatsBucket::new(kind_str(event.kind).to_string(), self.config.capacity)
        });
        bucket.record(&event, duration_ms, self.config.capacity);
    }
}

pub(crate) fn redact_json_value(value: &mut Value, redact_keys: &[String]) {
    if redact_keys.is_empty() {
        return;
    }
    match value {
        Value::Object(map) => {
            for (k, v) in map.iter_mut() {
                let lower = k.to_ascii_lowercase();
                if redact_keys.iter().any(|needle| lower.contains(needle)) {
                    *v = Value::String("[REDACTED]".to_string());
                } else {
                    redact_json_value(v, redact_keys);
                }
            }
        }
        Value::Array(items) => {
            for item in items.iter_mut() {
                redact_json_value(item, redact_keys);
            }
        }
        _ => {}
    }
}
