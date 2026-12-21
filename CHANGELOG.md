# Changelog

All notable changes are recorded here. Versioning follows the workspace
version in `Cargo.toml`; `0.10.0` is the current release line.

## 0.10.0 — smooth crossings, exact text typing, two-position Android trackpad

### Desktop (Linux ↔ Linux)
- **Entry/exit cursor spring fixed.** `warp_cursor_verified` is now
  single-shot everywhere except Windows (where the helper park-glue race
  exists). The old non-Windows readback retry re-warped the visible cursor up
  to ten times while the hand kept moving after a crossing, producing the
  split-second back-and-forth rubber-band on entry and exit.
- **Typed text is exact.** Linux X11 text injection now types with the active
  keyboard layout's existing keycodes and Shift levels (with XKB group and
  Caps Lock handling) instead of remapping one scratch keycode per character;
  out-of-layout Unicode falls back to a settled scratch remap. This removes
  the client-translation race that turned `destroy` into `dsrryeedd`.

### Android controller
- Rotation is strictly two-position: portrait (0°) and landscape (90°),
  driven by the gyroscope/rotation-vector sensor (accelerometer fallback) with
  hysteresis; the Activity's screen orientation follows, using a thin header,
  large horizontal trackpad and compact type bar in landscape.
- Removed the Left/Right click and previous/next/rotate text buttons. A small
  rotate icon button toggles orientation; the top bar shows the current
  device and switches computers with a sideways touch swipe.
- Redesigned the orientation illustration: symmetric phone silhouette with
  matching ends, curved rotation arrows and smooth 0°↔90° animation, with no
  text or degree readout.
- Native rotation state normalises to 0/1; landscape touch axes are no longer
  double-rotated now that the screen itself rotates.

## Unreleased — precise speed scaling, Linux↔Linux control continuity + clipboard/autostart fixes

### Pointer & scroll speed sliders
- **Mid-screen control cut-off on Linux↔Linux fixed.** Per-peer speed scaling
  ran only on the receiver while the sender's `EdgeRouter` integrated raw
  (unscaled) deltas into its virtual cursor. At the old configured 0.4× speed
  the visible remote cursor moved 0.4 px per virtual px, so the sender reached
  the remote edge and returned home while the pointer was still mid-screen.
  New links negotiate sender-side scaling: the driver scales `MouseMove` /
  wheel deltas **before** routing (with the same fixed-point remainder scaler
  the receiver used), keeps its virtual cursor/edge math and the visible
  receiver cursor in one coordinate space, and the receiver skips its own
  scaling (`Hello.sender_scales_speeds` / `Accepted.receiver_skips_speed_scale`).
  Legacy peers keep the old receiver-only behaviour; handoff remainders are
  never double-scaled.
- **Fine, dramatically wider range (0.20×–4.00×).** New additive wire/control
  fields (`pointer_speed_fine` / `scroll_speed_fine`, hundredths, 100 = 1.00×)
  replace the coarse 1..=10 steps for new peers while legacy fields stay
  populated for old peers/books. Old step values migrate 1:1 (step 2 -> 0.40×,
  5 -> 1.00×, 10 -> 2.00×); the new ceiling is 4.00×.
- **Sliders rebuilt for precision and live feedback.** Settings uses a custom
  Slint `SensitivitySlider` (0.20×–4.00×, 0.01× precision, 0.05× magnetic
  detents with a wider 1.00× neutral catch, immediate raw drag, release-only
  140 ms settle animation, local drag value immune to model refreshes, and a
  live two-decimal multiplier label). UI updates are coalesced by one worker
  through `SetPeerSpeeds` (split pointer/scroll updates cannot overwrite each
  other), responses update the roster immediately, and the topology child
  polls stored speeds every 20 ms so the effect is live during a drag.
- **Service-daemon speed updates now reach the link child.** `load_merged_peer_book`
  previously ignored the system book's speed fields for already-pinned user
  book peers, so `SetPeerSpeeds` writes from the UI never reached Hello/
  PointerSettings; newer speed revisions now merge by revision (last writer
  wins).

