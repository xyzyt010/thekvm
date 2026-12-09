# Cross-machine motion: the DPI-space phantom (root cause and fix)

Date: 2026-12-09
Builds: Windows daemon `f4d0bd5660a71529fa881243807cc7574655f310a4da951f94134e62d15ad606`
(previous, broken: `f1bfeacb…`, and every build back to `d21e202`).

## Symptom

"Windows cannot properly control Linux by crossing over." In practice a
crossing opens, the peer cursor lurches toward the bottom-right, and control
snaps back home within tens of milliseconds. Often the drive then held the
local park, so the local mouse did nothing until the app was killed
(the "tangle").

## Root cause (one line)

`sample_hook_motion` differenced the Windows low-level hook's message point
(**physical** pixels) against the drive park (**logical** pixels), so every
forwarded delta carried the park's DPI offset baked in as a constant.

On this machine the display is 1536x960 logical at 125% (1920x1200 physical).
The park is the logical screen centre, `(768,480)`. The hook reports the point
Windows *would* place the cursor at, in physical pixels: the same centre is
`(960,600)`. Differencing them yields `(192,120)` — a fixed (+192,+120)
drift added to **every** motion event, regardless of where the hand moved.

## Evidence

`motion diag` (new, see below), one line per sampled event, broken build:

```
motion diag source="hook" info_x=864 info_y=600 cursor_x=768 cursor_y=480 \
  park_x=768 park_y=480 last_x=768 last_y=480 from_x=0 from_y=480 \
  decision="forward" dx=96 dy=120
```

- `cursor_*` and `park_*` are `(768,480)` (logical) — the cursor is parked.
- `info_*` is `(864,600)` (physical): `600 = 480 x 1.25`.
- `dy=120` is constant across every event; `dx` only ever tracks the injected
  horizontal motion plus the `192` offset.

The daemon's post-handoff trace shows the consequence — a run of
`dx=73..190 dy=117..129` events, all pushing toward the right/bottom edge,
each ending in an instant `topology edge return`:

```
motion trace dx=178 dy=117 before_x=1389 after_x=1535
topology edge return; control is local ... edge=Right
```

## Fix

`kvm-platform/src/capture.rs`:

- `capture_dpi()` — the capture process is DPI-unaware, so `GetDpiForSystem`
  reports 96. Measure the scale instead from the desktop caps:
  `GetDeviceCaps(desktop DC, DESKTOPHORZRES) / GetSystemMetrics(SM_CXSCREEN)`
  (1920/1536 = 125% -> 120). Falls back to the DPI API, then 100%.
- `physical_to_logical()` / pure `scale_point_to_logical()` — convert the
  hook's physical point into the daemon's logical space before differencing.
- `sample_hook_motion` now converts once and uses the logical point for the
  delta, the stale pre-warp check, and the diag line.

Unit test `physical_hook_points_scale_into_daemon_logical_space` pins the exact
live numbers.

## Proof (same scripted crossing, fixed build)

```
motion trace dx=-77 dy=0   # injected leftward, forwarding leftward
motion trace dx=-78 dy=0
...
motion trace dx=-96 dy=0
...
motion trace dx=216 dy=0   # injected rightward return
motion trace dx=217 dy=0
topology edge return; control is local ... edge=Right armed=true
RawInput legacy delivery toggled for the drive session suppress=false
```

`dy=0` throughout — the constant offset is gone — and the deltas follow the
injected direction exactly (`-30` device units -> `-77` logical px). The
return fires only after a real rightward push. The census closes clean
(`drive_active=false`, `suppress=false`, `hook_move=25`).

## Diagnostic scaffold (kept, off by default)

- **Per-sample motion journal** — `THEKVM_MOTION_DIAG=1` (or the sentinel file
  `%APPDATA%\TheKVM\motion-diag.on`) logs, for every hook/raw/slow-tick sample
  while driving: source, hook point, live cursor, park, delta baseline, the
  pre-warp origin, and the decision (`forward`/`zero`/`stale`/`bogus`/`echo`).
  Bounded to 4000 lines; `=all` for unbounded.
- **Post-handoff motion trace** — the daemon already logs the first 60
  forwarded deltas after each crossing with the virtual cursor before/after
  (`motion trace`), so a phantom is read from numbers, not inferred from the
  return line.
- **UDP motion census** and **precise sender census** remain.

## Scope

Windows-only (`win32_hooks` is `#[cfg(target_os = "windows")]`); the Mint
receiver needs no rebuild for the fix. The daemon-side `motion trace` is
cross-platform.
