use std::collections::VecDeque;
use std::time::{Duration, Instant};

#[derive(Default)]
pub(crate) struct ClusterRates {
    active: VecDeque<(Instant, f64)>,
    pub(crate) peak: Option<f64>,
}

impl ClusterRates {
    // One sample per fresh telemetry poll. The chart's two-second buckets
    // contain maxima, so averaging those would overstate typical throughput.
    pub(super) fn record(&mut self, now: Instant, rate: f64) {
        while self
            .active
            .front()
            .is_some_and(|(t, _)| now.duration_since(*t) >= Duration::from_secs(300))
        {
            self.active.pop_front();
        }
        if rate.is_finite() && rate > 0.0 {
            self.active.push_back((now, rate));
            self.peak = Some(self.peak.unwrap_or_default().max(rate));
        }
    }

    pub(crate) fn average(&self) -> Option<f64> {
        let count = self.active.len();
        (count > 0).then(|| self.active.iter().map(|(_, rate)| rate).sum::<f64>() / count as f64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_polls_expire_average_but_keep_peak() {
        let mut rates = ClusterRates::default();
        let start = Instant::now();
        rates.record(start, 612.0);
        rates.record(start + Duration::from_secs(1), 251.0);
        rates.record(start + Duration::from_secs(300), 0.0);
        assert_eq!(rates.average(), Some(251.0));
        rates.record(start + Duration::from_secs(301), 0.0);
        assert_eq!(rates.average(), None);
        assert_eq!(rates.peak, Some(612.0));
    }
}
