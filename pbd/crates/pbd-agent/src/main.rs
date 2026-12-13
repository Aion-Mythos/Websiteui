//! pbd-agent: shows pbd's warnings as desktop notifications in the user's
//! session and sends the chosen action back. It stays silent while another
//! frontend (such as Wernix Shell) is registered as the primary one.
//!
//! The countdown is the daemon's: this agent only displays it, so if the
//! agent crashes the suspend still happens.

mod present;

use futures_util::StreamExt;
use pbd_core::faults::Level;
use pbd_core::warnings::Action;
use present::{on_closed_by_user, render, Warning};
use std::collections::{HashMap, HashSet};
use std::time::Duration;
use tracing::{info, warn};
use zbus::{proxy, Connection, Variant};

#[proxy(interface = "org.wernix.Pbd1", default_service = "org.wernix.Pbd1", default_path = "/org/wernix/Pbd1")]
trait Pbd {
    #[zbus(property)]
    fn active_warnings(&self) -> zbus::Result<Vec<(u32, String, String, i64, bool)>>;
    #[zbus(property)]
    fn primary_frontend(&self) -> zbus::Result<String>;
    fn respond_to_warning(&self, id: u32, action: &str) -> zbus::Result<()>;
    #[zbus(signal)]
    fn warning_raised(&self, level: String, id: u32, message: String, deadline: i64) -> zbus::Result<()>;
    #[zbus(signal)]
    fn warning_cleared(&self, id: u32) -> zbus::Result<()>;
}

#[proxy(
    interface = "org.freedesktop.Notifications",
    default_service = "org.freedesktop.Notifications",
    default_path = "/org/freedesktop/Notifications"
)]
trait Notifications {
    #[allow(clippy::too_many_arguments)]
    fn notify(
        &self,
        app_name: &str,
        replaces_id: u32,
        app_icon: &str,
        summary: &str,
        body: &str,
        actions: &[&str],
        hints: HashMap<&str, Variant<'_>>,
        expire_timeout: i32,
    ) -> zbus::Result<u32>;
    fn close_notification(&self, id: u32) -> zbus::Result<()>;
    #[zbus(signal)]
    fn action_invoked(&self, id: u32, action_key: String) -> zbus::Result<()>;
    #[zbus(signal)]
    fn notification_closed(&self, id: u32, reason: u32) -> zbus::Result<()>;
}

/// NotificationClosed reason: dismissed by the user.
const CLOSED_BY_USER: u32 = 2;

struct Agent<'a> {
    pbd: PbdProxy<'a>,
    notes: NotificationsProxy<'a>,
    /// warning id → (warning, notification id; 0 = not on screen)
    shown: HashMap<u32, (Warning, u32)>,
    /// Notifications we closed ourselves (their Closed signal is not the user).
    closing: HashSet<u32>,
    silent: bool,
}

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

impl Agent<'_> {
    async fn show(&mut self, w: Warning) {
        let replaces = self.shown.get(&w.id).map(|s| s.1).unwrap_or(0);
        let n = render(&w, now());
        let actions: Vec<&str> = n.actions.iter().map(String::as_str).collect();
        let mut hints = HashMap::new();
        hints.insert("urgency", Variant::from(n.urgency));
        hints.insert("desktop-entry", Variant::from("pbd-agent"));
        hints.insert("category", Variant::from("device"));
        if w.level == Level::Critical {
            hints.insert("resident", Variant::from(true));
        }
        match self
            .notes
            .notify("Power", replaces, n.icon, &n.summary, &n.body, &actions, hints, n.expire_timeout)
            .await
        {
            Ok(nid) => {
                self.shown.insert(w.id, (w, nid));
            }
            Err(e) => {
                warn!("cannot show notification: {e}");
                self.shown.insert(w.id, (w, 0));
            }
        }
    }

    async fn close(&mut self, warning_id: u32) {
        if let Some((_, nid)) = self.shown.remove(&warning_id)
            && nid != 0
        {
            self.closing.insert(nid);
            let _ = self.notes.close_notification(nid).await;
        }
    }

    async fn close_all(&mut self) {
        let ids: Vec<u32> = self.shown.keys().copied().collect();
        for id in ids {
            self.close(id).await;
        }
    }

    /// Show whatever the daemon has on screen right now.
    async fn sync(&mut self) {
        self.close_all().await;
        if self.silent {
            return;
        }
        match self.pbd.active_warnings().await {
            Ok(list) => {
                for (id, level, message, deadline, _) in list {
                    if let Some(level) = Level::parse(&level) {
                        self.show(Warning { id, level, message, deadline }).await;
                    }
                }
            }
            Err(e) => info!("pbd not reachable yet: {e}"),
        }
    }

    fn by_notification(&self, nid: u32) -> Option<(u32, Level)> {
        self.shown.iter().find(|(_, (_, n))| *n == nid).map(|(id, (w, _))| (*id, w.level))
    }

    async fn respond(&self, id: u32, action: Action) {
        if let Err(e) = self.pbd.respond_to_warning(id, action.as_str()).await {
            warn!("answering warning {id}: {e}");
        }
    }

    fn needs_tick(&self) -> bool {
        self.shown.values().any(|(w, _)| w.level == Level::Critical && w.deadline > 0)
    }

    async fn tick(&mut self) {
        let crit: Vec<Warning> = self
            .shown
            .values()
            .filter(|(w, _)| w.level == Level::Critical && w.deadline > 0)
            .map(|(w, _)| w.clone())
            .collect();
        for w in crit {
            self.show(w).await;
        }
    }
}

