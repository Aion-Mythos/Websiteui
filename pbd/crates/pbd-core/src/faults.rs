//! Fault detection: the reasons not to trust the percentage.

use crate::config::{DesignVoltage, Thresholds};
use crate::sysfs::BatteryReading;
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Level {
    Notice,
    Warning,
    Critical,
}

impl Level {
    pub fn as_str(self) -> &'static str {
        match self {
            Level::Notice => "notice",
            Level::Warning => "warning",
            Level::Critical => "critical",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "notice" => Some(Level::Notice),
            "warning" => Some(Level::Warning),
            "critical" => Some(Level::Critical),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum FaultKind {
    VoltageSag,
    PercentJump,
    LearnedCutoff,
    WornBattery,
    FastDrain,
    NearCutoff,
}

impl FaultKind {
    pub fn as_str(self) -> &'static str {
        match self {
            FaultKind::VoltageSag => "voltage-sag",
            FaultKind::PercentJump => "percent-jump",
            FaultKind::LearnedCutoff => "learned-cutoff",
            FaultKind::WornBattery => "worn-battery",
            FaultKind::FastDrain => "fast-drain",
            FaultKind::NearCutoff => "near-cutoff",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Fault {
    pub kind: FaultKind,
    pub level: Level,
    pub message: String,
}

/// What earlier sessions taught us about where this battery really dies.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Learned {
    pub cutoff_pct: Option<f64>,
    pub voltage_floor_v: Option<f64>,
    /// Unix time of the abrupt shutdown it was learned from.
    pub learned_at: Option<i64>,
}

impl Learned {
    /// Merge a new observation. The cutoff only ever goes up ("raises the
    /// effective 0 %"); `pbctl forget-cutoff` resets it.
    pub fn merge(self, new: Learned) -> Learned {
        let max = |a: Option<f64>, b: Option<f64>| match (a, b) {
            (Some(x), Some(y)) => Some(x.max(y)),
            (x, y) => x.or(y),
        };
        Learned {
            cutoff_pct: max(self.cutoff_pct, new.cutoff_pct),
            voltage_floor_v: max(self.voltage_floor_v, new.voltage_floor_v),
            learned_at: new.learned_at.or(self.learned_at),
        }
    }
}

/// Everything the detector needs about one moment.
#[derive(Debug, Clone)]
pub struct FaultInput<'a> {
    pub t: f64,
    pub on_ac: bool,
    pub battery: &'a BatteryReading,
    /// Smoothed drain in basis units per hour.
    pub drain_rate: Option<f64>,
    pub drain_watts: Option<f64>,
    /// Enough drain history to act on.
    pub drain_settled: bool,
    pub time_left_s: Option<f64>,
    pub health: Option<f64>,
    pub learned: Learned,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct FaultReport {
    pub faults: Vec<Fault>,
    /// One low-voltage reading seen but not yet confirmed: poll faster.
    pub sag_suspect: bool,
}

impl FaultReport {
    pub fn max_level(&self) -> Option<Level> {
        self.faults.iter().map(|f| f.level).max()
    }
    pub fn has(&self, kind: FaultKind) -> bool {
        self.faults.iter().any(|f| f.kind == kind)
    }
}

/// Ratio of a near-full voltage to `voltage_min_design` above which the
/// design value must be the real minimum (4.2 V / 3.0 V = 1.4; nominal
/// 4.2 V / 3.7 V = 1.13).
pub const MINIMUM_PROOF_RATIO: f64 = 1.25;
/// Floor as a fraction of a *nominal* design voltage (3.7 V → 3.15 V/cell).
pub const NOMINAL_FLOOR_RATIO: f64 = 0.85;

#[derive(Debug, Clone, Default)]
pub struct FaultDetector {
    sag_streak: u32,
    pct_history: VecDeque<(f64, f64)>,
    jump: Option<(f64, String)>,
    design_is_minimum: Option<bool>,
}

impl FaultDetector {
    pub fn new() -> Self {
        Self::default()
    }

    /// Forget short-term state (after resume or AC changes).
    pub fn reset_transient(&mut self) {
        self.sag_streak = 0;
        self.pct_history.clear();
    }

    /// Learn whether `voltage_min_design` is the real minimum or the nominal
    /// voltage, from readings where the answer is obvious.
    fn observe_design(&mut self, b: &BatteryReading) {
        if self.design_is_minimum.is_some() {
            return;
        }
        if let (Some(pct), Some(v), Some(d)) = (b.percent(), b.voltage_v, b.voltage_min_design_v) {
            if pct >= 90.0 {
                self.design_is_minimum = Some(v / d >= MINIMUM_PROOF_RATIO);
            } else if pct > 30.0 && v < d {
                // A real minimum is never reached with a third of the charge left.
                self.design_is_minimum = Some(false);
            }
        }
    }

    fn detect_jump(&mut self, t: f64, pct: f64, b: &BatteryReading, rate: Option<f64>, th: &Thresholds) {
        while let Some(&(t0, _)) = self.pct_history.front() {
            if t0 < t - th.jump_window_s {
                self.pct_history.pop_front();
            } else {
                break;
            }
        }
        let peak = self
            .pct_history
            .iter()
            .copied()
            .max_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal));
        if let Some((t_peak, p_peak)) = peak {
            let drop = p_peak - pct;
            let explained = match (rate, b.full()) {
                (Some(r), Some(full)) if full > 0.0 => r * (t - t_peak) / 3600.0 / full * 100.0,
                _ => 0.0,
            };
            if drop >= th.jump_points && drop > 2.0 * explained {
                let msg = format!(
                    "Charge fell from {p_peak:.0}% to {pct:.0}% in {}; the percentage is not reliable",
                    fmt_duration(t - t_peak)
                );
                self.jump = Some((t + th.jump_hold_s, msg));
                self.pct_history.clear();
            }
        }
        self.pct_history.push_back((t, pct));
    }

    /// Voltage at or below which the battery counts as sagging, and where the
    /// number came from.
    pub fn voltage_floor(
        &self,
        b: &BatteryReading,
        learned: &Learned,
        th: &Thresholds,
    ) -> Option<(f64, &'static str)> {
        let design = b.voltage_min_design_v.map(|d| {
            let is_minimum = match th.design_voltage {
                DesignVoltage::Minimum => true,
                DesignVoltage::Nominal => false,
                DesignVoltage::Auto => self.design_is_minimum == Some(true),
            };
            let base = if is_minimum { d } else { d * NOMINAL_FLOOR_RATIO };
            base * (1.0 + th.sag_margin)
        });
        match (design, learned.voltage_floor_v) {
            (Some(d), Some(l)) if l >= d => Some((l, "learned")),
            (Some(d), _) => Some((d, "design")),
            (None, Some(l)) => Some((l, "learned")),
            (None, None) => None,
        }
    }

    pub fn evaluate(&mut self, input: &FaultInput<'_>, th: &Thresholds) -> FaultReport {
        let b = input.battery;
        self.observe_design(b);
        let mut report = FaultReport::default();
        let mut push = |kind, level, message: String| {
            report.faults.push(Fault { kind, level, message });
        };

        if let Some(h) = input.health
            && h < th.worn_health
        {
            push(
                FaultKind::WornBattery,
                Level::Notice,
                format!("Battery health is {:.0}% of its design capacity", h * 100.0),
            );
        }
        if input.on_ac {
            self.reset_transient();
            return report;
        }

        let pct = b.percent();
        let cutoff = input.learned.cutoff_pct;
        if let Some(c) = cutoff {
            push(
                FaultKind::LearnedCutoff,
                Level::Notice,
                format!("This battery shut down at {c:.0}% before, so pbd treats {c:.0}% as empty"),
            );
        }

        // Voltage sag
        let floor = self.voltage_floor(b, &input.learned, th);
        let mut sag_suspect = false;
        match (b.voltage_v, floor) {
            (Some(v), Some((floor, src))) => {
                if v <= floor {
                    self.sag_streak += 1;
                } else {
                    self.sag_streak = 0;
                }
                if self.sag_streak >= th.sag_confirm_samples.max(1) {
                    let pct_txt = pct.map(|p| format!("{p:.0}%")).unwrap_or_else(|| "unknown".into());
                    push(
                        FaultKind::VoltageSag,
                        Level::Critical,
                        format!(
                            "Battery voltage {v:.2} V is at its cutoff ({floor:.2} V, {src}) although charge reads {pct_txt}"
                        ),
                    );
                } else if self.sag_streak > 0 {
                    sag_suspect = true;
                }
            }
            _ => self.sag_streak = 0,
        }

        // Percentage jump
        if let Some(p) = pct {
            self.detect_jump(input.t, p, b, input.drain_rate, th);
        }
        if let Some((until, msg)) = &self.jump {
            if input.t < *until {
                push(FaultKind::PercentJump, Level::Notice, msg.clone());
            } else {
                self.jump = None;
            }
        }

        // Time-based rules, only once the drain estimate has settled.
        let eff = pct.map(|p| crate::timeleft::effective_percent(p, cutoff));
        let tl = input.time_left_s.filter(|_| input.drain_settled);
        if let Some(tl) = tl
            && tl < th.fast_drain_min * 60.0
        {
            let at = input
                .drain_watts
                .map(|w| format!("At {w:.0} W"))
                .unwrap_or_else(|| "At this drain".into());
            push(
                FaultKind::FastDrain,
                Level::Warning,
                format!("{at} the battery lasts about {}", fmt_duration(tl)),
            );
        }
        let by_time = matches!((tl, eff), (Some(tl), Some(e))
            if tl < th.near_cutoff_min * 60.0 && e <= th.near_cutoff_max_pct);
        let by_pct = pct.is_some_and(|p| p <= cutoff.unwrap_or(0.0) + th.near_cutoff_margin_pct);
        if by_time || by_pct {
            let msg = match (tl, pct) {
                (Some(tl), _) if by_time => format!("Battery nearly empty: about {} left", fmt_duration(tl)),
                (_, Some(p)) => format!("Battery nearly empty: {p:.0}% is at the cutoff"),
                _ => "Battery nearly empty".into(),
            };
            push(FaultKind::NearCutoff, Level::Critical, msg);
        }

        report.sag_suspect = sag_suspect;
        report
    }
}

/// Human time: "45 s", "12 min", "1 h 05 min".
pub fn fmt_duration(secs: f64) -> String {
    let s = secs.max(0.0).round() as u64;
    if s < 60 {
        format!("{s} s")
    } else if s < 3600 {
        format!("{} min", s / 60)
    } else {
        format!("{} h {:02} min", s / 3600, (s % 3600) / 60)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sysfs::ChargeStatus;

    fn th() -> Thresholds {
        Thresholds::default()
    }

    fn battery(pct: f64, volts: Option<f64>) -> BatteryReading {
        BatteryReading {
            name: "BAT0".into(),
            capacity: Some(pct),
            status: Some(ChargeStatus::Discharging),
            voltage_v: volts,
            voltage_min_design_v: Some(10.8),
            energy_now_wh: Some(26.0 * pct / 100.0),
            energy_full_wh: Some(26.0),
            energy_full_design_wh: Some(57.0),
            power_w: Some(12.0),
            ..Default::default()
        }
    }

    fn input<'a>(t: f64, b: &'a BatteryReading) -> FaultInput<'a> {
        FaultInput {
            t,
            on_ac: false,
            battery: b,
            drain_rate: Some(12.0),
            drain_watts: Some(12.0),
            drain_settled: true,
            time_left_s: Some(3600.0),
            health: Some(0.9),
            learned: Learned::default(),
        }
    }

