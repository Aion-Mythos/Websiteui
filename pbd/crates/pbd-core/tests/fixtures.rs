//! The model against the fake sysfs trees in `tests/fixtures/`. This test file
//! does its own file reading so the library stays I/O-free.

use pbd_core::health::health;
use pbd_core::sysfs::{parse_supply, Basis, Snapshot};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures").join(name)
}

fn load(name: &str) -> Snapshot {
    let dir = fixture(name).join("class/power_supply");
    let mut supplies = vec![];
    for entry in std::fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let mut attrs = HashMap::new();
        for f in std::fs::read_dir(entry.path()).unwrap() {
            let f = f.unwrap();
            if let Ok(v) = std::fs::read_to_string(f.path()) {
                attrs.insert(f.file_name().to_string_lossy().into_owned(), v);
            }
        }
        supplies.push(parse_supply(&entry.file_name().to_string_lossy(), &attrs));
    }
    Snapshot::from_supplies(supplies)
}

#[test]
fn energy_fixture() {
    let s = load("energy");
    assert!(!s.on_ac());
    let b = s.battery().unwrap();
    assert_eq!(b.basis(), Basis::Energy);
    assert_eq!(b.percent(), Some(64.0));
    assert_eq!(b.rate(), Some(9.2));
    assert!(b.has_charge_end_threshold);
    let h = health(b.full(), b.design()).unwrap();
    assert!((h - 52.0 / 57.0).abs() < 1e-9);
}

#[test]
fn charge_fixture() {
    let s = load("charge");
    let b = s.battery().unwrap();
    assert_eq!(b.basis(), Basis::Charge);
    assert_eq!(b.rate(), Some(1.15));
    assert!((b.watts().unwrap() - 1.15 * 7.62).abs() < 1e-9);
    assert!((health(b.full(), b.design()).unwrap() - 0.92).abs() < 1e-9);
}

#[test]
fn no_voltage_fixture() {
    let b = load("no_voltage").battery().unwrap();
    assert_eq!(b.basis(), Basis::Energy);
    assert_eq!(b.voltage_v, None);
    assert_eq!(b.rate(), None, "no power, no current: deltas only");
    assert_eq!(b.watts(), None);
    assert_eq!(health(b.full(), b.design()), Some(1.0));
}

#[test]
fn worn_fixture() {
    let b = load("worn").battery().unwrap();
    let h = health(b.full(), b.design()).unwrap();
    assert!(h < 0.6, "{h}");
    assert_eq!(b.cycle_count, Some(913));
}

#[test]
fn no_battery_fixture() {
    let s = load("no_battery");
    assert!(s.battery().is_none(), "the mouse battery is not a system battery");
    assert!(s.on_ac());
}
