//! D-Bus interfaces: the power-profiles-daemon API (under both its current
//! and legacy names) and pbd's own `org.wernix.Pbd1`.
//!
//! Interfaces never hold engine state: getters read a [`Shared`] snapshot
//! the main loop publishes, and calls go to the main loop over a channel.
//! Signals are emitted from the main loop through static emitters, so no
//! interface lock is ever held across an await (no deadlocks).

use pbd_core::engine::{AppHold, Command, Reply, Status};
use pbd_core::faults::Level;
use pbd_core::history::Sample;
use pbd_core::profile::Profile;
use pbd_core::warnings::Action;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tokio::sync::{mpsc, oneshot};
use zbus::message::Header;
use zbus::object_server::SignalEmitter;
use zbus::{fdo, interface, proxy, Connection, OwnedVariant, Variant};

pub const PPD_NAME: &str = "org.freedesktop.UPower.PowerProfiles";
pub const PPD_PATH: &str = "/org/freedesktop/UPower/PowerProfiles";
pub const PPD_LEGACY_NAME: &str = "net.hadess.PowerProfiles";
pub const PPD_LEGACY_PATH: &str = "/net/hadess/PowerProfiles";
pub const PBD_NAME: &str = "org.wernix.Pbd1";
pub const PBD_PATH: &str = "/org/wernix/Pbd1";

/// polkit actions. The PPD ones keep their upstream ids so existing desktop
/// policies keep working.
pub const ACTION_SWITCH: &str = "org.freedesktop.UPower.PowerProfiles.switch-profile";
pub const ACTION_HOLD: &str = "org.freedesktop.UPower.PowerProfiles.hold-profile";
pub const ACTION_CONTROL: &str = "org.wernix.pbd.control";
pub const ACTION_RESPOND: &str = "org.wernix.pbd.respond-warning";

#[derive(Debug, Clone, PartialEq)]
pub struct WarningInfo {
    pub id: u32,
    pub level: Level,
    pub message: String,
    /// Unix seconds; 0 = no countdown.
    pub deadline: i64,
    pub test: bool,
}

/// What the getters show. Written only by the main loop.
#[derive(Debug, Clone, Default)]
pub struct Shared {
    pub status: Status,
    pub active: Option<Profile>,
    pub holds: Vec<AppHold>,
    pub warnings: Vec<WarningInfo>,
    /// (name the frontend gave, its unique bus name)
    pub frontend: Option<(String, String)>,
    pub platform_driver: Option<String>,
    pub cpu_driver: Option<String>,
    pub auto_suspend: bool,
}

pub type SharedRef = Arc<Mutex<Shared>>;

pub enum Request {
    Cmd(Command, oneshot::Sender<Result<Reply, String>>),
    History(u32, oneshot::Sender<Vec<Sample>>),
    RegisterFrontend { name: String, owner: String, reply: oneshot::Sender<()> },
    UnregisterFrontend { owner: String, reply: oneshot::Sender<()> },
}

#[proxy(
    interface = "org.freedesktop.PolicyKit1.Authority",
    default_service = "org.freedesktop.PolicyKit1",
    default_path = "/org/freedesktop/PolicyKit1/Authority"
)]
trait Authority {
    fn check_authorization(
        &self,
        subject: &(&str, HashMap<&str, Variant<'_>>),
        action_id: &str,
        details: &HashMap<&str, &str>,
        flags: u32,
        cancellation_id: &str,
    ) -> zbus::Result<(bool, bool, HashMap<String, String>)>;
}

#[derive(Clone)]
pub struct Ctx {
    pub shared: SharedRef,
    pub tx: mpsc::Sender<Request>,
    /// false on the session bus (tests): everyone is allowed.
    pub polkit: bool,
}

impl Ctx {
    fn shared(&self) -> std::sync::MutexGuard<'_, Shared> {
        self.shared.lock().unwrap_or_else(|e| e.into_inner())
    }