### Linux↔Linux input continuity
- **False native reclaim after homecoming fixed.** X11 pointer warps now use
  `XWarpPointer` only; the capture backend no longer pre-warms a process-owned
  `TheKVM Virtual AbsMouse` on X11 (still pre-warmed on Wayland, where uinput
  is required). The old duplicated uinput warp emitted own-device raw motion
  after returning home, which fed `NativeReclaim` and dropped the peer's
  inbound drive moments later. NativeReclaim also re-baselines after a
  homecoming warp and discards stale echo growth after two quiescent 500 ms
  samples.
- **Autostart seat guard.** The XDG autostart entry only launches on the
  physical `:0` seat (or a real Wayland session when `WAYLAND_DISPLAY` is
  present), preventing a competing UI/clipboard relay from starting on
  KasmVNC/Xvnc `:1` — the root cause of cross-device file paste landing on the
  wrong display. The session sidecar also publishes the Wayland flag so the
  headless service daemon keeps correct cursor-warp semantics on Wayland.

### Trackpad double-click, phantom drag/scrollbar clicks & X11 raw capture
- **X11 raw capture now subscribes to XIAllDevices and keeps only the slave
  copy.** Subscribing to `XIAllMasterDevices` alone delivered raw button
  presses but lost releases (and libinput tap-to-click releases) on X11
  Xorg. `CapturedState` therefore stranded `Left` after every local click/tap;
  the next handoff's `StateSync` re-pressed it on the peer at the entry pixel
  (right edge = browser scrollbar), causing phantom drag/selection, scrollbar
  jumps, and swallowing the first press of a double-click/double-tap.
  Filtering master duplicates (`deviceid != sourceid`) keeps exactly one
  press/release/motion per physical event and fixes both issues. Added a
  defensive X11 `XQueryPointer` check before `StateSync` to clear a stale
  `Left` if a release is ever lost, without clearing a genuinely held drag.
  On Windows, capture-backend teardown now emits explicit releases for every
  held key/button and clears captured state before rebuilding, so a helper or
  hook failure cannot strand a phantom hold into a later `StateSync`.
- **Repeated double-clicks no longer collapse on Linux receivers.** Touchpad
  tap-and-drag emits the release of tap N immediately followed by the press
  of tap N+1; the receiver's uinput mouse then delivers that release+press
  pair microseconds apart. libinput 1.25 (Ubuntu 24.04 and older) still
  applies its 25 ms button-debounce filter to virtual mice, merging the pair
  into one long press, so the first double-click could land while later ones
  disappeared. The Linux injector now spaces a same-button release→press
  pair by at least 50 ms (well under the 400 ms double-click window), so both
  clicks survive libinput on X11 and Wayland. Verified with a 10-pair
  zero-gap cross-device run: 10/10 GDK double-click events (0 triple).
- **Always-on compact input diagnostics + opt-in verbose trace.** Capture
  button transitions, route local/forward, wire send/recv button/key events
  and handoff `StateSync` pressed-control sets are logged on both machines.
  `THEKVM_TRACE_INPUT=1` adds raw X11/daemon per-event tracing;
  `docs/INPUT-DIAGNOSTICS.md` and `tools/collect-input-diagnostics.sh` bundle
  logs from both hosts for rapid triage.

### Windows↔Windows hardening (code-verified, hardware test still required)
- Secure-desktop takeover (lock/UAC) now wakes the hook thread on force-release
  so `RIDEV_NOLEGACY` and the guard shield are lifted immediately, and the
  capture helper exits so the controller notices `HelpersClosed`, drops cached
  exclusivity and re-arms cleanly. Capture-helper command fan-out prunes dead
  helper streams and bounds writes (1 s), so a dead Winlogon helper cannot
  block `SetExclusive(false)` to the live Default helper; a stalled helper now
  closes instead of forwarding with suppression silently off.
- Windows key mapping fixes: Pause and media VKs are decoded before colliding
  scan codes, keypad `*` no longer masquerades as PrintScreen, and NumLock is
  injected with its extended scan flag (`E0 45`).
- Edge-gated Windows service controller records physical key/button state
  before routing, keeps still-held controls across return-home, and no longer
  sends an initial `StateSync` before the first handoff.