    #[test]
    fn healthy_battery_has_no_faults() {
        let mut d = FaultDetector::new();
        let b = battery(70.0, Some(11.6));
        let r = d.evaluate(&input(0.0, &b), &th());
        assert_eq!(r.faults, vec![]);
        assert!(!r.sag_suspect);
    }

    #[test]
    fn on_ac_only_reports_wear() {
        let mut d = FaultDetector::new();
        let b = battery(2.0, Some(9.0));
        let mut i = input(0.0, &b);
        i.on_ac = true;
        i.health = Some(0.4);
        i.time_left_s = Some(60.0);
        let r = d.evaluate(&i, &th());
        assert_eq!(r.faults.len(), 1);
        assert_eq!(r.faults[0].kind, FaultKind::WornBattery);
    }

    #[test]
    fn worn_battery_notice() {
        let mut d = FaultDetector::new();
        let b = battery(70.0, Some(11.6));
        let mut i = input(0.0, &b);
        i.health = Some(0.46);
        let r = d.evaluate(&i, &th());
        assert!(r.has(FaultKind::WornBattery));
        assert_eq!(r.max_level(), Some(Level::Notice));
        assert!(r.faults[0].message.contains("46%"), "{}", r.faults[0].message);
    }

    #[test]
    fn fast_drain_warns_but_only_when_settled() {
        let mut d = FaultDetector::new();
        let b = battery(60.0, Some(11.4));
        let mut i = input(0.0, &b);
        i.time_left_s = Some(14.0 * 60.0);
        i.drain_watts = Some(60.0);
        let r = d.evaluate(&i, &th());
        assert!(r.has(FaultKind::FastDrain));
        assert_eq!(r.max_level(), Some(Level::Warning), "plenty of charge: warn only");

        let mut d = FaultDetector::new();
        i.drain_settled = false;
        assert!(!d.evaluate(&i, &th()).has(FaultKind::FastDrain));
    }

