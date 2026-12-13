//! Profile backends. All reads and writes go through [`SysAccess`] so tests
//! can use a fake; the daemon supplies the real filesystem under the sysfs root.

use crate::profile::Profile;

/// Paths are relative to the sysfs root (e.g. `firmware/acpi/platform_profile`).
pub trait SysAccess {
    fn read(&self, path: &str) -> Option<String>;
    fn write(&mut self, path: &str, value: &str) -> Result<(), String>;
    /// Entry names of a directory.
    fn list(&self, dir: &str) -> Vec<String>;
}

pub const PLATFORM_PROFILE: &str = "firmware/acpi/platform_profile";
pub const PLATFORM_CHOICES: &str = "firmware/acpi/platform_profile_choices";
const CPU_DIR: &str = "devices/system/cpu";
const DEFAULT_EPP: &str = "default performance balance_performance balance_power power";

/// Pick the closest firmware choice for a profile.
pub fn platform_choice(p: Profile, choices: &[String]) -> Option<&str> {
    let wanted: &[&str] = match p {
        Profile::PowerSaver => &["low-power", "quiet", "cool", "balanced"],
        Profile::Balanced => &["balanced", "balanced-performance", "quiet"],
        Profile::Performance => &["performance", "balanced-performance", "balanced"],
    };
    wanted
        .iter()
        .find_map(|w| choices.iter().find(|c| c == w).map(String::as_str))
}

/// Pick the closest energy_performance_preference for a profile.
pub fn epp_choice(p: Profile, available: &[String]) -> Option<&str> {
    let wanted: &[&str] = match p {
        Profile::PowerSaver => &["power", "balance_power", "default"],
        Profile::Balanced => &["balance_performance", "default", "balance_power"],
        Profile::Performance => &["performance", "balance_performance", "default"],
    };
    wanted
        .iter()
        .find_map(|w| available.iter().find(|c| c == w).map(String::as_str))
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Backends {
    pub platform_choices: Option<Vec<String>>,
    /// `energy_performance_preference` files, one per CPU.
    pub epp_paths: Vec<String>,
    pub epp_available: Vec<String>,
    pub cpu_driver: Option<String>,
}

impl Backends {
    /// Find what this machine offers. `use_platform` / `use_epp` come from config.
    pub fn probe(sys: &dyn SysAccess, use_platform: bool, use_epp: bool) -> Self {
        let mut b = Backends::default();
        if use_platform && sys.read(PLATFORM_PROFILE).is_some() {
            let choices: Vec<String> = sys
                .read(PLATFORM_CHOICES)
                .unwrap_or_default()
                .split_whitespace()
                .map(str::to_string)
                .collect();
            if !choices.is_empty() {
                b.platform_choices = Some(choices);
            }
        }
        let mut cpus: Vec<(u32, String)> = sys
            .list(CPU_DIR)
            .into_iter()
            .filter_map(|n| n.strip_prefix("cpu")?.parse::<u32>().ok().map(|i| (i, n.clone())))
            .collect();
        cpus.sort();
        b.cpu_driver = cpus
            .iter()
            .find_map(|(_, n)| sys.read(&format!("{CPU_DIR}/{n}/cpufreq/scaling_driver")))
            .map(|s| s.trim().to_string());
        let pstate = b
            .cpu_driver
            .as_deref()
            .is_some_and(|d| d == "intel_pstate" || d.starts_with("amd-pstate") || d.starts_with("amd_pstate"));
        if use_epp && pstate {
            for (_, n) in &cpus {
                let path = format!("{CPU_DIR}/{n}/cpufreq/energy_performance_preference");
                if sys.read(&path).is_some() {
                    if b.epp_available.is_empty() {
                        b.epp_available = sys
                            .read(&format!("{CPU_DIR}/{n}/cpufreq/energy_performance_available_preferences"))
                            .unwrap_or_else(|| DEFAULT_EPP.into())
                            .split_whitespace()
                            .map(str::to_string)
                            .collect();
                    }
                    b.epp_paths.push(path);
                }
            }
        }
        b
    }

    pub fn is_empty(&self) -> bool {
        self.platform_choices.is_none() && self.epp_paths.is_empty()
    }

    pub fn platform_driver(&self) -> Option<&'static str> {
        self.platform_choices.as_ref().map(|_| "platform_profile")
    }

    /// Apply a profile. Unchanged values aren't rewritten. Returns one line
    /// per problem; an empty list means success.
    pub fn apply(&self, sys: &mut dyn SysAccess, p: Profile) -> Vec<String> {
        let mut errors = vec![];
        let mut set = |sys: &mut dyn SysAccess, path: &str, value: &str| {
            if sys.read(path).is_some_and(|cur| cur.trim() == value) {
                return;
            }
            if let Err(e) = sys.write(path, value) {
                errors.push(e);
            }
        };
        if let Some(choices) = &self.platform_choices
            && let Some(c) = platform_choice(p, choices)
        {
            set(sys, PLATFORM_PROFILE, c);
        }
        if let Some(c) = epp_choice(p, &self.epp_available) {
            for path in &self.epp_paths {
                set(sys, path, c);
            }
        }
        errors
    }
}

