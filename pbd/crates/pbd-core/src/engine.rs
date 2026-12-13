//! The whole daemon brain as one synchronous state machine.
//!
//! The daemon feeds it sysfs snapshots and D-Bus commands with the time, and
//! carries out the [`Effect`]s it returns. [`Engine::next_wakeup`] says when
//! it needs to be called again, so the daemon never polls on a fixed beat.

use crate::config::Config;
use crate::faults::{Fault, FaultDetector, FaultInput, FaultReport, Learned, Level};
use crate::health::health;
use crate::history::Sample;
use crate::mode::{decide, Decision, Hysteresis, ModeInput, Rule};
use crate::profile::Profile;
use crate::smoothing::DrainEstimator;
use crate::sysfs::Snapshot;
use crate::timeleft::{effective_percent, time_left_s, usable_level};
use crate::warnings::{Action, Shown, WarnEvent, WarningManager, WarningSettings};

/// Monotonic seconds (for timers; does not jump on suspend or clock changes)
/// and wall-clock Unix seconds (for logs and deadlines shown to people).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Time {
    pub mono: f64,
    pub wall: i64,
}

impl Time {
    pub fn wall_of(&self, mono: f64) -> i64 {
        self.wall + (mono - self.mono).round() as i64
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Effect {
    /// Write the profile to the backends; it is now the active profile.
    ApplyProfile(Profile),
    StatusChanged,
    HoldsChanged,
    /// PPD `ProfileReleased(cookie)`.
    HoldReleased(u32),
    WarningRaised { id: u32, level: Level, message: String, deadline_wall: Option<i64>, test: bool },
    WarningCleared(u32),
    Suspend { test: bool, reason: String },
    Record(Sample),
    LearnedChanged(Learned),
}

#[derive(Debug, Clone, PartialEq)]
pub enum Command {
    /// Manual choice with no expiry (PPD `ActiveProfile` setter, `pbctl set`).
    Set(Profile),
    /// Manual hold for `duration_s` (None = until `Auto`).
    Hold { profile: Profile, duration_s: Option<f64> },
    /// Drop manual choices and go back to the rules.
    Auto,
    /// PPD `HoldProfile`.
    AppHold { profile: Profile, reason: String, app_id: String, owner: String },
    /// PPD `ReleaseProfile`.
    AppRelease { cookie: u32 },
    /// A bus client went away: drop its holds.
    OwnerGone { owner: String },
    Respond { id: u32, action: Action },
    TestWarning { level: Level, real: bool },
    ForgetLearned,
    /// The machine woke from sleep.
    Resumed,
    Reload(Box<Config>),
}

#[derive(Debug, Clone, PartialEq)]
pub enum Reply {
    Ok,
    Cookie(u32),
    Id(u32),
}

#[derive(Debug, Clone, PartialEq)]
pub struct AppHold {
    pub cookie: u32,
    pub profile: Profile,
    pub reason: String,
    pub app_id: String,
    pub owner: String,
}

/// Everything frontends want to show.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Status {
    pub has_battery: bool,
    pub on_ac: bool,
    pub state: String,
    pub percent: Option<f64>,
    pub effective_percent: Option<f64>,
    pub voltage_v: Option<f64>,
    pub drain_w: Option<f64>,
    pub time_left_s: Option<f64>,
    pub health: Option<f64>,
    pub cycle_count: Option<u32>,
    pub faults: Vec<Fault>,
    pub profile: Option<Profile>,
    pub target: Option<Profile>,
    pub reason: String,
    pub hold: Option<String>,
    pub learned: Learned,
}

#[derive(Debug, Clone)]
struct ManualHold {
    profile: Profile,
    until: Option<f64>,
}

#[derive(Debug, Clone)]
pub struct Engine {
    cfg: Config,
    snapshot: Snapshot,
    est: DrainEstimator,
    detector: FaultDetector,
    report: FaultReport,
    hyst: Hysteresis,
    warnings: WarningManager,
    learned: Learned,
    manual: Option<ManualHold>,
    app_holds: Vec<AppHold>,
    next_cookie: u32,
    decision: Option<Decision>,
    status: Status,
    last_update: Option<f64>,
    last_record: Option<f64>,
    was_on_ac: Option<bool>,
}

impl Engine {
    pub fn new(cfg: Config, learned: Learned) -> Self {
        Self {
            est: DrainEstimator::new(cfg.timing.smoothing_window_s),
            warnings: WarningManager::new(WarningSettings::from_config(&cfg)),
            cfg,
            snapshot: Snapshot::default(),
            detector: FaultDetector::new(),
            report: FaultReport::default(),
            hyst: Hysteresis::default(),
            learned,
            manual: None,
            app_holds: vec![],
            next_cookie: 1,
            decision: None,
            status: Status::default(),
            last_update: None,
            last_record: None,
            was_on_ac: None,
        }
    }