- Fixed two Windows-target compile regressions caught by a cross-target
  `cargo check` (geometry sidecar's Linux-only Wayland probe and the missing
  `ConnectPolicy.sender_scales_speeds` initializer). Both `kvm-platform` and
  `kvm-daemon` now check for `x86_64-pc-windows-gnu`, including `--tests`.

### Packaging & Android UI
- Added Gentoo source ebuild (`packaging/gentoo/thekvm-0.9.99.ebuild`),
  wired the seat-guarded login autostart entry into Debian/Arch/RPM/Gentoo
  packaging and release tarballs, and documented X11/Wayland + x86_64/ARM64
  packaging coverage across Debian, Fedora/openSUSE, Arch and Gentoo.
- Android trackpad: larger pad area with compact header/hint, symmetrical
  equal-width 48dp controls, and a compact squircle-phone + rotation-arrow
  orientation illustration overlaid on the pad (non-interactive so touches
  fall through) that animates each Rotate press.

### Clipboard — recursive folder transfer (Linux↔Linux, text/file/folder)
- **Folders now copy across devices with their whole tree.** New links
  negotiate an additive `clipboard_tree` capability (`Hello`/`Accepted`) and
  carry safe relative paths + explicit directory markers in
  `ClipboardFileStart` (`relative_path`, `is_directory`); old peers ignore the
  extra fields and receive the legacy flat-basename transfer capped at 64
  entries. Empty folders, nested folders and nested files are preserved up to
  2048 entries under the configured byte limit (16 MiB default, 128 MiB wire
  ceiling); symlinks are never followed and traversal/unsafe names are
  sanitized on both ends. Text and single-file clipboard sync keep their
  existing wire path; the UI relay, daemon agent, offline queue and receive
  staging all understand tree entries and top-level clipboard paths.

### Tests
- `kvm-protocol` 63 passed; `kvm-daemon` 123 passed; `kvm-platform` 70 passed
  (7 ignored live; +Windows-only test compilation via cross-check);
  `kvm-ui` 23 passed. Added fine-speed migration/LWW and wire
  validation tests, merged-system-peer speed adoption, NativeReclaim quiescence,
  slider/autostart checks, and recursive folder tree staging/fingerprint/path
  sanitization tests.

## Unreleased — Android launch fix, Skia UI, priority/stability, Linux↔Linux + clipboard fixes

### Android
- **White-screen/splash hang fixed.** `Controller::emit()` in
  `kvm-android-jni` locked `text_result` twice in one snapshot expression;
  Rust's temporary lifetime rule kept the first `MutexGuard` alive, so the
  second `.lock()` hard-deadlocked on the Android main thread inside
  `Application.onCreate` and the splash never dismissed (ANR). The
  snapshot now locks once and fallback lock ordering is normalized.
- `Native.nativeInit` runs on a background thread with failure surfaced to
  the UI (`Engine unavailable: …`) instead of blocking startup; first-run
  background colour restored to `#0B0F14`; Android 12+ starting theme uses
  the dark splash background and MainActivity installs `Theme.TheKVM` and
  guarantees the Devices fragment is shown. Verified on an API 36 AVD
  (cold launch ~2.5 s to Devices, no ANR/crash, signed release APK).

### GUI / rendering
- **Skia rendering enabled.** Slint now builds with `renderer-skia` and
  explicitly selects the winit backend + Skia renderer; the CPU rasterizer
  is presented through softbuffer (no OpenGL/Mesa runtime needed). Slint's
  StyledText markdown gives underlined active endpoints. Binary adds
  ~20 MB private memory; first paint remains ~0.2 s warm / ~1 s cold.
- **Main Devices text +1 level**: device rows on the main Devices section
  raised from 16px to 17px.
- **Crisper cursor indicator**: shared `CursorDot` uses a 12px hollow grey
  ring (1.5px border) with a centred 5px inner dot when active; idle rows
  stay hollow grey, no green and no solid fill. Applied to Devices,
  Settings and grid tiles.
