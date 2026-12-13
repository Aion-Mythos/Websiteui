//! Drain smoothing over a rolling window (about 2 minutes by default).
//!
//! Instantaneous rates (power or current) are averaged over the window. If the
//! hardware gives no instantaneous rate, the change in level between the
//! oldest and newest sample in the window is used instead.

use std::collections::VecDeque;

#[derive(Debug, Clone, Copy, PartialEq)]
struct RateSample {
    t: f64,
    rate: Option<f64>,
    watts: Option<f64>,
    level: Option<f64>,
}

#[derive(Debug, Clone)]
pub struct DrainEstimator {
    window_s: f64,
    samples: VecDeque<RateSample>,
}

/// Level deltas need at least this much span to mean anything.
pub const MIN_DELTA_SPAN_S: f64 = 30.0;

impl DrainEstimator {
    pub fn new(window_s: f64) -> Self {
        Self { window_s, samples: VecDeque::new() }
    }

    pub fn set_window(&mut self, window_s: f64) {
        self.window_s = window_s;
        if let Some(last) = self.samples.back().map(|s| s.t) {
            self.prune(last);
        }
    }

    fn prune(&mut self, now: f64) {
        while let Some(front) = self.samples.front() {
            if front.t < now - self.window_s {
                self.samples.pop_front();
            } else {
                break;
            }
        }
    }

    /// Add a discharging sample. `rate` is in basis units per hour.
    pub fn push(&mut self, t: f64, rate: Option<f64>, watts: Option<f64>, level: Option<f64>) {
        self.samples.push_back(RateSample { t, rate, watts, level });
        self.prune(t);
    }

    pub fn reset(&mut self) {
        self.samples.clear();
    }

    fn mean(values: impl Iterator<Item = f64>) -> Option<f64> {
        let (n, total) = values.fold((0usize, 0.0), |(n, t), v| (n + 1, t + v));
        (n > 0).then(|| total / n as f64)
    }

    fn level_delta_rate(&self) -> Option<f64> {
        let mut with_level = self.samples.iter().filter_map(|s| Some((s.t, s.level?)));
        let (t0, l0) = with_level.next()?;
        let (t1, l1) = with_level.next_back()?;
        let span = t1 - t0;
        if span < MIN_DELTA_SPAN_S || l0 <= l1 {
            return None;
        }
        Some((l0 - l1) / span * 3600.0)
    }

    /// Smoothed drain in basis units per hour.
    pub fn rate(&self) -> Option<f64> {
        Self::mean(self.samples.iter().filter_map(|s| s.rate)).or_else(|| self.level_delta_rate())
    }

    /// Smoothed power in W, when known.
    pub fn watts(&self) -> Option<f64> {
        Self::mean(self.samples.iter().filter_map(|s| s.watts))
    }

    /// True once there is enough history to act on (3 samples or 30 s).
    pub fn is_settled(&self) -> bool {
        match (self.samples.front(), self.samples.back()) {
            (Some(a), Some(b)) => self.samples.len() >= 3 || b.t - a.t >= MIN_DELTA_SPAN_S,
            _ => false,
        }
    }

    pub fn len(&self) -> usize {
        self.samples.len()
    }

    pub fn is_empty(&self) -> bool {
        self.samples.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_has_no_rate() {
        let e = DrainEstimator::new(120.0);
        assert_eq!(e.rate(), None);
        assert_eq!(e.watts(), None);
        assert!(!e.is_settled());
    }

    #[test]
    fn averages_instantaneous_rates() {
        let mut e = DrainEstimator::new(120.0);
        e.push(0.0, Some(10.0), Some(10.0), Some(30.0));
        e.push(20.0, Some(20.0), Some(20.0), Some(29.9));
        e.push(40.0, Some(30.0), Some(30.0), Some(29.7));
        assert_eq!(e.rate(), Some(20.0));
        assert_eq!(e.watts(), Some(20.0));
        assert!(e.is_settled());
    }

    #[test]
    fn spike_is_smoothed_out() {
        let mut e = DrainEstimator::new(120.0);
        for i in 0..6 {
            e.push(i as f64 * 20.0, Some(8.0), Some(8.0), None);
        }
        e.push(120.0, Some(50.0), Some(50.0), None);
        let r = e.rate().unwrap();
        assert!(r < 15.0, "one spike must not dominate: {r}");
    }

    #[test]
    fn old_samples_fall_out_of_window() {
        let mut e = DrainEstimator::new(120.0);
        e.push(0.0, Some(100.0), None, None);
        e.push(200.0, Some(10.0), None, None);
        e.push(220.0, Some(10.0), None, None);
        assert_eq!(e.rate(), Some(10.0));
        assert_eq!(e.len(), 2);
    }

    #[test]
    fn falls_back_to_level_delta() {
        let mut e = DrainEstimator::new(120.0);
        // 0.5 Wh over 60 s = 30 W
        e.push(0.0, None, None, Some(20.0));
        e.push(30.0, None, None, Some(19.75));
        e.push(60.0, None, None, Some(19.5));
        let r = e.rate().unwrap();
        assert!((r - 30.0).abs() < 1e-9, "{r}");
    }

    #[test]
    fn level_delta_needs_span_and_a_drop() {
        let mut e = DrainEstimator::new(120.0);
        e.push(0.0, None, None, Some(20.0));
        e.push(10.0, None, None, Some(19.9));
        assert_eq!(e.rate(), None, "10 s is too short");
        let mut e = DrainEstimator::new(120.0);
        e.push(0.0, None, None, Some(20.0));
        e.push(60.0, None, None, Some(20.0));
        assert_eq!(e.rate(), None, "no drop, no estimate");
    }

    #[test]
    fn reset_clears() {
        let mut e = DrainEstimator::new(120.0);
        e.push(0.0, Some(5.0), None, None);
        e.reset();
        assert!(e.is_empty());
        assert_eq!(e.rate(), None);
    }

    #[test]
    fn settled_by_span() {
        let mut e = DrainEstimator::new(120.0);
        e.push(0.0, Some(5.0), None, None);
        e.push(35.0, Some(5.0), None, None);
        assert!(e.is_settled());
    }
}
