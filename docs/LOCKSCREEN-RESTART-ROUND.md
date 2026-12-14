# Lock-screen restart fix + logo restore + Double-edge-only (2026-12-14)

## 1. Windows lock screen after restart (the reported failure)

**Symptom (user, after reboot):** Windows auto-connected to Mint at the
lock screen/greeter and the Windows mouse could drive Mint, but the
Windows lock screen itself was uncontrollable until the link was
disconnected from the Mint side. Service log evidence
(`C:\ProgramData\TheKVM\Logs\daemon.log`, 11:15Z): pre-login inbound
admitted at greeter → entry warp to (1535,958) failed ack
("winsta0\default does not own input") → peer closed the session →
controller redials rejected ("this computer disconnected from you").

**Root causes**

1. The pre-login service controller called `capture.set_exclusive(true)`
   at connect and streamed EVERY captured event to the peer. Exclusive
   capture parks + hides the local cursor and swallows local input from
   the first connect — at the greeter that means the native lock-screen
   cursor never moves; all motion belongs to Mint. There was also no
   return path: the controller's response drain discarded everything
   except Reject, so a receiver-hop return from Mint could never land.
2. While exclusive capture held the cursor parked at centre, the
   receiver's entry warp (Mint crossing INTO the Windows greeter) was
   glued straight back to the park by the capture helpers' samplers —
   hence the failed warp ack above.

**Fix — edge-gated greeter driving (MWB behaviour at the lock screen)**

- Capture helpers now relay cursor truth home
  (`HelperMessage::CursorPos`, logical px measured on the helper's own
  desktop, emitted on change ahead of the Input frame it describes;
  `ServiceCaptureProxy` surfaces `ServiceCaptureEvent::CursorPos`).
- The service controller builds an `EdgeRouter` from the configured
  layout (Double edge, 40ms handoff grace) and starts capture
  NON-exclusive: the native greeter cursor moves freely, seeded from
  the first cursor-truth report (re-seeded on >96px jumps when the
  peer drives the greeter cursor elsewhere).
- Events route through the router like the logged-in topology child:
  `Local` = dropped (native owns the lock screen, nothing recorded or
  forwarded); `Handoff` (guards: target fingerprint == connected
  peer, visible cursor truth at the exit border) → exclusive capture,
  `PointerHandoff` + state sync, then streaming; `Forward` = stream;
  `ReturnHome` (sender-side armed edge return) → release suppression,
  warp to the router landing, bounded `ReleaseAll`.
