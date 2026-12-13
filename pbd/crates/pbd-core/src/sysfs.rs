//! The power-supply model: turns the attribute files of one
//! `/sys/class/power_supply/<name>` directory (handed in as a map) into typed
//! readings. Every field is optional because laptops differ wildly.

use std::collections::HashMap;

/// What a battery's level and drain are measured in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Basis {
    /// `energy_*` fields: level in Wh, drain in W.
    Energy,
    /// `charge_*` fields: level in Ah, drain in A.
    Charge,
    /// Only `capacity`: level in %, drain in %/h (from deltas only).
    Percent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChargeStatus {
    Charging,
    Discharging,
    Full,
    NotCharging,
    Unknown,
}

impl ChargeStatus {
    pub fn parse(s: &str) -> Self {
        match s.trim() {
            "Charging" => Self::Charging,
            "Discharging" => Self::Discharging,
            "Full" => Self::Full,
            "Not charging" => Self::NotCharging,
            _ => Self::Unknown,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Charging => "Charging",
            Self::Discharging => "Discharging",
            Self::Full => "Full",
            Self::NotCharging => "Not charging",
            Self::Unknown => "Unknown",
        }
    }
}

/// One battery, in SI units (V, W, A, Wh, Ah).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct BatteryReading {
    pub name: String,
    pub capacity: Option<f64>,
    pub status: Option<ChargeStatus>,
    pub voltage_v: Option<f64>,
    pub voltage_min_design_v: Option<f64>,
    pub power_w: Option<f64>,
    pub current_a: Option<f64>,
    pub energy_now_wh: Option<f64>,
    pub energy_full_wh: Option<f64>,
    pub energy_full_design_wh: Option<f64>,
    pub charge_now_ah: Option<f64>,
    pub charge_full_ah: Option<f64>,
    pub charge_full_design_ah: Option<f64>,
    pub cycle_count: Option<u32>,
    pub has_charge_end_threshold: bool,
}

/// What a supply directory turned out to be.
#[derive(Debug, Clone, PartialEq)]
pub enum Supply {
    Battery(BatteryReading),
    /// A mains/USB adapter and whether it is online.
    Ac { name: String, online: bool },
    /// Peripheral batteries (`scope=Device`) and anything else we ignore.
    Ignored,
}

fn num(attrs: &HashMap<String, String>, key: &str) -> Option<f64> {
    attrs
        .get(key)
        .and_then(|v| v.trim().parse::<f64>().ok())
        .filter(|v| v.is_finite())
}

/// A micro-unit sysfs value (µV, µW, µA, µWh, µAh) converted to base units.
fn micro(attrs: &HashMap<String, String>, key: &str) -> Option<f64> {
    num(attrs, key).map(|v| v / 1_000_000.0)
}

/// A level/capacity field: negative or absurd values are treated as missing.
fn micro_pos(attrs: &HashMap<String, String>, key: &str) -> Option<f64> {
    micro(attrs, key).filter(|v| *v >= 0.0)
}

pub fn parse_supply(name: &str, attrs: &HashMap<String, String>) -> Supply {
    let kind = attrs.get("type").map(|s| s.trim()).unwrap_or("");
    let scope = attrs.get("scope").map(|s| s.trim()).unwrap_or("");
    let is_adapter_name = name.starts_with("AC") || name.starts_with("ADP");
    match kind {
        "Battery" if scope == "Device" => Supply::Ignored,
        "Battery" if num(attrs, "present") == Some(0.0) => Supply::Ignored,
        "Battery" => Supply::Battery(BatteryReading {
            name: name.to_string(),
            capacity: num(attrs, "capacity").filter(|c| (0.0..=100.0).contains(c)),
            status: attrs.get("status").map(|s| ChargeStatus::parse(s)),
            voltage_v: micro_pos(attrs, "voltage_now").filter(|v| *v > 0.0),
            voltage_min_design_v: micro_pos(attrs, "voltage_min_design").filter(|v| *v > 0.0),
            power_w: micro(attrs, "power_now"),
            current_a: micro(attrs, "current_now"),
            energy_now_wh: micro_pos(attrs, "energy_now"),
            energy_full_wh: micro_pos(attrs, "energy_full"),
            energy_full_design_wh: micro_pos(attrs, "energy_full_design"),
            charge_now_ah: micro_pos(attrs, "charge_now"),
            charge_full_ah: micro_pos(attrs, "charge_full"),
            charge_full_design_ah: micro_pos(attrs, "charge_full_design"),
            cycle_count: num(attrs, "cycle_count")
                .filter(|c| *c > 0.0)
                .map(|c| c as u32),
            has_charge_end_threshold: attrs.contains_key("charge_control_end_threshold"),
        }),
        "Mains" | "USB" => Supply::Ac {
            name: name.to_string(),
            online: num(attrs, "online").unwrap_or(0.0) > 0.0,
        },
        "" if is_adapter_name => Supply::Ac {
            name: name.to_string(),
            online: num(attrs, "online").unwrap_or(0.0) > 0.0,
        },
        _ => Supply::Ignored,
    }
}

