//! `/etc/pbd/pbd.toml`. Every field has a default, so an empty file is valid.

use crate::profile::Profile;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub profiles: Profiles,
    pub thresholds: Thresholds,
    pub timing: Timing,
    pub suspend: Suspend,
    pub battery: Battery,
    pub backends: Backends,
    pub history: History,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Profiles {
    pub ac: Profile,
    pub battery: Profile,
}

impl Default for Profiles {
    fn default() -> Self {
        Self { ac: Profile::Balanced, battery: Profile::Balanced }
    }
}

/// How to read `voltage_min_design`. Many firmwares put the *nominal* pack
/// voltage there (3.7 V/cell), not the real minimum (about 3.0 V/cell).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DesignVoltage {
    /// Treat it as nominal unless a near-full reading proves it is the minimum.
    Auto,
    Minimum,
    Nominal,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Thresholds {
    /// Rule 4: power-saver below this much time left (minutes).
    pub low_time_left_min: f64,
    /// Rule 4: power-saver below this charge (%).
    pub low_charge_pct: f64,
    /// Below this health ratio the battery counts as worn.
    pub worn_health: f64,
    /// Fast-drain warning below this much time left (minutes).
    pub fast_drain_min: f64,
    /// Near-cutoff critical below this much time left (minutes)...
    pub near_cutoff_min: f64,
    /// ...but only while at most this much usable charge remains (%), so a
    /// burst of heavy load with real charge left never counts.
    pub near_cutoff_max_pct: f64,
    /// Near-cutoff critical within this many points of the (learned) 0 %.
    pub near_cutoff_margin_pct: f64,
    /// Voltage sag: within this fraction above the design floor.
    pub sag_margin: f64,
    /// Consecutive low-voltage readings needed before sag is a fault.
    pub sag_confirm_samples: u32,
    pub design_voltage: DesignVoltage,
    /// A % drop of at least this many points...
    pub jump_points: f64,
    /// ...within this many seconds counts as a jump.
    pub jump_window_s: f64,
    /// How long a detected jump stays an active fault (seconds).
    pub jump_hold_s: f64,
    /// Abrupt deaths above this % are not learned (likely a crash, not the battery).
    pub max_learned_cutoff_pct: f64,
}

