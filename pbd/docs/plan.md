# pbd implementation plan (working notes)

## Shape

Almost all behaviour lives in `pbd-core` as a pure, synchronous `Engine`. Time is
injected (`Time { mono, wall }`), sysfs comes in as attribute maps, and every
side effect goes out as an `Effect` value. The daemon is a thin I/O shell around it.

```
sysfs dirs --(attr maps)--> sysfs::parse --> Snapshot
Snapshot + Time --> Engine::update --> Vec<Effect>
D-Bus call     --> Engine::command --> (Reply, Vec<Effect>)
timer          --> Engine::tick    --> Vec<Effect>
Engine::next_wakeup(now) -> when the daemon must wake next (no polling loop)
```

Effects: `ApplyProfile`, `ProfileChanged`, `StatusChanged`, `HoldsChanged`,
`WarningRaised`, `WarningCleared`, `Suspend { test }`, `Record(Sample)`.

## pbd-core modules

| module | contents |
|---|---|
| `sysfs` | parse one supply dir (attr map) → `BatteryReading` / `AcReading`; aggregate into `Snapshot`. Basis = Wh, Ah or % depending on fields present |
| `smoothing` | `DrainEstimator`: rolling ~120 s window of instantaneous rates, falling back to level deltas |
| `health` | full ÷ design |
| `timeleft` | usable level above the learned cutoff ÷ smoothed drain |
| `faults` | `FaultDetector`: sag (2-sample confirm), % jump, worn, fast drain, near cutoff |
| `history` | sample/marker records, line codec, pruning, last-session analysis → learned cutoff |
| `mode` | rule chain → `Decision { profile, reason }`, `Hysteresis`, backend choice mapping |
| `backend` | `ProfileBackend` trait + pure mapping helpers (platform_profile, EPP) |
| `warnings` | `WarningManager` state machine: once-per-boot notices, warning repeat, critical countdown, rate limit |
| `config` | serde `Config` with defaults, parsed from a TOML string |
| `engine` | glue + holds (manual/app), status snapshot |
| `duration` | `30m`, `1h30m` parser for pbctl |

## Daemon (`pbd`)

current-thread tokio runtime. Tasks: kernel uevent netlink socket (power_supply only,
debounced), one sleep until `next_wakeup`, D-Bus object server (PPD API on both
names + `org.wernix.Pbd1`), SIGHUP reload, SIGTERM clean-shutdown marker, logind
`PrepareForSleep`. D-Bus handlers send commands over an mpsc channel to the main
loop, which owns the engine. Backends implemented over a `SysWriter` trait.

## Milestones

1. core sysfs/smoothing/health/timeleft + fixtures (tests first)
2. faults, history, learned cutoff, 20 % replay
3. mode rules, hysteresis, backends via trait
4. daemon: uevents, timers, PPD D-Bus, conflict check
5. warnings, countdown, logind chain, Pbd1
6. pbctl
7. pbd-agent
8. config reload, units, polkit, PKGBUILD, README

After each: `cargo test`, `cargo clippy --all-targets -- -D warnings`.
