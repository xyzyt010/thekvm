# Idle daemon death, login-screen control, and the shutdown-page trap

Date: 2026-12-11
Builds: Windows daemon `07302a306fedca…` (this fix), UI rebuilt same day.
Mint: daemon + UI rebuilt from the same tree.

## Issue 1 — daemon "turns off" after inactivity; GUI shows Start service

Live reproduction (2026-12-11): the service process was RUNNING while
`kvm-daemon status` failed with `All pipe instances are busy (os error
231)`, and the UI log showed hundreds of consecutive 231 poll failures.
Contributing defects, all fixed:

- **Unbounded control handlers.** The Windows pipe accept loop spawned
  a handler task per connection with no cap; wedged handlers each pin a
  named-pipe instance (64 machine-wide) until the 60s watchdog. Over a
  long uptime the pool drained and every client (UI poll, presence
  lease, CLI) failed 231 while the service stayed alive. A shared
  24-permit semaphore now bounds concurrent handlers; excess
  connections are refused at accept time so instances recycle.
- **Silent clients held instances for 10s.** First-frame timeout on
  Windows is now 4s (legit frames are written immediately).
- **UI flipped to offline on the first miss.** One transient failure
  set the banner and cleared live session state. The poll now marks
  offline only after 3 consecutive failures (`poll_should_mark_offline`);
  one success resets immediately.
- **Start service could not recover a wedged service.** SCM said
  RUNNING, so Start was a no-op ("started") while the endpoint stayed
  silent. The Start button now verifies the daemon actually answers
  and, if it is running-but-unreachable, restarts the service
  (Stop+Start, one UAC prompt).
- **Duplicate user daemons.** The UI spawned a fallback user daemon on
  retries without checking whether the previous one lived, and the
  dedupe path dropped (orphaned) the newcomer instead of killing it.
  Spawning is now gated on a liveness check and duplicates are killed.
- **Pipe-busy retry too short.** UI pipe open retried 231 for 1s; now
  2.5s inside the existing 3s open timeout.

## Issue 2 — autostart + login screen (both directions, like a normal screen)

The service is AUTO_START with SCM restart-on-failure and the UI has a
Startup-folder shortcut; both machines' service configs carry
pre-login + lock-screen opt-ins with Bidirectional mode. The gap was
the **fallback user-session daemon**: it serves from the per-user
config, whose pairing-era copy has pre-login/auto-connect OFF, so the
moment the system service was unreachable the fallback silently never
auto-connected at sign-in or the lock screen. The daemon now overlays
the machine (system) config's connection policy onto any non-system
data dir at startup (`overlay_machine_connection_flags`), so boot and
login-screen behaviour matches the configured both-ways/client-server
relation on either machine. Mint's `thekvmd` is enabled+active with
the same flags; its UI autostart entry exists.

## Issue 3 — shutdown "anyway" page untouchable (cursor trapped on peer)

Invariant enforced: at any moment, either edge control works both
ways, or native local input owns the machine — never trapped between.

- **Outbound drives (capture helpers):** if the system input desktop
  flips away from the desktop the drive started on (lock screen, UAC,
  shutdown page taking input), the capture helper now releases
  suppression (latched force-release) and stops forwarding to the
  peer, so the physical cursor is native and clickable on the secure
  desktop (`secure_takeover_releases`). A greeter-started drive is
  unaffected while the greeter keeps input; the flip back at login
  releases into the desktop controller's hands, as before.
- **Inbound drives (receiver):** native reclaim at a locked screen no
  longer stands down merely because the UI app is present
  (`screen_locked()` exemption) — sustained native motion at a secure
  desktop ends the peer session softly and frees the local cursor.

## Tests

New units: `poll_marks_offline_only_after_sustained_failures`,
`machine_connection_flags_overlay_the_user_fallback`,
`secure_takeover_releases_only_on_flip_away_from_drive_start`.
Suites: kvm-core 79, kvm-daemon 109, kvm-ui 15 — all passing.

## Not self-verified

Per instruction, functional verification (physical idle/reboot/login/
shutdown cycles on both machines) is left to the user.