    pub fn config(&self) -> &Config {
        &self.cfg
    }
    pub fn status(&self) -> &Status {
        &self.status
    }
    pub fn learned(&self) -> Learned {
        self.learned
    }
    pub fn app_holds(&self) -> &[AppHold] {
        &self.app_holds
    }
    pub fn active_profile(&self) -> Option<Profile> {
        self.hyst.applied()
    }
    pub fn shown_warnings(&self) -> Vec<Shown> {
        self.warnings.shown()
    }

    /// Warnings active or the battery low: history is flushed more often.
    pub fn is_low(&self) -> bool {
        !self.warnings.shown().is_empty()
            || self.status.effective_percent.is_some_and(|p| p < 30.0) && !self.status.on_ac
    }

    fn poll_interval(&self) -> Option<f64> {
        let t = &self.cfg.timing;
        if !self.status.has_battery {
            return None;
        }
        if self.status.on_ac {
            return Some(t.poll_ac_s);
        }
        let alert = self.report.sag_suspect
            || self.report.max_level().is_some_and(|l| l >= Level::Warning)
            || self.warnings.shown().iter().any(|w| w.level >= Level::Warning);
        Some(if alert { t.poll_warning_s } else { t.poll_battery_s })
    }

    /// When the engine next needs `update` (monotonic seconds); `None` = only
    /// on events (uevents, D-Bus calls).
    pub fn next_wakeup(&self) -> Option<f64> {
        let mut times = vec![];
        if let (Some(last), Some(iv)) = (self.last_update, self.poll_interval()) {
            times.push(last + iv);
        }
        times.extend(self.hyst.deadline(self.cfg.timing.hysteresis_s));
        times.extend(self.warnings.next_wakeup());
        if let Some(until) = self.manual.as_ref().and_then(|m| m.until) {
            times.push(until);
        }
        times.into_iter().reduce(f64::min)
    }

    /// A fresh sysfs reading.
    pub fn update(&mut self, snap: Snapshot, t: Time) -> Vec<Effect> {
        let mut fx = vec![];
        let on_ac = snap.on_ac();
        if self.was_on_ac.is_some_and(|w| w != on_ac) {
            self.est.reset();
            self.detector.reset_transient();
        }
        let ac_changed = self.was_on_ac != Some(on_ac);
        self.was_on_ac = Some(on_ac);
        self.snapshot = snap;
        let battery = self.snapshot.battery();

        if let Some(b) = &battery
            && !on_ac
        {
            self.est.push(t.mono, b.rate(), b.watts(), b.level());
        }
        self.report = match &battery {
            None => FaultReport::default(),
            Some(b) => {
                let (tl, h) = self.derived(b, on_ac);
                let input = FaultInput {
                    t: t.mono,
                    on_ac,
                    battery: b,
                    drain_rate: self.est.rate(),
                    drain_watts: self.est.watts().or(b.watts()),
                    drain_settled: self.est.is_settled(),
                    time_left_s: tl,
                    health: h,
                    learned: self.learned,
                };
                self.detector.evaluate(&input, &self.cfg.thresholds)
            }
        };

        if let Some(b) = &battery {
            let interval = self.poll_interval().unwrap_or(self.cfg.timing.poll_ac_s);
            let due = self.last_record.is_none_or(|r| t.mono - r >= interval * 0.9);
            if due || ac_changed {
                self.last_record = Some(t.mono);
                fx.push(Effect::Record(Sample {
                    t: t.wall,
                    pct: b.percent(),
                    voltage_v: b.voltage_v,
                    power_w: b.watts(),
                    on_ac,
                }));
            }
        }
        self.last_update = Some(t.mono);
        self.evaluate(t, false, &mut fx);
        fx
    }