    #[test]
    fn near_cutoff_by_time_needs_low_charge() {
        let mut d = FaultDetector::new();
        // heavy burst with real charge left: 4 min "left" at 60 % is not critical
        let b = battery(60.0, Some(11.4));
        let mut i = input(0.0, &b);
        i.time_left_s = Some(240.0);
        let r = d.evaluate(&i, &th());
        assert!(!r.has(FaultKind::NearCutoff));
        assert!(r.has(FaultKind::FastDrain));
        // the same with 8 % left is critical
        let b = battery(8.0, Some(11.0));
        let mut i = input(0.0, &b);
        i.time_left_s = Some(240.0);
        let r = d.evaluate(&i, &th());
        assert!(r.has(FaultKind::NearCutoff));
        assert_eq!(r.max_level(), Some(Level::Critical));
    }

    #[test]
    fn near_cutoff_by_percentage() {
        let mut d = FaultDetector::new();
        let b = battery(3.0, None);
        let mut i = input(0.0, &b);
        i.time_left_s = None;
        assert!(d.evaluate(&i, &th()).has(FaultKind::NearCutoff));
        // with a learned cutoff of 20 %, 23 % is already near it
        let b = battery(23.0, None);
        let mut i = input(0.0, &b);
        i.time_left_s = None;
        i.learned.cutoff_pct = Some(20.0);
        let r = d.evaluate(&i, &th());
        assert!(r.has(FaultKind::NearCutoff));
        assert!(r.has(FaultKind::LearnedCutoff));
    }