- **Active connection address underline**: connected device rows render
  their address via `StyledText` and underline the exact endpoint in use
  (exact address match, falling back to host; IPv4/IPv6/hostnames handled
  and markdown-escaped). Works for multi-address LAN/Tailscale rows and
  single-address connected rows; disconnected rows stay plain. Details
  card and Settings/allowed rows follow link transitions.

### Desktop priority, startup speed and stability
- **Linux**: system units run at max user-space nice `-20` (was `-15`)
  with existing max CPU/IO weight, OOM `-900`, ambient `CAP_SYS_NICE` and
  `SCHED_FIFO` capture; units no longer wait for `network-online.target`
  or deprecated `systemd-udev-settle.service`. Installers grant a
  `cap_sys_nice` file capability to `/usr/bin/kvm-ui` and
  `/usr/bin/kvm-daemon`, so the UI and user-session controllers also reach
  nice `-20` / RT capture outside systemd (capture fallback never lowers
  priority). The UI calls `raise_priority()` before any startup work.
- **Windows**: all binaries already raise `HIGH_PRIORITY_CLASS` + 1 ms
  timer at process start; UI now does too (verified High priority class).
  The service Tokio runtime is bounded to 4 workers / 32 blocking threads
  / 2 MiB stacks like the CLI; service failure recovery restarts after 1 s.
- **Fast first paint**: UI startup defers blocking work off the UI thread:
  ResumeControllers, Linux `xhost` grant, autostart read/write, local
  address enumeration, grid peer refresh (generation-guarded), window icon
  PNG decode, tray creation/readiness wait, and clipboard relay.

### Clipboard: all directions
- **Windows→Linux (and dialer-side) file copy fixed.** The UI-supervised
  `kvm-daemon connect` child suppressed its own outbound files because a
  single-sender election assumed the UI relay was the only file sender;
  UI-relay offers only reach the `serve` process (inbound associations),
  and `connect_topology` never subscribed to them. The child now emits
  `ClipboardChanged::Files` on the outbound episode; inbound files remain
  single-applier in the UI relay, preserving echo/selection-owner safety.
- **Linux↔Linux**: fixed native-input reclaim being dead while UI present
  by separating own-injector echo census (ungrabbed, feeds
  `NativeReclaim`) from grab-gated divert census (X11 + evdev);
  enforced receiver lock-screen opt-in in every input path with a cached
  250 ms watcher (lifts held input on lock, defers/replays entry warp);
  propagated negotiated `lock_screen_enabled`; config migration no longer
  overwrites an explicit `allow_lock_screen_control: false`; XDND requests
  `x-special/gnome-copied-files` fallback and seeds readable session
  XAUTHORITY; X11 file selection handles `TIMESTAMP`, obsolete
  `property=0`, ownership handshake, and prompt superseded-owner exit;
  legacy capture stream handles file clipboard frames.

### Tests
- `kvm-core` 94, `kvm-daemon` 136, `kvm-platform` 66 (+3 ignored live),
  `kvm-protocol` 62, `kvm-ui` 23; LVGL ctest 6/6; Android release lint 0
  errors and emulator cold-launch verified.

## Unreleased — smooth motion restored + multi-address display

### Smooth motion (Deskflow/MWB feel)
- **Periodic remote-cursor freezes fixed on Linux receivers.** The
  pre-login/session supervisor probed lock state every 2 s inline on a
  Tokio worker: `loginctl list-sessions` plus `loginctl show-session`
  for *every* session (a Mint host with 132 leaked `closing` sessions
  spent ~1.3 s in subprocesses), plus locker commands and X11 queries —
  ~1.5 s blocked every 3.5 s. The receiver input loop logged thousands
  of `receiver input loop stalled` warnings (stalled_ms 1.3–1.9 s) and
  remote injection visibly stuttered in the same cadence. Session
  probing now parses the STATE column from one `list-sessions` call,
  inspects only `active` sessions, checks each locker command once, and
  is cached for 500 ms; the supervisor skips the probe when the desktop
  app is present (or pre-login control is unconfigured) and runs it on
  a blocking worker, as do the admission gates.