    fn derived(&self, b: &crate::sysfs::BatteryReading, on_ac: bool) -> (Option<f64>, Option<f64>) {
        let h = health(b.full(), b.design());
        if on_ac {
            return (None, h);
        }
        let tl = match (b.level(), b.full()) {
            (Some(l), Some(f)) => time_left_s(usable_level(l, f, self.learned.cutoff_pct), self.est.rate()),
            _ => None,
        };
        (tl, h)
    }

    /// Precedence: a timed `pbctl hold` > application holds (PPD
    /// `HoldProfile`, which override the user's choice until released) >
    /// the user's choice (`Set` / the `ActiveProfile` setter).
    fn effective_hold(&mut self, now: f64, fx: &mut Vec<Effect>) -> Option<(Profile, String)> {
        if self.manual.as_ref().is_some_and(|m| m.until.is_some_and(|u| now >= u)) {
            self.manual = None;
            fx.push(Effect::HoldsChanged);
        }
        if let Some(m) = &self.manual
            && let Some(u) = m.until
        {
            let why = format!("manual: {} for {}", m.profile, crate::faults::fmt_duration(u - now));
            return Some((m.profile, why));
        }
        // PPD semantics: power-saver holds win over performance holds.
        let app = self
            .app_holds
            .iter()
            .find(|h| h.profile == Profile::PowerSaver)
            .or_else(|| self.app_holds.first());
        if let Some(h) = app {
            return Some((h.profile, format!("held by {}: {}", h.app_id, h.reason)));
        }
        self.manual.as_ref().map(|m| (m.profile, format!("manual: {}", m.profile)))
    }

    fn evaluate(&mut self, t: Time, manual_change: bool, fx: &mut Vec<Effect>) {
        let on_ac = self.snapshot.on_ac();
        let battery = self.snapshot.battery();

        for e in self.warnings.update(t.mono, on_ac, &self.report) {
            fx.push(self.convert(e, t));
        }

        let (tl, h) = battery.as_ref().map(|b| self.derived(b, on_ac)).unwrap_or((None, None));
        let pct = battery.as_ref().and_then(|b| b.percent());
        let eff = pct.map(|p| effective_percent(p, self.learned.cutoff_pct));
        let hold = self.effective_hold(t.mono, fx);
        let input = ModeInput {
            hold,
            on_ac,
            has_battery: battery.is_some(),
            faults: &self.report,
            critical_warning: self.warnings.has_critical(),
            time_left_s: tl,
            drain_settled: self.est.is_settled(),
            effective_pct: eff,
            health: h,
        };
        let d = decide(&input, &self.cfg);
        let critical = d.rule == Rule::Fault
            && (self.report.max_level() == Some(Level::Critical) || self.warnings.has_critical());
        let immediate = manual_change || critical || d.rule == Rule::Hold;
        if let Some(p) = self.hyst.update(d.profile, t.mono, self.cfg.timing.hysteresis_s, immediate) {
            fx.push(Effect::ApplyProfile(p));
        }

        let status = Status {
            has_battery: battery.is_some(),
            on_ac,
            state: battery
                .as_ref()
                .and_then(|b| b.status)
                .map(|s| s.as_str().to_string())
                .unwrap_or_else(|| if battery.is_some() { "Unknown" } else { "No battery" }.into()),
            percent: pct,
            effective_percent: eff,
            voltage_v: battery.as_ref().and_then(|b| b.voltage_v),
            drain_w: if on_ac { None } else { self.est.watts().or(battery.as_ref().and_then(|b| b.watts())) },
            time_left_s: tl.filter(|_| self.est.is_settled()),
            health: h,
            cycle_count: battery.as_ref().and_then(|b| b.cycle_count),
            faults: self.report.faults.clone(),
            profile: self.hyst.applied(),
            target: Some(d.profile),
            reason: d.reason.clone(),
            hold: input.hold.as_ref().map(|h| h.1.clone()),
            learned: self.learned,
        };
        self.decision = Some(d);
        if status != self.status {
            self.status = status;
            fx.push(Effect::StatusChanged);
        }
    }

