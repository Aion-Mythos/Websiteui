# Decisions

Calls made where the brief left room, roughly in the order they came up.

## Layout and tooling

- **D1. Location.** The session's only repository is the Wernix website, so the
  workspace lives in its `pbd/` subdirectory, committed on the session branch. It
  is self-contained and can be moved to its own repo with `git subtree split -P pbd`.
- **D2. Kernel uevents instead of libudev.** The daemon opens a
  `NETLINK_KOBJECT_UEVENT` socket itself (via `libc`) and filters for
  `SUBSYSTEM=power_supply`. The kernel emits the same events udev sees, so there's no
  `libudev` link dependency, no udevd requirement and fewer crates. (The build box
  also had no libudev headers.) If the socket can't be opened, the daemon logs a
  warning and relies on its fallback timer.
- **D3. zbus 6 on tokio, current-thread runtime.** One thread, so there's no
  thread-pool wake-up cost.

## Battery model

- **D4. Three bases.** `energy_*` → Wh and W; `charge_*` → Ah and A (time left =
  charge ÷ current, so no nominal voltage needs guessing); `capacity` only → % and %/h
  from deltas. Displayed watts come from `power_now` or `current_now × voltage_now`
  whatever the basis.
- **D5. Peripheral batteries are ignored.** Supplies with `scope=Device` (wireless
  mice, keyboards) are never system batteries. Adapters are `type=Mains`, `type=USB`
  (USB-C/UCSI sources) or untyped `AC*`/`ADP*`. Any online adapter means AC.
- **D6. No adapter node.** AC is inferred from battery status (`Discharging` = on
  battery). With no battery at all, the machine counts as on AC and the daemon idles.
- **D7. Several batteries are merged.** Levels and rates are summed; voltage comes
  from the discharging pack with the lowest voltage (it hits the cutoff first).
- **D8. Bogus rates.** Negative rates are taken as absolute values, and `0` while
  discharging is treated as "unknown" so the level-delta fallback takes over.
- **D9. Smoothing** is a plain mean of the instantaneous rates in the window. With
  no instantaneous rate, it uses (oldest level − newest level) ÷ span, needing at least
  30 s of span and a real drop. Time-based rules only act once the estimate has
  "settled" (3 samples or 30 s), so a boot-time spike can't fire a warning.
- **D10. Health is capped at 100 %**, because new packs often report full > design.

## Faults

- **D11. `voltage_min_design` is often the nominal voltage.** Many firmwares
  report 3.7 V/cell there, not the ~3.0 V/cell empty voltage. Taken literally, every
  battery would "sag" under load at 50 %. In `design_voltage = "auto"` mode it is
  treated as nominal (floor = 85 % of it, ~3.15 V/cell) unless a reading at ≥ 90 %
  charge shows voltage ≥ 1.25 × the design value, which proves it is the real minimum.
  A reading below it at > 30 % charge proves it nominal. Configurable.
- **D12. Sag needs two consecutive low readings** (`sag_confirm_samples`), so one
  load spike isn't enough. The first low reading sets "sag suspect", which drops
  the poll interval to 5 s, so confirmation arrives within seconds, not 20 s. The
  learned floor is used as-is (it was a real death voltage); the design floor gets
  `sag_margin` (3 %) above it.
- **D13. Near cutoff by time also needs low charge.** "< 5 min left" only counts
  while ≤ 15 % usable charge remains (`near_cutoff_max_pct`). This blocks the
  anti-goal of suspending during a heavy burst with real charge left. Near cutoff by
  percentage fires within 3 points of the learned 0 % (or of 0 % with no learning).
- **D14. Learned cutoff as a fault.** It appears as a `learned-cutoff` *notice*
  (shown once per boot) so the user learns why the percentage now reads lower.
- **D15. A % jump stays listed for 10 min** (`jump_hold_s`), then clears. "More than
  drain explains" means the drop exceeds twice what the smoothed drain accounts for.