fn positive(v: Option<f64>) -> Option<f64> {
    v.map(f64::abs).filter(|v| *v > 0.0)
}

impl BatteryReading {
    pub fn basis(&self) -> Basis {
        if self.energy_now_wh.is_some() && self.energy_full_wh.is_some() {
            Basis::Energy
        } else if self.charge_now_ah.is_some() && self.charge_full_ah.is_some() {
            Basis::Charge
        } else {
            Basis::Percent
        }
    }
    /// Current level in basis units (Wh, Ah or %).
    pub fn level(&self) -> Option<f64> {
        match self.basis() {
            Basis::Energy => self.energy_now_wh,
            Basis::Charge => self.charge_now_ah,
            Basis::Percent => self.capacity,
        }
    }
    /// Full level in basis units.
    pub fn full(&self) -> Option<f64> {
        match self.basis() {
            Basis::Energy => self.energy_full_wh,
            Basis::Charge => self.charge_full_ah,
            Basis::Percent => Some(100.0),
        }
    }
    /// Design full level in basis units.
    pub fn design(&self) -> Option<f64> {
        match self.basis() {
            Basis::Energy => self.energy_full_design_wh,
            Basis::Charge => self.charge_full_design_ah,
            Basis::Percent => None,
        }
    }
    /// Instantaneous drain in basis units per hour, if the hardware reports one.
    pub fn rate(&self) -> Option<f64> {
        match self.basis() {
            Basis::Energy => positive(self.power_w).or_else(|| self.current_times_voltage()),
            Basis::Charge => positive(self.current_a),
            Basis::Percent => None,
        }
    }
    fn current_times_voltage(&self) -> Option<f64> {
        Some(positive(self.current_a)? * self.voltage_v?)
    }
    /// Instantaneous power in W, if it can be known.
    pub fn watts(&self) -> Option<f64> {
        positive(self.power_w).or_else(|| self.current_times_voltage())
    }
    /// State of charge in %, from `capacity` or computed from levels.
    pub fn percent(&self) -> Option<f64> {
        if let Some(c) = self.capacity {
            return Some(c);
        }
        match (self.level(), self.full()) {
            (Some(l), Some(f)) if f > 0.0 => Some((l / f * 100.0).clamp(0.0, 100.0)),
            _ => None,
        }
    }
    pub fn is_discharging(&self) -> bool {
        self.status == Some(ChargeStatus::Discharging)
    }
}

/// Everything read from sysfs at one moment.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Snapshot {
    pub batteries: Vec<BatteryReading>,
    /// `Some` when at least one adapter was found.
    pub ac_online: Option<bool>,
}

impl Snapshot {
    pub fn from_supplies(supplies: Vec<Supply>) -> Self {
        let mut snap = Snapshot::default();
        for s in supplies {
            match s {
                Supply::Battery(b) => snap.batteries.push(b),
                Supply::Ac { online, .. } => {
                    snap.ac_online = Some(snap.ac_online.unwrap_or(false) || online)
                }
                Supply::Ignored => {}
            }
        }
        snap.batteries.sort_by(|a, b| a.name.cmp(&b.name));
        snap
    }

    /// All system batteries merged into one view.
    pub fn battery(&self) -> Option<BatteryReading> {
        match self.batteries.as_slice() {
            [] => None,
            [one] => Some(one.clone()),
            many => Some(merge(many)),
        }
    }

    /// True on external power. Without an adapter node, falls back to the
    /// battery status; with no battery at all, true (nothing to protect).
    pub fn on_ac(&self) -> bool {
        if let Some(online) = self.ac_online {
            return online;
        }
        match self.battery() {
            None => true,
            Some(b) => !b.is_discharging(),
        }
    }
}

fn sum(values: impl Iterator<Item = Option<f64>>) -> Option<f64> {
    let mut total = 0.0;
    for v in values {
        total += v?;
    }
    Some(total)
}