    #[test]
    fn learned_cutoff_is_a_notice() {
        let mut d = FaultDetector::new();
        let b = battery(70.0, Some(11.6));
        let mut i = input(0.0, &b);
        i.learned.cutoff_pct = Some(20.0);
        let r = d.evaluate(&i, &th());
        assert_eq!(r.faults.len(), 1);
        assert_eq!(r.faults[0].kind, FaultKind::LearnedCutoff);
        assert_eq!(r.faults[0].level, Level::Notice);
    }

    #[test]
    fn design_floor_assumes_nominal_until_proven() {
        let d = FaultDetector::new();
        let b = battery(50.0, Some(11.4));
        let (floor, src) = d.voltage_floor(&b, &Learned::default(), &th()).unwrap();
        assert!((floor - 10.8 * NOMINAL_FLOOR_RATIO * 1.03).abs() < 1e-9, "{floor}");
        assert_eq!(src, "design");
    }

    #[test]
    fn near_full_reading_proves_design_is_minimum() {
        let mut d = FaultDetector::new();
        let mut b = battery(98.0, Some(12.6));
        b.voltage_min_design_v = Some(9.0); // 12.6 / 9.0 = 1.4
        d.evaluate(&input(0.0, &b), &th());
        let (floor, _) = d.voltage_floor(&b, &Learned::default(), &th()).unwrap();
        assert!((floor - 9.0 * 1.03).abs() < 1e-9, "{floor}");
    }