    async fn authorize(
        &self,
        conn: &Connection,
        hdr: Option<&Header<'_>>,
        action: &str,
        interactive: bool,
    ) -> fdo::Result<()> {
        if !self.polkit {
            return Ok(());
        }
        let sender = hdr
            .and_then(|h| h.sender())
            .map(|s| s.to_string())
            .ok_or_else(|| fdo::Error::AccessDenied("no sender".into()))?;
        let dbus = fdo::DBusProxy::new(conn).await.map_err(to_fdo)?;
        let bus_name: zbus::names::BusName<'_> =
            sender.as_str().try_into().map_err(|e: zbus::Error| to_fdo(e))?;
        if dbus.get_connection_unix_user(bus_name).await? == 0 {
            return Ok(());
        }
        let authority = AuthorityProxy::new(conn).await.map_err(to_fdo)?;
        let mut subject_details = HashMap::new();
        subject_details.insert("name", Variant::from(sender.as_str()));
        let (ok, _, _) = authority
            .check_authorization(
                &("system-bus-name", subject_details),
                action,
                &HashMap::new(),
                u32::from(interactive),
                "",
            )
            .await
            .map_err(to_fdo)?;
        if ok {
            Ok(())
        } else {
            Err(fdo::Error::AccessDenied(format!("not authorized for {action}")))
        }
    }

    async fn cmd(&self, c: Command) -> fdo::Result<Reply> {
        let (tx, rx) = oneshot::channel();
        self.tx
            .send(Request::Cmd(c, tx))
            .await
            .map_err(|_| fdo::Error::Failed("daemon is shutting down".into()))?;
        rx.await
            .map_err(|_| fdo::Error::Failed("daemon is shutting down".into()))?
            .map_err(fdo::Error::InvalidArgs)
    }
}

fn to_fdo(e: zbus::Error) -> fdo::Error {
    fdo::Error::Failed(e.to_string())
}

fn parse_profile(s: &str) -> fdo::Result<Profile> {
    Profile::parse(s).ok_or_else(|| fdo::Error::InvalidArgs(format!("unknown profile '{s}'")))
}

fn ov<'a>(v: impl Into<Variant<'a>>) -> OwnedVariant {
    OwnedVariant::try_from(v.into()).expect("plain values convert")
}

/// The PPD `Profiles` property.
pub fn ppd_profiles(s: &Shared) -> Vec<HashMap<String, OwnedVariant>> {
    Profile::ALL
        .iter()
        .map(|p| {
            let mut m = HashMap::new();
            m.insert("Profile".to_string(), ov(p.as_str()));
            m.insert("Driver".to_string(), ov("pbd"));
            m.insert(
                "PlatformDriver".to_string(),
                ov(s.platform_driver.clone().unwrap_or_else(|| "placeholder".into())),
            );
            m.insert(
                "CpuDriver".to_string(),
                ov(s.cpu_driver.clone().unwrap_or_else(|| "placeholder".into())),
            );
            m
        })
        .collect()
}

pub fn ppd_holds(s: &Shared) -> Vec<HashMap<String, OwnedVariant>> {
    s.holds
        .iter()
        .map(|h| {
            let mut m = HashMap::new();
            m.insert("ApplicationId".to_string(), ov(h.app_id.as_str()));
            m.insert("Profile".to_string(), ov(h.profile.as_str()));
            m.insert("Reason".to_string(), ov(h.reason.as_str()));
            m
        })
        .collect()
}

pub fn active_str(s: &Shared) -> String {
    s.active.unwrap_or(Profile::Balanced).as_str().to_string()
}

