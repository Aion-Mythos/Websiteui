//! systemd-logind: the suspend → hibernate → power-off chain, and
//! `PrepareForSleep` so the history log knows about sleeps.

use futures_util::StreamExt;
use tokio::sync::mpsc;
use zbus::{proxy, Connection};

#[proxy(
    interface = "org.freedesktop.login1.Manager",
    default_service = "org.freedesktop.login1",
    default_path = "/org/freedesktop/login1"
)]
pub trait Manager {
    fn can_suspend(&self) -> zbus::Result<String>;
    fn can_hibernate(&self) -> zbus::Result<String>;
    fn can_power_off(&self) -> zbus::Result<String>;
    fn suspend(&self, interactive: bool) -> zbus::Result<()>;
    fn hibernate(&self, interactive: bool) -> zbus::Result<()>;
    fn power_off(&self, interactive: bool) -> zbus::Result<()>;
    #[zbus(signal)]
    fn prepare_for_sleep(&self, start: bool) -> zbus::Result<()>;
}

fn possible(answer: &zbus::Result<String>) -> bool {
    // "yes" or "challenge" may work for root; "na"/"no" never will.
    matches!(answer.as_deref(), Ok("yes") | Ok("challenge"))
}

/// Try Suspend, then Hibernate, then PowerOff. Returns the method that worked.
pub async fn suspend_chain(conn: &Connection) -> Result<&'static str, String> {
    let m = ManagerProxy::new(conn).await.map_err(|e| e.to_string())?;
    let mut errors = vec![];
    if possible(&m.can_suspend().await) {
        match m.suspend(false).await {
            Ok(()) => return Ok("Suspend"),
            Err(e) => errors.push(format!("Suspend: {e}")),
        }
    } else {
        errors.push("Suspend: not possible".into());
    }
    if possible(&m.can_hibernate().await) {
        match m.hibernate(false).await {
            Ok(()) => return Ok("Hibernate"),
            Err(e) => errors.push(format!("Hibernate: {e}")),
        }
    } else {
        errors.push("Hibernate: not possible".into());
    }
    match m.power_off(false).await {
        Ok(()) => Ok("PowerOff"),
        Err(e) => {
            errors.push(format!("PowerOff: {e}"));
            Err(errors.join("; "))
        }
    }
}

/// Forward `PrepareForSleep(start)` to the main loop.
pub async fn watch_sleep(conn: Connection, tx: mpsc::Sender<bool>) {
    let m = match ManagerProxy::new(&conn).await {
        Ok(m) => m,
        Err(e) => {
            tracing::info!("logind not available ({e}); sleep tracking off");
            return;
        }
    };
    let mut stream = match m.receive_prepare_for_sleep().await {
        Ok(s) => s,
        Err(e) => {
            tracing::info!("cannot watch PrepareForSleep ({e}); sleep tracking off");
            return;
        }
    };
    while let Some(sig) = stream.next().await {
        if let Ok(args) = sig.args()
            && tx.send(args.start).await.is_err()
        {
            break;
        }
    }
}
