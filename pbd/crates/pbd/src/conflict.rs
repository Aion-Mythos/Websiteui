//! Refuse to run next to another power manager.

use zbus::{proxy, Connection};

pub const CONFLICTS: &[(&str, &str)] = &[
    ("power-profiles-daemon.service", "power-profiles-daemon"),
    ("tlp.service", "tlp"),
    ("auto-cpufreq.service", "auto-cpufreq"),
];

#[proxy(
    interface = "org.freedesktop.systemd1.Manager",
    default_service = "org.freedesktop.systemd1",
    default_path = "/org/freedesktop/systemd1"
)]
trait Systemd {
    fn get_unit(&self, name: &str) -> zbus::Result<zbus::OwnedObjectPath>;
}

#[proxy(interface = "org.freedesktop.systemd1.Unit", default_service = "org.freedesktop.systemd1")]
trait Unit {
    #[zbus(property)]
    fn active_state(&self) -> zbus::Result<String>;
}

/// Units that systemd reports as active (or activating/reloading).
pub async fn active_units(conn: &Connection) -> Vec<&'static str> {
    let Ok(sd) = SystemdProxy::new(conn).await else { return vec![] };
    let mut found = vec![];
    for (unit, _) in CONFLICTS {
        // GetUnit fails for units that are not loaded: not running.
        let Ok(path) = sd.get_unit(unit).await else { continue };
        let Ok(u) = UnitProxy::builder(conn).path(path).build().await else { continue };
        if let Ok(state) = u.active_state().await
            && matches!(state.as_str(), "active" | "activating" | "reloading")
        {
            found.push(*unit);
        }
    }
    found
}

/// Processes whose name matches a conflicting daemon (works without systemd).
/// `auto-cpufreq` runs as a Python script, so the command line is checked too.
pub fn running_processes(proc_root: &std::path::Path) -> Vec<&'static str> {
    let mut found = vec![];
    let Ok(entries) = std::fs::read_dir(proc_root) else { return found };
    for e in entries.flatten() {
        let name = e.file_name();
        if !name.to_string_lossy().bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let comm = std::fs::read_to_string(e.path().join("comm")).unwrap_or_default();
        let cmdline = std::fs::read(e.path().join("cmdline")).unwrap_or_default();
        let cmd = String::from_utf8_lossy(&cmdline).replace('\0', " ");
        for (_, prog) in CONFLICTS {
            let hit = comm.trim() == *prog
                || (*prog != "tlp" && cmd.split(' ').any(|a| a.rsplit('/').next() == Some(prog)));
            if hit && !found.contains(prog) {
                found.push(*prog);
            }
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_fake_processes() {
        let dir = tempfile::tempdir().unwrap();
        let mk = |pid: &str, comm: &str, cmd: &[u8]| {
            let p = dir.path().join(pid);
            std::fs::create_dir(&p).unwrap();
            std::fs::write(p.join("comm"), format!("{comm}\n")).unwrap();
            std::fs::write(p.join("cmdline"), cmd).unwrap();
        };
        mk("1", "systemd", b"/sbin/init\0");
        mk("42", "python3", b"/usr/bin/python3\0/usr/bin/auto-cpufreq\0--daemon\0");
        mk("43", "power-profiles-", b"/usr/lib/power-profiles-daemon\0");
        std::fs::create_dir(dir.path().join("self")).unwrap();
        let mut f = running_processes(dir.path());
        f.sort();
        assert_eq!(f, vec!["auto-cpufreq", "power-profiles-daemon"]);
    }

    #[test]
    fn clean_system() {
        let dir = tempfile::tempdir().unwrap();
        assert!(running_processes(dir.path()).is_empty());
    }
}