macro_rules! ppd_interface {
    ($ty:ident, $name:literal) => {
        pub struct $ty(pub Ctx);

        #[interface(interface = $name)]
        impl $ty {
            #[zbus(property)]
            fn active_profile(&self) -> String {
                active_str(&self.0.shared())
            }

            #[zbus(property)]
            async fn set_active_profile(
                &self,
                profile: String,
                #[zbus(header)] hdr: Option<Header<'_>>,
                #[zbus(connection)] conn: &Connection,
            ) -> fdo::Result<()> {
                let p = parse_profile(&profile)?;
                self.0.authorize(conn, hdr.as_ref(), ACTION_SWITCH, false).await?;
                self.0.cmd(Command::Set(p)).await.map(|_| ())
            }

            #[zbus(property)]
            fn performance_inhibited(&self) -> String {
                String::new()
            }

            #[zbus(property)]
            fn performance_degraded(&self) -> String {
                String::new()
            }

            #[zbus(property)]
            fn profiles(&self) -> Vec<HashMap<String, OwnedVariant>> {
                ppd_profiles(&self.0.shared())
            }

            #[zbus(property)]
            fn actions(&self) -> Vec<String> {
                vec![]
            }

            #[zbus(property)]
            fn actions_info(&self) -> Vec<HashMap<String, OwnedVariant>> {
                vec![]
            }

            #[zbus(property)]
            fn active_profile_holds(&self) -> Vec<HashMap<String, OwnedVariant>> {
                ppd_holds(&self.0.shared())
            }

            #[zbus(property)]
            fn version(&self) -> String {
                concat!(env!("CARGO_PKG_VERSION"), " (pbd)").to_string()
            }

            #[zbus(property)]
            fn battery_aware(&self) -> bool {
                true
            }

            async fn hold_profile(
                &self,
                profile: &str,
                reason: &str,
                application_id: &str,
                #[zbus(header)] hdr: Header<'_>,
                #[zbus(connection)] conn: &Connection,
            ) -> fdo::Result<u32> {
                let p = parse_profile(profile)?;
                self.0.authorize(conn, Some(&hdr), ACTION_HOLD, false).await?;
                let owner = hdr.sender().map(|s| s.to_string()).unwrap_or_default();
                match self
                    .0
                    .cmd(Command::AppHold {
                        profile: p,
                        reason: reason.to_string(),
                        app_id: application_id.to_string(),
                        owner,
                    })
                    .await?
                {
                    Reply::Cookie(c) => Ok(c),
                    _ => Err(fdo::Error::Failed("no cookie".into())),
                }
            }

            async fn release_profile(&self, cookie: u32) -> fdo::Result<()> {
                self.0.cmd(Command::AppRelease { cookie }).await.map(|_| ())
            }

            fn set_action_enabled(&self, action: &str, _enabled: bool) -> fdo::Result<()> {
                Err(fdo::Error::NotSupported(format!("pbd has no action '{action}'")))
            }

            #[zbus(signal)]
            pub async fn profile_released(emitter: &SignalEmitter<'_>, cookie: u32) -> zbus::Result<()>;
        }
    };
}

ppd_interface!(PowerProfiles, "org.freedesktop.UPower.PowerProfiles");
ppd_interface!(LegacyPowerProfiles, "net.hadess.PowerProfiles");

/// -1 stands for "unknown" in pbd's numeric properties.
fn or_unknown(v: Option<f64>) -> f64 {
    v.unwrap_or(-1.0)
}

/// Every `org.wernix.Pbd1` property, for change notifications.
pub fn pbd_properties(s: &Shared) -> Vec<(&'static str, OwnedVariant)> {
    let st = &s.status;
    vec![
        ("HasBattery", ov(st.has_battery)),
        ("OnBattery", ov(st.has_battery && !st.on_ac)),
        ("State", ov(st.state.as_str())),
        ("Percentage", ov(or_unknown(st.percent))),
        ("EffectivePercentage", ov(or_unknown(st.effective_percent))),
        ("Voltage", ov(or_unknown(st.voltage_v))),
        ("DrainRate", ov(or_unknown(st.drain_w))),
        ("TimeLeft", ov(st.time_left_s.map(|t| t.round() as i64).unwrap_or(-1))),
        ("Health", ov(or_unknown(st.health))),
        ("CycleCount", ov(st.cycle_count.map(|c| c as i32).unwrap_or(-1))),
        ("Faults", ov(faults(s))),
        ("Reason", ov(st.reason.as_str())),
        ("ActiveProfile", ov(active_str(s))),
        ("TargetProfile", ov(st.target.map(|p| p.as_str()).unwrap_or(""))),
        ("HoldDescription", ov(st.hold.clone().unwrap_or_default())),
        ("LearnedCutoff", ov(or_unknown(st.learned.cutoff_pct))),
        ("LearnedVoltageFloor", ov(or_unknown(st.learned.voltage_floor_v))),
        ("ActiveWarnings", ov(warnings(s))),
        ("PrimaryFrontend", ov(s.frontend.as_ref().map(|f| f.0.clone()).unwrap_or_default())),
        ("AutoSuspend", ov(s.auto_suspend)),
    ]
}

fn faults(s: &Shared) -> Vec<(String, String, String)> {
    s.status
        .faults
        .iter()
        .map(|f| (f.kind.as_str().to_string(), f.level.as_str().to_string(), f.message.clone()))
        .collect()
}

fn warnings(s: &Shared) -> Vec<(u32, String, String, i64, bool)> {
    s.warnings
        .iter()
        .map(|w| (w.id, w.level.as_str().to_string(), w.message.clone(), w.deadline, w.test))
        .collect()
}

pub struct Pbd1(pub Ctx);

#[interface(interface = "org.wernix.Pbd1")]
impl Pbd1 {
    #[zbus(property)]
    fn has_battery(&self) -> bool {
        self.0.shared().status.has_battery
    }
    #[zbus(property)]
    fn on_battery(&self) -> bool {
        let s = self.0.shared();
        s.status.has_battery && !s.status.on_ac
    }
    /// Unknown, Charging, Discharging, Full, Not charging, No battery.
    #[zbus(property)]
    fn state(&self) -> String {
        self.0.shared().status.state.clone()
    }
    /// Reported charge in %, -1 if unknown.
    #[zbus(property)]
    fn percentage(&self) -> f64 {
        or_unknown(self.0.shared().status.percent)
    }
    /// Charge rescaled so the learned cutoff is 0 %, -1 if unknown.
    #[zbus(property)]
    fn effective_percentage(&self) -> f64 {
        or_unknown(self.0.shared().status.effective_percent)
    }
    /// Volts, -1 if unknown.
    #[zbus(property)]
    fn voltage(&self) -> f64 {
        or_unknown(self.0.shared().status.voltage_v)
    }
    /// Smoothed drain in W, -1 if unknown or on AC.
    #[zbus(property)]
    fn drain_rate(&self) -> f64 {
        or_unknown(self.0.shared().status.drain_w)
    }
    /// Seconds until the learned cutoff, -1 if unknown or on AC.
    #[zbus(property)]
    fn time_left(&self) -> i64 {
        self.0.shared().status.time_left_s.map(|t| t.round() as i64).unwrap_or(-1)
    }
    /// Full ÷ design capacity (0-1), -1 if unknown.
    #[zbus(property)]
    fn health(&self) -> f64 {
        or_unknown(self.0.shared().status.health)
    }
    #[zbus(property)]
    fn cycle_count(&self) -> i32 {
        self.0.shared().status.cycle_count.map(|c| c as i32).unwrap_or(-1)
    }
    /// (kind, level, message) for each active fault.
    #[zbus(property)]
    fn faults(&self) -> Vec<(String, String, String)> {
        faults(&self.0.shared())
    }
    /// Why the current profile was chosen, e.g. "on battery, 22 min left".
    #[zbus(property)]
    fn reason(&self) -> String {
        self.0.shared().status.reason.clone()
    }
    #[zbus(property)]
    fn active_profile(&self) -> String {
        active_str(&self.0.shared())
    }
    /// What the rules want now (may differ from ActiveProfile during hysteresis).
    #[zbus(property)]
    fn target_profile(&self) -> String {
        self.0.shared().status.target.map(|p| p.as_str().to_string()).unwrap_or_default()
    }
    /// Description of the hold in force, or "".
    #[zbus(property)]
    fn hold_description(&self) -> String {
        self.0.shared().status.hold.clone().unwrap_or_default()
    }
    /// The learned effective 0 % in %, -1 if none.
    #[zbus(property)]
    fn learned_cutoff(&self) -> f64 {
        or_unknown(self.0.shared().status.learned.cutoff_pct)
    }
    /// Volts, -1 if none.
    #[zbus(property)]
    fn learned_voltage_floor(&self) -> f64 {
        or_unknown(self.0.shared().status.learned.voltage_floor_v)
    }
    /// (id, level, message, deadline unix s or 0, test) for each warning on screen.
    #[zbus(property)]
    fn active_warnings(&self) -> Vec<(u32, String, String, i64, bool)> {
        warnings(&self.0.shared())
    }
    /// Name of the registered primary frontend, or "".
    #[zbus(property)]
    fn primary_frontend(&self) -> String {
        self.0.shared().frontend.as_ref().map(|f| f.0.clone()).unwrap_or_default()
    }
    #[zbus(property)]
    fn auto_suspend(&self) -> bool {
        self.0.shared().auto_suspend
    }

    async fn set_profile(
        &self,
        profile: &str,
        #[zbus(header)] hdr: Header<'_>,
        #[zbus(connection)] conn: &Connection,
    ) -> fdo::Result<()> {
        let p = parse_profile(profile)?;
        self.0.authorize(conn, Some(&hdr), ACTION_CONTROL, true).await?;
        self.0.cmd(Command::Set(p)).await.map(|_| ())
    }

    /// Hold a profile for `seconds` (0 = until Auto).
    async fn hold(
        &self,
        profile: &str,
        seconds: u64,
        #[zbus(header)] hdr: Header<'_>,
        #[zbus(connection)] conn: &Connection,
    ) -> fdo::Result<()> {
        let p = parse_profile(profile)?;
        self.0.authorize(conn, Some(&hdr), ACTION_CONTROL, true).await?;
        let duration_s = (seconds > 0).then_some(seconds as f64);
        self.0.cmd(Command::Hold { profile: p, duration_s }).await.map(|_| ())
    }

    async fn auto(&self, #[zbus(header)] hdr: Header<'_>, #[zbus(connection)] conn: &Connection) -> fdo::Result<()> {
        self.0.authorize(conn, Some(&hdr), ACTION_CONTROL, true).await?;
        self.0.cmd(Command::Auto).await.map(|_| ())
    }

    /// action: "plug-in", "dismiss" or "suspend".
    async fn respond_to_warning(
        &self,
        id: u32,
        action: &str,
        #[zbus(header)] hdr: Header<'_>,
        #[zbus(connection)] conn: &Connection,
    ) -> fdo::Result<()> {
        let a = Action::parse(action)
            .ok_or_else(|| fdo::Error::InvalidArgs(format!("unknown action '{action}'")))?;
        self.0.authorize(conn, Some(&hdr), ACTION_RESPOND, false).await?;
        self.0.cmd(Command::Respond { id, action: a }).await.map(|_| ())
    }

    /// Fire a fake warning. A test critical only really suspends if `real`.
    async fn test_warning(
        &self,
        level: &str,
        real: bool,
        #[zbus(header)] hdr: Header<'_>,
        #[zbus(connection)] conn: &Connection,
    ) -> fdo::Result<u32> {
        let l = Level::parse(level)
            .ok_or_else(|| fdo::Error::InvalidArgs(format!("unknown level '{level}'")))?;
        self.0.authorize(conn, Some(&hdr), ACTION_CONTROL, true).await?;
        match self.0.cmd(Command::TestWarning { level: l, real }).await? {
            Reply::Id(id) => Ok(id),
            _ => Err(fdo::Error::Failed("no id".into())),
        }
    }

    /// Recent samples, oldest first: (unix time, %, volts, watts, on AC).
    /// Unknown values are -1.
    async fn history(&self, limit: u32) -> fdo::Result<Vec<(i64, f64, f64, f64, bool)>> {
        let (tx, rx) = oneshot::channel();
        self.0
            .tx
            .send(Request::History(limit.clamp(1, 10_000), tx))
            .await
            .map_err(|_| fdo::Error::Failed("shutting down".into()))?;
        let samples = rx.await.map_err(|_| fdo::Error::Failed("shutting down".into()))?;
        Ok(samples
            .into_iter()
            .map(|s| (s.t, or_unknown(s.pct), or_unknown(s.voltage_v), or_unknown(s.power_w), s.on_ac))
            .collect())
    }

    /// Forget the learned cutoff (after replacing the battery).
    async fn forget_cutoff(
        &self,
        #[zbus(header)] hdr: Header<'_>,
        #[zbus(connection)] conn: &Connection,
    ) -> fdo::Result<()> {
        self.0.authorize(conn, Some(&hdr), ACTION_CONTROL, true).await?;
        self.0.cmd(Command::ForgetLearned).await.map(|_| ())
    }

    /// Become the primary frontend (e.g. Wernix Shell). While one is
    /// registered, pbd-agent stays silent. Released when the caller leaves the bus.
    async fn register_frontend(
        &self,
        name: &str,
        #[zbus(header)] hdr: Header<'_>,
        #[zbus(connection)] conn: &Connection,
    ) -> fdo::Result<()> {
        self.0.authorize(conn, Some(&hdr), ACTION_RESPOND, false).await?;
        let owner = hdr.sender().map(|s| s.to_string()).unwrap_or_default();
        let (tx, rx) = oneshot::channel();
        self.0
            .tx
            .send(Request::RegisterFrontend { name: name.to_string(), owner, reply: tx })
            .await
            .map_err(|_| fdo::Error::Failed("shutting down".into()))?;
        rx.await.map_err(|_| fdo::Error::Failed("shutting down".into()))
    }

    async fn unregister_frontend(&self, #[zbus(header)] hdr: Header<'_>) -> fdo::Result<()> {
        let owner = hdr.sender().map(|s| s.to_string()).unwrap_or_default();
        let (tx, rx) = oneshot::channel();
        self.0
            .tx
            .send(Request::UnregisterFrontend { owner, reply: tx })
            .await
            .map_err(|_| fdo::Error::Failed("shutting down".into()))?;
        rx.await.map_err(|_| fdo::Error::Failed("shutting down".into()))
    }

    #[zbus(signal)]
    pub async fn warning_raised(
        emitter: &SignalEmitter<'_>,
        level: &str,
        id: u32,
        message: &str,
        deadline: i64,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    pub async fn warning_cleared(emitter: &SignalEmitter<'_>, id: u32) -> zbus::Result<()>;

    /// The daemon is about to suspend (`test` = it won't really).
    #[zbus(signal)]
    pub async fn suspending(emitter: &SignalEmitter<'_>, reason: &str, test: bool) -> zbus::Result<()>;
}
