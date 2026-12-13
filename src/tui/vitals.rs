//! TUI vitals hysteresis (issue #97): a single missed vitals sample must not
//! flip a host to offline on Wi-Fi packet loss. The renderer keeps a
//! `MissTracker` across frames; a host is offline only after N consecutive
//! missed samples, and counts as online (in the Machines header) unless it
//! crosses that threshold.

use std::collections::BTreeMap;

/// Glyph the app renders for a degraded host: half circle, distinct from the
/// online ● and offline ○ used in node_card_lines (app.rs).
pub const DEGRADED_MARK: &str = "◐";

/// Consecutive missed samples before a host counts as offline.
/// Overridable via `CUTTLE_VITALS_OFFLINE_AFTER`.
pub const DEFAULT_OFFLINE_AFTER: u32 = 3;

/// Pure decision rule: no misses → Healthy; 1..threshold-1 consecutive misses
/// → Degraded; threshold or more → Offline. `last_ok_age_s` is the last-seen
/// age from the most recent good sample, surfaced by the renderer next to the
/// degraded mark; it does not affect the state decision.
pub fn host_state(misses: u32, threshold: u32, last_ok_age_s: f64) -> HostState {
    let _ = last_ok_age_s;
    if misses == 0 {
        HostState::Healthy
    } else if misses >= threshold {
        HostState::Offline
    } else {
        HostState::Degraded
    }
}

/// Display glyphs / state of a tracked host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostState {
    /// Sample arrived this round.
    Healthy,
    /// Missed samples but not yet offline; render degraded, show last-seen age.
    Degraded,
    /// Missed `threshold` consecutive samples.
    Offline,
}

fn parse_offline_after(raw: &str) -> Option<u32> {
    raw.trim().parse::<u32>().ok().filter(|n| *n >= 1)
}

/// Environment-driven threshold: `CUTTLE_VITALS_OFFLINE_AFTER`, default 3.
pub fn offline_after_threshold() -> u32 {
    std::env::var("CUTTLE_VITALS_OFFLINE_AFTER")
        .ok()
        .as_deref()
        .and_then(parse_offline_after)
        .unwrap_or(DEFAULT_OFFLINE_AFTER)
}

/// Per-host consecutive-miss counters. A successful sample resets that host's
/// counter to zero, clearing degraded immediately. Time-agnostic: the renderer
/// supplies last-seen ages from its own vitals data.
#[derive(Debug, Default)]
pub struct MissTracker {
    threshold: u32,
    misses: BTreeMap<String, u32>,
}

impl MissTracker {
    /// Tracker with the environment-driven threshold (default 3).
    pub fn new() -> Self {
        MissTracker::with_threshold(offline_after_threshold())
    }

    /// Tracker with an explicit threshold (e.g. from tests).
    pub fn with_threshold(threshold: u32) -> Self {
        MissTracker {
            threshold,
            misses: BTreeMap::new(),
        }
    }

    pub fn threshold(&self) -> u32 {
        self.threshold
    }

    /// Consecutive missed samples recorded for `host` (0 if unknown/healthy).
    pub fn misses(&self, host: &str) -> u32 {
        self.misses.get(host).copied().unwrap_or(0)
    }

    /// Record one sample outcome for `host`; returns the updated state.
    /// `sample_ok = true` resets the host's consecutive-miss count.
    pub fn record(&mut self, host: &str, sample_ok: bool) -> HostState {
        let misses = self.misses.entry(host.to_string()).or_insert(0);
        if sample_ok {
            *misses = 0;
        } else {
            *misses = misses.saturating_add(1);
        }
        host_state(*misses, self.threshold, 0.0)
    }

    /// Current state for `host`; unknown hosts are Healthy.
    pub fn state(&self, host: &str) -> HostState {
        host_state(self.misses(host), self.threshold, 0.0)
    }

    /// Machines header counts `(online, total)`: `total` is the number of
    /// known hosts; online counts every host not offline by the N-miss rule,
    /// so a degraded host still counts as online.
    pub fn machines_count(&self, total: u32) -> (u32, u32) {
        let offline = self
            .misses
            .values()
            .filter(|&&m| m >= self.threshold)
            .count() as u32;
        (total.saturating_sub(offline), total)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_state_matrix_zero_healthy_one_to_n_minus_one_degraded_n_offline() {
        // threshold 3: 0 misses healthy, 1..=2 degraded, 3+ offline.
        assert_eq!(host_state(0, 3, 0.5), HostState::Healthy);
        assert_eq!(host_state(1, 3, 4.0), HostState::Degraded);
        assert_eq!(host_state(2, 3, 9.0), HostState::Degraded);
        assert_eq!(host_state(3, 3, 12.0), HostState::Offline);
        assert_eq!(host_state(10, 3, 60.0), HostState::Offline);
    }

    #[test]
    fn success_resets_miss_counter_and_clears_degraded_immediately() {
        let mut tracker = MissTracker::with_threshold(3);
        tracker.record("a", false);
        tracker.record("a", false);
        assert_eq!(tracker.state("a"), HostState::Degraded);
        assert_eq!(tracker.record("a", true), HostState::Healthy);
        assert_eq!(tracker.misses("a"), 0);
    }

    #[test]
    fn host_flips_offline_only_after_three_consecutive_misses() {
        let mut tracker = MissTracker::with_threshold(3);
        assert_eq!(tracker.record("a", false), HostState::Degraded);
        assert_eq!(tracker.record("b", false), HostState::Degraded);
        // A recovers; B must keep its own count.
        assert_eq!(tracker.record("a", true), HostState::Healthy);
        assert_eq!(tracker.state("b"), HostState::Degraded);
        assert_eq!(tracker.record("b", false), HostState::Degraded);
        assert_eq!(tracker.record("b", false), HostState::Offline);
        assert_eq!(tracker.state("a"), HostState::Healthy);
    }

    #[test]
    fn header_count_keeps_degraded_host_online_until_threshold() {
        let mut tracker = MissTracker::with_threshold(3);
        tracker.record("a", false);
        tracker.record("b", true);
        tracker.record("c", true);
        // One degraded host: Machines (3/3), not (2/3).
        assert_eq!(tracker.machines_count(3), (3, 3));
        tracker.record("a", false);
        assert_eq!(tracker.machines_count(3), (3, 3));
        tracker.record("a", false);
        // Third consecutive miss: now offline, header drops it.
        assert_eq!(tracker.machines_count(3), (2, 3));
    }

    #[test]
    fn unknown_host_is_healthy_with_zero_misses() {
        let tracker = MissTracker::with_threshold(3);
        assert_eq!(tracker.state("never-seen"), HostState::Healthy);
        assert_eq!(tracker.misses("never-seen"), 0);
    }

    #[test]
    fn offline_after_threshold_parses_env_value_and_rejects_garbage() {
        assert_eq!(parse_offline_after("2"), Some(2));
        assert_eq!(parse_offline_after(" 5 "), Some(5));
        assert_eq!(parse_offline_after("0"), None);
        assert_eq!(parse_offline_after("abc"), None);
        assert_eq!(parse_offline_after(""), None);
    }

    #[test]
    fn default_threshold_is_three() {
        assert_eq!(DEFAULT_OFFLINE_AFTER, 3);
    }
}