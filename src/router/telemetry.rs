use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const MAX_RECENT_REQUESTS: usize = 50;
const MAX_SPARKLINE_POINTS: usize = 60;
const MAX_5M_BUCKETS: usize = 150;
const MAX_TTFT_SAMPLES: usize = 100;
/// Issue #19: rolling tok/s window per (model, node) — last N measured tps.
const MAX_MEASURED_SAMPLES: usize = 32;
/// Issue #19: hard cap on measured keys; past the cap the staleest last_ts is evicted.
const MAX_MEASURED_KEYS: usize = 256;
const LIVE_WINDOW: Duration = Duration::from_secs(2);
const MIN_DECODE_SECS: f64 = 0.05;
/// Issue #141: ttft below this floor is measurement noise; dividing fresh
/// prompt tokens by it would report absurd prefill tok/s.
const MIN_PREFILL_TTFT_MS: f64 = 5.0;
const MAX_JSON_ACCUM_BYTES: usize = 2 * 1024 * 1024;
/// Issue #89: slot-exhausted errors older than this window no longer count
/// toward wedged detection; the placement has likely recovered or rotated.
const WEDGED_RECENT_SECS: f64 = 300.0;

/// Issue #89: a deployment is wedged when litellm reported its concurrency
/// slots exhausted while cuttle has zero in-flight streams for that host and
/// the last such error is recent. A rate-limit error with requests genuinely
/// in flight is normal backpressure, not wedged.
pub fn is_wedged(slots_exhausted_errors: u64, inflight: u64, seconds_since_last_error: f64) -> bool {
    slots_exhausted_errors > 0
        && inflight == 0
        && (0.0..=WEDGED_RECENT_SECS).contains(&seconds_since_last_error)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StreamPhase {
    Prefill,
    Streaming,
}

impl StreamPhase {
    pub fn as_str(&self) -> &'static str {
        match self {
            StreamPhase::Prefill => "prefill",
            StreamPhase::Streaming => "streaming",
        }
    }
}

#[derive(Debug, Clone)]
pub struct ActiveStream {
    worker: Option<String>,
    pub id: u64,
    pub model: String,
    pub node: String,
    pub backend: Option<String>,
    pub lease_id: Option<u64>,
    pub tier: Option<String>,
    pub started_at: Instant,
    pub started_ts: f64,
    pub first_token_at: Option<Instant>,
    pub phase: StreamPhase,
    pub completion_tokens: u64,
    pub prompt_tokens: Option<u64>,
    pub cached_tokens: Option<u64>,
    pub recent_ticks: VecDeque<(Instant, u64)>,
    pub concurrency_at_start: u64,
}