/// Merge several packs. Levels and rates add up when every pack reports them;
/// voltage comes from the discharging pack with the lowest voltage, since that
/// is the one that will hit its cutoff first.
fn merge(packs: &[BatteryReading]) -> BatteryReading {
    let status = if packs.iter().any(|b| b.is_discharging()) {
        Some(ChargeStatus::Discharging)
    } else if packs.iter().any(|b| b.status == Some(ChargeStatus::Charging)) {
        Some(ChargeStatus::Charging)
    } else {
        packs[0].status
    };
    let volt_src = packs
        .iter()
        .filter(|b| b.is_discharging() && b.voltage_v.is_some())
        .min_by(|a, b| a.voltage_v.partial_cmp(&b.voltage_v).unwrap())
        .or_else(|| packs.iter().find(|b| b.voltage_v.is_some()))
        .unwrap_or(&packs[0]);
    let abs = |v: Option<f64>| v.map(f64::abs);
    let mut m = BatteryReading {
        name: packs.iter().map(|b| b.name.as_str()).collect::<Vec<_>>().join("+"),
        capacity: None,
        status,
        voltage_v: volt_src.voltage_v,
        voltage_min_design_v: volt_src.voltage_min_design_v,
        power_w: sum(packs.iter().map(|b| abs(b.power_w))),
        current_a: sum(packs.iter().map(|b| abs(b.current_a))),
        energy_now_wh: sum(packs.iter().map(|b| b.energy_now_wh)),
        energy_full_wh: sum(packs.iter().map(|b| b.energy_full_wh)),
        energy_full_design_wh: sum(packs.iter().map(|b| b.energy_full_design_wh)),
        charge_now_ah: sum(packs.iter().map(|b| b.charge_now_ah)),
        charge_full_ah: sum(packs.iter().map(|b| b.charge_full_ah)),
        charge_full_design_ah: sum(packs.iter().map(|b| b.charge_full_design_ah)),
        cycle_count: packs.iter().filter_map(|b| b.cycle_count).max(),
        has_charge_end_threshold: packs.iter().any(|b| b.has_charge_end_threshold),
    };
    if m.basis() == Basis::Percent {
        let caps: Vec<f64> = packs.iter().filter_map(|b| b.capacity).collect();
        if !caps.is_empty() {
            m.capacity = Some(caps.iter().sum::<f64>() / caps.len() as f64);
        }
    }
    m
}

#[cfg(test)]
mod tests {
    use super::*;

