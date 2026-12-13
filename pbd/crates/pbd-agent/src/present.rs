//! How a pbd warning becomes a desktop notification. Pure, so it's tested
//! without a notification server.

use pbd_core::faults::{fmt_duration, Level};
use pbd_core::warnings::{actions_for, Action};

#[derive(Debug, Clone, PartialEq)]
pub struct Warning {
    pub id: u32,
    pub level: Level,
    pub message: String,
    /// Unix seconds, 0 = no countdown.
    pub deadline: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Notification {
    pub summary: String,
    pub body: String,
    pub icon: &'static str,
    /// Flat key/label list, as `org.freedesktop.Notifications.Notify` wants.
    pub actions: Vec<String>,
    /// 0 low, 1 normal, 2 critical.
    pub urgency: u8,
    /// ms; -1 = server default, 0 = never expire.
    pub expire_timeout: i32,
}

pub fn label(a: Action) -> &'static str {
    match a {
        Action::PlugIn => "Plug in",
        Action::Dismiss => "Dismiss",
        Action::SuspendNow => "Suspend now",
    }
}

pub fn render(w: &Warning, now: i64) -> Notification {
    let (summary, icon, urgency, expire) = match w.level {
        Level::Notice => ("Battery notice", "battery-good-symbolic", 0, -1),
        Level::Warning => ("Battery running down fast", "battery-caution-symbolic", 1, 0),
        Level::Critical => ("Battery critical", "battery-empty-symbolic", 2, 0),
    };
    let mut body = w.message.clone();
    if w.level == Level::Critical && w.deadline > 0 {
        let left = (w.deadline - now).max(0);
        body.push_str(&format!("\nSuspending in {} unless you plug in.", fmt_duration(left as f64)));
    }
    let actions = actions_for(w.level)
        .iter()
        .flat_map(|a| [a.as_str().to_string(), label(*a).to_string()])
        .collect();
    Notification { summary: summary.into(), body, icon, actions, urgency, expire_timeout: expire }
}

/// What a closed popup means. Closing a notice or warning is a dismissal
/// (so it is not repeated); closing a critical one answers nothing, the
/// countdown goes on and the popup comes back on the next tick.
pub fn on_closed_by_user(level: Level) -> Option<Action> {
    match level {
        Level::Notice | Level::Warning => Some(Action::Dismiss),
        Level::Critical => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn w(level: Level, deadline: i64) -> Warning {
        Warning { id: 3, level, message: "Battery voltage 10.95 V is at its cutoff".into(), deadline }
    }

    #[test]
    fn critical_has_countdown_and_urgency() {
        let n = render(&w(Level::Critical, 1060), 1018);
        assert_eq!(n.urgency, 2);
        assert_eq!(n.expire_timeout, 0);
        assert!(n.body.ends_with("Suspending in 42 s unless you plug in."), "{}", n.body);
        assert_eq!(n.actions, ["plug-in", "Plug in", "suspend", "Suspend now"]);
    }

    #[test]
    fn countdown_never_negative() {
        let n = render(&w(Level::Critical, 1000), 1500);
        assert!(n.body.contains("Suspending in 0 s"));
    }

    #[test]
    fn critical_without_auto_suspend_has_no_countdown() {
        let n = render(&w(Level::Critical, 0), 1000);
        assert!(!n.body.contains("Suspending"));
    }

    #[test]
    fn warning_and_notice_actions() {
        let n = render(&w(Level::Warning, 0), 0);
        assert_eq!(n.actions, ["plug-in", "Plug in", "dismiss", "Dismiss"]);
        assert_eq!(n.urgency, 1);
        let n = render(&w(Level::Notice, 0), 0);
        assert_eq!(n.actions, ["dismiss", "Dismiss"]);
        assert_eq!(n.urgency, 0);
    }

    #[test]
    fn closing() {
        assert_eq!(on_closed_by_user(Level::Warning), Some(Action::Dismiss));
        assert_eq!(on_closed_by_user(Level::Critical), None);
    }
}