    fn convert(&self, e: WarnEvent, t: Time) -> Effect {
        match e {
            WarnEvent::Raised { id, level, message, deadline } => {
                let test = self.warnings.shown().iter().any(|s| s.id == id && s.test);
                Effect::WarningRaised { id, level, message, deadline_wall: deadline.map(|d| t.wall_of(d)), test }
            }
            WarnEvent::Cleared { id } => Effect::WarningCleared(id),
            WarnEvent::Suspend { test, reason } => Effect::Suspend { test, reason },
        }
    }

    /// Re-evaluate without new sysfs data (timers that are not poll timers).
    pub fn tick(&mut self, t: Time) -> Vec<Effect> {
        let mut fx = vec![];
        self.evaluate(t, false, &mut fx);
        fx
    }

    pub fn command(&mut self, cmd: Command, t: Time) -> (Result<Reply, String>, Vec<Effect>) {
        let mut fx = vec![];
        let mut reply = Ok(Reply::Ok);
        let mut manual_change = false;
        match cmd {
            Command::Set(p) => {
                self.manual = Some(ManualHold { profile: p, until: None });
                for h in self.app_holds.drain(..) {
                    fx.push(Effect::HoldReleased(h.cookie));
                }
                fx.push(Effect::HoldsChanged);
                manual_change = true;
            }
            Command::Hold { profile, duration_s } => {
                self.manual = Some(ManualHold { profile, until: duration_s.map(|d| t.mono + d) });
                fx.push(Effect::HoldsChanged);
                manual_change = true;
            }
            Command::Auto => {
                self.manual = None;
                fx.push(Effect::HoldsChanged);
                manual_change = true;
            }
            Command::AppHold { profile, reason, app_id, owner } => {
                if profile == Profile::Balanced {
                    return (Err("only performance and power-saver can be held".into()), fx);
                }
                let cookie = self.next_cookie;
                self.next_cookie += 1;
                self.app_holds.push(AppHold { cookie, profile, reason, app_id, owner });
                fx.push(Effect::HoldsChanged);
                reply = Ok(Reply::Cookie(cookie));
                manual_change = true;
            }
            Command::AppRelease { cookie } => {
                let before = self.app_holds.len();
                self.app_holds.retain(|h| h.cookie != cookie);
                if self.app_holds.len() == before {
                    return (Err(format!("no hold with cookie {cookie}")), fx);
                }
                fx.push(Effect::HoldReleased(cookie));
                fx.push(Effect::HoldsChanged);
                manual_change = true;
            }
            Command::OwnerGone { owner } => {
                let (gone, keep): (Vec<_>, Vec<_>) =
                    std::mem::take(&mut self.app_holds).into_iter().partition(|h| h.owner == owner);
                self.app_holds = keep;
                if gone.is_empty() {
                    return (Ok(Reply::Ok), fx);
                }
                for h in gone {
                    fx.push(Effect::HoldReleased(h.cookie));
                }
                fx.push(Effect::HoldsChanged);
                manual_change = true;
            }
            Command::Respond { id, action } => match self.warnings.respond(id, action, t.mono) {
                Ok(events) => {
                    for e in events {
                        fx.push(self.convert(e, t));
                    }
                }
                Err(e) => return (Err(e), fx),
            },
            Command::TestWarning { level, real } => {
                let (id, events) = self.warnings.test(level, real, t.mono);
                for e in events {
                    fx.push(self.convert(e, t));
                }
                reply = Ok(Reply::Id(id));
            }
            Command::ForgetLearned => {
                self.learned = Learned::default();
                fx.push(Effect::LearnedChanged(self.learned));
            }
            Command::Resumed => {
                for e in self.warnings.reset() {
                    fx.push(self.convert(e, t));
                }
                self.est.reset();
                self.detector.reset_transient();
            }
            Command::Reload(cfg) => {
                self.est.set_window(cfg.timing.smoothing_window_s);
                self.warnings.set_settings(WarningSettings::from_config(&cfg));
                self.cfg = *cfg;
                manual_change = true;
            }
        }
        self.evaluate(t, manual_change, &mut fx);
        (reply, fx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sysfs::{BatteryReading, ChargeStatus, Supply};

    /// A 26 Wh (worn, design 57 Wh) 3-cell pack.
    fn snap(pct: f64, volts: f64, watts: f64, ac: bool) -> Snapshot {
        Snapshot::from_supplies(vec![
            Supply::Battery(BatteryReading {
                name: "BAT0".into(),
                capacity: Some(pct),
                status: Some(if ac { ChargeStatus::Charging } else { ChargeStatus::Discharging }),
                voltage_v: Some(volts),
                voltage_min_design_v: Some(10.8),
                power_w: Some(watts),
                energy_now_wh: Some(26.0 * pct / 100.0),
                energy_full_wh: Some(26.0),
                energy_full_design_wh: Some(57.0),
                ..Default::default()
            }),
            Supply::Ac { name: "AC".into(), online: ac },
        ])
    }

    fn healthy(pct: f64, watts: f64, ac: bool) -> Snapshot {
        let mut s = snap(pct, 11.6, watts, ac);
        s.batteries[0].energy_full_design_wh = Some(27.0);
        s
    }

    fn at(s: f64) -> Time {
        Time { mono: s, wall: 1_700_000_000 + s as i64 }
    }

    fn applied(fx: &[Effect]) -> Vec<Profile> {
        fx.iter().filter_map(|e| if let Effect::ApplyProfile(p) = e { Some(*p) } else { None }).collect()
    }

    fn raised(fx: &[Effect]) -> Vec<(u32, Level)> {
        fx.iter()
            .filter_map(|e| if let Effect::WarningRaised { id, level, .. } = e { Some((*id, *level)) } else { None })
            .collect()
    }

    fn suspends(fx: &[Effect]) -> Vec<bool> {
        fx.iter().filter_map(|e| if let Effect::Suspend { test, .. } = e { Some(*test) } else { None }).collect()
    }

    #[test]
    fn no_battery_is_idle() {
        let mut e = Engine::new(Config::default(), Learned::default());
        let s = Snapshot::from_supplies(vec![Supply::Ac { name: "AC".into(), online: true }]);
        let fx = e.update(s, at(0.0));
        assert_eq!(applied(&fx), vec![Profile::Balanced]);
        assert!(!fx.iter().any(|f| matches!(f, Effect::Record(_))));
        assert_eq!(e.next_wakeup(), None, "no timers at all");
        assert_eq!(e.status().state, "No battery");
    }

    #[test]
    fn poll_intervals_follow_state() {
        let mut e = Engine::new(Config::default(), Learned::default());
        e.update(healthy(80.0, 8.0, true), at(0.0));
        assert_eq!(e.next_wakeup(), Some(60.0));
        e.update(healthy(80.0, 8.0, false), at(1.0));
        assert_eq!(e.next_wakeup(), Some(21.0));
        let _ = e.command(Command::TestWarning { level: Level::Warning, real: false }, at(2.0));
        assert_eq!(e.next_wakeup(), Some(6.0), "5 s while a warning is active");
    }

    #[test]
    fn battery_default_profile_and_reason() {
        let mut e = Engine::new(Config::default(), Learned::default());
        let mut t = 0.0;
        while t <= 60.0 {
            e.update(healthy(80.0, 8.0, false), at(t));
            t += 20.0;
        }
        let st = e.status();
        assert_eq!(st.profile, Some(Profile::Balanced));
        assert!(st.reason.starts_with("on battery, 2 h 36 min left"), "{}", st.reason);
        assert_eq!(st.drain_w, Some(8.0));
        assert!((st.time_left_s.unwrap() - 26.0 * 0.8 / 8.0 * 3600.0).abs() < 1.0);
    }

    #[test]
    fn plug_in_applies_after_hysteresis() {
        let mut cfg = Config::default();
        cfg.profiles.ac = Profile::Performance;
        let mut e = Engine::new(cfg, Learned::default());
        assert_eq!(applied(&e.update(healthy(80.0, 8.0, false), at(0.0))), vec![Profile::Balanced]);
        assert!(applied(&e.update(healthy(80.0, 0.0, true), at(10.0))).is_empty());
        assert_eq!(e.next_wakeup(), Some(40.0));
        assert!(applied(&e.tick(at(30.0))).is_empty());
        assert_eq!(applied(&e.tick(at(40.0))), vec![Profile::Performance]);
    }

    #[test]
    fn manual_set_hold_auto() {
        let mut e = Engine::new(Config::default(), Learned::default());
        e.update(healthy(80.0, 8.0, false), at(0.0));
        let (r, fx) = e.command(Command::Set(Profile::Performance), at(1.0));
        assert_eq!(r, Ok(Reply::Ok));
        assert_eq!(applied(&fx), vec![Profile::Performance], "manual is immediate");
        assert_eq!(e.status().reason, "manual: performance");
        let (_, fx) = e.command(Command::Auto, at(2.0));
        assert_eq!(applied(&fx), vec![Profile::Balanced]);
        let (_, fx) = e.command(
            Command::Hold { profile: Profile::PowerSaver, duration_s: Some(600.0) },
            at(3.0),
        );
        assert_eq!(applied(&fx), vec![Profile::PowerSaver]);
        assert!(e.status().reason.starts_with("manual: power-saver for 10 min"));
        assert_eq!(e.next_wakeup(), Some(20.0), "the next poll comes before the hold expiry");
        let fx = e.tick(at(603.0));
        assert!(fx.contains(&Effect::HoldsChanged));
        assert_eq!(e.status().hold, None);
        // the hold expired; back to rules (subject to hysteresis)
        assert!(applied(&fx).is_empty());
        assert_eq!(applied(&e.tick(at(633.0))), vec![Profile::Balanced]);
    }

    #[test]
    fn app_holds_follow_ppd_semantics() {
        let mut e = Engine::new(Config::default(), Learned::default());
        e.update(healthy(80.0, 8.0, false), at(0.0));
        let hold = |p: Profile, owner: &str| Command::AppHold {
            profile: p,
            reason: "game".into(),
            app_id: "org.example.App".into(),
            owner: owner.into(),
        };
        assert!(e.command(hold(Profile::Balanced, ":1.5"), at(1.0)).0.is_err());
        let (r, fx) = e.command(hold(Profile::Performance, ":1.5"), at(1.0));
        assert_eq!(r, Ok(Reply::Cookie(1)));
        assert_eq!(applied(&fx), vec![Profile::Performance]);
        let (_, fx) = e.command(hold(Profile::PowerSaver, ":1.6"), at(2.0));
        assert_eq!(applied(&fx), vec![Profile::PowerSaver], "power-saver wins");
        let (_, fx) = e.command(Command::OwnerGone { owner: ":1.6".into() }, at(3.0));
        assert!(fx.contains(&Effect::HoldReleased(2)));
        assert_eq!(applied(&fx), vec![Profile::Performance]);
        assert!(e.command(Command::AppRelease { cookie: 9 }, at(4.0)).0.is_err());
        let (_, fx) = e.command(Command::Set(Profile::Balanced), at(5.0));
        assert!(fx.contains(&Effect::HoldReleased(1)), "a user choice releases app holds");
        assert!(e.app_holds().is_empty());
    }

    #[test]
    fn app_hold_overrides_user_choice_until_released() {
        let mut e = Engine::new(Config::default(), Learned::default());
        e.update(healthy(80.0, 8.0, false), at(0.0));
        let _ = e.command(Command::Set(Profile::Performance), at(1.0));
        let (r, fx) = e.command(
            Command::AppHold {
                profile: Profile::PowerSaver,
                reason: "battery saver".into(),
                app_id: "org.gnome.Shell".into(),
                owner: ":1.9".into(),
            },
            at(2.0),
        );
        assert_eq!(applied(&fx), vec![Profile::PowerSaver]);
        let Ok(Reply::Cookie(c)) = r else { panic!() };
        let (_, fx) = e.command(Command::AppRelease { cookie: c }, at(3.0));
        assert_eq!(applied(&fx), vec![Profile::Performance], "back to the user's choice");
        // but a timed manual hold beats app holds
        let _ = e.command(
            Command::AppHold { profile: Profile::PowerSaver, reason: "x".into(), app_id: "a".into(), owner: ":1.9".into() },
            at(4.0),
        );
        let (_, fx) = e.command(Command::Hold { profile: Profile::Performance, duration_s: Some(60.0) }, at(5.0));
        assert_eq!(applied(&fx), vec![Profile::Performance]);
    }

    /// The motivating case, end to end: a worn pack that died at 20 % / 10.9 V
    /// last time. This session it reads 27 % and sags under load. The engine
    /// must go critical, switch to power-saver at once, count down and suspend,
    /// all while the percentage still reads ≥ 20 %.
    #[test]
    fn replay_twenty_percent_death_end_to_end() {
        let learned = Learned { cutoff_pct: Some(20.0), voltage_floor_v: Some(10.9), learned_at: Some(1) };
        let mut e = Engine::new(Config::default(), learned);
        // (%, volts, watts): heavy load on a dying pack
        let trace = [
            (30.0, 11.30, 25.0),
            (29.0, 11.22, 26.0),
            (28.0, 11.10, 27.0),
            (27.0, 10.98, 28.0),
            (27.0, 10.89, 30.0),
            (26.0, 10.85, 30.0),
            (26.0, 10.82, 30.0),
            (25.0, 10.80, 30.0),
        ];
        let mut t = 0.0;
        let mut first_critical = None;
        let mut power_saver_at = None;
        let mut suspended_at = None;
        let mut i = 0;
        while t < 400.0 && suspended_at.is_none() {
            let (pct, v, w) = trace[i.min(trace.len() - 1)];
            i += 1;
            let fx = e.update(snap(pct, v, w, false), at(t));
            if first_critical.is_none() && raised(&fx).iter().any(|r| r.1 == Level::Critical) {
                first_critical = Some((t, pct));
            }
            if power_saver_at.is_none() && applied(&fx).contains(&Profile::PowerSaver) {
                power_saver_at = Some(t);
            }
            if suspends(&fx) == vec![false] {
                suspended_at = Some((t, pct));
            }
            t = e.next_wakeup().unwrap();
        }
        let (tc, pc) = first_critical.expect("critical warning");
        assert!(pc >= 20.0, "critical at {pc}%");
        // 30 % with a learned 20 % cutoff is 12.5 % effective: power-saver from the start
        assert!(power_saver_at.is_some_and(|p| p <= tc), "power-saver by the critical at the latest");
        assert_eq!(e.active_profile(), Some(Profile::PowerSaver));
        let (ts, ps) = suspended_at.expect("suspend");
        assert!(ps >= 20.0, "suspended at {ps}%, before the % reached 0");
        assert!((ts - tc - 60.0).abs() < 5.1, "after the 60 s countdown (critical {tc}, suspend {ts})");
    }

    /// Anti-goal: heavy work with real charge left must never suspend, and
    /// must not repeat popups.
    #[test]
    fn heavy_load_with_charge_left_only_warns() {
        let mut e = Engine::new(Config::default(), Learned::default());
        let mut t = 0.0;
        let mut pct: f64 = 90.0;
        let mut warnings = 0;
        while t < 3600.0 && pct > 35.0 {
            // 90 W on a 26 Wh pack (lasts ~17 min at full charge)
            let fx = e.update(healthy(pct, 90.0, false), at(t));
            assert!(suspends(&fx).is_empty(), "suspended at {pct}%");
            warnings += raised(&fx).iter().filter(|r| r.1 == Level::Warning).count();
            assert!(!raised(&fx).iter().any(|r| r.1 == Level::Critical), "critical at {pct}%");
            let next = e.next_wakeup().unwrap();
            pct -= (next - t) * 90.0 / 3600.0 / 26.0 * 100.0;
            t = next;
        }
        assert!((1..=2).contains(&warnings), "fast-drain warning shown {warnings} times");
    }

    #[test]
    fn plugging_in_cancels_countdown() {
        let mut e = Engine::new(Config::default(), Learned::default());
        let mut fx = vec![];
        for k in 0..4 {
            fx.extend(e.update(healthy(2.0, 8.0, false), at(k as f64 * 5.0)));
        }
        let id = raised(&fx).iter().find(|r| r.1 == Level::Critical).expect("critical").0;
        let fx = e.update(healthy(2.0, 0.0, true), at(30.0));
        assert!(fx.contains(&Effect::WarningCleared(id)));
        let fx = e.tick(at(90.0));
        assert!(suspends(&fx).is_empty());
    }

    #[test]
    fn test_warning_never_really_suspends_without_real() {
        let mut e = Engine::new(Config::default(), Learned::default());
        e.update(healthy(80.0, 8.0, false), at(0.0));
        let (r, fx) = e.command(Command::TestWarning { level: Level::Critical, real: false }, at(1.0));
        let Ok(Reply::Id(id)) = r else { panic!("{r:?}") };
        let deadline = fx.iter().find_map(|f| match f {
            Effect::WarningRaised { id: i, deadline_wall, test, .. } if *i == id => {
                assert!(*test);
                *deadline_wall
            }
            _ => None,
        });
        assert_eq!(deadline, Some(1_700_000_061));
        let fx = e.tick(at(61.0));
        assert_eq!(suspends(&fx), vec![true]);
    }

    #[test]
    fn respond_to_warning() {
        let mut e = Engine::new(Config::default(), Learned::default());
        e.update(healthy(80.0, 8.0, false), at(0.0));
        let (r, _) = e.command(Command::TestWarning { level: Level::Warning, real: false }, at(1.0));
        let Ok(Reply::Id(id)) = r else { panic!() };
        let (r, fx) = e.command(Command::Respond { id, action: Action::Dismiss }, at(2.0));
        assert_eq!(r, Ok(Reply::Ok));
        assert!(fx.contains(&Effect::WarningCleared(id)));
        assert!(e.command(Command::Respond { id, action: Action::Dismiss }, at(3.0)).0.is_err());
    }

    #[test]
    fn records_samples_at_poll_cadence() {
        let mut e = Engine::new(Config::default(), Learned::default());
        let mut n = 0;
        for k in 0..60 {
            // uevents every second must not produce a record every second
            let fx = e.update(healthy(80.0, 8.0, false), at(k as f64));
            n += fx.iter().filter(|f| matches!(f, Effect::Record(_))).count();
        }
        assert_eq!(n, 4, "one per ~20 s (0, 18, 36, 54 with the 10 % tolerance)");
    }

    #[test]
    fn forget_learned() {
        let l = Learned { cutoff_pct: Some(20.0), voltage_floor_v: Some(10.9), learned_at: Some(1) };
        let mut e = Engine::new(Config::default(), l);
        e.update(healthy(50.0, 8.0, false), at(0.0));
        assert_eq!(e.status().effective_percent, Some(37.5));
        let (_, fx) = e.command(Command::ForgetLearned, at(1.0));
        assert!(fx.contains(&Effect::LearnedChanged(Learned::default())));
        assert_eq!(e.status().effective_percent, Some(50.0));
    }

    #[test]
    fn reload_changes_rules() {
        let mut e = Engine::new(Config::default(), Learned::default());
        e.update(healthy(80.0, 8.0, false), at(0.0));
        let mut cfg = Config::default();
        cfg.profiles.battery = Profile::PowerSaver;
        let (_, fx) = e.command(Command::Reload(Box::new(cfg)), at(1.0));
        assert_eq!(applied(&fx), vec![Profile::PowerSaver]);
    }

    #[test]
    fn resume_does_not_fire_stale_countdown() {
        let mut e = Engine::new(Config::default(), Learned::default());
        for k in 0..3 {
            e.update(healthy(2.0, 8.0, false), at(k as f64 * 5.0));
        }
        assert!(e.warnings.has_critical());
        let (_, mut fx) = e.command(Command::Resumed, at(20.0));
        fx.extend(e.update(healthy(2.0, 8.0, false), at(21.0)));
        assert!(suspends(&fx).is_empty(), "fresh countdown after resume");
        let deadline = fx.iter().find_map(|f| match f {
            Effect::WarningRaised { level: Level::Critical, deadline_wall, .. } => *deadline_wall,
            _ => None,
        });
        assert_eq!(deadline, Some(at(80.0).wall), "a new 60 s countdown from the resume");
    }
}
