//! Picking the profile: an ordered rule list (first match wins) and hysteresis.

use crate::config::Config;
use crate::faults::{fmt_duration, FaultKind, FaultReport, Level};
use crate::profile::Profile;

/// Which rule produced a decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rule {
    Hold,
    OnAc,
    Fault,
    LowBattery,
    Worn,
    Default,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Decision {
    pub profile: Profile,
    pub rule: Rule,
    pub reason: String,
}

#[derive(Debug, Clone)]
pub struct ModeInput<'a> {
    /// A manual or application hold: the profile and a description of it.
    pub hold: Option<(Profile, String)>,
    pub on_ac: bool,
    pub has_battery: bool,
    pub faults: &'a FaultReport,
    pub critical_warning: bool,
    pub time_left_s: Option<f64>,
    pub drain_settled: bool,
    /// Charge rescaled to the learned cutoff.
    pub effective_pct: Option<f64>,
    pub health: Option<f64>,
}

/// Faults that force power-saver (rule 3): anything at warning level or
/// above, plus a percentage jump (the % can't be trusted). Wear and the
/// learned-cutoff notice are handled by later rules instead.
fn forcing_faults(f: &FaultReport) -> Vec<FaultKind> {
    let mut kinds: Vec<FaultKind> = f
        .faults
        .iter()
        .filter(|x| x.level >= Level::Warning || x.kind == FaultKind::PercentJump)
        .map(|x| x.kind)
        .collect();
    kinds.sort();
    kinds.dedup();
    kinds
}

fn battery_summary(input: &ModeInput<'_>) -> String {
    match (input.time_left_s.filter(|_| input.drain_settled), input.effective_pct) {
        (Some(tl), _) => format!("on battery, {} left", fmt_duration(tl)),
        (None, Some(p)) => format!("on battery, {p:.0}% charge"),
        (None, None) => "on battery".into(),
    }
}

pub fn decide(input: &ModeInput<'_>, cfg: &Config) -> Decision {
    let d = |profile, rule, reason: String| Decision { profile, rule, reason };
    let th = &cfg.thresholds;

    if let Some((p, why)) = &input.hold {
        return d(*p, Rule::Hold, why.clone());
    }
    if input.on_ac || !input.has_battery {
        let why = if input.has_battery { "on AC power" } else { "no battery" };
        return d(cfg.profiles.ac, Rule::OnAc, why.into());
    }
    let forcing = forcing_faults(input.faults);
    if !forcing.is_empty() || input.critical_warning {
        let why = if forcing.is_empty() {
            "on battery, critical warning".to_string()
        } else {
            let names: Vec<&str> = forcing.iter().map(|k| k.as_str()).collect();
            format!("on battery, fault: {}", names.join(", "))
        };
        return d(Profile::PowerSaver, Rule::Fault, why);
    }
    let tl = input.time_left_s.filter(|_| input.drain_settled);
    if let Some(t) = tl
        && t < th.low_time_left_min * 60.0
    {
        return d(Profile::PowerSaver, Rule::LowBattery, format!("on battery, {} left", fmt_duration(t)));
    }
    if let Some(p) = input.effective_pct
        && p < th.low_charge_pct
    {
        return d(Profile::PowerSaver, Rule::LowBattery, format!("on battery, {p:.0}% charge"));
    }
    if let Some(h) = input.health
        && h < th.worn_health
    {
        let p = cfg.profiles.battery.min(Profile::Balanced);
        return d(
            p,
            Rule::Worn,
            format!("{}; worn battery ({:.0}% health), at most balanced", battery_summary(input), h * 100.0),
        );
    }
    d(cfg.profiles.battery, Rule::Default, battery_summary(input))
}

/// A new automatic target must stay wanted for `hold_s` before it applies.
#[derive(Debug, Clone, Default)]
pub struct Hysteresis {
    applied: Option<Profile>,
    pending: Option<(Profile, f64)>,
}

impl Hysteresis {
    pub fn applied(&self) -> Option<Profile> {
        self.applied
    }

