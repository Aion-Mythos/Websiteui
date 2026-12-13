//! pbctl: talk to pbd over D-Bus.

use clap::{Parser, Subcommand};
use pbd_core::duration::parse_duration;
use pbd_core::faults::fmt_duration;
use pbd_core::profile::Profile;
use zbus::{proxy, Connection};

#[proxy(interface = "org.wernix.Pbd1", default_service = "org.wernix.Pbd1", default_path = "/org/wernix/Pbd1")]
trait Pbd {
    #[zbus(property)]
    fn has_battery(&self) -> zbus::Result<bool>;
    #[zbus(property)]
    fn on_battery(&self) -> zbus::Result<bool>;
    #[zbus(property)]
    fn state(&self) -> zbus::Result<String>;
    #[zbus(property)]
    fn percentage(&self) -> zbus::Result<f64>;
    #[zbus(property)]
    fn effective_percentage(&self) -> zbus::Result<f64>;
    #[zbus(property)]
    fn voltage(&self) -> zbus::Result<f64>;
    #[zbus(property)]
    fn drain_rate(&self) -> zbus::Result<f64>;
    #[zbus(property)]
    fn time_left(&self) -> zbus::Result<i64>;
    #[zbus(property)]
    fn health(&self) -> zbus::Result<f64>;
    #[zbus(property)]
    fn cycle_count(&self) -> zbus::Result<i32>;
    #[zbus(property)]
    fn faults(&self) -> zbus::Result<Vec<(String, String, String)>>;
    #[zbus(property)]
    fn reason(&self) -> zbus::Result<String>;
    #[zbus(property)]
    fn active_profile(&self) -> zbus::Result<String>;
    #[zbus(property)]
    fn target_profile(&self) -> zbus::Result<String>;
    #[zbus(property)]
    fn hold_description(&self) -> zbus::Result<String>;
    #[zbus(property)]
    fn learned_cutoff(&self) -> zbus::Result<f64>;
    #[zbus(property)]
    fn learned_voltage_floor(&self) -> zbus::Result<f64>;
    #[zbus(property)]
    fn active_warnings(&self) -> zbus::Result<Vec<(u32, String, String, i64, bool)>>;
    #[zbus(property)]
    fn primary_frontend(&self) -> zbus::Result<String>;
    #[zbus(property)]
    fn auto_suspend(&self) -> zbus::Result<bool>;
    fn set_profile(&self, profile: &str) -> zbus::Result<()>;
    fn hold(&self, profile: &str, seconds: u64) -> zbus::Result<()>;
    fn auto(&self) -> zbus::Result<()>;
    fn respond_to_warning(&self, id: u32, action: &str) -> zbus::Result<()>;
    fn test_warning(&self, level: &str, real: bool) -> zbus::Result<u32>;
    fn history(&self, limit: u32) -> zbus::Result<Vec<(i64, f64, f64, f64, bool)>>;
    fn forget_cutoff(&self) -> zbus::Result<()>;
}

#[derive(Parser)]
#[command(name = "pbctl", version, about = "Control pbd, the battery-aware power daemon")]
struct Cli {
    /// Talk to a pbd on the session bus (testing)
    #[arg(long, global = true)]
    session_bus: bool,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Profile, reason, charge, drain, time left, health and faults
    Status,
    /// Choose a profile until `pbctl auto` (performance, balanced, power-saver)
    Set { profile: String },
    /// Hold a profile for a while, e.g. `pbctl hold performance 30m`
    Hold {
        profile: String,
        /// 90s, 30m, 2h, 1h30m (a bare number is minutes), or "forever"
        duration: String,
    },
    /// Let the rules pick the profile again
    Auto,
    /// Recent samples and the learned cutoff
    History {
        /// How many samples to show
        #[arg(short = 'n', long, default_value_t = 20)]
        count: u32,
    },
    /// Fire a fake warning to test the popups
    TestWarning {
        #[arg(value_parser = ["notice", "warning", "critical"])]
        level: String,
        /// Let a test critical warning really suspend when it runs out
        #[arg(long)]
        real: bool,
    },
    /// Answer a warning: plug-in, dismiss or suspend
    Respond { id: u32, action: String },
    /// Forget the learned cutoff (after replacing the battery)
    ForgetCutoff,
}