/// Write `charge_control_end_threshold` on every battery that has it.
/// Returns (path, result) for each attempt.
pub fn apply_charge_threshold(
    sys: &mut dyn SysAccess,
    batteries: &[String],
    threshold: u8,
) -> Vec<(String, Result<(), String>)> {
    let value = threshold.to_string();
    let mut out = vec![];
    for name in batteries {
        let path = format!("class/power_supply/{name}/charge_control_end_threshold");
        match sys.read(&path) {
            None => continue,
            Some(cur) if cur.trim() == value => continue,
            Some(_) => {
                let r = sys.write(&path, &value);
                out.push((path, r));
            }
        }
    }
    out
}

#[cfg(test)]
pub mod fake {
    use super::SysAccess;
    use std::collections::BTreeMap;

    /// An in-memory sysfs. Paths listed in `readonly` refuse writes.
    #[derive(Debug, Default, Clone)]
    pub struct FakeSys {
        pub files: BTreeMap<String, String>,
        pub writes: Vec<(String, String)>,
        pub readonly: Vec<String>,
    }

    impl FakeSys {
        pub fn with(files: &[(&str, &str)]) -> Self {
            Self {
                files: files.iter().map(|(k, v)| (k.to_string(), format!("{v}\n"))).collect(),
                ..Default::default()
            }
        }
    }