    #[test]
    fn learned_floor_wins_when_higher() {
        let d = FaultDetector::new();
        let b = battery(50.0, Some(11.4));
        let l = Learned { voltage_floor_v: Some(10.9), ..Default::default() };
        let (floor, src) = d.voltage_floor(&b, &l, &th()).unwrap();
        assert_eq!(floor, 10.9);
        assert_eq!(src, "learned");
    }

    #[test]
    fn no_voltage_fields_disable_sag() {
        let mut d = FaultDetector::new();
        let mut b = battery(50.0, None);
        b.voltage_min_design_v = None;
        assert!(d.voltage_floor(&b, &Learned::default(), &th()).is_none());
        let r = d.evaluate(&input(0.0, &b), &th());
        assert!(!r.has(FaultKind::VoltageSag));
    }

    #[test]
    fn sag_needs_confirmation() {
        let mut d = FaultDetector::new();
        let l = Learned { voltage_floor_v: Some(10.9), ..Default::default() };
        let b = battery(50.0, Some(10.85));
        let mut i = input(0.0, &b);
        i.learned = l;
        let r = d.evaluate(&i, &th());
        assert!(r.sag_suspect);
        assert!(!r.has(FaultKind::VoltageSag), "one dip is not a fault");
        i.t = 5.0;
        let r = d.evaluate(&i, &th());
        assert!(r.has(FaultKind::VoltageSag));
        assert_eq!(r.max_level(), Some(Level::Critical));
        // recovery clears it
        let ok = battery(50.0, Some(11.3));
        let mut i2 = input(10.0, &ok);
        i2.learned = l;
        let r = d.evaluate(&i2, &th());
        assert!(!r.has(FaultKind::VoltageSag));
        assert!(!r.sag_suspect);
    }

    #[test]
    fn percent_jump_detected() {
        let mut d = FaultDetector::new();
        let b = battery(40.0, Some(11.3));
        d.evaluate(&input(0.0, &b), &th());
        let b = battery(39.0, Some(11.3));
        d.evaluate(&input(20.0, &b), &th());
        // 40 → 31 in 40 s; 12 W on a 26 Wh pack explains ~0.5 points
        let b = battery(31.0, Some(11.2));
        let r = d.evaluate(&input(40.0, &b), &th());
        assert!(r.has(FaultKind::PercentJump));
        assert_eq!(
            r.faults.iter().find(|f| f.kind == FaultKind::PercentJump).unwrap().level,
            Level::Notice
        );
        // it stays listed for jump_hold_s, then goes away
        let b = battery(30.0, Some(11.2));
        assert!(d.evaluate(&input(300.0, &b), &th()).has(FaultKind::PercentJump));
        let b = battery(29.0, Some(11.2));
        assert!(!d.evaluate(&input(700.0, &b), &th()).has(FaultKind::PercentJump));
    }

    #[test]
    fn drain_explained_drop_is_not_a_jump() {
        let mut d = FaultDetector::new();
        // 26 Wh pack at 300 W (absurd but explains it): 6 points in 20 s
        let b = battery(40.0, Some(11.3));
        let mut i = input(0.0, &b);
        i.drain_rate = Some(300.0);
        d.evaluate(&i, &th());
        let b = battery(34.0, Some(11.3));
        let mut i = input(20.0, &b);
        i.drain_rate = Some(300.0);
        assert!(!d.evaluate(&i, &th()).has(FaultKind::PercentJump));
    }

