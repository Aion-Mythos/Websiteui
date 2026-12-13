//! Runs the real `pbd` binary against a fixture sysfs tree on a private
//! session bus and checks what comes out over D-Bus.

use futures_util::StreamExt;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;
use zbus::{proxy, Connection};

#[proxy(
    interface = "org.freedesktop.UPower.PowerProfiles",
    default_service = "org.freedesktop.UPower.PowerProfiles",
    default_path = "/org/freedesktop/UPower/PowerProfiles"
)]
trait Ppd {
    #[zbus(property)]
    fn active_profile(&self) -> zbus::Result<String>;
    #[zbus(property)]
    fn set_active_profile(&self, p: &str) -> zbus::Result<()>;
    #[zbus(property)]
    fn profiles(&self) -> zbus::Result<Vec<std::collections::HashMap<String, zbus::OwnedVariant>>>;
    fn hold_profile(&self, profile: &str, reason: &str, app: &str) -> zbus::Result<u32>;
    fn release_profile(&self, cookie: u32) -> zbus::Result<()>;
    #[zbus(signal)]
    fn profile_released(&self, cookie: u32) -> zbus::Result<()>;
}

#[proxy(
    interface = "net.hadess.PowerProfiles",
    default_service = "net.hadess.PowerProfiles",
    default_path = "/net/hadess/PowerProfiles"
)]
trait Legacy {
    #[zbus(property)]
    fn active_profile(&self) -> zbus::Result<String>;
}

#[proxy(interface = "org.wernix.Pbd1", default_service = "org.wernix.Pbd1", default_path = "/org/wernix/Pbd1")]
trait Pbd {
    #[zbus(property)]
    fn percentage(&self) -> zbus::Result<f64>;
    #[zbus(property)]
    fn reason(&self) -> zbus::Result<String>;
    #[zbus(property)]
    fn learned_cutoff(&self) -> zbus::Result<f64>;
    #[zbus(property)]
    fn primary_frontend(&self) -> zbus::Result<String>;
    #[zbus(property)]
    fn faults(&self) -> zbus::Result<Vec<(String, String, String)>>;
    fn register_frontend(&self, name: &str) -> zbus::Result<()>;
    fn respond_to_warning(&self, id: u32, action: &str) -> zbus::Result<()>;
    fn test_warning(&self, level: &str, real: bool) -> zbus::Result<u32>;
    fn history(&self, limit: u32) -> zbus::Result<Vec<(i64, f64, f64, f64, bool)>>;
    #[zbus(signal)]
    fn warning_raised(&self, level: String, id: u32, message: String, deadline: i64) -> zbus::Result<()>;
    #[zbus(signal)]
    fn warning_cleared(&self, id: u32) -> zbus::Result<()>;
    #[zbus(signal)]
    fn suspending(&self, reason: String, test: bool) -> zbus::Result<()>;
}

struct Bus {
    child: Child,
    address: String,
}

impl Bus {
    fn start() -> Bus {
        let mut child = Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--print-address=1"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("dbus-daemon must be installed for the integration test");
        let mut line = String::new();
        BufReader::new(child.stdout.take().unwrap()).read_line(&mut line).unwrap();
        Bus { child, address: line.trim().to_string() }
    }
}

impl Drop for Bus {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct Daemon(Child);

impl Drop for Daemon {
    fn drop(&mut self) {
        // SIGTERM: clean shutdown
        unsafe { libc::kill(self.0.id() as i32, libc::SIGTERM) };
        let _ = self.0.wait();
    }
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap().flatten() {
        let dst = to.join(e.file_name());
        if e.file_type().unwrap().is_dir() {
            copy_dir(&e.path(), &dst);
        } else {
            std::fs::copy(e.path(), dst).unwrap();
        }
    }
}

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures").join(name)
}

const FAST_CONFIG: &str = r#"
[timing]
hysteresis_s = 1.0
poll_ac_s = 1.0
poll_battery_s = 0.5
poll_warning_s = 0.3
smoothing_window_s = 10.0
countdown_s = 2.0
rate_limit_s = 2.0
warning_repeat_s = 60.0
[history]
flush_ac_s = 0.5
flush_battery_s = 0.5
flush_low_s = 0.5
"#;

// Field order is drop order: stop the daemon before removing its files.
struct Setup {
    _daemon: Daemon,
    conn: Connection,
    _bus: Bus,
    sys: PathBuf,
    cfg: PathBuf,
    _tmp: tempfile::TempDir,
}

impl Setup {
    fn hup(&self) {
        unsafe { libc::kill(self._daemon.0.id() as i32, libc::SIGHUP) };
    }

    fn bat(&self, attr: &str, value: &str) {
        std::fs::write(self.sys.join("class/power_supply/BAT0").join(attr), format!("{value}\n")).unwrap();
    }
}

