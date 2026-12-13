//! pbd: a battery-aware power profiles daemon.

mod conflict;
mod daemon;
mod dbus;
mod logind;
mod store;
mod sysfs_io;
mod uevent;

use daemon::Options;
use std::path::PathBuf;

const USAGE: &str = "\
pbd - battery-aware power profiles daemon

Usage: pbd [options]

Options:
  --config PATH          configuration file (default /etc/pbd/pbd.toml)
  --state-dir PATH       history and learned data (default /var/lib/pbd)
  --sysfs-root PATH      sysfs root (default $PBD_SYSFS_ROOT or /sys)
  --session-bus          serve on the session bus, without polkit (testing)
  --dry-run-suspend      log instead of suspending
  --skip-conflict-check  start even if another power manager is running
  --check-config         parse the configuration and exit
  -v, --verbose          debug logging
  -h, --help             show this help
  --version              show the version
";

fn parse_args() -> Result<(Options, bool, bool), String> {
    let mut opts = Options {
        session_bus: false,
        config: PathBuf::from("/etc/pbd/pbd.toml"),
        state_dir: PathBuf::from("/var/lib/pbd"),
        sysfs_root: std::env::var_os("PBD_SYSFS_ROOT").map(PathBuf::from).unwrap_or_else(|| "/sys".into()),
        proc_root: PathBuf::from("/proc"),
        dry_run_suspend: false,
        skip_conflict_check: false,
    };
    let mut verbose = false;
    let mut check = false;
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        let mut value = |name: &str| args.next().ok_or_else(|| format!("{name} needs a value"));
        match a.as_str() {
            "--config" => opts.config = value("--config")?.into(),
            "--state-dir" => opts.state_dir = value("--state-dir")?.into(),
            "--sysfs-root" => opts.sysfs_root = value("--sysfs-root")?.into(),
            "--session-bus" => opts.session_bus = true,
            "--dry-run-suspend" => opts.dry_run_suspend = true,
            "--skip-conflict-check" => opts.skip_conflict_check = true,
            "--check-config" => check = true,
            "-v" | "--verbose" => verbose = true,
            "-h" | "--help" => {
                print!("{USAGE}");
                std::process::exit(0);
            }
            "--version" => {
                println!("pbd {}", env!("CARGO_PKG_VERSION"));
                std::process::exit(0);
            }
            other => return Err(format!("unknown option '{other}'\n\n{USAGE}")),
        }
    }
    Ok((opts, verbose, check))
}

fn main() {
    let (opts, verbose, check) = match parse_args() {
        Ok(v) => v,
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(2);
        }
    };
    let filter = tracing_subscriber::EnvFilter::try_from_env("PBD_LOG")
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(if verbose { "debug" } else { "info" }));
    let fmt = tracing_subscriber::fmt().with_env_filter(filter).with_target(false);
    // journald adds its own timestamps
    if std::env::var_os("JOURNAL_STREAM").is_some() {
        fmt.without_time().with_ansi(false).init();
    } else {
        fmt.init();
    }

    if check {
        match daemon::load_config(&opts.config) {
            Ok(_) => {
                println!("{}: OK", opts.config.display());
                return;
            }
            Err(e) => {
                eprintln!("{e}");
                std::process::exit(1);
            }
        }
    }

    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("tokio runtime");
    if let Err(e) = rt.block_on(daemon::run(opts)) {
        tracing::error!("{e}");
        std::process::exit(1);
    }
}
