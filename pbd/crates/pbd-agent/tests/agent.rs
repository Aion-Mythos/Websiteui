//! pbd + pbd-agent + a fake notification server on one private bus.

use futures_util::StreamExt;
use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;
use tokio::sync::mpsc;
use zbus::object_server::SignalEmitter;
use zbus::{interface, proxy, OwnedVariant};

#[derive(Debug)]
enum Call {
    Notify { id: u32, replaces: u32, body: String, actions: Vec<String>, urgency: u8 },
    Close(u32),
}

struct FakeNotifications {
    next: AtomicU32,
    tx: mpsc::UnboundedSender<Call>,
}

#[interface(interface = "org.freedesktop.Notifications")]
impl FakeNotifications {
    #[allow(clippy::too_many_arguments)]
    fn notify(
        &self,
        _app_name: String,
        replaces_id: u32,
        _app_icon: String,
        _summary: String,
        body: String,
        actions: Vec<String>,
        hints: HashMap<String, OwnedVariant>,
        _expire_timeout: i32,
    ) -> u32 {
        let id = if replaces_id != 0 { replaces_id } else { self.next.fetch_add(1, Ordering::SeqCst) };
        let urgency = hints.get("urgency").and_then(|v| u8::try_from(v.clone()).ok()).unwrap_or(1);
        let _ = self.tx.send(Call::Notify { id, replaces: replaces_id, body, actions, urgency });
        id
    }
    fn close_notification(&self, id: u32) {
        let _ = self.tx.send(Call::Close(id));
    }
    fn get_capabilities(&self) -> Vec<String> {
        vec!["actions".into(), "body".into()]
    }
    fn get_server_information(&self) -> (String, String, String, String) {
        ("fake".into(), "test".into(), "1".into(), "1.2".into())
    }
    #[zbus(signal)]
    async fn action_invoked(emitter: &SignalEmitter<'_>, id: u32, action_key: &str) -> zbus::Result<()>;
}

#[proxy(interface = "org.wernix.Pbd1", default_service = "org.wernix.Pbd1", default_path = "/org/wernix/Pbd1")]
trait Pbd {
    fn test_warning(&self, level: &str, real: bool) -> zbus::Result<u32>;
    fn register_frontend(&self, name: &str) -> zbus::Result<()>;
    #[zbus(signal)]
    fn suspending(&self, reason: String, test: bool) -> zbus::Result<()>;
    #[zbus(signal)]
    fn warning_cleared(&self, id: u32) -> zbus::Result<()>;
}

struct Kill(Child);
impl Drop for Kill {
    fn drop(&mut self) {
        unsafe { libc::kill(self.0.id() as i32, libc::SIGTERM) };
        let _ = self.0.wait();
    }
}

fn sibling_binary(name: &str) -> PathBuf {
    let me = PathBuf::from(env!("CARGO_BIN_EXE_pbd-agent"));
    let path = me.with_file_name(name);
    if !path.exists() {
        let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
        let ok = Command::new(cargo).args(["build", "-p", name]).status().unwrap().success();
        assert!(ok, "building {name}");
    }
    path
}

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures").join(name)
}

async fn next_call(rx: &mut mpsc::UnboundedReceiver<Call>, secs: u64) -> Option<Call> {
    tokio::time::timeout(Duration::from_secs(secs), rx.recv()).await.ok().flatten()
}

