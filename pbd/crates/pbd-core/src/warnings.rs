//! Warnings, the critical countdown and the suspend decision.
//!
//! The countdown lives here (in the daemon), not in any frontend, so a crashed
//! agent can't stop a suspend.
//!
//! * Notice: one per fault kind per boot; stays until dismissed or the fault goes.
//! * Warning: one slot; shown again once after `warning_repeat_s` if unanswered.
//! * Critical: countdown of `countdown_s`; suspend at 0 if still critical and
//!   unanswered. "Plug in" buys one more countdown, after which the warning is
//!   raised again (unanswered).
//! * A level is never raised twice within `rate_limit_s`, except critical.
//! * AC cancels every warning and countdown at once.

use crate::config::Config;
use crate::faults::{FaultKind, FaultReport, Level};
use std::collections::{BTreeSet, HashMap};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    PlugIn,
    Dismiss,
    SuspendNow,
}

impl Action {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "plug-in" | "plugin" | "plug_in" => Some(Action::PlugIn),
            "dismiss" => Some(Action::Dismiss),
            "suspend" | "suspend-now" => Some(Action::SuspendNow),
            _ => None,
        }
    }
    pub fn as_str(self) -> &'static str {
        match self {
            Action::PlugIn => "plug-in",
            Action::Dismiss => "dismiss",
            Action::SuspendNow => "suspend",
        }
    }
}

