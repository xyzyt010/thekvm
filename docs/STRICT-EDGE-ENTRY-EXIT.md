# Strict edge entry/exit and the centre-start regression

Date: 2026-12-11
Builds: Windows daemon/UI and Mint daemon/UI rebuilt from this tree.

User report: crossing Windows -> Mint -> back to Windows, re-entry to
Windows starts from the middle of the screen instead of the exact edge;
cursor feel is below native/Mouse-Without-Borders/Deskflow level.
Functional verification left to the user per instruction; unit tests
only here.

## Research basis

Deskflow source (master) and Mouse Without Borders source (MIT, in
PowerToys since 0.70) were read directly. Both send **absolute** cursor
positions by default (Deskflow `DMMV`, MWB normalised absolute) and keep
one authoritative virtual cursor, so the peer OS's pointer curve never
re-fires and entry/exit are fraction-exact. Relative mode in both is an
opt-in gaming exception. Our receiver already places absolutely first
(single-monitor), so the remaining gaps were elsewhere — see below.

## Why re-entry still started at the centre (the Dec-10 guard was not enough)

The Dec-10 guard protected one adoption site (`resync_home_to_truth`)
and assumed the following physical warp sticks. It doesn't:

1. **Peer cross-back and ReturnHome arms never called the guard.**
   `service.rs:4445` (peer `HandoffRequest`) and `:7914` (router
   ReturnHome) warped immediately after `release_suppression`, which —
   with SYSTEM-helper capture — is only an atomic store. The helper
   processes the release up to ~5ms later; meanwhile the warp's own
   generated motion event hits the still-exclusive samplers, which
   glue the cursor back to the park centre before discarding the motion
   as bogus. Router believes edge, screen shows centre.
2. **The unguarded 20Hz truth resync** (`service.rs:7425`) then adopted
   the centre residue into both live and saved cursor positions —
   permanent.
3. **Guard geometry mismatch**: the Dec-10 arm compared against the
   layout screen's centre; the park is the *virtual-desktop* centre
   (multi-monitor / negative-origin safe only via system metrics).
4. **Silent warp failures**: sender warps were single-shot
   `SetCursorPos` with results discarded; the peer-return arm even
   propagated Err, killing the child, whose respawn seeded from the
   park centre.
5. Samplers re-parked unconditionally even after suppression released.

### Fixes

- **`warp_cursor_verified`** (kvm-platform): warp + readback, retry
  ~150ms until the cursor provably lands (one attempt in the common
  case). `CaptureGuard::warp_cursor` — used by every homecoming arm —
  now goes through it. This makes the physical landing stick regardless
  of helper-release timing.
- **`adopt_local_truth`**: OS truth inside the park-residue box (16px of
  the real virtual centre, new `capture::virtual_centre()`) is refused
  while the router sits at a landing edge; genuine roaming (router
  mid-screen) still adopts, including through the centre. Applied at
  the 20Hz resync and inside `resync_home_to_truth` (which also gained
  the real-centre check ahead of the layout-centre fallback).
- **Samplers no longer re-park once `BLOCK_LOCAL` is released**
  (parked sampler loop, stale branch, hook glue): a homecoming warp
  racing release is no longer glued back to centre in-process.
- **Unknown-screen handoff arm** now restores local + guarded resync +
  verified warp instead of stranding the cursor on the park; peer-return
  warps are verified and non-fatal (no child-kill respawn-to-centre).
- New unit tests: `park_residue_matches_only_around_the_centre`,
  `adopt_local_truth_refuses_park_residue_at_the_edge`.

## Strict edge entry/exit on every OS

Receiver entry snap (`snap_entry_to_edge`, crossing axis onto the
border pixel, along-edge preserved) and exit rest
(`exit_border_point`, terminal absolute placement on the exit edge)
were Windows-only. Both are now platform-independent and applied on
Linux receivers too: the cursor enters Mint *at* the edge pixel and
rests *on* the exit edge, exactly as on Windows. Tests ungated
(`receiver_entry_snaps_onto_the_edge`, `receiver_exit_rests_on_the_border`).

Sender-side routing landings keep their designed insets (entry target
96px inside for the peer's router, homecoming landing 8px inside the
facing edge with refractory/sustained-push gates). Those are virtual
coordinates; the *visible* receiver cursor is placed on the border
pixel, and changing the sender insets would re-open the ping-pong class
the sustained-push rules exist to prevent.

## Smoothness items addressed

- **X11 Core cage (Mint sender)**: the recenter cage blindly swallowed
  3 MotionNotify events per warp — micro-freezes exactly at edge
  pushes. The quiet window now clears as soon as an arrival lands near
  the warp target (echo consumed, anchor correct), typically saving
  the remaining genuine events. (`x11_capture.rs`)
- Already in place and re-verified by audit: sender overflow
  accumulation (no dropped displacement), absolute-first receiver
  placement on both OSes (no double acceleration on the normal path),
  UDP motion lane, top-priority scheduling (previous round).

### Deliberately not changed (documented trade-offs)

- **Wire format stays relative deltas over QUIC/UDP.** Deskflow's
  absolute-per-event wire would fix UDP-loss drift permanently, but it
  is a protocol break across the fleet for a LAN-rare loss case;
  absolute placement already self-heals positionally on the next packet
  and at every handoff warp. Revisit only with a negotiated protocol
  revision.
- **Windows service proxy write timeout stays 1s.** Motion frames are
  ~60-byte JSON writes to pipes whose buffers absorb thousands of
  frames; a wedge drops the stream and recovers. Shortening the
  timeout for the motion lane only would need per-message timeout
  plumbing for a once-per-wedge stall.
- **Bogus-zone whole-delta drop stays** (Deskflow parity): clamping
  warp-echo races would inject phantom motion.

## Tests

kvm-core 79, kvm-daemon 111 (incl. 2 new), kvm-platform 54, kvm-ui 15 —
all passing on Windows; Linux-only code (X11 cage, ungated snap)
compiled and tested via the Mint build. No functional testing (user).
