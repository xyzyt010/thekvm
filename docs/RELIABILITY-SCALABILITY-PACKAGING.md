# Reliability, scalability & packaging round (0.9.99 refresh)

Nine deep-research subagents traced every connection type end-to-end
(Windows↔Windows, Windows↔Linux Mint, Linux↔Linux X11, Wayland
portal/libei + greeters, Android JNI/Slint, QUIC/UDP transport + mesh,
resource use under load, packaging/arch/distros). This document records
what landed, what was deliberately deferred (with the exact reason and
the on-device check that unblocks it), and the deployed hashes.

User-visible fixes from this round:

- No more silently dropped clicks: episode-stream writes are
  frame-atomic under deadline (bounded slices; presses retry, partial
  frames error the episode instead of desyncing it). The timeout-cancel
  mid-frame behaviour was the top double-click killer on every OS pair.
- Cross-lane ordering barrier both ways: the sender drains queued
  motion before priority key/button events (sequence order now matches
  physical order), and the receiver drops pre-barrier motion arriving
  on UDP/lane/datagram lanes after a click (no more cursor moves after
  the click it preceded; double-click distance preserved).
- Mint↔Mint scroll/cursor: X11 horizontal scroll sign corrected
  (buttons 6/7 + valuators were inverted vs every other backend);
  combined motion+scroll reports no longer discard the motion;
  evdev clicks emit after their report's motion; XI grab sweep
  enumerates real master devices and retries cooked-only masks.
- Lock-screen parity on Linux Wayland greeters (GDM/SDDM): the
  `/run/user` fallback no longer classifies the greeter's own runtime
  dir as a logged-in human.
- Nearby devices only lists computers that actually answer: auto-scan
  empty results publish (dead peers disappear within one scan),
  Connect probes liveness first, and the Start-service banner button
  is finally vertically aligned with its text.
- Heavy-load behaviour: exponential reconnect backoff (no fixed 1s
  heal loop forever), deterministic inbound-session ordering (UI
  dial-back no longer flips between peers in a mesh), per-session UDP
  senders (parked B no longer sends encrypted-for-C motion in a chain),
  UDP sequence reset on new episode (restarted sender children no
  longer black-hole), receiver permit enforced on every injecting lane.
- Android: daemon no longer fabricates dialable addresses/layout
  screens for phones; phone sessions can't steal the active target on
  background auto-connect; background sessions stop lease-expiring;
  Stop is per-peer and can't be resurrected by an in-flight dial.
- Install everywhere: arch+PM-detecting one-paste Linux installer with
  checksum verification, Windows one-paste installer, ARM64 CI release
  jobs (Linux + Windows), `.deb` arch parameterization, RPM spec +
  Arch PKGBUILD, LICENSE wired into wizard/deb/spec/PKGBUILD, exe icons,
  dark custom wizard page, `SHA256SUMS.txt` on releases.

## Tests

core 89, daemon 114, protocol 58, platform 57 (+2 ignored env-bound),
android-jni 2, ui 17 — all passing on the Windows host; Linux-only
modules (x11/evdev/wayland) compile-checked for
`x86_64-unknown-linux-gnu` with `--cfg libei` and built natively on
Mint. New regression tests: bounded-write partial/zero/retry semantics,
layout wrap self-target + axis-gate fallback, reconnect backoff curve,
mesh arrangement validation, peer-kind upgrade monotonicity, X11
button/valuator sign conventions, master-device enumeration,
Wayland axis signs/scaling/banking, greeter classifier.

## Deliberately deferred (needs hardware or a bigger refactor)

Recorded honestly rather than guessed:

1. **Wayland portal `Begin` seeding** — the `input-capture` crate
   discards the activation cursor position, so the router cannot seed
   at the barrier point (audit P0-1). This round fixed the release
   policy (portal stays active during push accumulation), repeat
   synthesis, stuck-hold flush, consent timeout, and backend plan; the
   remaining piece needs a crate patch/fork to surface `Begin`
   position, verified on GNOME + KDE hardware.
2. **XI grab acceptance on Mint Xorg** — enumeration + cooked-only
   retry widen the net; if Mint's Xorg still refuses every XI grab
   (`grab=Core` in the journal), raw deltas remain unavailable and
   scroll stays detent-quantized under Core. Check: connect logs on
   Mint; if Core persists, the follow-up is deriving smooth scroll +
   motion from the read-only evdev tap while Core-grabbed.