    /// Feed the current target. Returns `Some` when it must be applied now.
    /// `immediate` skips the wait (manual changes, critical faults, start-up).
    pub fn update(&mut self, target: Profile, now: f64, hold_s: f64, immediate: bool) -> Option<Profile> {
        if self.applied == Some(target) {
            self.pending = None;
            return None;
        }
        if immediate || self.applied.is_none() {
            self.applied = Some(target);
            self.pending = None;
            return Some(target);
        }
        match self.pending {
            Some((p, since)) if p == target => {
                if now - since >= hold_s {
                    self.applied = Some(target);
                    self.pending = None;
                    Some(target)
                } else {
                    None
                }
            }
            _ => {
                self.pending = Some((target, now));
                if hold_s <= 0.0 {
                    self.applied = Some(target);
                    self.pending = None;
                    return Some(target);
                }
                None
            }
        }
    }

    /// When the pending target becomes due, if any.
    pub fn deadline(&self, hold_s: f64) -> Option<f64> {
        self.pending.map(|(_, since)| since + hold_s)
    }

    pub fn pending(&self) -> Option<Profile> {
        self.pending.map(|p| p.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::faults::Fault;

    fn fault(kind: FaultKind, level: Level) -> Fault {
        Fault { kind, level, message: String::new() }
    }

    fn base(faults: &FaultReport) -> ModeInput<'_> {
        ModeInput {
            hold: None,
            on_ac: false,
            has_battery: true,
            faults,
            critical_warning: false,
            time_left_s: Some(3.0 * 3600.0),
            drain_settled: true,
            effective_pct: Some(70.0),
            health: Some(0.9),
        }
    }

    #[test]
    fn rule1_hold_wins_over_everything() {
        let f = FaultReport { faults: vec![fault(FaultKind::VoltageSag, Level::Critical)], sag_suspect: false };
        let mut i = base(&f);
        i.hold = Some((Profile::Performance, "manual hold".into()));
        i.on_ac = true;
        let d = decide(&i, &Config::default());
        assert_eq!((d.profile, d.rule), (Profile::Performance, Rule::Hold));
        assert_eq!(d.reason, "manual hold");
    }

    #[test]
    fn rule2_on_ac() {
        let f = FaultReport::default();
        let mut i = base(&f);
        i.on_ac = true;
        i.effective_pct = Some(5.0);
        let mut cfg = Config::default();
        cfg.profiles.ac = Profile::Performance;
        let d = decide(&i, &cfg);
        assert_eq!((d.profile, d.rule), (Profile::Performance, Rule::OnAc));
        assert_eq!(d.reason, "on AC power");
    }

    #[test]
    fn no_battery_counts_as_ac() {
        let f = FaultReport::default();
        let mut i = base(&f);
        i.has_battery = false;
        assert_eq!(decide(&i, &Config::default()).rule, Rule::OnAc);
    }

    #[test]
    fn rule3_fault_or_critical_warning() {
        let f = FaultReport { faults: vec![fault(FaultKind::FastDrain, Level::Warning)], sag_suspect: false };
        let d = decide(&base(&f), &Config::default());
        assert_eq!((d.profile, d.rule), (Profile::PowerSaver, Rule::Fault));
        assert!(d.reason.contains("fast-drain"), "{}", d.reason);

        let f = FaultReport { faults: vec![fault(FaultKind::PercentJump, Level::Notice)], sag_suspect: false };
        assert_eq!(decide(&base(&f), &Config::default()).rule, Rule::Fault);

        let f = FaultReport::default();
        let mut i = base(&f);
        i.critical_warning = true;
        assert_eq!(decide(&i, &Config::default()).rule, Rule::Fault);
    }

    #[test]
    fn wear_and_learned_notices_do_not_force_power_saver() {
        let f = FaultReport {
            faults: vec![
                fault(FaultKind::WornBattery, Level::Notice),
                fault(FaultKind::LearnedCutoff, Level::Notice),
            ],
            sag_suspect: false,
        };
        let mut i = base(&f);
        i.health = Some(0.5);
        let mut cfg = Config::default();
        cfg.profiles.battery = Profile::Performance;
        let d = decide(&i, &cfg);
        assert_eq!((d.profile, d.rule), (Profile::Balanced, Rule::Worn));
    }

    #[test]
    fn rule4_low_time_or_charge() {
        let f = FaultReport::default();
        let mut i = base(&f);
        i.time_left_s = Some(22.0 * 60.0);
        let d = decide(&i, &Config::default());
        assert_eq!((d.profile, d.rule), (Profile::PowerSaver, Rule::LowBattery));
        assert_eq!(d.reason, "on battery, 22 min left");

        let mut i = base(&f);
        i.effective_pct = Some(18.0);
        let d = decide(&i, &Config::default());
        assert_eq!(d.rule, Rule::LowBattery);
        assert_eq!(d.reason, "on battery, 18% charge");
    }

    #[test]
    fn unsettled_time_left_is_ignored() {
        let f = FaultReport::default();
        let mut i = base(&f);
        i.time_left_s = Some(60.0);
        i.drain_settled = false;
        assert_eq!(decide(&i, &Config::default()).rule, Rule::Default);
    }

    #[test]
    fn rule5_worn_caps_at_balanced() {
        let f = FaultReport::default();
        let mut i = base(&f);
        i.health = Some(0.55);
        let mut cfg = Config::default();
        cfg.profiles.battery = Profile::Performance;
        let d = decide(&i, &cfg);
        assert_eq!(d.profile, Profile::Balanced);
        assert!(d.reason.contains("55%"), "{}", d.reason);
        // a power-saver default stays power-saver ("at most balanced")
        cfg.profiles.battery = Profile::PowerSaver;
        assert_eq!(decide(&i, &cfg).profile, Profile::PowerSaver);
    }

    #[test]
    fn rule6_default() {
        let f = FaultReport::default();
        let d = decide(&base(&f), &Config::default());
        assert_eq!((d.profile, d.rule), (Profile::Balanced, Rule::Default));
        assert_eq!(d.reason, "on battery, 3 h 00 min left");
        let mut i = base(&f);
        i.time_left_s = None;
        assert_eq!(decide(&i, &Config::default()).reason, "on battery, 70% charge");
    }

    #[test]
    fn hysteresis_waits_then_applies() {
        let mut h = Hysteresis::default();
        assert_eq!(h.update(Profile::Balanced, 0.0, 30.0, false), Some(Profile::Balanced), "first is immediate");
        assert_eq!(h.update(Profile::PowerSaver, 10.0, 30.0, false), None);
        assert_eq!(h.deadline(30.0), Some(40.0));
        assert_eq!(h.update(Profile::PowerSaver, 25.0, 30.0, false), None);
        assert_eq!(h.update(Profile::PowerSaver, 40.0, 30.0, false), Some(Profile::PowerSaver));
        assert_eq!(h.applied(), Some(Profile::PowerSaver));
        assert_eq!(h.deadline(30.0), None);
    }

    #[test]
    fn hysteresis_flapping_never_applies() {
        let mut h = Hysteresis::default();
        h.update(Profile::Balanced, 0.0, 30.0, false);
        for k in 1..20 {
            let p = if k % 2 == 0 { Profile::Balanced } else { Profile::PowerSaver };
            assert_eq!(h.update(p, k as f64 * 20.0, 30.0, false), None, "step {k}");
        }
        assert_eq!(h.applied(), Some(Profile::Balanced));
    }

    #[test]
    fn hysteresis_restarts_when_target_changes() {
        let mut h = Hysteresis::default();
        h.update(Profile::Balanced, 0.0, 30.0, false);
        h.update(Profile::PowerSaver, 10.0, 30.0, false);
        h.update(Profile::Performance, 20.0, 30.0, false);
        assert_eq!(h.update(Profile::Performance, 45.0, 30.0, false), None);
        assert_eq!(h.update(Profile::Performance, 50.0, 30.0, false), Some(Profile::Performance));
    }

    #[test]
    fn hysteresis_immediate() {
        let mut h = Hysteresis::default();
        h.update(Profile::Balanced, 0.0, 30.0, false);
        assert_eq!(h.update(Profile::Performance, 1.0, 30.0, true), Some(Profile::Performance));
        assert_eq!(h.update(Profile::Performance, 2.0, 30.0, true), None, "already applied");
    }
}
