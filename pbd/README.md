# pbd: a battery-aware power daemon

`pbd` is a drop-in replacement for **power-profiles-daemon** on Arch-based systems
(built for Wernix OS). It picks `performance`, `balanced` or `power-saver` from how the
battery is *really* behaving. It warns you before the laptop dies, and suspends it if
nobody answers the warning.

## Why

A worn battery can read 20 % and die on the spot. Under load its voltage sags below the
cutoff long before the percentage says so. power-profiles-daemon, TLP and UPower all
trust the percentage. pbd does not:

- **Voltage sag:** voltage near the battery's floor while the % still looks fine is a
  critical fault.
- **Learned cutoff:** if a session ends abruptly on battery, pbd stores the last % and
  voltage it saw. From then on it treats that % as empty and that voltage as the floor.
- **Percentage jumps:** a drop of several points in seconds, more than the drain
  explains, is flagged.
- **Time left** is the usable energy *above the learned cutoff* ÷ the smoothed drain.

## What you get

| binary | runs as | does |
|---|---|---|
| `pbd` | root, `pbd.service` | reads `/sys/class/power_supply`, picks and applies profiles, raises warnings, suspends |
| `pbd-agent` | you, `pbd-agent.service` (user) | shows warnings as desktop notifications with action buttons |
| `pbctl` | you | status, manual control, history, test warnings |

GNOME, KDE and Waybar power-profile toggles keep working unchanged. pbd serves the PPD
D-Bus API under both `org.freedesktop.UPower.PowerProfiles` and `net.hadess.PowerProfiles`.

## Install (Arch)

```sh
cd dist && makepkg -si          # or from the AUR once published
sudo systemctl enable --now pbd.service
systemctl --user enable --now pbd-agent.service
```

The package `provides=power-profiles-daemon` and `conflicts` with
power-profiles-daemon, TLP and auto-cpufreq. The daemon also refuses to start if one of
them is active.

## Using it

```text
$ pbctl status
Profile:     power-saver
Reason:      on battery, fault: voltage-sag
Battery:     27% (9% usable), Discharging
Drain:       28.4 W
Time left:   2 min
Health:      46% (913 cycles)
Voltage:     10.86 V
Learned:     empty at 20%, floor 10.90 V
Faults:      critical voltage-sag   Battery voltage 10.86 V is at its cutoff (10.90 V, learned) although charge reads 27%
             notice   worn-battery  Battery health is 46% of its design capacity
Warnings:    #4 critical Battery voltage 10.86 V is at its cutoff ... [countdown 41 s]
```

```sh
pbctl set performance            # until `pbctl auto`
pbctl hold performance 1h30m     # for a while
pbctl auto                       # back to the rules
pbctl history -n 50              # recent samples + learned cutoff
pbctl test-warning critical      # try the popups; does NOT suspend
pbctl test-warning critical --real   # ...unless you ask
pbctl respond 4 plug-in          # answer a warning from a terminal
pbctl forget-cutoff              # after replacing the battery
```

## How the profile is picked

Rules run in order; the first match wins:

1. a manual hold → the held profile until it expires
2. on AC → `profiles.ac` (default `balanced`)
3. an active fault (warning level or above, or a % jump) or a critical warning → `power-saver`
4. under 30 min left, or under 20 % charge (rescaled to the learned cutoff) → `power-saver`
5. health under 60 % → at most `balanced`
6. otherwise → `profiles.battery` (default `balanced`)

An automatic change must stay wanted for 30 s before it applies (hysteresis). Manual
changes and critical faults apply at once. Each decision has a reason, shown by
`pbctl status` and on D-Bus.

Backends, used when present: ACPI `platform_profile` (mapped to the closest of
`platform_profile_choices`) and the CPU `energy_performance_preference` for
`intel_pstate` / `amd-pstate`. `charge_control_end_threshold` is set once from
`battery.charge_stop_threshold`.

## Warnings and auto-suspend

| level | actions | if unanswered |
|---|---|---|
| notice | Dismiss (once per boot) | nothing |
| warning | Plug in / Dismiss | shown once more after 5 min, then never |
| critical | Plug in / Suspend now, 60 s countdown | suspend at 0 |

- Only critical faults count down: voltage sag, or under 5 min left with ≤ 15 % usable
  charge, or within 3 points of the learned 0 %. Fast drain with charge to spare only warns.
- If the fault clears before the countdown ends (the load stopped, voltage recovered),
  there's no suspend.
- Plugging in cancels everything at once. "Plug in" buys one more countdown, then the
  warning comes back if you're still on battery.