## History and learning

- **D16. Log format.** Plain comma-separated lines (`B`oot, `S`ample, slee`Z`,
  `W`ake, `C`lean) in `/var/lib/pbd/history.log`. A torn write damages at most
  one line, and damaged lines are skipped. Writes are batched: every 10 min on AC,
  every 2 min on battery, every 30 s when low or warning, plus on sleep and shutdown.
- **D17. What counts as an abrupt death.** The last record of the previous
  session is a battery sample (not `Clean`, not `Sleep`, not on AC). A session that
  ended asleep isn't learned, because the pack may simply have drained in suspend.
  Deaths above 40 % (`max_learned_cutoff_pct`) are treated as crashes and not learned.
- **D18. The learned cutoff only goes up.** New observations merge with `max()`.
  It's stored in `/var/lib/pbd/learned.toml`. `pbctl forget-cutoff` resets it (e.g.
  after replacing the battery).
- **D19. Batching makes learning conservative.** The last sample on disk may be up
  to one flush interval older than the real death, so the learned cutoff can read a
  little high. That errs toward warning early, which is the safe side.

## Engine and mode selection

- **D20. One pure engine.** All behaviour lives in `pbd_core::engine::Engine`, a
  synchronous state machine. It takes readings, commands and the time, and returns
  effects. It also says when it next needs waking, so the daemon has no fixed polling
  loop. Timers use the monotonic clock, which doesn't advance during suspend; wall time
  is used only for logs and deadlines shown to people.
- **D21. Hysteresis exemptions.** These skip the 30 s wait: the first decision at
  start-up, manual changes (set/hold/auto, PPD setter, app holds, config reload), and
  any decision forced by a critical fault. Everything automatic waits, including
  plugging in, so a loose connector can't flap the profile.
