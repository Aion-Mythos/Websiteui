//! The main loop: one task owns the engine. It sleeps until the engine's
//! next wake-up, a uevent, a D-Bus request or a signal, then carries out the
//! resulting effects.

use crate::dbus::{self, LegacyPowerProfiles, Pbd1, PowerProfiles, Request, Shared, SharedRef, WarningInfo};
use crate::store::Store;
use crate::sysfs_io::{read_snapshot, RealSys};
use crate::{conflict, logind, uevent};
use futures_util::StreamExt;
use pbd_core::backend::{apply_charge_threshold, Backends};
use pbd_core::config::Config;
use pbd_core::engine::{Command, Effect, Engine, Time};
use pbd_core::history::{LastSession, Record};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::signal::unix::{signal, SignalKind};
use tokio::sync::mpsc;
use tokio::time::Instant;
use tracing::{error, info, warn};
use zbus::fdo::{Properties, RequestNameFlags, RequestNameReply};
use zbus::names::InterfaceName;
use zbus::object_server::SignalEmitter;
use zbus::{Connection, OwnedVariant};

#[derive(Debug, Clone)]
pub struct Options {
    pub session_bus: bool,
    pub config: PathBuf,
    pub state_dir: PathBuf,
    pub sysfs_root: PathBuf,
    pub proc_root: PathBuf,
    pub dry_run_suspend: bool,
    pub skip_conflict_check: bool,
}

