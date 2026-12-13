//! Time left: usable charge above the learned cutoff divided by smoothed drain.

/// Level still usable before the effective 0 %: `level − full × cutoff%`.
pub fn usable_level(level: f64, full: f64, cutoff_pct: Option<f64>) -> f64 {
    let floor = full * cutoff_pct.unwrap_or(0.0) / 100.0;
    (level - floor).max(0.0)
}

/// Seconds until the usable level runs out at `rate_per_h` (basis units/h).
pub fn time_left_s(usable: f64, rate_per_h: Option<f64>) -> Option<f64> {
    match rate_per_h {
        Some(r) if r > 0.0 => Some(usable.max(0.0) / r * 3600.0),
        _ => None,
    }
}

/// The displayed percentage rescaled so the learned cutoff reads as 0 %.
pub fn effective_percent(pct: f64, cutoff_pct: Option<f64>) -> f64 {
    match cutoff_pct {
        Some(c) if c > 0.0 && c < 100.0 => ((pct - c) / (100.0 - c) * 100.0).clamp(0.0, 100.0),
        _ => pct.clamp(0.0, 100.0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usable_without_cutoff_is_level() {
        assert_eq!(usable_level(20.0, 50.0, None), 20.0);
    }

    #[test]
    fn usable_ends_at_learned_cutoff() {
        // 50 Wh pack, dies at 20 % (10 Wh): at 15 Wh only 5 Wh are usable
        assert_eq!(usable_level(15.0, 50.0, Some(20.0)), 5.0);
        assert_eq!(usable_level(8.0, 50.0, Some(20.0)), 0.0);
    }

    #[test]
    fn time_left() {
        assert_eq!(time_left_s(10.0, Some(10.0)), Some(3600.0));
        assert_eq!(time_left_s(5.0, Some(20.0)), Some(900.0));
        assert_eq!(time_left_s(5.0, None), None);
        assert_eq!(time_left_s(5.0, Some(0.0)), None);
        assert_eq!(time_left_s(0.0, Some(5.0)), Some(0.0));
    }

    #[test]
    fn effective_percentage() {
        assert_eq!(effective_percent(60.0, Some(20.0)), 50.0);
        assert_eq!(effective_percent(20.0, Some(20.0)), 0.0);
        assert_eq!(effective_percent(10.0, Some(20.0)), 0.0);
        assert_eq!(effective_percent(42.0, None), 42.0);
    }
}