- **Windows capture-helper cursor relay is opt-in.** The helper used to
  call `GetCursorPos`, serialize a `CursorPos` frame and take the pipe
  lock for *every* captured event even though only the Session-0
  service controller consumes it (the normal UI-child reader parsed and
  discarded it) — doubling IPC frames on every Windows→peer motion
  event. The service controller now enables the relay with an
  `EnableCursorPos` control frame; the helper emits it only when opted
  in, only while not driving, and at most ~30 Hz. The normal desktop
  capture path pays nothing, restoring the per-event fast path of the
  smoothness round.

### Multi-address display
- **One device, several networks, one row.** Discovery now dedupes
  replies by `(fingerprint, source IP)` instead of fingerprint alone,
  so a computer reachable on LAN and Tailscale returns both addresses.
  A new `local_ipv4_addresses()` helper lists this machine's real
  interface addresses (skipping loopback/link-local and virtual/overlay
  adapters: docker/veth/bridges, VMnet/vEthernet/WSL, ZeroTier,
  WireGuard, tun/tap).
- Addresses for one device are deduped by host, ordered LAN (RFC1918)
  first, Tailscale/CGNAT (`100.64.0.0/10`) next, and joined with
  `" | "` — applied to This computer, the Connect roster, Connected
  Computers, Settings allowed connections, details cards, Android
  controller rows and LAN discovery labels. Discovery results are
  grouped by fingerprint into one row, and the live session address
  joins the same list when it came up on another network.
- LVGL mock (design C) carries the same dual-address labels for parity.

## Unreleased — cross-device file sharing + login-handoff link drop

### Clipboard / file sharing
- The 2 MiB clipboard default (and the Slint Settings field's `"2"`
  initial value) silently refused *every* file copy-paste and
  drag-and-drop over two megabytes — the main reason "file sharing does
  not work". Default is now 16 MiB, the hard ceiling 128 MiB, and schema
  revision 3 migrates any stored 2 (the old default, never a deliberate
  choice) to the new default. The UI relay's pre-Status placeholder also
  stops at 16 MiB instead of 2 MiB.
- A configured cap above ~18 MiB still failed with "clipboard offer is
  malformed": the daemon's control-chunk assembler rejected offers with
  more than 512 × 48 KiB chunks (≈24 MiB of base64). The limit now
  covers the 128 MiB wire ceiling.
- Wire validator ceiling follows the config ceiling (128 MiB), so a
  transfer the sender is allowed to make is never rejected on arrival.

### Login handoff no longer drops the live link
- The pre-login auto-connect child's supervisor decided "the desktop app
  adopted the link" whenever the lease *id* changed on the same epoch.
  The child's own reconnect (lease ping failure, slow evdev present) also
  changes that id, so logging in while the pre-login child was alive
  killed the only live link and hung it up on both sides — cross-device
  input then simply did nothing. Adoption now requires a lease
  registered by a *different* PID (Unix `SO_PEERCRED`), so only the
  desktop app's real dial-back hands the link over.

### Input
- Reverted the round-14 "count own-injector arrivals even while
  ungrabbed" change in the X11 and evdev capture backends. The
  homecoming warp and injector-start frames were counted as
  `INBOUND_DIVERTED`, so the divert-burst auto-yield fired within a
  second of a crossing and bounced control back home (crossing appeared
  not to work). The signal is again only counted while a local drive
  grab is held. The lock-screen evdev fallback and Linux native probe
  are unaffected (they have their own paths).

## Unreleased — reliability / scalability / packaging round

Theme: nine deep-research subagents traced every connection type
(Windows↔Windows, Windows↔Linux, Linux↔Linux X11, Wayland, Android,
transport/mesh, resource use, packaging). This round lands the
correctness fixes that are headless-verifiable; items that need
specific hardware (Wayland portal session seeding, X11 grab behaviour
on a given Xorg, scroll calibration per compositor) are documented in
`docs/RELIABILITY-SCALABILITY-PACKAGING.md` with the exact on-device
checks, instead of being guessed at.