- Receiver-hop returns are honoured: the controller drain now parses
  `HandoffRequest` from Mint's receiver and ends the drive the same
  way (exclusive off in stream order, landing warp via the capture
  helpers' new `WarpCursor` handling, remapped into local dims).
- Native reclaim at the greeter reuses `NativeReclaim`: while the peer
  drives in and the controller is local, sustained physical input
  under fresh echo growth ends the inbound session softly
  (`drop_inbound_link`, link survives).
- No arrangement → legacy exclusive stream (unchanged fallback).

Capture helpers also gained `WarpCursor` handling on their command
thread (same-thread order: a preceding `SetExclusive(false)` lifts the
park glue before the landing warp executes).

## 2. Logo restored to the original purple-arrow artwork

The Dec-14 keyboard/mouse derivation was wrong. The original Android
adaptive-icon vector (git `32cab95`, deleted in `34efe63`): purple
downward arrow `#A855F7` over a teal `#2DD4BF` bar on near-black
`#0B0F14`. Restored `drawable/ic_launcher_foreground.xml` verbatim,
adaptive icons repointed to it, `ic_launcher_background` back to
`#0B0F14`. `python dist/gen-logo-icons.py` renders the vector and
regenerates every surface: `packaging/windows/assets/logo.png`
(1024 master), `setup.ico`, `tray-256.png`, `packaging/linux/thekvm.png`,
APK mipmap buckets 48–192. Screens in all four UIs are icon-free
(text wordmarks only); the icon lives on window/taskbar/tray/
installer/desktop surfaces.

## 3. Double edge only (Single/Double choice eliminated)

- `kvm-core` config load now forces Double/Mirror unconditionally
  (stored Single never honoured).
- Production Devices page: green Single/Mirror chips and the
  EdgeModePicker removed (dead picker components deleted); static
  both-edges description instead. Guide explains switching only.
- Alt-A/Alt-B/LVGL: pickers removed the same way; guide pages
  retitled "How switching works".

## 4. Grids: computers only, real monitors, drag + double-click

- Android never occupies a grid cell (Alt-B's "Pixel-9 | Android"
  cell/chip removed; Alt-A already filtered; production mesh is
  computer-only by construction).
- Alt-B editor cells draw monitors (bezel/screen/stand); tiles drag
  with a ghost and snap into cells (real array mutation), double-click
  selects, click-to-place still works.
- Alt-A editor tiles drag with ghost + smooth 200ms snap (Rust
  `move-grid-peer`), double-click picks up.
- LVGL tiles drag sideways (translate-follow, swap on release past
  48px) and double-click swaps; single click selects.
- Production mesh already had full drag + double-click flip.

## 5. Mint <-> Mint clipboard hardening

- Folder copies no longer leak URI text to the peer: the text leg is
  suppressed when every decoded URI path exists (file OR directory),
  not only regular files (daemon agent + UI relay).
- File-vs-image flavour race: a tick that emits Files consumes the
  image sighting silently instead of letting an Image paste land
  after it and win on the peer.
- Drag-and-drop between desktops (XDND synthesis) remains a planned
  feature (see the audit in the round notes); copy/paste file
  transfer is the supported path and is code-symmetric Mint<->Mint.

## Verification

- `cargo check -p kvm-daemon` clean; daemon tests 114/114.
- Alt-A/Alt-B `cargo build` clean; LVGL fresh-tree build + `ctest` 5/5.
- Live lock exercise (2026-12-14 evening, this machine): workstation
  locked via `LockWorkStation` (screenshot-confirmed), UI killed so
  the presence lease lapsed; service log shows the controller
  engaging at the lock screen within ~0.2s of lease end
  (`Windows interactive capture helpers connected helpers=2`,
  `episode caps negotiated`, two `pre-login inbound admitted …
  at greeter` + motion lanes — both-ways armed). Synthetic
  `SendInput` from a Default-desktop process cannot reach the secure
  desktop (expected isolation), so no seeded/crossing lines from it.
- Mint→Windows crossing exercised from Mint (xdotool pushes on the
  Mint X display): Windows receiver logged
  `Windows helper entry warp outcome x=0 y=549 placed=true` +
  `receiver placed cursor at entry` — the warp that FAILED ack in the
  original bug report now lands (capture is no longer exclusive-held
  while local, so nothing glues it back to the park).
- CursorPos relay verified standalone (`dist/_relaytest.py`): the
  deployed capture helper against a fake listener emitted 11
  CursorPos frames in correct logical coordinates (centre 768,480;
  right edge 1535; left edge 0 at 125% scaling) ahead of Input frames.
- Still pending the user's hands: physical mouse at the greeter —
  native move, right-edge push (PointerHandoff crossing), return push
  (router ReturnHome and/or Mint receiver-hop), Mint drive-in +
  return by edge. Log lines to expect in
  `C:\ProgramData\TheKVM\Logs\daemon.log`: `cursor seeded from
  greeter truth`, `edge crossing at greeter`, `edge return at
  greeter` / `receiver-hop return at greeter`.
- Known gap (separate scenario): locked-with-UI-running (Win+L after
  login). Native lock cursor and Mint→Windows driving work, but
  outbound crossing from that lock screen does not engage (child's
  capture helper releases on the secure desktop; the controller
  yields to the live UI lease). The restart→greeter path above is
  the fixed/reported one.