    fn attrs(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    fn bat(pairs: &[(&str, &str)]) -> BatteryReading {
        let mut a = attrs(pairs);
        a.entry("type".into()).or_insert_with(|| "Battery".into());
        match parse_supply("BAT0", &a) {
            Supply::Battery(b) => b,
            other => panic!("expected battery, got {other:?}"),
        }
    }

    #[test]
    fn status_parsing() {
        assert_eq!(ChargeStatus::parse("Discharging\n"), ChargeStatus::Discharging);
        assert_eq!(ChargeStatus::parse("Not charging"), ChargeStatus::NotCharging);
        assert_eq!(ChargeStatus::parse("Full"), ChargeStatus::Full);
        assert_eq!(ChargeStatus::parse("Charging"), ChargeStatus::Charging);
        assert_eq!(ChargeStatus::parse("weird"), ChargeStatus::Unknown);
        assert_eq!(ChargeStatus::Discharging.as_str(), "Discharging");
    }

    #[test]
    fn energy_battery_units() {
        let b = bat(&[
            ("capacity", "55"),
            ("status", "Discharging"),
            ("voltage_now", "11400000"),
            ("voltage_min_design", "11100000"),
            ("power_now", "8500000"),
            ("energy_now", "27500000"),
            ("energy_full", "50000000"),
            ("energy_full_design", "57000000"),
            ("cycle_count", "312"),
        ]);
        assert_eq!(b.basis(), Basis::Energy);
        assert_eq!(b.level(), Some(27.5));
        assert_eq!(b.full(), Some(50.0));
        assert_eq!(b.design(), Some(57.0));
        assert_eq!(b.rate(), Some(8.5));
        assert_eq!(b.watts(), Some(8.5));
        assert_eq!(b.voltage_v, Some(11.4));
        assert_eq!(b.cycle_count, Some(312));
        assert_eq!(b.percent(), Some(55.0));
        assert!(b.is_discharging());
    }

    #[test]
    fn charge_battery_uses_amps() {
        let b = bat(&[
            ("status", "Discharging"),
            ("voltage_now", "7600000"),
            ("current_now", "1000000"),
            ("charge_now", "2000000"),
            ("charge_full", "4000000"),
            ("charge_full_design", "5000000"),
        ]);
        assert_eq!(b.basis(), Basis::Charge);
        assert_eq!(b.level(), Some(2.0));
        assert_eq!(b.rate(), Some(1.0));
        assert!((b.watts().unwrap() - 7.6).abs() < 1e-9);
        // no capacity file: computed from levels
        assert_eq!(b.percent(), Some(50.0));
    }

    #[test]
    fn energy_battery_without_power_now_uses_current_times_voltage() {
        let b = bat(&[
            ("status", "Discharging"),
            ("voltage_now", "12000000"),
            ("current_now", "500000"),
            ("energy_now", "20000000"),
            ("energy_full", "40000000"),
        ]);
        assert!((b.rate().unwrap() - 6.0).abs() < 1e-9);
    }

    #[test]
    fn negative_and_zero_rates() {
        // some firmware reports discharge as negative current
        let b = bat(&[
            ("status", "Discharging"),
            ("current_now", "-1500000"),
            ("charge_now", "2000000"),
            ("charge_full", "4000000"),
        ]);
        assert_eq!(b.rate(), Some(1.5));
        // and some report 0 while discharging: treat as unknown
        let z = bat(&[
            ("status", "Discharging"),
            ("power_now", "0"),
            ("energy_now", "1"),
            ("energy_full", "2"),
        ]);
        assert_eq!(z.rate(), None);
    }

    #[test]
    fn missing_fields_are_none() {
        let b = bat(&[("capacity", "40"), ("status", "Discharging")]);
        assert_eq!(b.basis(), Basis::Percent);
        assert_eq!(b.level(), Some(40.0));
        assert_eq!(b.full(), Some(100.0));
        assert_eq!(b.design(), None);
        assert_eq!(b.rate(), None);
        assert_eq!(b.watts(), None);
        assert_eq!(b.voltage_v, None);
    }

    #[test]
    fn garbage_values_are_ignored() {
        let b = bat(&[("capacity", "abc"), ("voltage_now", ""), ("status", "Discharging")]);
        assert_eq!(b.capacity, None);
        assert_eq!(b.voltage_v, None);
    }

    #[test]
    fn peripheral_batteries_are_ignored() {
        let a = attrs(&[("type", "Battery"), ("scope", "Device"), ("capacity", "80")]);
        assert_eq!(parse_supply("hidpp_battery_0", &a), Supply::Ignored);
    }

    #[test]
    fn empty_battery_bay_is_ignored() {
        let a = attrs(&[("type", "Battery"), ("present", "0"), ("capacity", "0")]);
        assert_eq!(parse_supply("BAT1", &a), Supply::Ignored);
    }

    #[test]
    fn adapters() {
        let mains = attrs(&[("type", "Mains"), ("online", "1")]);
        assert_eq!(
            parse_supply("AC", &mains),
            Supply::Ac { name: "AC".into(), online: true }
        );
        // named ADP* without a type file
        let adp = attrs(&[("online", "0")]);
        assert_eq!(
            parse_supply("ADP1", &adp),
            Supply::Ac { name: "ADP1".into(), online: false }
        );
        let usb = attrs(&[("type", "USB"), ("online", "1")]);
        assert!(matches!(parse_supply("ucsi-source-psy-1", &usb), Supply::Ac { online: true, .. }));
    }

    #[test]
    fn snapshot_ac_detection() {
        let discharging = bat(&[("capacity", "50"), ("status", "Discharging")]);
        let s = Snapshot::from_supplies(vec![
            Supply::Battery(discharging.clone()),
            Supply::Ac { name: "AC".into(), online: false },
            Supply::Ac { name: "usb".into(), online: true },
        ]);
        assert!(s.on_ac(), "any online adapter means AC");

        let s = Snapshot::from_supplies(vec![Supply::Battery(discharging.clone())]);
        assert_eq!(s.ac_online, None);
        assert!(!s.on_ac(), "no adapter node: fall back to status");

        let s = Snapshot::from_supplies(vec![]);
        assert!(s.on_ac());
        assert!(s.battery().is_none());
    }

    #[test]
    fn two_batteries_are_merged() {
        let a = bat(&[
            ("status", "Discharging"),
            ("energy_now", "10000000"),
            ("energy_full", "20000000"),
            ("energy_full_design", "24000000"),
            ("power_now", "3000000"),
            ("voltage_now", "11000000"),
        ]);
        let mut b = bat(&[
            ("status", "Unknown"),
            ("energy_now", "20000000"),
            ("energy_full", "20000000"),
            ("energy_full_design", "24000000"),
            ("power_now", "0"),
            ("voltage_now", "12500000"),
        ]);
        b.name = "BAT1".into();
        let s = Snapshot::from_supplies(vec![Supply::Battery(a), Supply::Battery(b)]);
        let m = s.battery().unwrap();
        assert_eq!(m.level(), Some(30.0));
        assert_eq!(m.full(), Some(40.0));
        assert_eq!(m.design(), Some(48.0));
        assert_eq!(m.percent(), Some(75.0));
        assert_eq!(m.rate(), Some(3.0));
        assert!(m.is_discharging());
        assert_eq!(m.voltage_v, Some(11.0), "voltage of the discharging pack");
    }
}