### Reliability under load
- Episode-stream writes are frame-atomic under deadline
  (`write_frame_bounded`): a timed-out slice has accepted zero bytes
  and is retried; a partial frame past the deadline errors the episode
  (StateSync reconciles on the next one) instead of desyncing the
  length-prefixed stream. Presses retry up to 3×500ms and releases 2×1s
  before counting a stall — a stalled send delays a click, it no
  longer deletes it mid-frame. Pings and ReleaseAll-before-park use
  the same bounded path; a poisoned parked stream is finished, never
  reused.
- Capture-thread overflow travel (banked wheel/motion) flushes before
  priority key/button/pinch sends instead of being overtaken (the old
  flush branch was unreachable dead code).
- Receiver episode loop is biased toward the authenticated stream, so
  queued clicks are no longer starved by motion floods.
- Unknown HID usages at either injector are logged and dropped instead
  of tearing down the whole session.
- `connect()` reconnect uses exponential backoff (1s→30s ±20% jitter,
  reset on success) instead of a fixed 1s loop with a full heal
  (status probes + discovery sweep + DNS) per retry.
- Windows receiver drains banked wheel debt on `release_all` (it was
  cleared twice and discarded — stall-merged flicks scrolled short);
  Linux receiver flushes sub-detent hi-res remainders and zeroes its
  banks so a tail cannot detonate into the next session's scroll.

### Cross-lane ordering (double-click position correctness)
- Sender: queued motion/wheel is drained and handled before priority
  key/button events, so shared sequence allocation matches physical
  order (a click no longer takes a lower sequence than the motion
  that preceded it).
- Receiver: a stream ordering barrier — once a non-motion stream
  packet is processed, motion/wheel with sequence ≤ barrier arriving
  on UDP/lane/datagram lanes is dropped as stale instead of moving
  the cursor after the click.

### Input fidelity (all connection types)
- X11 horizontal scroll sign corrected to the repo-wide right-positive
  convention (buttons 6/7 and valuators); a Mint-X11 sender no longer
  pans the opposite direction from evdev/Wayland/Windows senders.
- Linux receiver de-duplicates button presses/releases against held
  state (a lost release can no longer manufacture a phantom click).
- X11 raw motion arriving in the same report as scroll is preserved
  (pending-motion queue) instead of being discarded.
- Evdev press de-duplication is per-device (a stale hold on one
  device can no longer eat another device's click), and button events
  decoded in a report emit AFTER that report's motion/wheel at SYN,
  so clicks land at the moved-to position.
- XI grab sweep now enumerates the server's real master devices
  (instead of assuming ids 2/3) and retries with a cooked-only mask
  when a strict server refuses RAW classes inside an active grab.
- ISO "<>|" key (scan 0x56 / VK_OEM_102 → HID 0x64) now crosses
  Windows→Linux like every other key.

### Wayland
- Portal consent timeout raised 10s→60s with detach-instead-of-join
  (the old code joined a worker blocked on the human's dialog click —
  startup could hang forever behind it).
- Worker select is biased (commands win over event floods); release
  errors degrade instead of killing the worker.
- Held keys/buttons are tracked: repeats are synthesized (500ms/33ms)
  for the edge-only libei stream, and synthetic releases flush before
  any portal release and at worker exit (no more stuck keys on the
  peer after lock/home-return).
- The portal is released only on NoTarget/Locked clamps — never during
  push-budget accumulation, which previously deactivated capture after
  the first excess pixel and reset the cursor inside the barrier.
- Greeter classification: the `/run/user` fallback now runs only when
  logind didn't answer, and skips uid<1000 / greeter accounts (a GDM
  Wayland greeter's own runtime dir previously read as a logged-in
  human and dead-ended pre-login control).
- Backend selection: no more silent Xwayland XInput2 fallback on
  Wayland sessions (it cannot see native Wayland input); portal is
  attempted only on real Wayland sessions (plus the explicit override).
- Wayland scroll test corrected to the true libei sign (discrete
  positive = down) and continuous-axis scaling/banking pinned by test.

### Receiver arbitration & transport
- The single-driver permit is now enforced on every injecting lane
  (episode stream Input, StateSync, TextInput, motion lane), not just
  PointerHandoff/datagram/UDP: a second controller's frames are
  dropped and counted busy instead of interleaving into the injector.
  First frame claims lazily — the adoption point for fixed-peer drivers
  and Android clients (which also now raise the live-drive signal).