impl Default for Thresholds {
    fn default() -> Self {
        Self {
            low_time_left_min: 30.0,
            low_charge_pct: 20.0,
            worn_health: 0.60,
            fast_drain_min: 15.0,
            near_cutoff_min: 5.0,
            near_cutoff_max_pct: 15.0,
            near_cutoff_margin_pct: 3.0,
            sag_margin: 0.03,
            sag_confirm_samples: 2,
            design_voltage: DesignVoltage::Auto,
            jump_points: 5.0,
            jump_window_s: 60.0,
            jump_hold_s: 600.0,
            max_learned_cutoff_pct: 40.0,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Timing {
    pub hysteresis_s: f64,
    pub poll_ac_s: f64,
    pub poll_battery_s: f64,
    pub poll_warning_s: f64,
    pub smoothing_window_s: f64,
    /// An unanswered warning is shown again once after this long.
    pub warning_repeat_s: f64,
    /// The same level is not raised again within this long (critical exempt).
    pub rate_limit_s: f64,
    /// Critical countdown length.
    pub countdown_s: f64,
    /// Bursts of uevents are folded into one read.
    pub uevent_debounce_s: f64,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            hysteresis_s: 30.0,
            poll_ac_s: 60.0,
            poll_battery_s: 20.0,
            poll_warning_s: 5.0,
            smoothing_window_s: 120.0,
            warning_repeat_s: 300.0,
            rate_limit_s: 300.0,
            countdown_s: 60.0,
            uevent_debounce_s: 1.0,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Suspend {
    pub auto_suspend: bool,
}

impl Default for Suspend {
    fn default() -> Self {
        Self { auto_suspend: true }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub struct Battery {
    /// Written to `charge_control_end_threshold` at start and on reload.
    /// Unset leaves the firmware value alone.
    pub charge_stop_threshold: Option<u8>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Backends {
    pub platform_profile: bool,
    pub cpu_epp: bool,
}

impl Default for Backends {
    fn default() -> Self {
        Self { platform_profile: true, cpu_epp: true }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct History {
    pub max_hours: f64,
    /// Write batches at most this often on AC / on battery / when low (s).
    pub flush_ac_s: f64,
    pub flush_battery_s: f64,
    pub flush_low_s: f64,
}

impl Default for History {
    fn default() -> Self {
        Self { max_hours: 24.0, flush_ac_s: 600.0, flush_battery_s: 120.0, flush_low_s: 30.0 }
    }
}

impl Config {
    pub fn from_toml_str(s: &str) -> Result<Self, String> {
        let cfg: Config = toml::from_str(s).map_err(|e| e.to_string())?;
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn validate(&self) -> Result<(), String> {
        let t = &self.timing;
        let positive = [
            ("timing.poll_ac_s", t.poll_ac_s),
            ("timing.poll_battery_s", t.poll_battery_s),
            ("timing.poll_warning_s", t.poll_warning_s),
            ("timing.smoothing_window_s", t.smoothing_window_s),
            ("timing.countdown_s", t.countdown_s),
            ("history.max_hours", self.history.max_hours),
        ];
        for (name, v) in positive {
            if !(v.is_finite() && v > 0.0) {
                return Err(format!("{name} must be greater than 0"));
            }
        }
        if !(0.0..=1.0).contains(&self.thresholds.worn_health) {
            return Err("thresholds.worn_health must be between 0 and 1".into());
        }
        if let Some(th) = self.battery.charge_stop_threshold
            && !(1..=100).contains(&th)
        {
            return Err("battery.charge_stop_threshold must be 1-100".into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_is_defaults() {
        assert_eq!(Config::from_toml_str("").unwrap(), Config::default());
    }

    #[test]
    fn defaults_match_the_spec() {
        let c = Config::default();
        assert_eq!(c.profiles.ac, Profile::Balanced);
        assert_eq!(c.profiles.battery, Profile::Balanced);
        assert_eq!(c.timing.hysteresis_s, 30.0);
        assert_eq!(c.timing.poll_ac_s, 60.0);
        assert_eq!(c.timing.poll_battery_s, 20.0);
        assert_eq!(c.timing.poll_warning_s, 5.0);
        assert_eq!(c.timing.countdown_s, 60.0);
        assert_eq!(c.thresholds.worn_health, 0.6);
        assert!(c.suspend.auto_suspend);
    }

    #[test]
    fn partial_override() {
        let c = Config::from_toml_str(
            "[profiles]\nbattery = \"power-saver\"\n[suspend]\nauto_suspend = false\n[battery]\ncharge_stop_threshold = 80\n",
        )
        .unwrap();
        assert_eq!(c.profiles.battery, Profile::PowerSaver);
        assert_eq!(c.profiles.ac, Profile::Balanced);
        assert!(!c.suspend.auto_suspend);
        assert_eq!(c.battery.charge_stop_threshold, Some(80));
    }

    #[test]
    fn rejects_typos_and_bad_values() {
        assert!(Config::from_toml_str("[timing]\ncountdwn_s = 3\n").is_err());
        assert!(Config::from_toml_str("[profiles]\nac = \"turbo\"\n").is_err());
        assert!(Config::from_toml_str("[timing]\ncountdown_s = 0\n").is_err());
        assert!(Config::from_toml_str("[battery]\ncharge_stop_threshold = 0\n").is_err());
    }

    #[test]
    fn shipped_default_config_parses_and_matches_defaults() {
        let shipped = include_str!("../../../dist/pbd.toml");
        assert_eq!(Config::from_toml_str(shipped).unwrap(), Config::default());
    }
}