#[tokio::test]
async fn agent_shows_countdown_and_sends_actions_back() {
    // private bus
    let mut bus = Command::new("dbus-daemon")
        .args(["--session", "--nofork", "--print-address=1"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("dbus-daemon");
    let mut addr = String::new();
    BufReader::new(bus.stdout.take().unwrap()).read_line(&mut addr).unwrap();
    let addr = addr.trim().to_string();
    let _bus = Kill(bus);

    // fake notification server
    let (tx, mut rx) = mpsc::unbounded_channel();
    let server = zbus::connection::Builder::address(addr.as_str())
        .serve_at("/org/freedesktop/Notifications", FakeNotifications { next: AtomicU32::new(1), tx })
        .name("org.freedesktop.Notifications")
        .build()
        .await
        .unwrap();

    // daemon on a fixture, then the agent
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("pbd.toml"), "[timing]\ncountdown_s = 4.0\n").unwrap();
    let _pbd = Kill(
        Command::new(sibling_binary("pbd"))
            .args(["--session-bus", "--dry-run-suspend", "--skip-conflict-check"])
            .arg("--sysfs-root")
            .arg(fixture("energy"))
            .arg("--state-dir")
            .arg(tmp.path().join("state"))
            .arg("--config")
            .arg(tmp.path().join("pbd.toml"))
            .env("DBUS_SESSION_BUS_ADDRESS", &addr)
            .env("PBD_LOG", "warn")
            .spawn()
            .unwrap(),
    );
    let client = zbus::connection::Builder::address(addr.as_str()).build().await.unwrap();
    let dbus = zbus::fdo::DBusProxy::new(&client).await.unwrap();
    for _ in 0..100 {
        if dbus.list_names().await.unwrap().iter().any(|n| n.as_str() == "org.wernix.Pbd1") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let _agent = Kill(
        Command::new(env!("CARGO_BIN_EXE_pbd-agent"))
            .arg("--pbd-session-bus")
            .env("DBUS_SESSION_BUS_ADDRESS", &addr)
            .env("PBD_LOG", "warn")
            .spawn()
            .unwrap(),
    );
    tokio::time::sleep(Duration::from_millis(500)).await;

    let pbd = PbdProxy::new(&client).await.unwrap();
    let mut suspending = pbd.receive_suspending().await.unwrap();

    // 1. a critical warning becomes a critical notification with a countdown
    let wid = pbd.test_warning("critical", false).await.unwrap();
    let Some(Call::Notify { id: nid, replaces: 0, body, actions, urgency }) = next_call(&mut rx, 3).await else {
        panic!("no notification")
    };
    assert_eq!(urgency, 2);
    assert!(body.contains("Suspending in"), "{body}");
    assert_eq!(actions, ["plug-in", "Plug in", "suspend", "Suspend now"]);
    // ...and the body is updated in place as the countdown runs
    let Some(Call::Notify { replaces, body: body2, .. }) = next_call(&mut rx, 3).await else {
        panic!("no countdown update")
    };
    assert_eq!(replaces, nid);
    assert!(body2.contains("Suspending in"));

    // 2. clicking "Suspend now" goes back to the daemon (test warning: dry run)
    let em = SignalEmitter::new(&server, "/org/freedesktop/Notifications").unwrap();
    FakeNotifications::action_invoked(&em, nid, "suspend").await.unwrap();
    let s = tokio::time::timeout(Duration::from_secs(3), suspending.next()).await.unwrap().unwrap();
    assert!(s.args().unwrap().test);
    // the agent closes the popup once the daemon clears the warning
    let closed = loop {
        match next_call(&mut rx, 3).await {
            Some(Call::Close(id)) => break id,
            Some(_) => continue,
            None => panic!("notification not closed"),
        }
    };
    assert_eq!(closed, nid);
    let _ = wid;

    // 3. with a primary frontend registered, the agent stays silent
    let shell = zbus::connection::Builder::address(addr.as_str()).build().await.unwrap();
    PbdProxy::new(&shell).await.unwrap().register_frontend("wernix-shell").await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    while rx.try_recv().is_ok() {}
    pbd.test_warning("warning", false).await.unwrap();
    assert!(next_call(&mut rx, 2).await.is_none(), "agent must stay silent");

    // 4. the shell leaves: the agent shows what is still active
    drop(shell);
    match next_call(&mut rx, 3).await {
        Some(Call::Notify { urgency: 1, .. }) => {}
        other => panic!("expected the warning to appear, got {other:?}"),
    }
}