/// The actions a frontend should offer for a level.
pub fn actions_for(level: Level) -> &'static [Action] {
    match level {
        Level::Notice => &[Action::Dismiss],
        Level::Warning => &[Action::PlugIn, Action::Dismiss],
        Level::Critical => &[Action::PlugIn, Action::SuspendNow],
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum WarnEvent {
    Raised { id: u32, level: Level, message: String, deadline: Option<f64> },
    Cleared { id: u32 },
    /// `test` = log only, don't really suspend.
    Suspend { test: bool, reason: String },
}

#[derive(Debug, Clone, PartialEq)]
pub struct Shown {
    pub id: u32,
    pub level: Level,
    pub message: String,
    pub deadline: Option<f64>,
    pub test: bool,
}

#[derive(Debug, Clone)]
struct Slot {
    id: u32,
    level: Level,
    message: String,
    raised_at: f64,
    deadline: Option<f64>,
    shown: bool,
    answered: bool,
    repeated: bool,
    grace_until: Option<f64>,
}

#[derive(Debug, Clone)]
struct Notice {
    id: u32,
    kind: FaultKind,
    message: String,
}

#[derive(Debug, Clone)]
struct Test {
    id: u32,
    level: Level,
    deadline: Option<f64>,
    real: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WarningSettings {
    pub repeat_s: f64,
    pub rate_limit_s: f64,
    pub countdown_s: f64,
    pub auto_suspend: bool,
}

impl WarningSettings {
    pub fn from_config(c: &Config) -> Self {
        Self {
            repeat_s: c.timing.warning_repeat_s,
            rate_limit_s: c.timing.rate_limit_s,
            countdown_s: c.timing.countdown_s,
            auto_suspend: c.suspend.auto_suspend,
        }
    }
}

#[derive(Debug, Clone)]
pub struct WarningManager {
    s: WarningSettings,
    next_id: u32,
    slot: Option<Slot>,
    notices: Vec<Notice>,
    notices_shown: BTreeSet<FaultKind>,
    tests: Vec<Test>,
    last_raised: HashMap<Level, f64>,
    suspend_pending: bool,
    /// A notice or slot raise held back by the rate limit until this time.
    blocked_until: Option<f64>,
}

impl WarningManager {
    pub fn new(s: WarningSettings) -> Self {
        Self {
            s,
            next_id: 1,
            slot: None,
            notices: vec![],
            notices_shown: BTreeSet::new(),
            tests: vec![],
            last_raised: HashMap::new(),
            suspend_pending: false,
            blocked_until: None,
        }
    }

    pub fn set_settings(&mut self, s: WarningSettings) {
        self.s = s;
    }

    fn id(&mut self) -> u32 {
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1).max(1);
        id
    }

    fn allowed(&self, level: Level, now: f64) -> bool {
        level == Level::Critical
            || self.last_raised.get(&level).is_none_or(|t| now - t >= self.s.rate_limit_s)
    }

    /// Everything currently on screen, for frontends that start late.
    pub fn shown(&self) -> Vec<Shown> {
        let mut out = vec![];
        if let Some(s) = self.slot.as_ref().filter(|s| s.shown) {
            out.push(Shown {
                id: s.id,
                level: s.level,
                message: s.message.clone(),
                deadline: s.deadline,
                test: false,
            });
        }
        for n in &self.notices {
            out.push(Shown { id: n.id, level: Level::Notice, message: n.message.clone(), deadline: None, test: false });
        }
        for t in &self.tests {
            out.push(Shown { id: t.id, level: t.level, message: test_message(t.level), deadline: t.deadline, test: true });
        }
        out
    }

    fn block(&mut self, level: Level) {
        if let Some(t) = self.last_raised.get(&level) {
            let until = t + self.s.rate_limit_s;
            self.blocked_until = Some(self.blocked_until.map_or(until, |b: f64| b.min(until)));
        }
    }

    fn raise_slot(&mut self, now: f64, level: Level, message: String, ev: &mut Vec<WarnEvent>) {
        let id = self.id();
        let deadline = (level == Level::Critical).then_some(now + self.s.countdown_s);
        ev.push(WarnEvent::Raised { id, level, message: message.clone(), deadline });
        self.last_raised.insert(level, now);
        self.slot = Some(Slot {
            id,
            level,
            message,
            raised_at: now,
            deadline,
            shown: true,
            answered: false,
            repeated: false,
            grace_until: None,
        });
    }

    fn clear_slot(&mut self, ev: &mut Vec<WarnEvent>) {
        if let Some(s) = self.slot.take()
            && s.shown
        {
            ev.push(WarnEvent::Cleared { id: s.id });
        }
    }

    pub fn has_critical(&self) -> bool {
        self.slot.as_ref().is_some_and(|s| s.level == Level::Critical)
    }

    /// Feed the current faults. Call on every evaluation.
    pub fn update(&mut self, now: f64, on_ac: bool, faults: &FaultReport) -> Vec<WarnEvent> {
        let mut ev = vec![];
        self.blocked_until = None;

        // Test warnings: only their own countdown, and AC.
        let mut keep = vec![];
        for t in std::mem::take(&mut self.tests) {
            if on_ac {
                ev.push(WarnEvent::Cleared { id: t.id });
            } else if t.deadline.is_some_and(|d| now >= d) {
                ev.push(WarnEvent::Suspend {
                    test: !t.real,
                    reason: "test critical warning countdown ended".into(),
                });
                ev.push(WarnEvent::Cleared { id: t.id });
            } else {
                keep.push(t);
            }
        }
        self.tests = keep;

        if on_ac {
            self.clear_slot(&mut ev);
            self.suspend_pending = false;
        } else {
            self.update_slot(now, faults, &mut ev);
        }
        self.update_notices(now, faults, &mut ev);
        ev
    }

    fn update_slot(&mut self, now: f64, faults: &FaultReport, ev: &mut Vec<WarnEvent>) {
        let top = faults.faults.iter().map(|f| f.level).filter(|l| *l >= Level::Warning).max();
        let message = top.map(|l| {
            faults
                .faults
                .iter()
                .filter(|f| f.level == l)
                .map(|f| f.message.as_str())
                .collect::<Vec<_>>()
                .join("; ")
        });
        let same = matches!((&self.slot, top), (Some(s), Some(l)) if s.level == l);
        if !same {
            self.clear_slot(ev);
            if top != Some(Level::Critical) {
                self.suspend_pending = false;
            }
            if let (Some(l), Some(m)) = (top, message) {
                if self.allowed(l, now) {
                    self.raise_slot(now, l, m, ev);
                } else {
                    self.block(l);
                }
            }
            return;
        }
        let s = self.slot.as_mut().expect("same implies a slot");
        match s.level {
            Level::Warning => {
                if s.shown && !s.answered && !s.repeated && now >= s.raised_at + self.s.repeat_s {
                    s.repeated = true;
                    ev.push(WarnEvent::Raised {
                        id: s.id,
                        level: s.level,
                        message: s.message.clone(),
                        deadline: None,
                    });
                    self.last_raised.insert(Level::Warning, now);
                }
            }
            Level::Critical => {
                if s.grace_until.is_some_and(|g| now >= g) {
                    // Answered "plug in" but still on battery: ask again.
                    let m = message.unwrap_or_default();
                    self.slot = None;
                    self.raise_slot(now, Level::Critical, m, ev);
                } else if !s.answered && s.deadline.is_some_and(|d| now >= d) {
                    if self.s.auto_suspend {
                        s.deadline = None;
                        s.shown = false;
                        ev.push(WarnEvent::Cleared { id: s.id });
                        if !self.suspend_pending {
                            self.suspend_pending = true;
                            ev.push(WarnEvent::Suspend {
                                test: false,
                                reason: format!("critical warning unanswered: {}", s.message),
                            });
                        }
                    } else {
                        // Warn only: keep it on screen, no countdown.
                        s.deadline = None;
                    }
                }
            }
            Level::Notice => {}
        }
    }

    fn update_notices(&mut self, now: f64, faults: &FaultReport, ev: &mut Vec<WarnEvent>) {
        let present: BTreeSet<FaultKind> =
            faults.faults.iter().filter(|f| f.level == Level::Notice).map(|f| f.kind).collect();
        self.notices.retain(|n| {
            let keep = present.contains(&n.kind);
            if !keep {
                ev.push(WarnEvent::Cleared { id: n.id });
            }
            keep
        });
        let next = faults
            .faults
            .iter()
            .find(|f| f.level == Level::Notice && !self.notices_shown.contains(&f.kind));
        if let Some(f) = next {
            if self.allowed(Level::Notice, now) {
                let id = self.id();
                ev.push(WarnEvent::Raised { id, level: Level::Notice, message: f.message.clone(), deadline: None });
                self.last_raised.insert(Level::Notice, now);
                self.notices_shown.insert(f.kind);
                self.notices.push(Notice { id, kind: f.kind, message: f.message.clone() });
                let more = faults
                    .faults
                    .iter()
                    .any(|f| f.level == Level::Notice && !self.notices_shown.contains(&f.kind));
                if more {
                    self.block(Level::Notice);
                }
            } else {
                self.block(Level::Notice);
            }
        }
    }

    pub fn respond(&mut self, id: u32, action: Action, now: f64) -> Result<Vec<WarnEvent>, String> {
        let mut ev = vec![];
        if let Some(pos) = self.tests.iter().position(|t| t.id == id) {
            let t = self.tests.remove(pos);
            if action == Action::SuspendNow {
                ev.push(WarnEvent::Suspend { test: !t.real, reason: "test warning: Suspend now".into() });
            }
            ev.push(WarnEvent::Cleared { id });
            return Ok(ev);
        }
        if let Some(pos) = self.notices.iter().position(|n| n.id == id) {
            self.notices.remove(pos);
            ev.push(WarnEvent::Cleared { id });
            return Ok(ev);
        }
        let countdown = self.s.countdown_s;
        let Some(s) = self.slot.as_mut().filter(|s| s.id == id && s.shown) else {
            return Err(format!("no active warning with id {id}"));
        };
        s.answered = true;
        s.shown = false;
        ev.push(WarnEvent::Cleared { id });
        if s.level == Level::Critical {
            s.deadline = None;
            if action == Action::SuspendNow {
                if !self.suspend_pending {
                    self.suspend_pending = true;
                    ev.insert(0, WarnEvent::Suspend { test: false, reason: "user chose Suspend now".into() });
                }
            } else {
                s.grace_until = Some(now + countdown);
            }
        }
        Ok(ev)
    }

    /// Fire a fake warning. A test critical only really suspends with `real`.
    pub fn test(&mut self, level: Level, real: bool, now: f64) -> (u32, Vec<WarnEvent>) {
        let id = self.id();
        let deadline = (level == Level::Critical).then_some(now + self.s.countdown_s);
        self.tests.push(Test { id, level, deadline, real });
        (id, vec![WarnEvent::Raised { id, level, message: test_message(level), deadline }])
    }

    /// After resume: forget countdowns so a stale deadline can't fire at once.
    pub fn reset(&mut self) -> Vec<WarnEvent> {
        let mut ev = vec![];
        self.clear_slot(&mut ev);
        for t in self.tests.drain(..) {
            ev.push(WarnEvent::Cleared { id: t.id });
        }
        self.suspend_pending = false;
        self.blocked_until = None;
        ev
    }

    /// The next time `update` has work to do on its own, if any.
    pub fn next_wakeup(&self) -> Option<f64> {
        let mut times = vec![];
        if let Some(s) = &self.slot {
            if s.shown && !s.answered {
                times.extend(s.deadline);
                if s.level == Level::Warning && !s.repeated {
                    times.push(s.raised_at + self.s.repeat_s);
                }
            }
            times.extend(s.grace_until);
        }
        times.extend(self.tests.iter().filter_map(|t| t.deadline));
        times.extend(self.blocked_until);
        times.into_iter().reduce(f64::min)
    }
}

fn test_message(level: Level) -> String {
    format!("This is a test {} warning from pbctl. Nothing is wrong.", level.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::faults::Fault;

    fn settings() -> WarningSettings {
        WarningSettings { repeat_s: 300.0, rate_limit_s: 300.0, countdown_s: 60.0, auto_suspend: true }
    }

    fn report(items: &[(FaultKind, Level)]) -> FaultReport {
        FaultReport {
            faults: items
                .iter()
                .map(|(k, l)| Fault { kind: *k, level: *l, message: format!("{} happened", k.as_str()) })
                .collect(),
            sag_suspect: false,
        }
    }

    fn raised(ev: &[WarnEvent]) -> Vec<(u32, Level)> {
        ev.iter()
            .filter_map(|e| match e {
                WarnEvent::Raised { id, level, .. } => Some((*id, *level)),
                _ => None,
            })
            .collect()
    }

    fn suspends(ev: &[WarnEvent]) -> Vec<bool> {
        ev.iter()
            .filter_map(|e| match e {
                WarnEvent::Suspend { test, .. } => Some(*test),
                _ => None,
            })
            .collect()
    }

    fn cleared(ev: &[WarnEvent]) -> Vec<u32> {
        ev.iter()
            .filter_map(|e| match e {
                WarnEvent::Cleared { id } => Some(*id),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn actions() {
        assert_eq!(Action::parse("plug-in"), Some(Action::PlugIn));
        assert_eq!(Action::parse("suspend"), Some(Action::SuspendNow));
        assert_eq!(Action::parse("nope"), None);
        assert_eq!(actions_for(Level::Critical), &[Action::PlugIn, Action::SuspendNow]);
    }

    #[test]
    fn notice_once_per_boot() {
        let mut w = WarningManager::new(settings());
        let worn = report(&[(FaultKind::WornBattery, Level::Notice)]);
        let ev = w.update(0.0, false, &worn);
        let r = raised(&ev);
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].1, Level::Notice);
        assert!(raised(&w.update(10.0, false, &worn)).is_empty());
        let ev = w.respond(r[0].0, Action::Dismiss, 20.0).unwrap();
        assert_eq!(cleared(&ev), vec![r[0].0]);
        for t in [30.0, 400.0, 5000.0] {
            assert!(raised(&w.update(t, false, &worn)).is_empty(), "shown once per boot");
        }
        assert_eq!(w.next_wakeup(), None);
    }

    #[test]
    fn notices_are_rate_limited_not_lost() {
        let mut w = WarningManager::new(settings());
        let both = report(&[
            (FaultKind::WornBattery, Level::Notice),
            (FaultKind::LearnedCutoff, Level::Notice),
        ]);
        assert_eq!(raised(&w.update(0.0, false, &both)).len(), 1);
        assert!(raised(&w.update(100.0, false, &both)).is_empty());
        assert_eq!(w.next_wakeup(), Some(300.0));
        assert_eq!(raised(&w.update(300.0, false, &both)).len(), 1);
        assert!(raised(&w.update(900.0, false, &both)).is_empty());
    }

    #[test]
    fn notice_goes_when_fault_goes() {
        let mut w = WarningManager::new(settings());
        let jump = report(&[(FaultKind::PercentJump, Level::Notice)]);
        let id = raised(&w.update(0.0, false, &jump))[0].0;
        let ev = w.update(700.0, false, &FaultReport::default());
        assert_eq!(cleared(&ev), vec![id]);
        assert!(w.shown().is_empty());
    }

    #[test]
    fn warning_repeats_once_then_stops() {
        let mut w = WarningManager::new(settings());
        let fast = report(&[(FaultKind::FastDrain, Level::Warning)]);
        let r = raised(&w.update(0.0, false, &fast));
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].1, Level::Warning);
        let mut total = 1;
        let mut t = 5.0;
        while t < 3600.0 {
            total += raised(&w.update(t, false, &fast)).len();
            t += 5.0;
        }
        assert_eq!(total, 2, "first + one repeat, never more");
        assert!(suspends(&w.update(t, false, &fast)).is_empty(), "a warning never suspends");
    }

    #[test]
    fn answered_warning_does_not_repeat() {
        let mut w = WarningManager::new(settings());
        let fast = report(&[(FaultKind::FastDrain, Level::Warning)]);
        let id = raised(&w.update(0.0, false, &fast))[0].0;
        let ev = w.respond(id, Action::Dismiss, 10.0).unwrap();
        assert_eq!(cleared(&ev), vec![id]);
        for t in [100.0, 400.0, 1000.0] {
            assert!(raised(&w.update(t, false, &fast)).is_empty());
        }
    }

    #[test]
    fn warning_rate_limit_across_episodes() {
        let mut w = WarningManager::new(settings());
        let fast = report(&[(FaultKind::FastDrain, Level::Warning)]);
        let none = FaultReport::default();
        assert_eq!(raised(&w.update(0.0, false, &fast)).len(), 1);
        w.update(20.0, false, &none);
        assert!(raised(&w.update(40.0, false, &fast)).is_empty(), "flapping fault: no popup storm");
        assert_eq!(raised(&w.update(300.0, false, &fast)).len(), 1);
    }

    #[test]
    fn critical_counts_down_and_suspends() {
        let mut w = WarningManager::new(settings());
        let sag = report(&[(FaultKind::VoltageSag, Level::Critical)]);
        let ev = w.update(0.0, false, &sag);
        let deadline = ev.iter().find_map(|e| match e {
            WarnEvent::Raised { deadline, .. } => *deadline,
            _ => None,
        });
        assert_eq!(deadline, Some(60.0));
        assert_eq!(w.next_wakeup(), Some(60.0));
        assert!(suspends(&w.update(30.0, false, &sag)).is_empty());
        let ev = w.update(60.0, false, &sag);
        assert_eq!(suspends(&ev), vec![false], "real suspend");
        assert!(w.update(61.0, false, &sag).iter().all(|e| !matches!(e, WarnEvent::Suspend { .. })),
            "only one suspend request");
    }

    #[test]
    fn critical_that_recovers_does_not_suspend() {
        let mut w = WarningManager::new(settings());
        let sag = report(&[(FaultKind::VoltageSag, Level::Critical)]);
        let id = raised(&w.update(0.0, false, &sag))[0].0;
        // load stops, voltage recovers before the deadline
        let ev = w.update(40.0, false, &FaultReport::default());
        assert_eq!(cleared(&ev), vec![id]);
        assert!(suspends(&w.update(60.0, false, &FaultReport::default())).is_empty());
    }

    #[test]
    fn auto_suspend_off_only_warns() {
        let mut s = settings();
        s.auto_suspend = false;
        let mut w = WarningManager::new(s);
        let sag = report(&[(FaultKind::VoltageSag, Level::Critical)]);
        w.update(0.0, false, &sag);
        assert!(suspends(&w.update(60.0, false, &sag)).is_empty());
        assert!(suspends(&w.update(600.0, false, &sag)).is_empty());
        assert_eq!(w.shown().len(), 1, "still on screen");
    }

    #[test]
    fn plugging_in_cancels_everything() {
        let mut w = WarningManager::new(settings());
        let sag = report(&[
            (FaultKind::VoltageSag, Level::Critical),
            (FaultKind::WornBattery, Level::Notice),
        ]);
        let ids: Vec<u32> = raised(&w.update(0.0, false, &sag)).iter().map(|r| r.0).collect();
        assert_eq!(ids.len(), 2);
        let (tid, _) = w.test(Level::Critical, false, 1.0);
        let ev = w.update(10.0, true, &report(&[(FaultKind::WornBattery, Level::Notice)]));
        let c = cleared(&ev);
        assert!(c.contains(&ids[0]) && c.contains(&tid), "{c:?}");
        // the worn notice is about the battery itself and survives AC
        assert!(!c.contains(&ids[1]));
        assert!(suspends(&w.update(120.0, true, &FaultReport::default())).is_empty());
        assert_eq!(w.next_wakeup(), None);
    }

    #[test]
    fn suspend_now() {
        let mut w = WarningManager::new(settings());
        let sag = report(&[(FaultKind::NearCutoff, Level::Critical)]);
        let id = raised(&w.update(0.0, false, &sag))[0].0;
        let ev = w.respond(id, Action::SuspendNow, 5.0).unwrap();
        assert_eq!(suspends(&ev), vec![false]);
        assert_eq!(cleared(&ev), vec![id]);
    }

    #[test]
    fn plug_in_answer_buys_one_countdown_then_reraises() {
        let mut w = WarningManager::new(settings());
        let sag = report(&[(FaultKind::NearCutoff, Level::Critical)]);
        let id = raised(&w.update(0.0, false, &sag))[0].0;
        let ev = w.respond(id, Action::PlugIn, 10.0).unwrap();
        assert_eq!(cleared(&ev), vec![id]);
        assert!(suspends(&w.update(60.0, false, &sag)).is_empty(), "answered: no suspend");
        assert_eq!(w.next_wakeup(), Some(70.0));
        let ev = w.update(70.0, false, &sag);
        let r = raised(&ev);
        assert_eq!(r.len(), 1, "still on battery: raised again");
        assert_ne!(r[0].0, id);
        assert_eq!(suspends(&w.update(130.0, false, &sag)), vec![false]);
    }

    #[test]
    fn escalation_replaces_the_warning() {
        let mut w = WarningManager::new(settings());
        let fast = report(&[(FaultKind::FastDrain, Level::Warning)]);
        let wid = raised(&w.update(0.0, false, &fast))[0].0;
        let both = report(&[
            (FaultKind::FastDrain, Level::Warning),
            (FaultKind::NearCutoff, Level::Critical),
        ]);
        let ev = w.update(20.0, false, &both);
        assert_eq!(cleared(&ev), vec![wid]);
        assert_eq!(raised(&ev)[0].1, Level::Critical);
        assert!(w.has_critical());
    }

    #[test]
    fn unknown_id_is_an_error() {
        let mut w = WarningManager::new(settings());
        assert!(w.respond(42, Action::Dismiss, 0.0).is_err());
    }

    #[test]
    fn test_critical_does_not_really_suspend() {
        let mut w = WarningManager::new(settings());
        let (id, ev) = w.test(Level::Critical, false, 0.0);
        assert_eq!(raised(&ev), vec![(id, Level::Critical)]);
        assert_eq!(suspends(&w.update(60.0, false, &FaultReport::default())), vec![true]);
        let (_, _) = w.test(Level::Critical, true, 100.0);
        assert_eq!(suspends(&w.update(160.0, false, &FaultReport::default())), vec![false]);
    }

    #[test]
    fn test_warnings_ignore_rate_limit() {
        let mut w = WarningManager::new(settings());
        for k in 0..3 {
            let (id, ev) = w.test(Level::Warning, false, k as f64);
            assert_eq!(raised(&ev), vec![(id, Level::Warning)]);
        }
        let (id, _) = w.test(Level::Notice, false, 5.0);
        assert_eq!(cleared(&w.respond(id, Action::Dismiss, 6.0).unwrap()), vec![id]);
    }

    #[test]
    fn reset_after_resume() {
        let mut w = WarningManager::new(settings());
        let sag = report(&[(FaultKind::VoltageSag, Level::Critical)]);
        let id = raised(&w.update(0.0, false, &sag))[0].0;
        w.update(60.0, false, &sag);
        let ev = w.reset();
        assert!(cleared(&ev).is_empty() || cleared(&ev) == vec![id]);
        // fresh countdown after resume, no instant suspend
        let ev = w.update(61.0, false, &sag);
        assert_eq!(raised(&ev).len(), 1);
        assert!(suspends(&ev).is_empty());
    }
}