    impl SysAccess for FakeSys {
        fn read(&self, path: &str) -> Option<String> {
            self.files.get(path).cloned()
        }
        fn write(&mut self, path: &str, value: &str) -> Result<(), String> {
            if self.readonly.iter().any(|r| r == path) {
                return Err(format!("{path}: permission denied"));
            }
            if !self.files.contains_key(path) {
                return Err(format!("{path}: no such file"));
            }
            self.writes.push((path.to_string(), value.to_string()));
            self.files.insert(path.to_string(), format!("{value}\n"));
            Ok(())
        }
        fn list(&self, dir: &str) -> Vec<String> {
            let prefix = format!("{dir}/");
            let mut out: Vec<String> = self
                .files
                .keys()
                .filter_map(|k| k.strip_prefix(&prefix))
                .filter_map(|rest| rest.split('/').next())
                .map(str::to_string)
                .collect();
            out.dedup();
            out
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fake::FakeSys;
    use super::*;

    fn v(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn platform_mapping() {
        let std = v(&["low-power", "balanced", "performance"]);
        assert_eq!(platform_choice(Profile::PowerSaver, &std), Some("low-power"));
        assert_eq!(platform_choice(Profile::Balanced, &std), Some("balanced"));
        assert_eq!(platform_choice(Profile::Performance, &std), Some("performance"));
        // vendors with other names
        let other = v(&["quiet", "balanced", "balanced-performance"]);
        assert_eq!(platform_choice(Profile::PowerSaver, &other), Some("quiet"));
        assert_eq!(platform_choice(Profile::Performance, &other), Some("balanced-performance"));
        let cool = v(&["cool", "balanced"]);
        assert_eq!(platform_choice(Profile::PowerSaver, &cool), Some("cool"));
        assert_eq!(platform_choice(Profile::Performance, &cool), Some("balanced"));
        assert_eq!(platform_choice(Profile::Balanced, &v(&["custom"])), None);
    }

    #[test]
    fn epp_mapping() {
        let all = v(&["default", "performance", "balance_performance", "balance_power", "power"]);
        assert_eq!(epp_choice(Profile::PowerSaver, &all), Some("power"));
        assert_eq!(epp_choice(Profile::Balanced, &all), Some("balance_performance"));
        assert_eq!(epp_choice(Profile::Performance, &all), Some("performance"));
        let few = v(&["default", "balance_power"]);
        assert_eq!(epp_choice(Profile::PowerSaver, &few), Some("balance_power"));
        assert_eq!(epp_choice(Profile::Balanced, &few), Some("default"));
    }

    fn laptop() -> FakeSys {
        FakeSys::with(&[
            (PLATFORM_PROFILE, "balanced"),
            (PLATFORM_CHOICES, "low-power balanced performance"),
            ("devices/system/cpu/cpu0/cpufreq/scaling_driver", "intel_pstate"),
            ("devices/system/cpu/cpu0/cpufreq/energy_performance_preference", "balance_performance"),
            (
                "devices/system/cpu/cpu0/cpufreq/energy_performance_available_preferences",
                "default performance balance_performance balance_power power",
            ),
            ("devices/system/cpu/cpu1/cpufreq/energy_performance_preference", "balance_performance"),
            ("devices/system/cpu/cpufreq/policy0/scaling_driver", "intel_pstate"),
            ("devices/system/cpu/online", "0-1"),
        ])
    }

    #[test]
    fn probe_finds_backends() {
        let b = Backends::probe(&laptop(), true, true);
        assert_eq!(b.platform_choices.as_ref().unwrap().len(), 3);
        assert_eq!(b.epp_paths.len(), 2);
        assert_eq!(b.cpu_driver.as_deref(), Some("intel_pstate"));
        assert_eq!(b.platform_driver(), Some("platform_profile"));
    }

    #[test]
    fn probe_respects_config_and_absence() {
        let b = Backends::probe(&laptop(), false, false);
        assert!(b.is_empty());
        let b = Backends::probe(&FakeSys::default(), true, true);
        assert!(b.is_empty());
        // EPP on a driver that is not pstate is not used
        let mut s = laptop();
        s.files.insert("devices/system/cpu/cpu0/cpufreq/scaling_driver".into(), "acpi-cpufreq\n".into());
        assert!(Backends::probe(&s, true, true).epp_paths.is_empty());
    }

    #[test]
    fn apply_writes_only_changes() {
        let mut s = laptop();
        let b = Backends::probe(&s, true, true);
        assert!(b.apply(&mut s, Profile::Balanced).is_empty());
        assert!(s.writes.is_empty(), "already balanced: {:?}", s.writes);
        assert!(b.apply(&mut s, Profile::PowerSaver).is_empty());
        assert_eq!(s.read(PLATFORM_PROFILE).unwrap().trim(), "low-power");
        assert_eq!(
            s.read("devices/system/cpu/cpu1/cpufreq/energy_performance_preference").unwrap().trim(),
            "power"
        );
        assert_eq!(s.writes.len(), 3);
    }

    #[test]
    fn apply_reports_errors_but_continues() {
        let mut s = laptop();
        s.readonly.push(PLATFORM_PROFILE.into());
        let b = Backends::probe(&s, true, true);
        let errs = b.apply(&mut s, Profile::Performance);
        assert_eq!(errs.len(), 1, "{errs:?}");
        assert_eq!(s.writes.len(), 2, "EPP still written");
    }

    #[test]
    fn charge_threshold() {
        let mut s = FakeSys::with(&[
            ("class/power_supply/BAT0/charge_control_end_threshold", "100"),
        ]);
        let r = apply_charge_threshold(&mut s, &v(&["BAT0", "BAT1"]), 80);
        assert_eq!(r.len(), 1, "BAT1 has no threshold file");
        assert!(r[0].1.is_ok());
        assert_eq!(s.read("class/power_supply/BAT0/charge_control_end_threshold").unwrap().trim(), "80");
        // unchanged: no rewrite
        let r = apply_charge_threshold(&mut s, &v(&["BAT0"]), 80);
        assert!(r.is_empty());
    }
}