- **D22. Which faults force power-saver (rule 3).** Any fault at warning level or above,
  plus a % jump (the % can't be trusted). Wear and the learned-cutoff notice don't;
  otherwise rule 5 ("health < 60 % → at most balanced") could never apply.
- **D23. Manual choices.** `pbctl set` and the PPD `ActiveProfile` setter are a choice
  with no expiry, until `pbctl auto`. Precedence: a timed `pbctl hold` > application
  holds (`HoldProfile`) > the plain choice. As in PPD, a new user choice releases app
  holds, and when several apps hold, power-saver wins over performance. Holds end when
  their bus client disconnects. `HoldProfile("balanced")` is rejected, as in PPD.
- **D24. `Profiles` always lists all three profiles**, even with no backend. Toggles keep
  working, and the choice still drives warnings and the reason text. Missing drivers are
  reported as `placeholder`, like PPD.
- **D25. Usable charge uses the effective percentage.** "Charge < 20 %" (rule 4) is
  measured on the percentage rescaled so the learned cutoff reads 0 %.

## Warnings

- **D26. Critical "Plug in" buys one countdown.** Pressing it closes the popup and
  suspends nothing for one more countdown. If AC still hasn't appeared, the warning is
  raised again, unanswered, with a fresh countdown. This respects "only suspend when
  unanswered" without letting one click run the battery flat. "Dismiss" sent for a
  critical warning is treated the same way. "Suspend now" suspends even with
  `auto_suspend = false` (it's an explicit request).
- **D27. The deadline re-checks the condition.** At 0 the daemon suspends only if the
  critical fault is still active. A sag that recovers when the load stops cancels the
  countdown: no suspend during heavy work that ends in time.
- **D28. Notices.** One per fault kind per boot. A notice stays listed until dismissed
  or until its fault goes away. Several notices at once are queued behind the 5-minute
  rate limit, not dropped. The worn-battery notice is about the pack itself, so it
  survives plugging in; every warning and countdown is cancelled by AC.
- **D29. Closing a popup.** Closing a notice or warning notification counts as
  *Dismiss*, so it isn't repeated. Closing a critical one answers nothing: the countdown
  continues, and the agent shows it again on its next 1 s tick.
- **D30. After resume** every countdown is reset, so a deadline that passed during
  sleep can't fire the instant the machine wakes. The profile is re-applied, because
  some firmware forgets `platform_profile` over sleep.

## D-Bus, polkit and frontends

- **D31. polkit actions.** `switch-profile` and `hold-profile` keep PPD's action ids, so
  existing desktop rules still apply. pbd adds `org.wernix.pbd.control` (pbctl
  commands) and `org.wernix.pbd.respond-warning` (answering warnings, registering a
  frontend). Callers with uid 0 skip polkit. pbctl calls allow interactive
  authentication; toggles and agents do not. In `--session-bus` mode polkit is off.
- **D32. Unknown numbers are `-1`** on D-Bus (D-Bus has no optional type).
- **D33. Primary frontend.** The latest `RegisterFrontend` wins. It ends on
  `UnregisterFrontend` or when that client leaves the bus (`NameOwnerChanged`). The agent
  then re-reads `ActiveWarnings` and shows what's still active. A pbd restart (bus owner
  change) makes the agent drop its popups and resync, since warning ids restart.
- **D34. Signals are sent without interface locks.** The main loop emits signals and
  `PropertiesChanged` through static emitters, and answers callers before emitting.
  So a property setter waiting on the loop can never deadlock with it.
- **D35. Property names.** The hold description is `HoldDescription`, because `Hold`
  is the method.

## Daemon

- **D36. Conflict check.** pbd refuses to start if a conflicting process is running
  (`/proc` scan, which works without systemd and catches auto-cpufreq's Python process)
  or a conflicting unit is active (systemd over D-Bus, system bus only). It also refuses
  if another program already owns the PPD bus names. `--skip-conflict-check` exists for
  debugging and is used by the tests.
- **D37. Suspend chain.** Each of `CanSuspend` and `CanHibernate` must answer `yes` or
  `challenge` before its call is tried. `PowerOff` is the last resort and is always
  tried. `--dry-run-suspend` logs instead (tests). Before suspending, the history is
  flushed. `PrepareForSleep` writes sleep/wake markers.
- **D38. Samples are recorded at the poll cadence.** That's one per poll interval
  (±10 %), not one per uevent, so chatty firmware can't bloat the log.
- **D39. Uevent bursts are debounced** (1 s, `uevent_debounce_s`) into one sysfs read.
- **D40. Missing config file means defaults.** An unreadable or invalid file is fatal at
  start-up (fail loudly). On SIGHUP it is rejected and the running configuration kept.

## Frontends, CLI, packaging

- **D41. pbctl durations.** A bare number means minutes (`pbctl hold performance 45`).
  `forever` or `0` means no expiry.
- **D42. The agent ticks once a second only while a critical countdown is on
  screen.** Otherwise it sleeps on D-Bus signals.
- **D43. systemd units.** `pbd.service` is `Type=dbus` with
  `Alias=power-profiles-daemon.service`, so anything that references PPD's unit finds
  pbd, plus `Conflicts=` with the three daemons. It uses `ProtectSystem=strict` and
  related hardening. It keeps writable `/sys` (needed for the backends) and has no
  capability restrictions, because sysfs writes rely on root's file permissions. D-Bus
  activation files for all three names point at `pbd.service`. A system bus policy lets
  root own the names and anyone talk to them; authorization happens in polkit.
- **D44. PKGBUILD source.** pbd currently lives in a subdirectory of the website repo,
  so the PKGBUILD builds from that git repo (`sha256sums=SKIP`). Switch `source=` to a
  release tarball with a real checksum before publishing to the AUR. `check()` runs
  only the pure `pbd-core` suite, since the D-Bus integration tests need a bus and
  process spawning that some clean chroots don't allow.
- **D45. The license text** is the GPL-3 text from the build machine's
  `/usr/share/common-licenses`, because gnu.org is outside this environment's network
  allowlist.
