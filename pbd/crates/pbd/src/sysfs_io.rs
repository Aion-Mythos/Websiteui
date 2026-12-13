//! Reading `/sys/class/power_supply` (or a fixture tree) and the real
//! [`SysAccess`] used by the backends.

use pbd_core::backend::SysAccess;
use pbd_core::sysfs::{parse_supply, Snapshot};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// Only the attributes the model uses are read: some embedded controllers
/// answer slowly, so reading every file would cost time and wake-ups.
const ATTRS: &[&str] = &[
    "type",
    "scope",
    "present",
    "online",
    "status",
    "capacity",
    "voltage_now",
    "voltage_min_design",
    "power_now",
    "current_now",
    "energy_now",
    "energy_full",
    "energy_full_design",
    "charge_now",
    "charge_full",
    "charge_full_design",
    "cycle_count",
    "charge_control_end_threshold",
];

pub fn supply_dir(root: &Path) -> PathBuf {
    root.join("class/power_supply")
}

/// Read every supply under `<root>/class/power_supply`. Missing files and
/// unreadable values are simply absent; a missing directory is no supplies.
pub fn read_snapshot(root: &Path) -> Snapshot {
    let mut supplies = vec![];
    let Ok(entries) = std::fs::read_dir(supply_dir(root)) else {
        return Snapshot::default();
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let dir = entry.path();
        let mut attrs = HashMap::new();
        for a in ATTRS {
            if let Ok(v) = std::fs::read_to_string(dir.join(a)) {
                attrs.insert((*a).to_string(), v);
            }
        }
        supplies.push(parse_supply(&name, &attrs));
    }
    Snapshot::from_supplies(supplies)
}

pub struct RealSys {
    root: PathBuf,
}

impl RealSys {
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }
}

impl SysAccess for RealSys {
    fn read(&self, path: &str) -> Option<String> {
        std::fs::read_to_string(self.root.join(path)).ok()
    }

    fn write(&mut self, path: &str, value: &str) -> Result<(), String> {
        std::fs::write(self.root.join(path), value).map_err(|e| format!("{path}: {e}"))
    }

    fn list(&self, dir: &str) -> Vec<String> {
        std::fs::read_dir(self.root.join(dir))
            .map(|it| it.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect())
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pbd_core::backend::Backends;
    use pbd_core::sysfs::Basis;

    fn fixture(name: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures").join(name)
    }

    #[test]
    fn reads_every_fixture() {
        let s = read_snapshot(&fixture("energy"));
        assert_eq!(s.battery().unwrap().basis(), Basis::Energy);
        let s = read_snapshot(&fixture("charge"));
        assert_eq!(s.battery().unwrap().basis(), Basis::Charge);
        let s = read_snapshot(&fixture("no_voltage"));
        assert_eq!(s.battery().unwrap().voltage_v, None);
        let s = read_snapshot(&fixture("worn"));
        assert_eq!(s.battery().unwrap().cycle_count, Some(913));
        let s = read_snapshot(&fixture("no_battery"));
        assert!(s.battery().is_none());
        assert!(read_snapshot(Path::new("/nonexistent")).batteries.is_empty());
    }

    #[test]
    fn probes_fixture_backends() {
        let b = Backends::probe(&RealSys::new(fixture("energy")), true, true);
        assert_eq!(b.epp_paths.len(), 2);
        assert!(b.platform_choices.is_some());
        let b = Backends::probe(&RealSys::new(fixture("charge")), true, true);
        assert!(b.is_empty());
    }
}