async fn setup(fixture_name: &str, learned: Option<&str>) -> Setup {
    let bus = Bus::start();
    let tmp = tempfile::tempdir().unwrap();
    let sys = tmp.path().join("sys");
    copy_dir(&fixture(fixture_name), &sys);
    let state = tmp.path().join("state");
    std::fs::create_dir_all(&state).unwrap();
    if let Some(l) = learned {
        std::fs::write(state.join("learned.toml"), l).unwrap();
    }
    let cfg = tmp.path().join("pbd.toml");
    std::fs::write(&cfg, FAST_CONFIG).unwrap();
    let daemon = Daemon(
        Command::new(env!("CARGO_BIN_EXE_pbd"))
            .args(["--session-bus", "--dry-run-suspend", "--skip-conflict-check"])
            .arg("--sysfs-root")
            .arg(&sys)
            .arg("--state-dir")
            .arg(&state)
            .arg("--config")
            .arg(&cfg)
            .env("DBUS_SESSION_BUS_ADDRESS", &bus.address)
            .env("PBD_LOG", "warn")
            .spawn()
            .unwrap(),
    );
    let conn = zbus::connection::Builder::address(bus.address.as_str()).build().await.unwrap();
    // wait for the daemon to own its names
    let dbus = zbus::fdo::DBusProxy::new(&conn).await.unwrap();
    for _ in 0..100 {
        let names = dbus.list_names().await.unwrap();
        if names.iter().any(|n| n.as_str() == "org.wernix.Pbd1") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    Setup { _daemon: daemon, conn, _bus: bus, sys, cfg, _tmp: tmp }
}

async fn within<F: std::future::Future>(secs: u64, f: F) -> F::Output {
    tokio::time::timeout(Duration::from_secs(secs), f).await.expect("timed out")
}

#[tokio::test]
async fn ppd_api_works_unchanged() {
    let s = setup("energy", None).await;
    let ppd = PpdProxy::new(&s.conn).await.unwrap();
    let legacy = LegacyProxy::new(&s.conn).await.unwrap();
    assert_eq!(ppd.active_profile().await.unwrap(), "balanced");
    assert_eq!(legacy.active_profile().await.unwrap(), "balanced");
    let profiles = ppd.profiles().await.unwrap();
    let names: Vec<String> = profiles
        .iter()
        .map(|m| String::try_from(m["Profile"].clone()).unwrap())
        .collect();
    assert_eq!(names, ["power-saver", "balanced", "performance"]);

    // a desktop toggle sets the property
    let mut changes = ppd.receive_active_profile_changed().await;
    ppd.set_active_profile("performance").await.unwrap();
    within(3, async {
        while let Some(c) = changes.next().await {
            if c.get().await.unwrap() == "performance" {
                break;
            }
        }
    })
    .await;
    assert_eq!(legacy.active_profile().await.unwrap(), "performance");
    assert_eq!(std::fs::read_to_string(s.sys.join("firmware/acpi/platform_profile")).unwrap().trim(), "performance");
    assert_eq!(
        std::fs::read_to_string(s.sys.join("devices/system/cpu/cpu1/cpufreq/energy_performance_preference"))
            .unwrap()
            .trim(),
        "performance"
    );
    assert!(ppd.set_active_profile("turbo").await.is_err());

    // holds (which a user choice releases, as in PPD)
    let mut released = ppd.receive_profile_released().await.unwrap();
    let cookie = ppd.hold_profile("power-saver", "testing", "org.example.Test").await.unwrap();
    assert_eq!(ppd.active_profile().await.unwrap(), "power-saver");
    assert!(ppd.hold_profile("balanced", "x", "y").await.is_err(), "PPD only holds performance/power-saver");
    ppd.release_profile(cookie).await.unwrap();
    let sig = within(3, released.next()).await.unwrap();
    assert_eq!(sig.args().unwrap().cookie, cookie);
}

/// The motivating case over D-Bus: a pack that died at 20 % / 11.0 V last
/// time reads 30 % and sags. The critical warning must come out while the
/// percentage is far from 0, the profile must go to power-saver, and the
/// countdown must end in a (dry-run) suspend.
#[tokio::test]
async fn voltage_sag_goes_critical_and_suspends() {
    let s = setup("worn", Some("cutoff_pct = 20.0\nvoltage_floor_v = 11.0\nlearned_at = 1\n")).await;
    let pbd = PbdProxy::new(&s.conn).await.unwrap();
    let ppd = PpdProxy::new(&s.conn).await.unwrap();
    assert_eq!(pbd.learned_cutoff().await.unwrap(), 20.0);
    s.bat("capacity", "30");
    s.bat("energy_now", "7800000");
    s.bat("voltage_now", "11400000");
    tokio::time::sleep(Duration::from_millis(800)).await;

    let mut raised = pbd.receive_warning_raised().await.unwrap();
    let mut suspending = pbd.receive_suspending().await.unwrap();
    // load arrives: voltage sags to the learned floor while it still reads 30 %
    s.bat("voltage_now", "10950000");
    s.bat("power_now", "30000000");

    let (level, id, deadline) = within(5, async {
        loop {
            let sig = raised.next().await.unwrap();
            let a = sig.args().unwrap();
            if a.level == "critical" && a.message.contains("voltage") {
                break (a.level.clone(), a.id, a.deadline);
            }
        }
    })
    .await;
    assert_eq!(level, "critical");
    assert!(deadline > 0, "critical carries the countdown deadline");
    assert_eq!(pbd.percentage().await.unwrap(), 30.0, "critical long before 0 %");
    let faults = pbd.faults().await.unwrap();
    assert!(faults.iter().any(|f| f.0 == "voltage-sag" && f.1 == "critical"), "{faults:?}");
    assert_eq!(ppd.active_profile().await.unwrap(), "power-saver");

    let sig = within(5, suspending.next()).await.unwrap();
    assert!(sig.args().unwrap().test, "dry run");
    let _ = id;
}

#[tokio::test]
async fn plugging_in_cancels_the_countdown() {
    let s = setup("energy", None).await;
    let pbd = PbdProxy::new(&s.conn).await.unwrap();
    let mut raised = pbd.receive_warning_raised().await.unwrap();
    let mut cleared = pbd.receive_warning_cleared().await.unwrap();
    let mut suspending = pbd.receive_suspending().await.unwrap();
    s.bat("capacity", "2");
    s.bat("energy_now", "1040000");
    let id = within(5, async {
        loop {
            let a = raised.next().await.unwrap();
            let a = a.args().unwrap();
            if a.level == "critical" {
                break a.id;
            }
        }
    })
    .await;
    std::fs::write(s.sys.join("class/power_supply/AC/online"), "1\n").unwrap();
    s.bat("status", "Charging");
    let c = within(3, cleared.next()).await.unwrap();
    assert_eq!(c.args().unwrap().id, id);
    // no suspend after the countdown would have ended
    let r = tokio::time::timeout(Duration::from_secs(3), suspending.next()).await;
    assert!(r.is_err(), "must not suspend after plugging in");
}

#[tokio::test]
async fn test_warning_and_frontends() {
    let s = setup("energy", None).await;
    let pbd = PbdProxy::new(&s.conn).await.unwrap();
    let mut raised = pbd.receive_warning_raised().await.unwrap();
    let mut cleared = pbd.receive_warning_cleared().await.unwrap();
    let id = pbd.test_warning("warning", false).await.unwrap();
    let sig = within(3, raised.next()).await.unwrap();
    assert_eq!(sig.args().unwrap().id, id);
    pbd.respond_to_warning(id, "dismiss").await.unwrap();
    assert_eq!(within(3, cleared.next()).await.unwrap().args().unwrap().id, id);
    assert!(pbd.respond_to_warning(id, "dismiss").await.is_err());
    assert!(pbd.test_warning("loud", false).await.is_err());

    // a primary frontend registers, and is forgotten when it leaves the bus
    let shell = zbus::connection::Builder::address(s._bus.address.as_str()).build().await.unwrap();
    PbdProxy::new(&shell).await.unwrap().register_frontend("wernix-shell").await.unwrap();
    assert_eq!(pbd.primary_frontend().await.unwrap(), "wernix-shell");
    drop(shell);
    within(3, async {
        loop {
            if pbd.primary_frontend().await.unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await;

    let h = pbd.history(10).await.unwrap();
    assert!(!h.is_empty());
    assert_eq!(h.last().unwrap().1, 64.0);
}

#[tokio::test]
async fn no_battery_stays_idle() {
    let s = setup("no_battery", None).await;
    let pbd = PbdProxy::new(&s.conn).await.unwrap();
    let ppd = PpdProxy::new(&s.conn).await.unwrap();
    assert_eq!(pbd.percentage().await.unwrap(), -1.0);
    assert_eq!(pbd.reason().await.unwrap(), "no battery");
    assert_eq!(ppd.active_profile().await.unwrap(), "balanced");
}

#[tokio::test]
async fn sighup_reloads_config_and_survives_a_bad_one() {
    let s = setup("energy", None).await;
    let ppd = PpdProxy::new(&s.conn).await.unwrap();
    assert_eq!(ppd.active_profile().await.unwrap(), "balanced");
    let mut changes = ppd.receive_active_profile_changed().await;
    std::fs::write(&s.cfg, format!("{FAST_CONFIG}\n[profiles]\nbattery = \"power-saver\"\n")).unwrap();
    s.hup();
    within(3, async {
        while let Some(c) = changes.next().await {
            if c.get().await.unwrap() == "power-saver" {
                break;
            }
        }
    })
    .await;
    // a broken file is rejected and the running configuration kept
    std::fs::write(&s.cfg, "[profiles]\nbattery = \"turbo\"\n").unwrap();
    s.hup();
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(ppd.active_profile().await.unwrap(), "power-saver");
}