fn known(v: f64) -> Option<f64> {
    (v >= 0.0).then_some(v)
}

fn local_time(t: i64) -> String {
    // SAFETY: localtime_r writes into the tm we own.
    unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        let tt = t as libc::time_t;
        if libc::localtime_r(&tt, &mut tm).is_null() {
            return t.to_string();
        }
        format!(
            "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
            tm.tm_year + 1900,
            tm.tm_mon + 1,
            tm.tm_mday,
            tm.tm_hour,
            tm.tm_min,
            tm.tm_sec
        )
    }
}

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn check_profile(p: &str) -> Result<(), String> {
    Profile::parse(p)
        .map(|_| ())
        .ok_or_else(|| format!("unknown profile '{p}' (use performance, balanced or power-saver)"))
}

async fn status(p: &PbdProxy<'_>) -> zbus::Result<()> {
    let row = |k: &str, v: String| println!("{k:<12} {v}");
    let active = p.active_profile().await?;
    let target = p.target_profile().await?;
    if target.is_empty() || target == active {
        row("Profile:", active);
    } else {
        row("Profile:", format!("{active} (switching to {target})"));
    }
    row("Reason:", p.reason().await?);
    let hold = p.hold_description().await?;
    if !hold.is_empty() {
        row("Hold:", hold);
    }
    if !p.has_battery().await? {
        row("Battery:", "none".into());
        return Ok(());
    }
    let pct = known(p.percentage().await?).map(|v| format!("{v:.0}%")).unwrap_or_else(|| "?".into());
    let eff = known(p.effective_percentage().await?);
    let cutoff = known(p.learned_cutoff().await?);
    let mut charge = pct;
    if let (Some(e), Some(_)) = (eff, cutoff) {
        charge.push_str(&format!(" ({e:.0}% usable)"));
    }
    row("Battery:", format!("{charge}, {}", p.state().await?));
    if p.on_battery().await? {
        row(
            "Drain:",
            known(p.drain_rate().await?).map(|w| format!("{w:.1} W")).unwrap_or_else(|| "unknown".into()),
        );
        let tl = p.time_left().await?;
        row("Time left:", if tl >= 0 { fmt_duration(tl as f64) } else { "unknown".into() });
    } else {
        row("Power:", "on AC".into());
    }
    let mut health =
        known(p.health().await?).map(|h| format!("{:.0}%", h * 100.0)).unwrap_or_else(|| "unknown".into());
    let cycles = p.cycle_count().await?;
    if cycles >= 0 {
        health.push_str(&format!(" ({cycles} cycles)"));
    }
    row("Health:", health);
    if let Some(v) = known(p.voltage().await?) {
        row("Voltage:", format!("{v:.2} V"));
    }
    if let Some(c) = cutoff {
        let floor = known(p.learned_voltage_floor().await?).map(|v| format!(", floor {v:.2} V")).unwrap_or_default();
        row("Learned:", format!("empty at {c:.0}%{floor}"));
    }
    let faults = p.faults().await?;
    if faults.is_empty() {
        row("Faults:", "none".into());
    } else {
        for (i, (kind, level, msg)) in faults.iter().enumerate() {
            row(if i == 0 { "Faults:" } else { "" }, format!("{level:<8} {kind:<14} {msg}"));
        }
    }
    let warnings = p.active_warnings().await?;
    for (i, (id, level, msg, deadline, test)) in warnings.iter().enumerate() {
        let mut line = format!("#{id} {level}{} {msg}", if *test { " (test)" } else { "" });
        if *deadline > 0 {
            line.push_str(&format!(" [countdown {}]", fmt_duration((*deadline - now()) as f64)));
        }
        row(if i == 0 { "Warnings:" } else { "" }, line);
    }
    if !p.auto_suspend().await? {
        row("Suspend:", "auto-suspend is off".into());
    }
    let fe = p.primary_frontend().await?;
    if !fe.is_empty() {
        row("Frontend:", fe);
    }
    Ok(())
}

