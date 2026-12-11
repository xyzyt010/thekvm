# Fresh-Mint install, top priority, and smoothness under load

Date: 2026-12-11
Version: 0.9.99 (assets refreshed under the existing tag; see "Old versions" below)

## Why the other Mint machine did not work properly

Three install-path defects, none of them visible on the long-running
machines (whose config/groups were set up by earlier fixes):

1. **The .deb never seeded the machine config.** `install.sh` creates
   `/var/lib/thekvm/config.json` (bidirectional + both lock-screen
   opt-ins) on a fresh machine; the .deb `postinst` did not. A fresh
   .deb install therefore ran with factory defaults —
   `allow_prelogin_auto_connect=false` — so the machine was dead at the
   login screen and could not drive its peer from there until a desktop
   session existed and something rewrote the flags.
2. **Group enrollment depended on `$SUDO_USER`.** Both installers only
   added `$SUDO_USER` (or an explicit `--desktop-user`) to the `thekvm`
   and `input` groups. Installed via `sudo -i`, `su`, or a root shell,
   nobody was enrolled: the UI could not open the control socket and
   the sender could not read physical devices — a healthy install that
   reports the daemon missing forever.
3. **Stale version string.** `build-deb.sh` carried `VER=0.9.94`; CI
   patches it from the tag, but any manual .deb build shipped a package
   claiming to be 0.9.94 with 0.9.99 binaries inside.

Fixes: the .deb postinst now seeds the same bidirectional/lock-screen
config when (and only when) none exists, and both installers enroll
**every** human account (uid >= 1000) in `thekvm` + `input` in addition
to `$SUDO_USER`/`--desktop-user`. `VER` is 0.9.99. Enrollments still
take effect at next login (OS rule, unchanged).

## Highest-priority scheduling (smarter than a blanket RT setting)

Deskflow runs as an ordinary user process at ambient priority; it feels
smooth because its loop never drops work. Ours now leads on both axes:

- **System units** (`thekvmd`, system Connect agent, and both copies
  embedded in the .deb): `Nice=-15`, `OOMScoreAdjust=-900`,
  `CPUWeight=10000`, `IOWeight=10000` (defaults are 100), plus
  `AmbientCapabilities=CAP_SYS_NICE` + `LimitRTPRIO=1` so the capture
  thread can take a real-time slot. Previously: `Nice=-5` on the
  receiver only, nothing at all on the sender.
- **Capture thread** (Linux): `raise_current_thread_priority()` was an
  empty function. It now tries `SCHED_FIFO` priority 1 (safe: the
  thread blocks in poll/read while idle) and falls back to per-thread
  nice -10, then to inherited priority. The shipped units grant the
  capability; unprivileged desktop launches degrade gracefully.
- **Process-wide** (Linux): `raise_priority()` now requests nice -15 /
  oom -900, matching the units, instead of -5/-500.
- **User-session agent unit**: maximum cgroup weights (the strongest
  lever an unprivileged unit can actually pull).
- Windows keeps `HIGH_PRIORITY_CLASS` + `THREAD_PRIORITY_HIGHEST` on the
  hook thread. A process-wide REALTIME class is deliberately NOT used
  on any platform: one wedged loop would starve the very input stack
  the user needs to recover — the opposite of the requirement.

## Smoothness under CPU/RAM pressure (the glitch after a couple of moves)

Root cause candidates in the old sender path, addressed without
touching any routing/mode logic:

- **Dropped displacement.** When the lossy motion channel (256) filled
  behind a busy drive task, overflowed `MouseMove`/`SmoothWheel`
  deltas were silently discarded — the remote cursor fell behind the
  hand, then lurched. The capture thread now accumulates overflowed
  motion/smooth-wheel travel and merges it into the next successful
  send (and parks on the priority queue first for wheels, as before),
  so total displacement is conserved under load exactly as when idle.
- **Starved capture.** The capture thread ran at ambient priority on
  Linux (see above); under load it read devices late, in bursts.
- **Receiver starvation.** Injection ran behind whatever else the
  machine was doing; nice -15 / CPUWeight 10000 / OOM -900 keep the
  receiver first in line and last to be reaped.

Packetization, QUIC/UDP selection, coalescing caps (2-move fold,
8-wheel fold), edge hysteresis and every mode (single/double edge,
both-ways, client-server, directions) are unchanged.

## Window: vertically minimisable

`AppWindow` preferred height 780 -> 640 and minimum height 560 -> 320
(Slint declaration *and* the explicit `set_size` in `kvm-ui` main,
which previously pinned 1200x780). Width is unchanged (1200 preferred,
720 minimum) per the request; every page already scrolls vertically,
so at 320px the window is a slim strip that still reaches every
control.

## Old versions removed

- GitHub: the superseded `v0.9.95-android` release and its tag are
  deleted; `v0.9.99` is the only published release, with refreshed
  assets.
- Locally: stale staging copies (old Android APK name, superseded
  release binaries in `dist/release-0.9.99/`) removed; both machines
  redeployed from the new builds.
- Other machines: `packaging/linux/purge-thekvm.sh` (in the tarball)
  removes services, package, binaries, units, autostart and rules;
  `--purge-data` also wipes identity/pairing/config for a clean slate.

## Tests

kvm-platform / kvm-core / kvm-daemon / kvm-ui suites run before
publishing (see commit message for counts). Shell scripts are
syntax-checked and the .deb is actually built on Mint; functional
verification under real load is left to the user as usual.