    #[test]
    fn slow_decline_is_not_a_jump() {
        let mut d = FaultDetector::new();
        for k in 0..20 {
            let b = battery(60.0 - k as f64, Some(11.4));
            let r = d.evaluate(&input(k as f64 * 60.0, &b), &th());
            assert!(!r.has(FaultKind::PercentJump), "step {k}");
        }
    }

    /// The case that motivated pbd: a worn pack reads 20 % and dies because
    /// voltage under load sags below the cutoff. The warning must reach
    /// critical while the percentage still reads well above 0.
    #[test]
    fn replay_twenty_percent_death() {
        let mut d = FaultDetector::new();
        let th = th();
        // (seconds, %, volts): a worn 3-cell pack under load
        let samples = [
            (0.0, 27.0, 11.25),
            (20.0, 26.0, 11.20),
            (40.0, 25.0, 11.12),
            (60.0, 24.0, 11.05),
            (80.0, 23.0, 10.98),
            (100.0, 22.0, 10.90),
            (105.0, 22.0, 10.84),
            (110.0, 21.0, 10.80),
            (115.0, 20.0, 10.72),
            (120.0, 20.0, 10.60),
        ];
        // No learned data yet, design voltage is nominal: the first death is
        // only caught by the percentage/time rules, so give it a real cutoff
        // floor via the learned value from the previous identical death.
        let learned = Learned { cutoff_pct: Some(20.0), voltage_floor_v: Some(10.9), learned_at: Some(1) };
        let mut first_critical = None;
        for (t, pct, v) in samples {
            let b = battery(pct, Some(v));
            let mut i = input(t, &b);
            i.health = Some(0.46);
            i.learned = learned;
            let r = d.evaluate(&i, &th);
            if r.max_level() == Some(Level::Critical) && first_critical.is_none() {
                first_critical = Some((t, pct));
            }
        }
        let (t, pct) = first_critical.expect("must go critical");
        assert!(pct >= 20.0, "critical at {pct}% (t={t})");
        assert!(t <= 105.0, "critical by the second sagging sample, got t={t}");
    }

    /// Same death on a machine with no learned data but a firmware that
    /// reports the real minimum voltage: the design floor catches it.
    #[test]
    fn replay_twenty_percent_death_design_floor() {
        let mut d = FaultDetector::new();
        let th = th();
        // prove the design value is the minimum with a full reading first
        let mut full = battery(100.0, Some(12.6));
        full.voltage_min_design_v = Some(9.0);
        d.evaluate(&input(0.0, &full), &th);
        let mut first_critical = None;
        for (k, (pct, v)) in [(21.0, 9.6), (20.0, 9.4), (20.0, 9.25), (20.0, 9.2), (20.0, 9.1)]
            .into_iter()
            .enumerate()
        {
            let mut b = battery(pct, Some(v));
            b.voltage_min_design_v = Some(9.0);
            let r = d.evaluate(&input(100.0 + k as f64 * 5.0, &b), &th);
            if r.has(FaultKind::VoltageSag) && first_critical.is_none() {
                first_critical = Some(pct);
            }
        }
        assert_eq!(first_critical, Some(20.0));
    }

    #[test]
    fn learned_merge_only_raises() {
        let a = Learned { cutoff_pct: Some(20.0), voltage_floor_v: Some(10.9), learned_at: Some(1) };
        let b = Learned { cutoff_pct: Some(15.0), voltage_floor_v: Some(11.0), learned_at: Some(2) };
        let m = a.merge(b);
        assert_eq!(m.cutoff_pct, Some(20.0));
        assert_eq!(m.voltage_floor_v, Some(11.0));
        assert_eq!(m.learned_at, Some(2));
        assert_eq!(Learned::default().merge(a), a);
    }

    #[test]
    fn durations() {
        assert_eq!(fmt_duration(42.0), "42 s");
        assert_eq!(fmt_duration(22.0 * 60.0), "22 min");
        assert_eq!(fmt_duration(3900.0), "1 h 05 min");
    }
}