3. **Linux receiver relative-vs-absolute motion** — receivers
   absolute-place every step (bypassing libinput acceleration). Making
   live motion relative-by-default for raw sources needs per-backend
   provenance tagging; do it with on-device feel comparison.
4. **Wheel dual-report on Linux (detent+hi-res in one SYN)** — kept
   for now: libinput-based stacks (Mint's xf86-input-libinput) prefer
   hi-res and ignore the companion detent, and legacy stacks need the
   detent. Verify on Mint with `libinput debug-events` while injecting
   a known SmoothWheel; switch to single-report only if the stack sums
   both. (Windows FIFO dedup queues likewise deferred — needs the
   three-source interleaving test on real trackpad hardware.)
5. **Multi-node runtime pools** — parked-session pool, warm-link map,
   shared QUIC endpoint, per-stream receiver tasks, and PushMesh
   revision/parallel-ack remain pair-shaped singletons (documented in
   the audit). The data model (5×3 grid, name handoffs, chained dials)
   already generalizes; pools are a focused follow-up round, not a
   drive-by change.
6. **ARM64 release artifacts** — CI jobs exist (native ARM runners);
   the first tag-triggered run publishes them. Local machines here are
   x86_64, so this refresh ships x86_64 assets exactly as before plus
   `setup.exe` and `SHA256SUMS.txt`.
7. **Wayland scroll scale calibration** — continuous Axis units differ
   per compositor (mutter ×10 factor vs KWin unscaled); needs raw
   on-device values per compositor before a constant is codes. Signs
   are correct and tested.
8. **Android APK binary** — JNI fixes are in source; the published APK
   is rebuilt from this tree (see hashes) — foreground-service /
   battery work and Slint-engine deletion remain follow-ups.

## Physical verification still yours

- Mint↔Mint: scroll smoothness both directions, double-click (incl.
  right after a crossing), cursor feel vs local.
- Windows↔Mint: horizontal pan direction on the Mint trackpad (the
  sign fix), Ctrl+wheel zoom, lock-screen drive both ways.
- Wayland (any GNOME/KDE box): portal consent flow, edge push feel,
  held-key repeat toward Windows, greeter drive at GDM/SDDM.
- Mesh: 3–4 machines, park/resume hops A→B→C→B, axis/wrap toggles live.
- Android: background-second-desktop switch, per-peer Disconnect stickiness.

## Deployed hashes (SHA-256)

Installed on both machines from this tree (Windows via the Inno setup,
Mint via the established deploy script; services running):

- Windows `kvm-daemon.exe`: `944DEFAAEC1596D38FD721236A0D3C441E687D0BEAE7E98134947F262FB913A3`
- Windows `kvm-ui.exe`: `06D5A47F8377781D6B01B30B76B8C6B35DE53E1FB664FBC66D8D5B21000836A2`
- Mint `kvm-daemon`: `a101d217d9fbe76c2f1b52bb236f52ef0e087ff54e2f0f0f3bf3d2d5bdc8b912`
- Mint `kvm-ui`: `244cda623e695a7476fe026dfaf030c3a8409db84eacf109f1d1688b5beb9be3`

Release assets refreshed under the existing `v0.9.99` tag (plus new
`thekvm-0.9.99-setup.exe` and `SHA256SUMS.txt`):

- `TheKVM-Linux-x86_64.tar.gz`: `bb5ee682a19fb4a268aad68deb1eccede15d598b584742c25946108d1286b03f`
- `thekvm_0.9.99_amd64.deb`: `adfa980da4ab4ce40fcad07fbef9dc992e484164a6782f987538827092ad6142`
- `TheKVM-Windows-x86_64.zip`: `dd3ee5166ac79137409ee9b13d4392b196416d8108aa34c323ccd6537a416d4b`
- `thekvm-0.9.99-setup.exe`: `c52664fb8b0f75d41993b2396994d13ea1e70833cb9f6371f8f8f03526ae4609`
- `TheKVM-Android-Material3.apk`: `7dea1d079bd767c2450b05225217b53ed372e48688876c56435c1b728977ee32`