- The countdown runs in the daemon, so a crashed agent can't stop it. Suspend goes
  through logind (`Suspend`, then `Hibernate`, then `PowerOff`). `auto_suspend = false`
  turns suspending off.

## Configuration

`/etc/pbd/pbd.toml`. The shipped file ([`dist/pbd.toml`](dist/pbd.toml)) lists every
option with its default and an explanation. Apply changes with `systemctl reload pbd`
(SIGHUP). A broken file is rejected and the running configuration kept. Check a file
with `pbd --check-config --config FILE`.

## Works on any laptop

Battery drivers differ. pbd reads `energy_*` (µWh) or `charge_*` (µAh), with or without
`voltage_*`, `power_now` and `current_now`. Each feature switches itself off cleanly
when its fields are missing:

- With no voltage, there's no sag detection.
- With no power or current, the drain comes from the change in level.
- With no design capacity, there's no health.

Wireless-mouse batteries (`scope=Device`) are ignored. On a machine with no battery, pbd
uses the AC profile and sets no timers at all.

## Low overhead

pbd is event-driven. Kernel `power_supply` uevents (read from netlink directly, no
libudev) and D-Bus calls wake it. A fallback timer runs every 60 s on AC, 20 s on
battery, and 5 s only while a warning is active. Otherwise it sleeps until the next
thing the engine needs (hysteresis deadline, countdown, hold expiry). It runs on one
thread. History writes are batched: every 10 min on AC, 2 min on battery, 30 s when low.

## D-Bus API (for Wernix Shell and other frontends)

`org.wernix.Pbd1` at `/org/wernix/Pbd1` on the system bus. Unknown numbers are `-1`.

| property | type | |
|---|---|---|
| `HasBattery`, `OnBattery` | b | |
| `State` | s | Charging, Discharging, Full, Not charging, Unknown, No battery |
| `Percentage`, `EffectivePercentage` | d | reported %, and % rescaled to the learned cutoff |
| `Voltage` | d | V |
| `DrainRate` | d | smoothed W |
| `TimeLeft` | x | seconds to the learned cutoff |
| `Health` | d | 0–1 |
| `CycleCount` | i | |
| `Faults` | a(sss) | kind, level, message |
| `Reason` | s | e.g. `on battery, 22 min left` |
| `ActiveProfile`, `TargetProfile` | s | applied profile, and what the rules want now |
| `HoldDescription` | s | |
| `LearnedCutoff`, `LearnedVoltageFloor` | d | |
| `ActiveWarnings` | a(ussxb) | id, level, message, deadline (Unix s, 0 = none), test |
| `PrimaryFrontend` | s | |
| `AutoSuspend` | b | |

Methods: `SetProfile(s)`, `Hold(s profile, t seconds)` (0 = until `Auto`), `Auto()`,
`RespondToWarning(u id, s action)` with action `plug-in` | `dismiss` | `suspend`,
`TestWarning(s level, b real) → u`, `History(u limit) → a(xdddb)`, `ForgetCutoff()`,
`RegisterFrontend(s name)`, `UnregisterFrontend()`.

Signals: `WarningRaised(s level, u id, s message, x deadline)`, `WarningCleared(u id)`,
`Suspending(s reason, b test)`. Property changes arrive as the usual `PropertiesChanged`.

**One popup, not two:** a shell that draws its own warnings calls `RegisterFrontend`.
While it's registered, `pbd-agent` stays silent. The registration ends when the shell
leaves the bus, and the agent then shows whatever is still active.

Permissions come from polkit ([`dist/org.wernix.pbd.policy`](dist/org.wernix.pbd.policy)):
the active local user may switch profiles and answer warnings without a password.

## Building and testing

```sh
cargo test --workspace                       # unit + D-Bus integration tests (needs dbus-daemon)
cargo clippy --workspace --all-targets -- -D warnings
PBD_SYSFS_ROOT=tests/fixtures/worn \
  dbus-run-session -- target/debug/pbd --session-bus --dry-run-suspend --state-dir /tmp/pbd
```

- `crates/pbd-core`: all logic, pure and synchronous. That covers the sysfs model,
  smoothing, health, time left, faults, history, mode rules, hysteresis, backends
  (behind a `SysAccess` trait) and the warning state machine. It ends in an `Engine`
  that the daemon feeds with readings and the time.
- `crates/pbd`: the I/O shell (sysfs, uevents, D-Bus, polkit, logind).
- `tests/fixtures`: fake sysfs trees: an `energy_*` battery, a `charge_*` battery, a
  battery with no voltage fields, a worn battery, and no battery.

Design calls are logged in [`docs/decisions.md`](docs/decisions.md).

## License

GPL-3.0-or-later. See [LICENSE](LICENSE).