- Motion lane contract enforced: key/button/pinch frames on the lane
  are dropped loudly instead of injecting unordered.
- UDP motion sender is per-session (stored in the episode, armed at
  open/pre-warm) instead of a process-global slot: a parked session
  resumed after another peer was armed no longer sends its motion
  encrypted for the wrong peer.
- UDP sequence state resets when a peer's episode re-registers its
  sink: a restarted sender child (same derived key, sequence near
  zero) no longer black-holes forever against the old high-water mark.
- Mesh arrangement validation: 2..=15 screens, this machine present
  exactly once, unique names/cells/fingerprints — a self-less or
  duplicate mesh can no longer wipe a working layout.

### Multi-node (>2 machines)
- Inbound session lists are sorted deterministically, so UI dial-back
  no longer flips between peers when several machines are linked.
- Layout wrap-around never targets the screen itself (diagonal/L
  layouts clamp cleanly), and the Double-mode lone-pair fallback
  respects the horizontal-edges toggle.

### Android
- Daemon kind-gating: an Android Hello no longer fabricates a dialable
  daemon address, writes a 1920×1080 layout screen, or overwrites the
  auto-connect address; `kind` is carried on ActiveSession/
  RecentInbound and the desktop UI never dials back or arranges a
  phone. Peer-book kind upgrades Desktop→Android (never downgrades).
- JNI engine: background auto-connects no longer steal the active
  target mid-drag; keep-alive pings every session (background sessions
  no longer lease-expire after 45s); the input pump coalesces motion/
  wheel bursts; duplicate-down touch resets release a latched drag
  instead of stranding the button; Stop is per-peer (with a connect
  generation so in-flight dials can't resurrect); fallbacks follow
  connection order.
- Legacy Slint Android engine compiles again against current wire
  structs (overshoot_entry, MeshScreen.address, mesh edge flags).

### Discovery correctness (UI)
- Nearby devices now disappear when a peer stops answering: periodic
  auto-scans publish empty results (previously discarded), tap-to-connect
  probes liveness before dialling, and stale progressive-reveal steps
  can no longer resurrect dead rows.
- The offline banner's Start-service button is vertically centred with
  the banner text (layout alignment fix).

### Packaging & distribution
- ARM64 release artifacts: Linux ARM64 (.deb + tarball) and Windows
  ARM64 (setup + zip) built in CI on native ARM runners; ARM64 CI jobs
  (Linux workspace check, Windows platform check) run on every push.
- One-paste Linux installer detects architecture and package manager
  (.deb on Debian family, tarball elsewhere), verifies SHA-256 against
  the release `SHA256SUMS.txt`, and pins `--version` for source builds.
- Windows one-paste installer (`install-one-liner.ps1`) detects x64 vs
  ARM64, verifies checksums, and runs setup silently.
- `LICENSE` (GPL-3.0) added and wired into the Inno wizard, the .deb,
  the RPM spec (`thekvm.spec`) and Arch `PKGBUILD` (both new).
- .deb builder takes version/arch from the environment (no more sed
  mutation), ships the product icon + desktop entry, and its postinst
  no longer fails when systemd is not PID 1.
- `install.sh` gains Gentoo (emerge) and Void (xbps) dependency
  branches, installs the hicolor icon, and degrades gracefully without
  systemd instead of aborting.
- Inno wizard: architecture-parameterized builds, dark-grey custom
  options page, version synced with Cargo.toml; both Windows exes now
  carry the product icon; manual-zip installer defaults to both-ways
  mode and opens the UDP motion port (42112), matching the wizard path.
- Release workflow publishes `SHA256SUMS.txt`, ships the extra Windows
  scripts and Linux docs/icon in the portable archives.

## 0.9.99 — spatial / scroll / multi-monitor round

See `docs/SPATIAL-SCROLL-MULTIMON.md`: 2-D spatial mode with axis
toggles and wrap-around, scroll-pipeline overhaul (magnitude-aware
Windows dedup, stall-debt banking, X11 Core-grab valuators, evdev span
normalization), multi-monitor detection phase 1, logs/guide polish.