async fn run(pbd_on_session: bool) -> Result<(), String> {
    let session = Connection::session().await.map_err(|e| format!("session bus: {e}"))?;
    let system = if pbd_on_session {
        session.clone()
    } else {
        Connection::system().await.map_err(|e| format!("system bus: {e}"))?
    };
    let pbd = PbdProxy::new(&system).await.map_err(|e| e.to_string())?;
    let notes = NotificationsProxy::new(&session).await.map_err(|e| e.to_string())?;

    let mut raised = pbd.receive_warning_raised().await.map_err(|e| e.to_string())?;
    let mut cleared = pbd.receive_warning_cleared().await.map_err(|e| e.to_string())?;
    let mut primary = pbd.receive_primary_frontend_changed().await;
    let mut owner = pbd.inner().receive_owner_changed().await.map_err(|e| e.to_string())?;
    let mut actions = notes.receive_action_invoked().await.map_err(|e| e.to_string())?;
    let mut closed = notes.receive_notification_closed().await.map_err(|e| e.to_string())?;

    let mut agent = Agent { pbd, notes, shown: HashMap::new(), closing: HashSet::new(), silent: false };
    agent.silent = agent.pbd.primary_frontend().await.map(|p| !p.is_empty()).unwrap_or(false);
    if agent.silent {
        info!("a primary frontend is registered: staying silent");
    }
    agent.sync().await;
    info!("pbd-agent running");

    loop {
        let tick = async {
            if agent.needs_tick() {
                tokio::time::sleep(Duration::from_secs(1)).await
            } else {
                std::future::pending().await
            }
        };
        tokio::select! {
            Some(sig) = raised.next() => {
                let Ok(a) = sig.args() else { continue };
                if agent.silent { continue; }
                if let Some(level) = Level::parse(&a.level) {
                    agent.show(Warning { id: a.id, level, message: a.message.clone(), deadline: a.deadline }).await;
                }
            }
            Some(sig) = cleared.next() => {
                if let Ok(a) = sig.args() { agent.close(a.id).await; }
            }
            Some(sig) = actions.next() => {
                let Ok(a) = sig.args() else { continue };
                let Some((id, _)) = agent.by_notification(a.id) else { continue };
                if let Some(action) = Action::parse(&a.action_key) {
                    agent.respond(id, action).await;
                }
            }
            Some(sig) = closed.next() => {
                let Ok(a) = sig.args() else { continue };
                if agent.closing.remove(&a.id) { continue; }
                let Some((id, level)) = agent.by_notification(a.id) else { continue };
                if a.reason == CLOSED_BY_USER && let Some(action) = on_closed_by_user(level) {
                    agent.shown.remove(&id);
                    agent.respond(id, action).await;
                } else if level == Level::Critical {
                    // keep the countdown visible: the next tick shows it again
                    if let Some(entry) = agent.shown.get_mut(&id) { entry.1 = 0; }
                } else {
                    agent.shown.remove(&id);
                }
            }
            Some(change) = primary.next() => {
                let silent = change.get().await.map(|p| !p.is_empty()).unwrap_or(false);
                if silent != agent.silent {
                    agent.silent = silent;
                    info!("{}", if silent { "primary frontend registered: going silent" } else { "no primary frontend: showing warnings" });
                    agent.sync().await;
                }
            }
            Some(o) = owner.next() => {
                // pbd restarted (warning ids start over) or stopped
                agent.silent = false;
                agent.close_all().await;
                if o.is_some() {
                    agent.silent = agent.pbd.primary_frontend().await.map(|p| !p.is_empty()).unwrap_or(false);
                    agent.sync().await;
                }
            }
            _ = tick => agent.tick().await,
            else => break,
        }
    }
    Ok(())
}

fn main() {
    let mut pbd_on_session = false;
    for a in std::env::args().skip(1) {
        match a.as_str() {
            "--pbd-session-bus" => pbd_on_session = true,
            "-h" | "--help" => {
                println!("pbd-agent - desktop notifications for pbd\n\nUsage: pbd-agent [--pbd-session-bus]\n\n  --pbd-session-bus  pbd runs on the session bus (testing)");
                return;
            }
            "--version" => {
                println!("pbd-agent {}", env!("CARGO_PKG_VERSION"));
                return;
            }
            other => {
                eprintln!("unknown option '{other}'");
                std::process::exit(2);
            }
        }
    }
    let filter = tracing_subscriber::EnvFilter::try_from_env("PBD_LOG")
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    tracing_subscriber::fmt().with_env_filter(filter).with_target(false).without_time().init();
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("runtime");
    if let Err(e) = rt.block_on(run(pbd_on_session)) {
        tracing::error!("{e}");
        std::process::exit(1);
    }
}
