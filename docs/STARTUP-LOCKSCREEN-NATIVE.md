# Startup / lock-screen stuck drives and native-input starvation

Date: 2026-12-10

## Symptoms

1. After a Windows reboot/restart, or after the app is killed improperly,
   the Windows cursor gets stuck "in Linux": local input does nothing
   until Linux disconnects or goes off.
2. At lock screen / in BothWays, the machine can end up only controlling
   the foreign machine while ignoring its native user.

## Root causes

### A. Pre-login controller never yields on login (startup stuck)

With `allow_prelogin_auto_connect` + `allow_lock_screen_control` armed
(the shipped configure step does), the Session-0 service controller dials
the peer at boot and exclusively captures the greeter. Its 1-second
session check ended the episode only on `ui_present()` — **not** when a
user logged in while the UI presence lease lagged (slow autostart, app
killed at shutdown). The episode then holds suppression and forwards to
the peer until the peer closes. The service journal proves the shape:
every controller session ends with `peer closed the input session`.

### B. Native input starved during a peer drive (BothWays)

- Logged-in: while a peer drives this machine, absolute placement snaps
  the cursor back to the peer's tracked point on every peer motion, so
  native movement is continually overwritten — the native machine reads
  as ignored. The existing auto-yield only fires while *we* drive out.
- Lock screen: the inbound receiver loop had no native-input observer
  at all; native moves/keys at the lock screen went nowhere while the
  peer drove.

## Fixes

- **One yield predicate** (`prelogin_must_yield`): UI present OR
  (interactive session && !locked). Used by the outer spawn gate, the
  redial loop and the controller's 1s session check — login now ends a
  pre-login episode within a second even before the UI lease lands, and
  the redial loop cannot resurrect it on an unlocked desktop.
- **Native reclaim, logged-in** (`NativeReclaim` in the topology child):
  fresh peer-echo growth + sustained native motion (>=96px) or any
  native press softly ends the peer's inbound session via the new
  `ControlRequest::DropInboundSession` (no epoch ban, no approval
  revoke, no controller pause — the link survives and the peer may
  re-drive on its next push once the native hand rests). Cooldown 5s.
- **Native reclaim, lock screen**: the receiver loop arms a passive
  SYSTEM capture proxy when lock-screen control is on, no UI child is
  present and the service controller is not streaming
  (`SERVICE_CONTROLLER_ACTIVE`); sustained native input under fresh
  echo growth ends the inbound session (`native input reclaim at lock
  screen`). It stands down the moment a UI child or the controller
  owns capture, so there is never a second capture owner.
- `ServiceCaptureProxy` now surfaces relayed `EchoCount` frames so the
  service process's inbound-while-driving counter reflects helper
  truth (the controller stream folds them in via `note_inbound_echo`).

Improper-kill audit (no code change needed): UI death reaps children via
the KILL_ON_JOB_CLOSE job; child death closes the helper stream (helper
releases + exits); service death closes helper streams the same way;
link-lease EOF hangs the link up on both sides. No orphan suppression
survives a kill.

## Tests

- `native_reclaim_fires_only_on_fresh_peer_growth_plus_native_insistence`
  pins the trigger (quiet peer never fires, growth floor, px budget,
  press, cooldown, re-baseline).
- Full workspace suites green (daemon 105, core 78, platform 53,
  protocol 54).

## Manual verification still worth doing (needs hands/reboot)

- Reboot Windows: at the greeter the controller may drive (opt-in); log
  in — local control must be native within ~1s, no Mint disconnect needed.
- Lock Windows, drive from Mint, then move the Windows mouse: the Mint
  drive must end softly and the link must stay up for the next push.
- Kill TheKVM UI mid-drive (Task Manager): local input free immediately,
  no stuck park on either machine.