async fn history(p: &PbdProxy<'_>, n: u32) -> zbus::Result<()> {
    let samples = p.history(n).await?;
    println!("{:<20} {:>6} {:>8} {:>8}  power", "time", "charge", "voltage", "drain");
    for (t, pct, v, w, ac) in samples {
        let f = |x: f64, unit: &str, d: usize| {
            known(x).map(|x| format!("{x:.d$}{unit}")).unwrap_or_else(|| "-".into())
        };
        println!(
            "{:<20} {:>6} {:>8} {:>8}  {}",
            local_time(t),
            f(pct, "%", 0),
            f(v, " V", 2),
            f(w, " W", 1),
            if ac { "AC" } else { "battery" }
        );
    }
    match known(p.learned_cutoff().await?) {
        Some(c) => {
            let floor =
                known(p.learned_voltage_floor().await?).map(|v| format!(" and {v:.2} V")).unwrap_or_default();
            println!("\nLearned cutoff: this battery died at {c:.0}%{floor}; pbd treats that as empty.");
        }
        None => println!("\nLearned cutoff: none (no abrupt shutdown on battery seen yet)."),
    }
    Ok(())
}

async fn run(cli: Cli) -> Result<(), String> {
    let conn = if cli.session_bus { Connection::session().await } else { Connection::system().await }
        .map_err(|e| format!("cannot reach D-Bus: {e}"))?;
    let p = PbdProxy::new(&conn).await.map_err(|e| e.to_string())?;
    let r = match cli.cmd {
        Cmd::Status => status(&p).await,
        Cmd::Set { profile } => {
            check_profile(&profile)?;
            p.set_profile(&profile).await.map(|_| println!("Profile set to {profile} until `pbctl auto`."))
        }
        Cmd::Hold { profile, duration } => {
            check_profile(&profile)?;
            let secs = parse_duration(&duration)?;
            p.hold(&profile, secs.unwrap_or(0)).await.map(|_| match secs {
                Some(s) => println!("Holding {profile} for {}.", fmt_duration(s as f64)),
                None => println!("Holding {profile} until `pbctl auto`."),
            })
        }
        Cmd::Auto => p.auto().await.map(|_| println!("Automatic profile selection.")),
        Cmd::History { count } => history(&p, count).await,
        Cmd::TestWarning { level, real } => p.test_warning(&level, real).await.map(|id| {
            println!("Fired test {level} warning #{id}.");
            if level == "critical" {
                if real {
                    println!("It WILL suspend when the countdown ends unless you answer it or plug in.");
                } else {
                    println!("It will not really suspend (pass --real for that).");
                }
            }
        }),
        Cmd::Respond { id, action } => p.respond_to_warning(id, &action).await,
        Cmd::ForgetCutoff => p.forget_cutoff().await.map(|_| println!("Learned cutoff forgotten.")),
    };
    r.map_err(|e| match e {
        zbus::Error::MethodError(name, msg, _) if name.as_str() == "org.freedesktop.DBus.Error.ServiceUnknown" => {
            format!("pbd is not running ({})", msg.unwrap_or_default())
        }
        zbus::Error::MethodError(name, msg, _) => {
            let short = name.as_str().rsplit('.').next().unwrap_or("").to_string();
            format!("{short}: {}", msg.unwrap_or_default())
        }
        other => other.to_string(),
    })
}

fn main() {
    // Behave like other CLI tools in pipelines (`pbctl status | head`).
    // SAFETY: setting a signal disposition before any threads exist.
    unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL) };
    let cli = Cli::parse();
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("runtime");
    if let Err(e) = rt.block_on(run(cli)) {
        eprintln!("pbctl: {e}");
        std::process::exit(1);
    }
}