pub fn load_config(path: &std::path::Path) -> Result<Config, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => Config::from_toml_str(&text).map_err(|e| format!("{}: {e}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

struct Daemon {
    opts: Options,
    start: Instant,
    engine: Engine,
    store: Store,
    sys: RealSys,
    backends: Backends,
    conn: Connection,
    system_conn: Option<Connection>,
    shared: SharedRef,
    pending_read: Option<f64>,
    last_props: HashMap<&'static str, OwnedVariant>,
    last_ppd: Option<(String, usize, Vec<String>)>,
}

impl Daemon {
    fn now(&self) -> Time {
        let wall = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
        Time { mono: self.start.elapsed().as_secs_f64(), wall }
    }

    fn read(&mut self) -> Vec<Effect> {
        let snap = read_snapshot(&self.opts.sysfs_root);
        let t = self.now();
        self.pending_read = None;
        self.engine.update(snap, t)
    }

    fn flush_interval(&self) -> f64 {
        let h = &self.engine.config().history;
        if self.engine.status().on_ac {
            h.flush_ac_s
        } else if self.engine.is_low() {
            h.flush_low_s
        } else {
            h.flush_battery_s
        }
    }

    fn next_deadline(&self) -> Option<f64> {
        [self.engine.next_wakeup(), self.pending_read, self.store.flush_due(self.flush_interval())]
            .into_iter()
            .flatten()
            .reduce(f64::min)
    }

    fn apply_charge_threshold(&mut self) {
        let Some(th) = self.engine.config().battery.charge_stop_threshold else { return };
        let names: Vec<String> = read_snapshot(&self.opts.sysfs_root).batteries.iter().map(|b| b.name.clone()).collect();
        for (path, r) in apply_charge_threshold(&mut self.sys, &names, th) {
            match r {
                Ok(()) => info!("charge stop threshold set to {th}% ({path})"),
                Err(e) => warn!("charge stop threshold: {e}"),
            }
        }
    }

    fn probe_backends(&mut self) {
        let b = &self.engine.config().backends;
        self.backends = Backends::probe(&self.sys, b.platform_profile, b.cpu_epp);
        info!(
            "backends: platform_profile={} epp={} cpus (driver {})",
            self.backends.platform_choices.as_ref().map(|c| c.join("/")).unwrap_or_else(|| "none".into()),
            self.backends.epp_paths.len(),
            self.backends.cpu_driver.as_deref().unwrap_or("none"),
        );
    }

    async fn handle(&mut self, fx: Vec<Effect>) {
        let t = self.now();
        let mut signals = vec![];
        for e in fx {
            match e {
                Effect::ApplyProfile(p) => {
                    for err in self.backends.apply(&mut self.sys, p) {
                        warn!("applying {p}: {err}");
                    }
                    info!("profile {p}: {}", self.engine.status().reason);
                }
                Effect::Record(s) => self.store.history.push(Record::Sample(s)),
                Effect::LearnedChanged(l) => self.store.save_learned(&l),
                Effect::Suspend { test, reason } => {
                    let dry = test || self.opts.dry_run_suspend;
                    signals.push(Effect::Suspend { test: dry, reason: reason.clone() });
                    if dry {
                        info!("test: would suspend now ({reason})");
                    } else {
                        warn!("suspending: {reason}");
                        self.store.flush(t.mono);
                        let conn = self.system_conn.clone();
                        tokio::spawn(async move {
                            let Some(conn) = conn else {
                                error!("cannot suspend: no system bus");
                                return;
                            };
                            match logind::suspend_chain(&conn).await {
                                Ok(m) => info!("logind {m} requested"),
                                Err(e) => error!("could not suspend, hibernate or power off: {e}"),
                            }
                        });
                    }
                }
                other => signals.push(other),
            }
        }
        self.publish(t);
        for s in signals {
            self.emit(s).await;
        }
        self.emit_property_changes().await;
    }

    /// Copy engine state into what the D-Bus getters read.
    fn publish(&self, t: Time) {
        let mut sh = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        sh.status = self.engine.status().clone();
        sh.active = self.engine.active_profile();
        sh.holds = self.engine.app_holds().to_vec();
        sh.warnings = self
            .engine
            .shown_warnings()
            .into_iter()
            .map(|w| WarningInfo {
                id: w.id,
                level: w.level,
                message: w.message,
                deadline: w.deadline.map(|d| t.wall_of(d)).unwrap_or(0),
                test: w.test,
            })
            .collect();
        sh.platform_driver = self.backends.platform_driver().map(str::to_string);
        sh.cpu_driver = self.backends.cpu_driver.clone().filter(|_| !self.backends.epp_paths.is_empty());
        sh.auto_suspend = self.engine.config().suspend.auto_suspend;
    }

    fn emitter(&self, path: &'static str) -> Option<SignalEmitter<'static>> {
        SignalEmitter::new(&self.conn, path).ok()
    }

    async fn emit(&self, e: Effect) {
        let r = match e {
            Effect::WarningRaised { id, level, message, deadline_wall, .. } => {
                info!("warning {id} ({}): {message}", level.as_str());
                let Some(em) = self.emitter(dbus::PBD_PATH) else { return };
                Pbd1::warning_raised(&em, level.as_str(), id, &message, deadline_wall.unwrap_or(0)).await
            }
            Effect::WarningCleared(id) => {
                let Some(em) = self.emitter(dbus::PBD_PATH) else { return };
                Pbd1::warning_cleared(&em, id).await
            }
            Effect::Suspend { test, reason } => {
                let Some(em) = self.emitter(dbus::PBD_PATH) else { return };
                Pbd1::suspending(&em, &reason, test).await
            }
            Effect::HoldReleased(cookie) => {
                if let Some(em) = self.emitter(dbus::PPD_PATH) {
                    let _ = PowerProfiles::profile_released(&em, cookie).await;
                }
                let Some(em) = self.emitter(dbus::PPD_LEGACY_PATH) else { return };
                LegacyPowerProfiles::profile_released(&em, cookie).await
            }
            _ => Ok(()),
        };
        if let Err(e) = r {
            warn!("emitting signal: {e}");
        }
    }

    async fn emit_property_changes(&mut self) {
        let (props, ppd) = {
            let sh = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            let props = dbus::pbd_properties(&sh);
            let ppd = (dbus::active_str(&sh), sh.holds.len(), sh.holds.iter().map(|h| format!("{h:?}")).collect());
            (props, ppd)
        };
        let mut changed: HashMap<&str, zbus::Variant<'_>> = HashMap::new();
        for (k, v) in &props {
            if self.last_props.get(k) != Some(v) {
                changed.insert(k, zbus::Variant::from(v.clone()));
            }
        }
        if !changed.is_empty()
            && let Some(em) = self.emitter(dbus::PBD_PATH)
        {
            let iface = InterfaceName::from_static_str_unchecked(dbus::PBD_NAME);
            if let Err(e) = Properties::properties_changed(&em, iface, changed, (&[][..]).into()).await {
                warn!("PropertiesChanged: {e}");
            }
        }
        self.last_props = props.into_iter().collect();

        if self.last_ppd.as_ref() != Some(&ppd) {
            let old = self.last_ppd.replace(ppd.clone());
            let sh = self.shared.lock().unwrap_or_else(|e| e.into_inner()).clone();
            for (name, path) in [(dbus::PPD_NAME, dbus::PPD_PATH), (dbus::PPD_LEGACY_NAME, dbus::PPD_LEGACY_PATH)] {
                let mut m: HashMap<&str, zbus::Variant<'_>> = HashMap::new();
                if old.as_ref().map(|o| &o.0) != Some(&ppd.0) {
                    m.insert("ActiveProfile", zbus::Variant::from(ppd.0.clone()));
                }
                if old.as_ref().map(|o| (&o.1, &o.2)) != Some((&ppd.1, &ppd.2)) {
                    m.insert("ActiveProfileHolds", zbus::Variant::from(dbus::ppd_holds(&sh)));
                }
                if m.is_empty() {
                    continue;
                }
                let Some(em) = self.emitter(path) else { continue };
                let iface = InterfaceName::from_static_str_unchecked(name);
                if let Err(e) = Properties::properties_changed(&em, iface, m, (&[][..]).into()).await {
                    warn!("PropertiesChanged: {e}");
                }
            }
        }
    }

    async fn request(&mut self, req: Request) {
        let t = self.now();
        match req {
            Request::Cmd(cmd, reply) => {
                let (r, fx) = self.engine.command(cmd, t);
                // Reply first: the caller must not wait on our signal emission.
                let _ = reply.send(r);
                self.handle(fx).await;
            }
            Request::History(limit, reply) => {
                let _ = reply.send(self.store.history.recent_samples(limit as usize));
            }
            Request::RegisterFrontend { name, owner, reply } => {
                info!("primary frontend: {name} ({owner})");
                self.shared.lock().unwrap_or_else(|e| e.into_inner()).frontend = Some((name, owner));
                let _ = reply.send(());
                self.emit_property_changes().await;
            }
            Request::UnregisterFrontend { owner, reply } => {
                self.drop_frontend(&owner);
                let _ = reply.send(());
                self.emit_property_changes().await;
            }
        }
    }

    fn drop_frontend(&self, owner: &str) {
        let mut sh = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        if sh.frontend.as_ref().is_some_and(|f| f.1 == owner) {
            info!("primary frontend {owner} gone");
            sh.frontend = None;
        }
    }

    async fn owner_gone(&mut self, owner: String) {
        self.drop_frontend(&owner);
        let t = self.now();
        let (_, fx) = self.engine.command(Command::OwnerGone { owner }, t);
        self.handle(fx).await;
    }

    async fn reload(&mut self) {
        match load_config(&self.opts.config) {
            Ok(cfg) => {
                info!("configuration reloaded");
                self.store.history.set_max_age((cfg.history.max_hours * 3600.0) as i64);
                let t = self.now();
                let (_, mut fx) = self.engine.command(Command::Reload(Box::new(cfg)), t);
                self.probe_backends();
                self.apply_charge_threshold();
                if let Some(p) = self.engine.active_profile() {
                    fx.push(Effect::ApplyProfile(p));
                }
                self.handle(fx).await;
            }
            Err(e) => error!("reload failed, keeping the old configuration: {e}"),
        }
    }

    async fn sleep_event(&mut self, going_to_sleep: bool) {
        let t = self.now();
        if going_to_sleep {
            self.store.history.push(Record::Sleep(t.wall));
            self.store.flush(t.mono);
        } else {
            info!("resumed");
            self.store.history.push(Record::Wake(t.wall));
            let (_, mut fx) = self.engine.command(Command::Resumed, t);
            // Some firmware forgets platform_profile over sleep.
            if let Some(p) = self.engine.active_profile() {
                fx.push(Effect::ApplyProfile(p));
            }
            fx.extend(self.read());
            self.handle(fx).await;
        }
    }

    fn shutdown(&mut self) {
        let t = self.now();
        self.store.history.push(Record::Clean(t.wall));
        self.store.flush(t.mono);
        info!("clean shutdown recorded");
    }
}

async fn watch_owners(conn: Connection, tx: mpsc::Sender<String>) {
    let Ok(proxy) = zbus::fdo::DBusProxy::new(&conn).await else { return };
    let Ok(mut stream) = proxy.receive_name_owner_changed().await else { return };
    while let Some(sig) = stream.next().await {
        let Ok(args) = sig.args() else { continue };
        if args.name().starts_with(':') && args.new_owner().is_none() && tx.send(args.name().to_string()).await.is_err() {
            break;
        }
    }
}

async fn own_name(conn: &Connection, name: &'static str) -> Result<(), String> {
    match conn.request_name_with_flags(name, RequestNameFlags::DO_NOT_QUEUE).await {
        Ok(RequestNameReply::PrimaryOwner) | Ok(RequestNameReply::AlreadyOwner) => Ok(()),
        Ok(_) => Err(format!(
            "{name} is already owned by another program; is power-profiles-daemon still running? \
             Stop it with `systemctl disable --now power-profiles-daemon`"
        )),
        Err(e) => Err(format!("cannot own {name}: {e}")),
    }
}

pub async fn run(opts: Options) -> Result<(), String> {
    let cfg = load_config(&opts.config)?;

    if !opts.skip_conflict_check {
        let mut found: Vec<&str> = conflict::running_processes(&opts.proc_root);
        if !opts.session_bus
            && let Ok(sys) = Connection::system().await
        {
            for u in conflict::active_units(&sys).await {
                if !found.iter().any(|f| u.starts_with(f)) {
                    found.push(u);
                }
            }
        }
        if !found.is_empty() {
            return Err(format!(
                "refusing to start: {} is active. pbd replaces power-profiles-daemon, TLP and \
                 auto-cpufreq; running two power managers makes them fight over the same settings. \
                 Disable it (e.g. `systemctl disable --now {}`) and start pbd again.",
                found.join(", "),
                found[0].trim_end_matches(".service"),
            ));
        }
    }

    let start = Instant::now();
    let wall = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
    let (store, startup) = Store::open(
        &opts.state_dir,
        (cfg.history.max_hours * 3600.0) as i64,
        cfg.thresholds.max_learned_cutoff_pct,
        wall,
    );
    match startup.last_session {
        LastSession::AbruptOnBattery(s) => warn!(
            "the last session ended abruptly on battery at {}% / {} V",
            s.pct.map(|p| format!("{p:.0}")).unwrap_or_else(|| "?".into()),
            s.voltage_v.map(|v| format!("{v:.2}")).unwrap_or_else(|| "?".into()),
        ),
        other => info!("last session: {other:?}"),
    }
    if let Some(n) = startup.newly_learned {
        warn!("learned from it: treating {:.0}% as empty from now on", n.cutoff_pct.unwrap_or(0.0));
    }
    if let Some(c) = startup.learned.cutoff_pct {
        info!("learned cutoff {c:.0}%, voltage floor {:?} V", startup.learned.voltage_floor_v);
    }

    let shared: SharedRef = Arc::new(Mutex::new(Shared::default()));
    let (req_tx, mut req_rx) = mpsc::channel::<Request>(16);
    let ctx = dbus::Ctx { shared: shared.clone(), tx: req_tx, polkit: !opts.session_bus };

    let builder = if opts.session_bus { zbus::connection::Builder::session() } else { zbus::connection::Builder::system() };
    let conn = builder
        .serve_at(dbus::PPD_PATH, PowerProfiles(ctx.clone()))
        .serve_at(dbus::PPD_LEGACY_PATH, LegacyPowerProfiles(ctx.clone()))
        .serve_at(dbus::PBD_PATH, Pbd1(ctx.clone()))
        .build()
        .await
        .map_err(|e| format!("D-Bus: {e}"))?;
    for name in [dbus::PPD_NAME, dbus::PPD_LEGACY_NAME, dbus::PBD_NAME] {
        own_name(&conn, name).await?;
    }
    let system_conn = if opts.session_bus { Connection::system().await.ok() } else { Some(conn.clone()) };

    let (owner_tx, mut owner_rx) = mpsc::channel(16);
    tokio::spawn(watch_owners(conn.clone(), owner_tx));
    let (sleep_tx, mut sleep_rx) = mpsc::channel(4);
    if let Some(sc) = system_conn.clone() {
        tokio::spawn(logind::watch_sleep(sc, sleep_tx));
    }
    let mut uevents = match uevent::spawn() {
        Ok(rx) => Some(rx),
        Err(e) => {
            warn!("kernel uevents unavailable ({e}); relying on the fallback timer");
            None
        }
    };
    let mut hup = signal(SignalKind::hangup()).map_err(|e| e.to_string())?;
    let mut term = signal(SignalKind::terminate()).map_err(|e| e.to_string())?;
    let mut int = signal(SignalKind::interrupt()).map_err(|e| e.to_string())?;

    let mut d = Daemon {
        engine: Engine::new(cfg, startup.learned),
        sys: RealSys::new(opts.sysfs_root.clone()),
        backends: Backends::default(),
        opts,
        start,
        store,
        conn,
        system_conn,
        shared,
        pending_read: None,
        last_props: HashMap::new(),
        last_ppd: None,
    };
    d.probe_backends();
    d.apply_charge_threshold();
    let fx = d.read();
    d.handle(fx).await;
    if !d.engine.status().has_battery {
        info!("no battery found: staying idle");
    }

    loop {
        let deadline = d.next_deadline();
        let sleep = async {
            match deadline {
                Some(s) => tokio::time::sleep_until(d.start + Duration::from_secs_f64(s.max(0.0))).await,
                None => std::future::pending().await,
            }
        };
        let uevent = async {
            match uevents.as_mut() {
                Some(rx) => rx.recv().await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            _ = sleep => {
                let t = d.now().mono;
                let read_due = d.pending_read.is_some_and(|p| t >= p)
                    || d.engine.next_wakeup().is_some_and(|w| t >= w);
                if read_due {
                    let fx = d.read();
                    d.handle(fx).await;
                }
                if d.store.flush_due(d.flush_interval()).is_some_and(|f| t >= f) {
                    d.store.flush(t);
                }
            }
            ev = uevent => {
                match ev {
                    Some(()) => {
                        if d.pending_read.is_none() {
                            let debounce = d.engine.config().timing.uevent_debounce_s;
                            d.pending_read = Some(d.now().mono + debounce);
                        }
                    }
                    None => uevents = None,
                }
            }
            Some(req) = req_rx.recv() => d.request(req).await,
            Some(owner) = owner_rx.recv() => d.owner_gone(owner).await,
            Some(start) = sleep_rx.recv() => d.sleep_event(start).await,
            _ = hup.recv() => d.reload().await,
            _ = term.recv() => break,
            _ = int.recv() => break,
        }
    }
    d.shutdown();
    Ok(())
}
