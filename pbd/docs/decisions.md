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