impl ActiveStream {
    pub fn live_tps(&self, now: Instant) -> Option<f64> {
        let ft = self.first_token_at?;
        if self.completion_tokens == 0 {
            return None;
        }
        let cutoff = now.checked_sub(LIVE_WINDOW).unwrap_or(ft);
        let window_ticks: Vec<(Instant, u64)> = self
            .recent_ticks
            .iter()
            .copied()
            .filter(|(t, _)| *t >= cutoff)
            .collect();
        if window_ticks.len() >= 2 {
            let (first_t, first_c) = window_ticks[0];
            let (last_t, last_c) = *window_ticks.last().unwrap();
            let dt = last_t.duration_since(first_t).as_secs_f64();
            let dc = last_c.saturating_sub(first_c);
            if dt >= 0.05 && dc > 0 {
                return Some((dc as f64) / dt);
            }
        }
        let decode_secs = now.duration_since(ft).as_secs_f64();
        if decode_secs >= MIN_DECODE_SECS {
            Some((self.completion_tokens as f64) / decode_secs)
        } else {
            None
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecentRequest {
    pub id: u64,
    pub ts: f64,
    pub model: String,
    pub node: String,
    pub backend: Option<String>,
    pub lease_id: Option<u64>,
    pub tier: Option<String>,
    pub ttft_ms: Option<f64>,
    pub duration_ms: f64,
    pub tps: Option<f64>,
    pub completion_tokens: u64,
    pub prompt_tokens: Option<u64>,
    pub cached_tokens: Option<u64>,
    pub status: u16,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct NodeHistoricStats {
    pub requests: u64,
    pub total_completion_tokens: u64,
    pub untimed_completion_tokens: u64,
    pub total_decode_secs: f64,
    pub max_tps: f64,
    pub max_tps_ts: f64,
    pub last_tps: Option<f64>,
    pub total_prompt_tokens: u64,
    pub total_cached_tokens: u64,
    pub ttft_sum_ms: f64,
    pub ttft_count: u64,
    pub avg_ttft_ms: Option<f64>,
    pub avg_prefill_tps: Option<f64>,
    pub last_active_ts: f64,
    pub tps_history: VecDeque<f64>,
    #[serde(skip)]
    pub ttft_samples_ms: VecDeque<f64>,
}

impl NodeHistoricStats {
    pub fn avg_tps(&self) -> Option<f64> {
        let timed = self
            .total_completion_tokens
            .saturating_sub(self.untimed_completion_tokens);
        if self.total_decode_secs > 0.0 && timed > 0 {
            Some((timed as f64) / self.total_decode_secs)
        } else {
            None
        }
    }

    pub fn cache_hit_pct(&self) -> Option<f64> {
        if self.total_prompt_tokens > 0 && self.total_cached_tokens > 0 {
            Some(((self.total_cached_tokens as f64) / (self.total_prompt_tokens as f64)) * 100.0)
        } else if self.total_prompt_tokens > 0 {
            Some(0.0)
        } else {
            None
        }
    }

    pub fn record_completion(
        &mut self,
        ts: f64,
        completion_tokens: u64,
        decode_secs: Option<f64>,
        ttft_ms: Option<f64>,
        prompt_tokens: Option<u64>,
        cached_tokens: Option<u64>,
    ) -> Option<f64> {
        self.requests += 1;
        self.last_active_ts = ts;
        if let Some(p) = prompt_tokens {
            self.total_prompt_tokens += p;
        }
        if let Some(c) = cached_tokens {
            self.total_cached_tokens += c;
        }
        if let Some(ttft) = ttft_ms {
            self.ttft_sum_ms += ttft;
            self.ttft_count += 1;
            self.avg_ttft_ms = Some(self.ttft_sum_ms / (self.ttft_count as f64));
            self.ttft_samples_ms.push_back(ttft);
            while self.ttft_samples_ms.len() > MAX_TTFT_SAMPLES {
                self.ttft_samples_ms.pop_front();
            }
        }

        let mut req_tps = None;
        if completion_tokens > 0 {
            // Account for all successful work, including responses too fast
            // to give a meaningful throughput sample.
            self.total_completion_tokens += completion_tokens;
            if let Some(d_secs) = decode_secs.filter(|d| *d >= MIN_DECODE_SECS) {
                let tps = (completion_tokens as f64) / d_secs;
                self.total_decode_secs += d_secs;
                self.last_tps = Some(tps);
                req_tps = Some(tps);

                let qualify_peak =
                    completion_tokens >= 8 || (self.max_tps == 0.0 && completion_tokens >= 2);
                if qualify_peak && tps > self.max_tps {
                    self.max_tps = tps;
                    self.max_tps_ts = ts;
                }

                self.tps_history.push_back(tps);
                while self.tps_history.len() > MAX_SPARKLINE_POINTS {
                    self.tps_history.pop_front();
                }
            } else {
                self.untimed_completion_tokens += completion_tokens;
            }
        }
        req_tps
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct PersistedStats {
    pub version: u32,
    pub models: HashMap<String, HashMap<String, NodeHistoricStats>>,
    /// Issue #19: measured tok/s windows per (model, node), persisted in the
    /// same shape the /telemetry snapshot exposes.
    pub measured: Vec<MeasuredRecord>,
}

impl Default for PersistedStats {
    fn default() -> Self {
        Self {
            version: 1,
            models: HashMap::new(),
            measured: Vec::new(),
        }
    }
}

/// Issue #19: one measured tok/s window for a (model, node) placement.
/// The consumer contract for `/telemetry`'s `measured` array.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MeasuredRecord {
    pub model: String,
    pub node: String,
    pub samples: VecDeque<f64>,
    pub tps_mean: f64,
    pub tps_p50: f64,
    pub last_ts: f64,
}

impl MeasuredRecord {
    fn new(model: &str, node: &str) -> Self {
        Self {
            model: model.to_string(),
            node: node.to_string(),
            samples: VecDeque::new(),
            tps_mean: 0.0,
            tps_p50: 0.0,
            last_ts: 0.0,
        }
    }

    fn push_sample(&mut self, tps: f64) {
        self.samples.push_back(tps);
        while self.samples.len() > MAX_MEASURED_SAMPLES {
            self.samples.pop_front();
        }
        let sum: f64 = self.samples.iter().sum();
        self.tps_mean = sum / self.samples.len() as f64;
        self.tps_p50 = percentile(&self.samples.iter().copied().collect::<Vec<_>>(), 0.5)
            .unwrap_or(self.tps_mean);
    }
}

/// Issue #19: record one measured tps for a (model, node) placement, keeping
/// the list capped at MAX_MEASURED_KEYS by evicting the staleest last_ts.
fn record_measured(list: &mut Vec<MeasuredRecord>, model: &str, node: &str, ts: f64, tps: f64) {
    if let Some(rec) = list
        .iter_mut()
        .find(|r| r.model == model && r.node == node)
    {
        rec.push_sample(tps);
        rec.last_ts = ts;
        return;
    }
    if list.len() >= MAX_MEASURED_KEYS {
        if let Some(pos) = list
            .iter()
            .enumerate()
            .min_by(|a, b| a.1.last_ts.partial_cmp(&b.1.last_ts).unwrap_or(std::cmp::Ordering::Equal))
            .map(|(i, _)| i)
        {
            list.remove(pos);
        }
    }
    let mut rec = MeasuredRecord::new(model, node);
    rec.push_sample(tps);
    rec.last_ts = ts;
    list.push(rec);
}

#[derive(Debug)]
struct SlotExhaustedRecord {
    errors: u64,
    last_error: Instant,
}

#[derive(Debug, Clone)]
struct SessionTurnStat {
    last_end: Instant,
    inference_ms_ema: f64,
    wall_ms_ema: f64,
}

#[derive(Debug, Default)]
struct TelemetryInner {
    next_id: u64,
    active: Vec<ActiveStream>,
    recent: VecDeque<RecentRequest>,
    historic: PersistedStats,
    cluster_buckets: VecDeque<(u64, f64)>,
    cluster_buckets_5m: VecDeque<(u64, f64)>,
    /// Issue #89: litellm slot-exhaustion errors per (model, host) placement.
    slot_exhausted: HashMap<(String, String), SlotExhaustedRecord>,
    tps_by_concurrency: HashMap<(String, String, u64), VecDeque<f64>>,
    avg_out_tokens: HashMap<(String, String), VecDeque<u64>>,
    prefill_tps_by_placement: HashMap<(String, String), VecDeque<f64>>,
    session_turns: HashMap<String, SessionTurnStat>,
}

pub struct TelemetryStore {
    inner: Mutex<TelemetryInner>,
    stats_path: Option<PathBuf>,
}

impl TelemetryStore {
    pub fn new_default() -> Self {
        let path = resolve_stats_path();
        Self::with_stats_path(path)
    }

    pub fn with_stats_path(stats_path: Option<PathBuf>) -> Self {
        let historic = stats_path
            .as_ref()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|s| serde_json::from_str::<PersistedStats>(&s).ok())
            .unwrap_or_default();
        Self {
            inner: Mutex::new(TelemetryInner {
                next_id: 1,
                active: Vec::new(),
                recent: VecDeque::new(),
                historic,
                cluster_buckets: VecDeque::new(),
                cluster_buckets_5m: VecDeque::new(),
                slot_exhausted: HashMap::new(),
                tps_by_concurrency: HashMap::new(),
                avg_out_tokens: HashMap::new(),
                prefill_tps_by_placement: HashMap::new(),
                session_turns: HashMap::new(),
            }),
            stats_path,
        }
    }

    /// Issue #89: record one litellm slot-exhaustion rate-limit error for a
    /// model placement. Wedgedness is evaluated against live in-flight counts
    /// at snapshot time, not recorded here.
    pub fn record_slot_exhausted(&self, model: &str, node: &str) {
        let mut guard = self.inner.lock().unwrap();
        let rec = guard
            .slot_exhausted
            .entry((model.to_string(), node.to_string()))
            .or_insert_with(|| SlotExhaustedRecord {
                errors: 0,
                last_error: Instant::now(),
            });
        rec.errors = rec.errors.saturating_add(1);
        rec.last_error = Instant::now();
    }

    /// Live streams per host. Empty and unknown nodes are omitted.
    pub fn active_by_node(&self) -> HashMap<String, u64> {
        let guard = self.inner.lock().unwrap();
        let mut counts = HashMap::new();
        for st in &guard.active {
            if st.node.is_empty() || st.node == "unknown" {
                continue;
            }
            *counts.entry(st.node.clone()).or_insert(0) += 1;
        }
        counts
    }

    /// Measured average decode tok/s per `(model, node)` for the scheduler.
    pub fn measured_tps_map(&self) -> HashMap<(String, String), f64> {
        let guard = self.inner.lock().unwrap();
        let mut out = HashMap::new();
        for (model, node_map) in &guard.historic.models {
            for (node, stats) in node_map {
                if let Some(tps) = stats.avg_tps() {
                    if tps > 0.0 {
                        out.insert((model.clone(), node.clone()), tps);
                    }
                }
            }
        }
        out
    }

    pub fn measured_tps_by_concurrency(&self) -> HashMap<(String, String, u64), f64> {
        let guard = self.inner.lock().unwrap();
        guard
            .tps_by_concurrency
            .iter()
            .filter_map(|(k, v)| {
                if v.is_empty() {
                    None
                } else {
                    Some((k.clone(), v.iter().sum::<f64>() / v.len() as f64))
                }
            })
            .collect()
    }

    pub fn measured_prefill_tps(&self) -> HashMap<(String, String), f64> {
        let guard = self.inner.lock().unwrap();
        let mut out = HashMap::new();
        for (model, node_map) in &guard.historic.models {
            for (node, stats) in node_map {
                if let Some(ptps) = stats.avg_prefill_tps {
                    if ptps > 0.0 {
                        out.insert((model.clone(), node.clone()), ptps);
                    }
                }
            }
        }
        for (k, v) in &guard.prefill_tps_by_placement {
            if !v.is_empty() {
                out.insert(k.clone(), v.iter().sum::<f64>() / v.len() as f64);
            }
        }
        out
    }

    pub fn avg_output_tokens(&self) -> HashMap<(String, String), f64> {
        let guard = self.inner.lock().unwrap();
        guard
            .avg_out_tokens
            .iter()
            .filter_map(|(k, v)| {
                if v.is_empty() {
                    None
                } else {
                    Some((k.clone(), v.iter().sum::<u64>() as f64 / v.len() as f64))
                }
            })
            .collect()
    }

    pub fn observed_duty_cycle(&self) -> f64 {
        let guard = self.inner.lock().unwrap();
        let samples: Vec<f64> = guard
            .session_turns
            .values()
            .filter(|s| s.wall_ms_ema > 0.0)
            .map(|s| (s.inference_ms_ema / s.wall_ms_ema).clamp(0.20, 0.98))
            .collect();
        if samples.len() < 4 {
            return 0.60;
        }
        let avg = samples.iter().sum::<f64>() / samples.len() as f64;
        avg.clamp(0.35, 0.95)
    }

    pub fn record_session_turn(&self, session_key: &str, inference_ms: f64) {
        let now = Instant::now();
        let mut guard = self.inner.lock().unwrap();
        if let Some(st) = guard.session_turns.get_mut(session_key) {
            let wall_ms = now.duration_since(st.last_end).as_secs_f64() * 1000.0 + inference_ms;
            st.inference_ms_ema = 0.7 * st.inference_ms_ema + 0.3 * inference_ms.max(1.0);
            st.wall_ms_ema = 0.7 * st.wall_ms_ema + 0.3 * wall_ms.max(inference_ms).max(1.0);
            st.last_end = now;
        } else {
            if guard.session_turns.len() >= 256 {
                if let Some(oldest) = guard
                    .session_turns
                    .iter()
                    .min_by_key(|(_, v)| v.last_end)
                    .map(|(k, _)| k.clone())
                {
                    guard.session_turns.remove(&oldest);
                }
            }
            guard.session_turns.insert(
                session_key.to_string(),
                SessionTurnStat {
                    last_end: now,
                    inference_ms_ema: inference_ms.max(1.0),
                    wall_ms_ema: (inference_ms / 0.60).max(1.0),
                },
            );
        }
    }

    /// Currently wedged `(model, node)` pairs.
    pub fn wedged_set(&self) -> std::collections::HashSet<(String, String)> {
        let guard = self.inner.lock().unwrap();
        let mut inflight: HashMap<&str, u64> = HashMap::new();
        for st in &guard.active {
            if !st.node.is_empty() && st.node != "unknown" {
                *inflight.entry(st.node.as_str()).or_insert(0) += 1;
            }
        }
        guard
            .slot_exhausted
            .iter()
            .filter_map(|((model, node), rec)| {
                let secs = rec.last_error.elapsed().as_secs_f64();
                let busy = inflight.get(node.as_str()).copied().unwrap_or(0);
                is_wedged(rec.errors, busy, secs).then(|| (model.clone(), node.clone()))
            })
            .collect()
    }

    pub fn begin_stream(
        self: &Arc<Self>,
        model: impl Into<String>,
        node: impl Into<String>,
        tier: Option<String>,
    ) -> StreamTracker {
        self.begin_worker_stream(model, node, tier, None, None)
    }

    pub(super) fn begin_worker_stream(
        self: &Arc<Self>,
        model: impl Into<String>,
        node: impl Into<String>,
        tier: Option<String>,
        worker: Option<String>,
        placement: Option<(&str, u64)>,
    ) -> StreamTracker {
        let now = Instant::now();
        let ts = now_ts();
        let model_s = model.into();
        let node_s = node.into();
        let mut guard = self.inner.lock().unwrap();
        let concurrency_at_start = guard
            .active
            .iter()
            .filter(|s| s.model == model_s && s.node == node_s)
            .count() as u64;
        let id = guard.next_id;
        guard.next_id += 1;
        guard.active.push(ActiveStream {
            worker,
            id,
            model: model_s,
            node: node_s,
            backend: placement.map(|(backend, _)| backend.to_owned()),
            lease_id: placement.map(|(_, id)| id),
            tier,
            started_at: now,
            started_ts: ts,
            first_token_at: None,
            phase: StreamPhase::Prefill,
            completion_tokens: 0,
            prompt_tokens: None,
            cached_tokens: None,
            recent_ticks: VecDeque::new(),
            concurrency_at_start,
        });
        StreamTracker {
            id,
            store: Arc::clone(self),
            line_buf: Vec::new(),
            json_buf: Vec::new(),
            is_sse: None,
            upstream_status: 200,
            saw_done: false,
            saw_output: false,
            structured: false,
            failed: false,
            finished: false,
            started_at: now,
            session_key: None,
        }
    }

    fn record_bucket(buckets: &mut VecDeque<(u64, f64)>, sec: u64, tps: f64) {
        if let Some((last_sec, last_val)) = buckets.back_mut() {
            if *last_sec == sec {
                if tps > *last_val {
                    *last_val = tps;
                }
                return;
            }
        }
        buckets.push_back((sec, tps));
        let min_sec = sec.saturating_sub(MAX_SPARKLINE_POINTS as u64 + 5);
        while buckets.front().is_some_and(|(s, _)| *s < min_sec) {
            buckets.pop_front();
        }
    }

    fn record_bucket_5m(buckets: &mut VecDeque<(u64, f64)>, sec: u64, tps: f64) {
        let slot = sec / 2;
        if let Some((last_slot, last_val)) = buckets.back_mut() {
            if *last_slot == slot {
                if tps > *last_val {
                    *last_val = tps;
                }
                return;
            }
        }
        buckets.push_back((slot, tps));
        let min_slot = slot.saturating_sub(MAX_5M_BUCKETS as u64 + 5);
        while buckets.front().is_some_and(|(s, _)| *s < min_slot) {
            buckets.pop_front();
        }
    }

    fn update_stream(&self, id: u64, delta_tokens: u64, usage: Option<UsageCounts>) {
        let now = Instant::now();
        let now_s = now_unix_sec();
        let mut guard = self.inner.lock().unwrap();
        if let Some(st) = guard.active.iter_mut().find(|s| s.id == id) {
            if delta_tokens > 0 {
                if st.first_token_at.is_none() {
                    st.first_token_at = Some(now);
                    st.phase = StreamPhase::Streaming;
                }
                st.completion_tokens += delta_tokens;
                st.recent_ticks.push_back((now, st.completion_tokens));
                let cutoff = now.checked_sub(LIVE_WINDOW).unwrap_or(st.started_at);
                while st.recent_ticks.front().is_some_and(|(t, _)| *t < cutoff) {
                    if st.recent_ticks.len() <= 2 {
                        break;
                    }
                    st.recent_ticks.pop_front();
                }
            }
            if let Some(u) = usage {
                if let Some(c) = u.completion_tokens {
                    st.completion_tokens = c;
                }
                if let Some(p) = u.prompt_tokens {
                    st.prompt_tokens = Some(p);
                }
                if let Some(cached) = u.cached_tokens {
                    st.cached_tokens = Some(cached);
                }
            }
        }
        let cluster_tps: f64 = guard
            .active
            .iter()
            .filter_map(|s| s.live_tps(now))
            .sum();
        if cluster_tps > 0.0 {
            Self::record_bucket(&mut guard.cluster_buckets, now_s, cluster_tps);
            Self::record_bucket_5m(&mut guard.cluster_buckets_5m, now_s, cluster_tps);
        }
    }

    fn finish_stream(&self, id: u64, status: u16) {
        let now = Instant::now();
        let ts = now_ts();
        let now_s = now_unix_sec();
        let persisted_snapshot: Option<String>;
        {
            let mut guard = self.inner.lock().unwrap();
            let Some(pos) = guard.active.iter().position(|s| s.id == id) else {
                return;
            };
            let st = guard.active.remove(pos);
            let duration_ms = now.duration_since(st.started_at).as_secs_f64() * 1000.0;
            let ttft_ms = st
                .first_token_at
                .map(|ft| ft.duration_since(st.started_at).as_secs_f64() * 1000.0);
            let decode_secs = match st.first_token_at {
                Some(ft) => Some(now.duration_since(ft).as_secs_f64()),
                None if st.completion_tokens > 0 => Some(now.duration_since(st.started_at).as_secs_f64()),
                None => None,
            };

            let req_tps = if status < 400 {
                let model_map = guard.historic.models.entry(st.model.clone()).or_default();
                let node_stats = model_map.entry(st.node.clone()).or_default();
                node_stats.record_completion(
                    ts,
                    st.completion_tokens,
                    decode_secs,
                    ttft_ms,
                    st.prompt_tokens,
                    st.cached_tokens,
                )
            } else {
                None
            };

            if let Some(tps) = req_tps {
                Self::record_bucket(&mut guard.cluster_buckets, now_s, tps);
                Self::record_bucket_5m(&mut guard.cluster_buckets_5m, now_s, tps);
                // Issue #19: measured tok/s window per (model, node); the
                // persisted historic snapshot below carries it to disk.
                record_measured(&mut guard.historic.measured, &st.model, &st.node, ts, tps);
                let bucket_k = st.concurrency_at_start.min(16);
                let tps_q = guard
                    .tps_by_concurrency
                    .entry((st.model.clone(), st.node.clone(), bucket_k))
                    .or_default();
                tps_q.push_back(tps);
                while tps_q.len() > 16 {
                    tps_q.pop_front();
                }
            }
            if status < 400 && st.completion_tokens > 0 {
                let out_q = guard
                    .avg_out_tokens
                    .entry((st.model.clone(), st.node.clone()))
                    .or_default();
                out_q.push_back(st.completion_tokens);
                while out_q.len() > 32 {
                    out_q.pop_front();
                }
            }
            if status < 400
                && st
                    .prompt_tokens
                    .unwrap_or(0)
                    .saturating_sub(st.cached_tokens.unwrap_or(0))
                    >= 1500
            {
                if let Some(ptps) = prefill_tps(st.prompt_tokens, st.cached_tokens, ttft_ms) {
                    let avg_ptps = {
                        let pf_q = guard
                            .prefill_tps_by_placement
                            .entry((st.model.clone(), st.node.clone()))
                            .or_default();
                        pf_q.push_back(ptps);
                        while pf_q.len() > 16 {
                            pf_q.pop_front();
                        }
                        pf_q.iter().sum::<f64>() / pf_q.len() as f64
                    };
                    if let Some(node_stats) = guard
                        .historic
                        .models
                        .get_mut(&st.model)
                        .and_then(|m| m.get_mut(&st.node))
                    {
                        node_stats.avg_prefill_tps = Some(avg_ptps);
                    }
                }
            }

            guard.recent.push_front(RecentRequest {
                id: st.id,
                ts,
                model: st.model,
                node: st.node,
                backend: st.backend,
                lease_id: st.lease_id,
                tier: st.tier,
                ttft_ms: ttft_ms.map(round1),
                duration_ms: round1(duration_ms),
                tps: req_tps.map(round1),
                completion_tokens: st.completion_tokens,
                prompt_tokens: st.prompt_tokens,
                cached_tokens: st.cached_tokens,
                status,
            });
            while guard.recent.len() > MAX_RECENT_REQUESTS {
                guard.recent.pop_back();
            }

            persisted_snapshot = self
                .stats_path
                .as_ref()
                .and_then(|_| serde_json::to_string_pretty(&guard.historic).ok());
        }

        if let (Some(path), Some(json_str)) = (&self.stats_path, persisted_snapshot) {
            let _ = write_atomic(path, json_str.as_bytes());
        }
    }

    pub fn snapshot(&self) -> Value {
        let now = Instant::now();
        let now_s = now_unix_sec();
        let ts = now_ts();
        let mut guard = self.inner.lock().unwrap();

        let mut active_streams = Vec::with_capacity(guard.active.len());
        let mut per_model_live: HashMap<String, (u64, f64, Option<StreamPhase>)> = HashMap::new();
        let mut cluster_live_tps = 0.0_f64;

        for st in &guard.active {
            let live_tps = st.live_tps(now);
            let tps_val = live_tps.unwrap_or(0.0);
            cluster_live_tps += tps_val;
            let entry = per_model_live
                .entry(st.model.clone())
                .or_insert((0, 0.0, None));
            entry.0 += 1;
            entry.1 += tps_val;
            entry.2 = Some(match entry.2 {
                Some(StreamPhase::Streaming) => StreamPhase::Streaming,
                _ => st.phase,
            });

            active_streams.push(json!({
                "worker": st.worker,
                "id": st.id,
                "model": st.model,
                "node": st.node,
                "backend": st.backend,
                "lease_id": st.lease_id,
                "tier": st.tier,
                "phase": st.phase.as_str(),
                "elapsed_ms": round1(now.duration_since(st.started_at).as_secs_f64() * 1000.0),
                "ttft_ms": st.first_token_at.map(|ft| round1(ft.duration_since(st.started_at).as_secs_f64() * 1000.0)),
                "live_tps": live_tps.map(round1),
                "completion_tokens": st.completion_tokens,
                "prompt_tokens": st.prompt_tokens,
                "cached_tokens": st.cached_tokens,
            }));
        }

        if cluster_live_tps > 0.0 {
            Self::record_bucket(&mut guard.cluster_buckets, now_s, cluster_live_tps);
            Self::record_bucket_5m(&mut guard.cluster_buckets_5m, now_s, cluster_live_tps);
        }

        let start_sec = now_s.saturating_sub((MAX_SPARKLINE_POINTS as u64).saturating_sub(1));
        let cluster_tps_history: Vec<u64> = (start_sec..=now_s)
            .map(|sec| {
                guard
                    .cluster_buckets
                    .iter()
                    .find(|(s, _)| *s == sec)
                    .map(|(_, v)| v.round() as u64)
                    .unwrap_or(0)
            })
            .collect();

        let now_slot = now_s / 2;
        let start_slot = now_slot.saturating_sub((MAX_5M_BUCKETS as u64).saturating_sub(1));
        let mut cluster_5m_min: Option<f64> = None;
        let mut cluster_5m_max: Option<f64> = None;
        let cluster_tps_history_5m: Vec<u64> = (start_slot..=now_slot)
            .map(|slot| {
                if let Some((_, v)) = guard.cluster_buckets_5m.iter().find(|(s, _)| *s == slot) {
                    if *v > 0.0 {
                        cluster_5m_min = Some(match cluster_5m_min {
                            Some(cur) => cur.min(*v),
                            None => *v,
                        });
                        cluster_5m_max = Some(match cluster_5m_max {
                            Some(cur) => cur.max(*v),
                            None => *v,
                        });
                    }
                    v.round() as u64
                } else {
                    0
                }
            })
            .collect();

        let prefill_samples: Vec<f64> = guard
            .recent
            .iter()
            .filter_map(|r| prefill_tps(r.prompt_tokens, r.cached_tokens, r.ttft_ms))
            .collect();
        let cluster_avg_prefill_tps = if prefill_samples.is_empty() {
            None
        } else {
            let sum: f64 = prefill_samples.iter().sum();
            Some(round1(sum / (prefill_samples.len() as f64)))
        };

        let historic_tokens: u64 = guard
            .historic
            .models
            .values()
            .flat_map(|m| m.values())
            .map(|ns| ns.total_completion_tokens)
            .sum();
        let active_tokens: u64 = guard.active.iter().map(|s| s.completion_tokens).sum();
        // Issue #141: only tokens from finished streams were actually served.
        // In-flight tokens of a stalled stream must not inflate the served
        // total, so they are reported separately as an explicit inflight
        // metric instead of being folded into total_tokens_served.
        let total_tokens_served = historic_tokens;

        let recent_requests: Vec<Value> = guard
            .recent
            .iter()
            .take(30)
            .map(|r| {
                let cache_hit_pct = match (r.prompt_tokens, r.cached_tokens) {
                    (Some(p), Some(c)) if p > 0 => Some(round1((c as f64 / p as f64) * 100.0)),
                    _ => None,
                };
                json!({
                    "id": r.id,
                    "ts": r.ts,
                    "model": r.model,
                    "node": r.node,
                    "backend": r.backend,
                    "lease_id": r.lease_id,
                    "tier": r.tier,
                    "ttft_ms": r.ttft_ms,
                    "duration_ms": r.duration_ms,
                    "tps": r.tps,
                    "completion_tokens": r.completion_tokens,
                    "prompt_tokens": r.prompt_tokens,
                    "cached_tokens": r.cached_tokens,
                    "cache_hit_pct": cache_hit_pct,
                    "status": r.status,
                })
            })
            .collect();

        let mut all_model_names: Vec<String> = guard.historic.models.keys().cloned().collect();
        for name in per_model_live.keys() {
            if !all_model_names.contains(name) {
                all_model_names.push(name.clone());
            }
        }
        all_model_names.sort();

        let mut models_out = Map::new();
        for name in all_model_names {
            let live_entry = per_model_live.get(&name).cloned();
            let node_map = guard.historic.models.get(&name);

            let mut total_reqs = 0_u64;
            let mut total_comp_tokens = 0_u64;
            let mut timed_tokens = 0_u64;
            let mut total_decode_secs = 0.0_f64;
            let mut total_prompt_tokens = 0_u64;
            let mut total_cached_tokens = 0_u64;
            let mut global_max_tps = 0.0_f64;
            let mut max_tps_node: Option<String> = None;
            let mut ttft_samples: Vec<f64> = Vec::new();
            let mut ttft_sum = 0.0_f64;
            let mut ttft_cnt = 0_u64;
            let mut history: Vec<u64> = Vec::new();
            let mut nodes_out = Map::new();

            if let Some(nmap) = node_map {
                let mut node_keys: Vec<&String> = nmap.keys().collect();
                node_keys.sort();
                for nkey in node_keys {
                    let ns = &nmap[nkey];
                    total_reqs += ns.requests;
                    total_comp_tokens += ns.total_completion_tokens;
                    timed_tokens += ns
                        .total_completion_tokens
                        .saturating_sub(ns.untimed_completion_tokens);
                    total_decode_secs += ns.total_decode_secs;
                    total_prompt_tokens += ns.total_prompt_tokens;
                    total_cached_tokens += ns.total_cached_tokens;
                    ttft_sum += ns.ttft_sum_ms;
                    ttft_cnt += ns.ttft_count;
                    ttft_samples.extend(ns.ttft_samples_ms.iter().copied());
                    if ns.max_tps > global_max_tps {
                        global_max_tps = ns.max_tps;
                        max_tps_node = Some(nkey.clone());
                    }
                    if history.is_empty() {
                        history = ns.tps_history.iter().map(|v| v.round() as u64).collect();
                    } else {
                        for v in &ns.tps_history {
                            history.push(v.round() as u64);
                        }
                    }

                    let node_p50 = percentile(&ns.ttft_samples_ms.iter().copied().collect::<Vec<_>>(), 0.5)
                        .or(ns.avg_ttft_ms);
                    nodes_out.insert(
                        nkey.clone(),
                        json!({
                            "requests": ns.requests,
                            "avg_tps": ns.avg_tps().map(round1),
                            "max_tps": if ns.max_tps > 0.0 { Some(round1(ns.max_tps)) } else { None },
                            "max_tps_ts": ns.max_tps_ts,
                            "last_tps": ns.last_tps.map(round1),
                            "ttft_p50_ms": node_p50.map(round1),
                            "completion_tokens": ns.total_completion_tokens,
                            "cache_hit_pct": ns.cache_hit_pct().map(round1),
                        }),
                    );
                }
            }

            if let Some((_, tps, _)) = live_entry {
                if tps > 0.0 {
                    history.push(tps.round() as u64);
                }
            }
            if history.len() > MAX_SPARKLINE_POINTS {
                history = history.split_off(history.len() - MAX_SPARKLINE_POINTS);
            }

            let avg_tps = if total_decode_secs > 0.0 && timed_tokens > 0 {
                Some(round1(timed_tokens as f64 / total_decode_secs))
            } else {
                None
            };
            let cache_hit_pct = if total_prompt_tokens > 0 {
                Some(round1(
                    (total_cached_tokens as f64 / total_prompt_tokens as f64) * 100.0,
                ))
            } else {
                None
            };
            let fallback_avg_ttft = if ttft_cnt > 0 {
                Some(ttft_sum / ttft_cnt as f64)
            } else {
                None
            };
            let ttft_p50_ms = percentile(&ttft_samples, 0.50).or(fallback_avg_ttft).map(round1);
            let ttft_p95_ms = percentile(&ttft_samples, 0.95).or(fallback_avg_ttft).map(round1);

            models_out.insert(
                name,
                json!({
                    "active_streams": live_entry.as_ref().map(|e| e.0).unwrap_or(0),
                    "live_tps": live_entry.as_ref().and_then(|e| if e.1 > 0.0 { Some(round1(e.1)) } else { None }),
                    "phase": live_entry.as_ref().and_then(|e| e.2.map(|p| p.as_str())),
                    "avg_tps": avg_tps,
                    "max_tps": if global_max_tps > 0.0 { Some(round1(global_max_tps)) } else { None },
                    "max_tps_node": max_tps_node,
                    "ttft_p50_ms": ttft_p50_ms,
                    "ttft_p95_ms": ttft_p95_ms,
                    "requests": total_reqs,
                    "completion_tokens": total_comp_tokens,
                    "prompt_tokens": total_prompt_tokens,
                    "cached_tokens": total_cached_tokens,
                    "cache_hit_pct": cache_hit_pct,
                    "tps_history": history,
                    "nodes": Value::Object(nodes_out),
                }),
            );
        }

        let wedged = Self::wedged_entries(&guard);

        // Issue #19: measured tok/s windows, sorted for deterministic output.
        let mut measured_out: Vec<Value> = guard
            .historic
            .measured
            .iter()
            .map(|r| {
                json!({
                    "model": r.model,
                    "node": r.node,
                    "samples": r.samples,
                    "tps_mean": round1(r.tps_mean),
                    "tps_p50": round1(r.tps_p50),
                    "last_ts": r.last_ts,
                })
            })
            .collect();
        measured_out.sort_by(|a, b| {
            (a["model"].as_str(), a["node"].as_str())
                .cmp(&(b["model"].as_str(), b["node"].as_str()))
        });

        json!({
            "ts": ts,
            "active_count": guard.active.len(),
            "cluster_live_tps": round1(cluster_live_tps),
            "cluster_tps_history": cluster_tps_history,
            "cluster_tps_history_5m": cluster_tps_history_5m,
            "cluster_5m_min_tps": cluster_5m_min.map(round1),
            "cluster_5m_max_tps": cluster_5m_max.map(round1),
            "cluster_avg_prefill_tps": cluster_avg_prefill_tps,
            "total_tokens_served": total_tokens_served,
            "inflight_tokens": active_tokens,
            "active_streams": active_streams,
            "recent_requests": recent_requests,
            "models": Value::Object(models_out),
            "wedged": Value::Array(wedged),
            "measured": Value::Array(measured_out),
        })
    }

    /// Issue #89: placements whose slots litellm reports exhausted while the
    /// store shows zero in-flight streams for that host, error still recent.
    fn wedged_entries(inner: &TelemetryInner) -> Vec<Value> {
        let mut inflight: HashMap<&str, u64> = HashMap::new();
        for st in &inner.active {
            if st.node.is_empty() || st.node == "unknown" {
                continue;
            }
            *inflight.entry(st.node.as_str()).or_insert(0) += 1;
        }
        let mut out: Vec<Value> = inner
            .slot_exhausted
            .iter()
            .filter_map(|((model, node), rec)| {
                let secs = rec.last_error.elapsed().as_secs_f64();
                let busy = inflight.get(node.as_str()).copied().unwrap_or(0);
                if !is_wedged(rec.errors, busy, secs) {
                    return None;
                }
                let deployment = if node.is_empty() || node == "unknown" {
                    model.clone()
                } else {
                    format!("{model}@{node}")
                };
                Some(json!({
                    "model": model,
                    "host": node,
                    "deployment": deployment,
                    "slots_exhausted_errors": rec.errors,
                    "seconds_since_last_error": round1(secs),
                }))
            })
            .collect();
        out.sort_by(|a, b| {
            let da = a["deployment"].as_str().unwrap_or("");
            let db = b["deployment"].as_str().unwrap_or("");
            da.cmp(db)
        });
        out
    }
}

#[derive(Debug, Default, Clone, Copy)]
struct UsageCounts {
    completion_tokens: Option<u64>,
    prompt_tokens: Option<u64>,
    cached_tokens: Option<u64>,
}

pub struct StreamTracker {
    id: u64,
    store: Arc<TelemetryStore>,
    line_buf: Vec<u8>,
    json_buf: Vec<u8>,
    is_sse: Option<bool>,
    upstream_status: u16,
    saw_done: bool,
    saw_output: bool,
    structured: bool,
    failed: bool,
    finished: bool,
    started_at: Instant,
    session_key: Option<String>,
}

impl StreamTracker {
    pub fn set_sse(&mut self, sse: bool) {
        self.is_sse = Some(sse);
    }

    pub fn set_session_key(&mut self, session_key: Option<String>) {
        self.session_key = session_key;
    }

    pub fn set_upstream_status(&mut self, status: u16) {
        self.upstream_status = status;
    }

    pub fn saw_done(&self) -> bool {
        self.saw_done
    }

    pub(crate) fn saw_output(&self) -> bool {
        self.saw_output
    }

    pub(crate) fn interrupted(&mut self) -> bool {
        self.flush_line();
        self.failed || (!self.saw_done && (self.structured || !self.saw_output))
    }

    pub fn on_chunk(&mut self, chunk: &[u8]) {
        if self.finished || chunk.is_empty() {
            return;
        }
        let sse = self.is_sse.unwrap_or_else(|| {
            chunk.starts_with(b"data:") || chunk.windows(6).any(|w| w == b"\ndata:")
        });
        if sse {
            self.on_sse_chunk(chunk);
        } else if self.json_buf.len() < MAX_JSON_ACCUM_BYTES {
            let take = chunk.len().min(MAX_JSON_ACCUM_BYTES - self.json_buf.len());
            self.json_buf.extend_from_slice(&chunk[..take]);
        }
    }

    pub fn on_sse_chunk(&mut self, bytes: &[u8]) {
        self.line_buf.extend_from_slice(bytes);
        while let Some(pos) = self.line_buf.iter().position(|b| *b == b'\n') {
            let mut line: Vec<u8> = self.line_buf.drain(..=pos).collect();
            if line.ends_with(b"\n") {
                line.pop();
            }
            if line.ends_with(b"\r") {
                line.pop();
            }
            if let Ok(s) = std::str::from_utf8(&line) {
                self.process_sse_line(s);
            }
        }
    }

    fn process_sse_line(&mut self, line: &str) {
        let trimmed = line.trim();
        let Some(payload) = trimmed.strip_prefix("data:") else {
            return;
        };
        let payload = payload.trim();
        if payload == "[DONE]" {
            self.saw_done = true;
            return;
        }
        if payload.is_empty() {
            return;
        }
        let Ok(val) = serde_json::from_str::<Value>(payload) else {
            return;
        };
        self.structured |= val.is_object();
        let event = val["type"].as_str().unwrap_or("");
        self.saw_done |= matches!(event, "message_stop" | "response.completed");
        self.failed |= !val["error"].is_null()
            || matches!(event, "error" | "response.failed" | "response.incomplete");
        let mut delta_tokens = 0_u64;
        if val.as_str().is_some_and(|v| !v.is_empty())
            || val["delta"].as_str().is_some_and(|v| !v.is_empty())
            || ["text", "thinking", "partial_json"]
                .iter()
                .any(|k| val["delta"][*k].as_str().is_some_and(|v| !v.is_empty()))
        {
            delta_tokens = 1;
        }
        if let Some(choice) = val.get("choices").and_then(|c| c.get(0)) {
            if let Some(delta) = choice.get("delta") {
                let text_chars = delta
                    .get("content")
                    .and_then(|v| v.as_str())
                    .map(|s| s.chars().count())
                    .unwrap_or(0)
                    + delta
                        .get("reasoning_content")
                        .and_then(|v| v.as_str())
                        .map(|s| s.chars().count())
                        .unwrap_or(0)
                    + delta
                        .get("reasoning")
                        .and_then(|v| v.as_str())
                        .map(|s| s.chars().count())
                        .unwrap_or(0);
                if text_chars > 0 {
                    delta_tokens = if text_chars <= 8 {
                        1
                    } else {
                        (text_chars as u64).div_ceil(4)
                    };
                } else if delta
                    .get("tool_calls")
                    .and_then(|t| t.as_array())
                    .is_some_and(|a| !a.is_empty())
                {
                    delta_tokens = 1;
                }
            }
        }
        let usage = extract_usage(&val);
        self.saw_output |= delta_tokens > 0
            || usage
                .as_ref()
                .and_then(|u| u.completion_tokens)
                .is_some_and(|n| n > 0);
        if delta_tokens > 0 || usage.is_some() {
            self.store.update_stream(self.id, delta_tokens, usage);
        }
    }

    pub fn on_json_response(&mut self, bytes: &[u8]) {
        let Ok(val) = serde_json::from_slice::<Value>(bytes) else {
            return;
        };
        self.on_json_value(&val);
    }

    pub(crate) fn on_json_value(&mut self, val: &Value) {
        if let Some(usage) = extract_usage(val) {
            self.store.update_stream(self.id, 0, Some(usage));
        }
    }

    pub fn finish(mut self, status: u16) {
        self.finalize(status);
    }

    fn flush_line(&mut self) {
        if !self.line_buf.is_empty() {
            let rem = std::mem::take(&mut self.line_buf);
            if let Ok(s) = std::str::from_utf8(&rem) {
                self.process_sse_line(s);
            }
        }
    }

    fn finalize(&mut self, status: u16) {
        if self.finished {
            return;
        }
        self.finished = true;
        self.flush_line();
        if !self.json_buf.is_empty() {
            let buf = std::mem::take(&mut self.json_buf);
            self.on_json_response(&buf);
        }
        self.store.finish_stream(self.id, status);
        if status < 400 {
            if let Some(sk) = self.session_key.as_deref() {
                let elapsed_ms = self.started_at.elapsed().as_secs_f64() * 1000.0;
                self.store.record_session_turn(sk, elapsed_ms);
            }
        }
    }
}

impl Drop for StreamTracker {
    fn drop(&mut self) {
        if !self.finished {
            let st = if self.saw_done { self.upstream_status } else { 499 };
            self.finalize(st);
        }
    }
}

fn extract_usage(val: &Value) -> Option<UsageCounts> {
    let usage = val
        .get("usage")
        .or_else(|| val.pointer("/response/usage"))
        .or_else(|| val.pointer("/message/usage"))?
        .as_object()?;
    let completion_tokens = usage
        .get("completion_tokens")
        .or_else(|| usage.get("output_tokens"))
        .and_then(Value::as_u64);
    let prompt_tokens = usage
        .get("prompt_tokens")
        .or_else(|| usage.get("input_tokens"))
        .and_then(Value::as_u64);
    let cached_tokens = usage
        .get("prompt_tokens_details")
        .and_then(|d| d.get("cached_tokens"))
        .and_then(|v| v.as_u64())
        .or_else(|| usage.get("cached_tokens").and_then(|v| v.as_u64()));
    Some(UsageCounts {
        completion_tokens,
        prompt_tokens,
        cached_tokens,
    })
}

pub fn load_persisted_stats() -> Option<PersistedStats> {
    let path = resolve_stats_path()?;
    let text = std::fs::read_to_string(path).ok()?;
    serde_json::from_str::<PersistedStats>(&text).ok()
}

fn resolve_stats_path() -> Option<PathBuf> {
    if let Ok(v) = std::env::var("CUTTLE_STATS_PATH") {
        let trimmed = v.trim();
        if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("none") {
            return None;
        }
        return Some(PathBuf::from(trimmed));
    }
    dirs::home_dir().map(|h| h.join(".cuttle").join("stats.json"))
}

pub fn write_atomic(path: &PathBuf, data: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    // Issue #81: a unique tmp name per call — pid + nanos + a per-process
    // counter. The old fixed `with_extension("json.tmp")` made two concurrent
    // flushers share one tmp path, so one could rename a file the other was
    // still filling (torn stats) or rename a tmp already consumed (ENOENT).
    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let stem = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "cuttle".to_string());
    let tmp = path
        .parent()
        .unwrap_or(Path::new("."))
        .join(format!(".{stem}.tmp.{}.{}.{}", std::process::id(), nanos, seq));
    std::fs::write(&tmp, data)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// Issue #81: size cap for append-only cuttle logs (child logs, decision
/// log). Override with CUTTLE_LOG_CAP_MB; default 50 MB.
pub fn log_cap_bytes() -> u64 {
    const DEFAULT_MB: u64 = 50;
    std::env::var("CUTTLE_LOG_CAP_MB")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|mb| *mb > 0)
        .map(|mb| mb.saturating_mul(1024 * 1024))
        .unwrap_or(DEFAULT_MB * 1024 * 1024)
}

/// Issue #81: size-capped rotation for append-only logs opened fresh per
/// write (the decision log written by `Router::log_decision_with_reason`).
/// Over `cap_bytes`, `path` is renamed to `{path}.1`, replacing any previous
/// generation — retention is the live file plus one rotated generation, so
/// at most 2×cap bytes. Rename keeps whole JSON lines (unlike in-place
/// truncation) and is safe here because no long-lived fd outlives a write.
/// Returns true when a rotation happened; a file already renamed by a
/// concurrent rotator (NotFound) reports false, not an error.
pub fn rotate_log_if_over_cap(path: &Path, cap_bytes: u64) -> std::io::Result<bool> {
    let len = match std::fs::metadata(path) {
        Ok(m) => m.len(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    if len <= cap_bytes {
        return Ok(false);
    }
    let Some(stem) = path.file_name() else {
        return Ok(false);
    };
    let rotated = path.with_file_name(format!("{}.1", stem.to_string_lossy()));
    match std::fs::rename(path, &rotated) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

fn now_ts() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn now_unix_sec() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn round1(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}

/// Prefill throughput from the tokens actually processed, excluding KV cache hits.
/// A prompt re-sent with most of its context cached must not report absurd tok/s.
/// Issue #141: the denominator is guarded twice — ttft below MIN_PREFILL_TTFT_MS
/// is too noisy to divide by, and a non-positive fresh-token count yields no
/// sample at all rather than a divide-by-tiny-number spike.
pub fn prefill_tps(prompt: Option<u64>, cached: Option<u64>, ttft_ms: Option<f64>) -> Option<f64> {
    match (prompt, ttft_ms) {
        (Some(p), Some(ttft)) if p > 0 && ttft >= MIN_PREFILL_TTFT_MS => {
            let fresh = p.saturating_sub(cached.unwrap_or(0));
            (fresh > 0).then(|| fresh as f64 / (ttft / 1000.0))
        }
        _ => None,
    }
}

fn percentile(samples: &[f64], p: f64) -> Option<f64> {
    if samples.is_empty() {
        return None;
    }
    let mut sorted = samples.to_vec();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let idx = ((sorted.len() as f64 - 1.0) * p.clamp(0.0, 1.0)).round() as usize;
    sorted.get(idx).copied()
}

#[cfg(test)]
mod tests {
    use super::{log_cap_bytes, record_measured, rotate_log_if_over_cap, write_atomic, TelemetryStore};
    use std::sync::{Arc, Barrier};

    /// Issue #81: concurrent flushers must never share a tmp path. N writers
    /// race on one target; every write must succeed and the final file must
    /// be byte-exact one writer's payload — never torn.
    #[test]
    fn write_atomic_concurrent_writers_never_torn() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("stats.json");
        let writers = 32;
        let payloads: Vec<Vec<u8>> = (0..writers)
            .map(|i| {
                let mut v = format!("{{\"writer\":{i}}}").into_bytes();
                v.resize(8 * 1024, b'x');
                v
            })
            .collect();
        let barrier = Arc::new(Barrier::new(writers));
        let handles: Vec<_> = payloads
            .iter()
            .map(|payload| {
                let path = path.clone();
                let payload = payload.clone();
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    barrier.wait();
                    write_atomic(&path, &payload)
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap().unwrap();
        }
        let final_bytes = std::fs::read(&path).unwrap();
        assert!(
            payloads.contains(&final_bytes),
            "final file ({} bytes) matches no writer's payload — torn write",
            final_bytes.len()
        );
        let mut leftovers = Vec::new();
        for entry in std::fs::read_dir(dir.path()).unwrap() {
            let name = entry.unwrap().file_name().to_string_lossy().into_owned();
            if name.contains(".tmp") {
                leftovers.push(name);
            }
        }
        assert!(leftovers.is_empty(), "tmp files left behind: {leftovers:?}");
    }

    /// Issue #81: an append-only log over the cap rotates to a single `.1`
    /// generation keeping every byte; one under the cap is untouched, and a
    /// second rotation replaces the prior generation instead of piling up.
    #[test]
    fn rotate_log_if_over_cap_keeps_one_generation() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("decisions.jsonl");

        std::fs::write(&path, vec![b'a'; 300]).unwrap();
        assert!(!rotate_log_if_over_cap(&path, 1024).unwrap());
        assert_eq!(std::fs::read(&path).unwrap().len(), 300);
        assert!(!dir.path().join("decisions.jsonl.1").exists());

        assert!(rotate_log_if_over_cap(&path, 100).unwrap());
        assert!(!path.exists());
        assert_eq!(
            std::fs::read(dir.path().join("decisions.jsonl.1")).unwrap(),
            vec![b'a'; 300]
        );

        std::fs::write(&path, vec![b'b'; 200]).unwrap();
        assert!(rotate_log_if_over_cap(&path, 100).unwrap());
        assert_eq!(
            std::fs::read(dir.path().join("decisions.jsonl.1")).unwrap(),
            vec![b'b'; 200]
        );

        // A missing file is a no-op, not an error (a concurrent rotator that
        // already renamed the file reports the same way).
        assert!(!rotate_log_if_over_cap(&path, 100).unwrap());
    }

    /// Issue #19: complete one successful stream with a known token count.
    /// Sleeps past MIN_DECODE_SECS so finish_stream derives a real tps.
    fn complete_stream(store: &Arc<TelemetryStore>, model: &str, node: &str, tokens: u64) {
        let mut tracker = store.begin_stream(model, node, None);
        let body = serde_json::to_vec(&serde_json::json!({
            "usage": {"completion_tokens": tokens, "prompt_tokens": tokens * 2}
        }))
        .unwrap();
        tracker.on_json_response(&body);
        std::thread::sleep(std::time::Duration::from_millis(70));
        tracker.finish(200);
    }

    /// Issue #19: two completed streams on the same (model, node) update one
    /// measured key and both tps samples land in its rolling window.
    #[test]
    fn only_active_streams_carry_worker_identity() {
        let store = Arc::new(TelemetryStore::with_stats_path(None));
        let mut tagged =
            store.begin_worker_stream("model", "node", None, Some("worker-x".into()), None);
        let _plain = store.begin_stream("model", "node", None);
        let active = &store.snapshot()["active_streams"];
        assert_eq!(active[0]["worker"], "worker-x");
        assert_eq!(active[0]["phase"], "prefill");
        assert!(active[1]["worker"].is_null());
        tagged.on_chunk(b"data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n");
        assert_eq!(store.snapshot()["active_streams"][0]["phase"], "streaming");
        tagged.finish(200);
        assert!(!store.snapshot().to_string().contains("worker-x"));
    }

    /// Issue #141: a stalled in-flight stream must contribute zero served
    /// tokens. Its tokens stay observable via the explicit inflight metric,
    /// and only join total_tokens_served once the stream completes.
    #[test]
    fn stalled_stream_contributes_zero_served_tokens() {
        let store = Arc::new(TelemetryStore::with_stats_path(None));
        let mut stalled = store.begin_stream("llama", "host-a", None);
        // The stalled stream streams content but never completes.
        stalled.on_chunk(b"data: {\"choices\":[{\"delta\":{\"content\":\"hello\"}}]}\n\n");
        let snap = store.snapshot();
        assert_eq!(snap["total_tokens_served"], 0, "in-flight tokens must not count as served");
        assert!(snap["inflight_tokens"].as_u64().unwrap() > 0, "chunk tokens stay observable as inflight");
        let body = serde_json::to_vec(&serde_json::json!({
            "usage": {"completion_tokens": 64, "prompt_tokens": 120}
        }))
        .unwrap();
        stalled.on_json_response(&body);
        let snap = store.snapshot();
        assert_eq!(snap["total_tokens_served"], 0, "in-flight tokens must not count as served");
        assert_eq!(snap["inflight_tokens"], 64, "in-flight tokens stay observable separately");
        // Completing the stream moves the tokens into the served total.
        std::thread::sleep(std::time::Duration::from_millis(70));
        stalled.finish(200);
        let snap = store.snapshot();
        assert_eq!(snap["total_tokens_served"], 64);
        assert_eq!(snap["inflight_tokens"], 0);
    }

    /// Issue #141: prefill_tps must refuse degenerate denominators instead of
    /// reporting absurd tok/s — ttft below the noise floor, a fully cached
    /// prompt (zero fresh tokens), or missing inputs.
    #[test]
    fn prefill_tps_guards_degenerate_denominators() {
        use super::prefill_tps;
        // ttft below the 5ms floor is noise, not a measurement.
        assert_eq!(prefill_tps(Some(1000), Some(0), Some(4.9)), None);
        assert_eq!(prefill_tps(Some(1000), Some(0), Some(0.0)), None);
        // A fully (or over-) cached prompt leaves no fresh tokens to divide.
        assert_eq!(prefill_tps(Some(1000), Some(1000), Some(50.0)), None);
        assert_eq!(prefill_tps(Some(1000), Some(1500), Some(50.0)), None);
        // Missing inputs yield no sample.
        assert_eq!(prefill_tps(None, None, Some(50.0)), None);
        assert_eq!(prefill_tps(Some(1000), None, None), None);
        // Healthy sample: 500 fresh tokens over 100ms = 5000 tok/s.
        let v = prefill_tps(Some(1000), Some(500), Some(100.0)).expect("healthy sample");
        assert!((v - 5000.0).abs() < 1e-6, "expected 5000 tok/s, got {v}");
    }

    #[test]
    fn measured_two_completed_streams_update_same_key() {
        let store = Arc::new(TelemetryStore::with_stats_path(None));
        complete_stream(&store, "llama", "host-a", 40);
        complete_stream(&store, "llama", "host-a", 80);
        let measured = store.snapshot()["measured"].as_array().expect("measured array").clone();
        assert_eq!(measured.len(), 1, "expected one measured key, got {measured:?}");
        assert_eq!(measured[0]["model"].as_str(), Some("llama"));
        assert_eq!(measured[0]["node"].as_str(), Some("host-a"));
        assert_eq!(measured[0]["samples"].as_array().unwrap().len(), 2);
    }

    /// Issue #19: tok/s is measured per model×engine×host — different hosts
    /// are different keys even for the same model.
    #[test]
    fn measured_different_hosts_are_different_keys() {
        let store = Arc::new(TelemetryStore::with_stats_path(None));
        complete_stream(&store, "llama", "host-a", 40);
        complete_stream(&store, "llama", "host-b", 40);
        let measured = store.snapshot()["measured"].as_array().unwrap().clone();
        assert_eq!(measured.len(), 2);
        let nodes: Vec<&str> = measured
            .iter()
            .map(|m| m["node"].as_str().unwrap())
            .collect();
        assert!(nodes.contains(&"host-a") && nodes.contains(&"host-b"));
    }

    /// Issue #19: the /telemetry snapshot carries the measured array with the
    /// exact consumer-contract fields.
    #[test]
    fn measured_snapshot_carries_contract_fields() {
        let store = Arc::new(TelemetryStore::with_stats_path(None));
        complete_stream(&store, "llama", "host-a", 40);
        let entry = &store.snapshot()["measured"][0];
        for field in ["model", "node", "samples", "tps_mean", "tps_p50", "last_ts"] {
            assert!(entry.get(field).is_some(), "missing contract field {field}");
        }
        assert!(entry["samples"].as_array().unwrap()[0].as_f64().unwrap() > 0.0);
        assert!(entry["tps_mean"].as_f64().unwrap() > 0.0);
        assert!(entry["tps_p50"].as_f64().unwrap() > 0.0);
        assert!(entry["last_ts"].as_f64().unwrap() > 0.0);
    }

    /// Issue #19: a fresh store hydrates measured windows from the stats
    /// file a previous store wrote (same shape as the snapshot).
    #[test]
    fn measured_hydrates_from_stats_file() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("stats.json");
        {
            let store = TelemetryStore::with_stats_path(Some(path.clone()));
            let store = Arc::new(store);
            complete_stream(&store, "llama", "host-a", 40);
            complete_stream(&store, "llama", "host-a", 80);
        }
        let store = TelemetryStore::with_stats_path(Some(path));
        let measured = store.snapshot()["measured"].as_array().unwrap().clone();
        assert_eq!(measured.len(), 1);
        assert_eq!(measured[0]["model"].as_str(), Some("llama"));
        assert_eq!(measured[0]["samples"].as_array().unwrap().len(), 2);
    }

    /// Issue #19: the measured map is capped at 256 keys; inserting past the
    /// cap evicts the staleest last_ts, not an arbitrary key.
    #[test]
    fn measured_cap_evicts_stalest_key() {
        let mut list = Vec::new();
        for i in 0..256 {
            record_measured(&mut list, &format!("m{i}"), "n", 1000.0 + i as f64, 10.0);
        }
        assert_eq!(list.len(), 256);
        record_measured(&mut list, "newest", "n", 5000.0, 12.0);
        assert_eq!(list.len(), 256, "cap must hold at 256 keys");
        assert!(list.iter().any(|m| m.model == "newest"));
        assert!(!list.iter().any(|m| m.model == "m0"), "stalest key must be evicted");
        assert!(list.iter().any(|m| m.model == "m1"));
    }

    #[test]
    fn log_cap_bytes_defaults_to_50mb_and_reads_env_override() {

                std::env::remove_var("CUTTLE_LOG_CAP_MB");
        assert_eq!(log_cap_bytes(), 50 * 1024 * 1024);
        std::env::set_var("CUTTLE_LOG_CAP_MB", "2");
        assert_eq!(log_cap_bytes(), 2 * 1024 * 1024);
        std::env::set_var("CUTTLE_LOG_CAP_MB", "not-a-number");
        assert_eq!(log_cap_bytes(), 50 * 1024 * 1024);
        std::env::remove_var("CUTTLE_LOG_CAP_MB");
    }

    #[test]
    fn sse_drop_after_done_records_200_not_499() {
        let store = Arc::new(TelemetryStore::with_stats_path(None));
        let mut tracker = store.begin_stream("qwen4-35b", "studio", None);
        tracker.set_sse(true);
        tracker.set_upstream_status(200);
        tracker.on_chunk(b"data: {\"choices\":[{\"delta\":{\"content\":\"hello world\"}}]}\n\n");
        std::thread::sleep(std::time::Duration::from_millis(70));
        tracker.on_chunk(b"data: {\"choices\":[],\"usage\":{\"completion_tokens\":20,\"prompt_tokens\":40}}\n\ndata: [DONE]\n\n");
        drop(tracker);
        let snap = store.snapshot();
        let recent = snap["recent_requests"].as_array().unwrap();
        assert_eq!(recent[0]["status"].as_u64(), Some(200));
        assert!(recent[0]["tps"].as_f64().is_some(), "expected tps on 200 after [DONE]");
    }

    #[test]
    fn sse_drop_before_done_records_499() {
        let store = Arc::new(TelemetryStore::with_stats_path(None));
        let mut tracker = store.begin_stream("qwen4-35b", "studio", None);
        tracker.set_sse(true);
        tracker.set_upstream_status(200);
        tracker.on_chunk(b"data: {\"choices\":[{\"delta\":{\"content\":\"partial\"}}]}\n\n");
        drop(tracker);
        let snap = store.snapshot();
        let recent = snap["recent_requests"].as_array().unwrap();
        assert_eq!(recent[0]["status"].as_u64(), Some(499));
    }

    #[test]
    fn sse_reasoning_delta_sets_first_token() {
        let store = Arc::new(TelemetryStore::with_stats_path(None));
        let mut tracker = store.begin_stream("qwen4-35b", "studio", None);
        tracker.set_sse(true);
        tracker.on_chunk(b"data: {\"choices\":[{\"delta\":{\"reasoning\":\"thinking...\"}}]}\n\n");
        std::thread::sleep(std::time::Duration::from_millis(20));
        tracker.finish(200);
        let snap = store.snapshot();
        let recent = snap["recent_requests"].as_array().unwrap();
        assert!(recent[0]["ttft_ms"].as_f64().is_some(), "expected ttft_ms from delta.reasoning");
    }

    #[test]
    fn avg_prefill_tps_persists_and_seeds_measured_prefill_tps() {
        let dir = tempfile::TempDir::new().unwrap();
        let stats_path = dir.path().join("stats.json");
        {
            let store = Arc::new(TelemetryStore::with_stats_path(Some(stats_path.clone())));
            let mut tracker = store.begin_stream("qwen4-35b", "framework", None);
            tracker.set_sse(true);
            std::thread::sleep(std::time::Duration::from_millis(20));
            tracker.on_chunk(b"data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}],\"usage\":{\"prompt_tokens\":2000,\"completion_tokens\":50,\"prompt_tokens_details\":{\"cached_tokens\":0}}}\n\n");
            tracker.finish(200);
        }
        let reloaded = TelemetryStore::with_stats_path(Some(stats_path));
        let map = reloaded.measured_prefill_tps();
        assert!(
            map.get(&("qwen4-35b".into(), "framework".into())).copied().unwrap_or(0.0) > 0.0,
            "expected avg_prefill_tps to persist and seed measured_prefill_tps: {map:?}"
        );
    }

    #[test]
    fn placement_prefill_ignores_tiny_prompts() {
        let store = Arc::new(TelemetryStore::with_stats_path(None));
        let mut tracker = store.begin_stream("qwen4-35b", "framework", None);
        tracker.set_sse(true);
        std::thread::sleep(std::time::Duration::from_millis(20));
        tracker.on_chunk(b"data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}],\"usage\":{\"prompt_tokens\":500,\"completion_tokens\":20,\"prompt_tokens_details\":{\"cached_tokens\":0}}}\n\n");
        tracker.finish(200);
        assert!(
            !store.measured_prefill_tps().contains_key(&("qwen4-35b".into(), "framework".into())),
            "tiny 500-token prompt should not seed placement prefill_tps"
        );
    }

    #[test]
    fn session_turn_records_full_stream_duration_on_finish() {
        let store = Arc::new(TelemetryStore::with_stats_path(None));
        for _ in 0..4 {
            let mut tracker = store.begin_stream("qwen4-35b", "studio", None);
            tracker.set_session_key(Some("sess-duty".into()));
            tracker.set_sse(true);
            std::thread::sleep(std::time::Duration::from_millis(30));
            tracker.finish(200);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let guard = store.inner.lock().unwrap();
        let st = guard.session_turns.get("sess-duty").unwrap();
        assert!(
            st.inference_ms_ema >= 25.0,
            "expected full stream duration >=25ms, got {}",
            st.inference_ms_ema
        );
    }
}
