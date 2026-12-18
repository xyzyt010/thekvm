# Round 18 (2026-12-18) — Android launch, Skia UI, priority/stability, Linux↔Linux + clipboard fixes

Request: fix the Android APK stuck on the white splash logo; make the
desktop app launch with very high priority and as fast as possible on
Windows and Linux and stay stable under heavy CPU/memory load; make
Linux↔Linux connections complete (controls, lock-screen control, file
copy sync); underline/highlight the exact connected IP address per device
in the GUI; use Skia for high-quality text; increase main Devices text by
one smallest level; make the active-cursor bullseye slightly bigger and
higher quality; fix Windows→Linux file copy/paste so all directions work.

## Android release APK

- **Root cause of the white-screen hang:** `Controller::emit()` in
  `kvm-android-jni/src/lib.rs` built its snapshot with
  `text_result_seq: self.text_result.lock().unwrap().0, text_ok: self.text_result.lock().unwrap().1`.
  The first `MutexGuard` temporary lives to the end of the `let`, so the
  second `.lock()` on the same non-reentrant mutex self-deadlocked on the
  Android main thread inside `Application.onCreate` → `nativeInit` →
  `controller.start()` → `emit()`. `MainActivity` never started and
  Android 12+ never dismissed the splash (ANR reproduced on an API 36
  x86_64 AVD; main thread futex stack inside `nativeInit`).
- Fixes: lock `text_result` once into locals; normalize fallback lock order
  (`sessions` → `session_order`) to remove a latent ABBA deadlock; update
  `Hello` struct fields for the current protocol; run `Native.nativeInit`
  on a background thread with `Throwable` caught and surfaced via
  `NativeBridge.setStatus`; restore dark `bg` `#0B0F14`; add
  `Theme.TheKVM.Starting` with Android 12+ dark splash attributes
  (`values-v31/themes.xml`); `MainActivity` applies `Theme.TheKVM` before
  `super.onCreate` and guarantees the Devices fragment is installed.
- Verification: `dist/build-android-app.ps1 -Release` succeeded (arm64-v8a
  and x86_64 JNI libs rebuilt); `lintRelease` 0 errors; APK signature v2
  verified; emulator cold launch reached `MainActivity` in ~2.5 s with
  Devices UI visible and no ANR/crash.

## Desktop GUI (Skia + typography + indicators)

- **Skia rendering:** `kvm-ui/Cargo.toml` uses `renderer-skia` (Slint
  1.17.1). `main()` pins `BackendSelector::new().backend_name("winit").renderer_name("skia").select()`
  before creating `AppWindow`, so env overrides cannot fall back to
  software; Skia's CPU rasterizer is presented via softbuffer (no
  OpenGL/Mesa runtime requirement). Verified on Windows: log line
  `renderer: winit backend with Skia CPU renderer selected`.
- **Main Devices text +1 level:** 16px → 17px for This computer and
  connected/allowed device row text/addresses (other screens unchanged).
- **Cursor indicator:** shared `CursorDot` component: 12px hollow grey ring
  (1.5px border) with a 5px centred inner dot only when active; no green,
  no filled outer circle. Used in Devices rows, Settings rows, grid tiles.
- **Active IP underline/highlight:** `ACTIVE_SESSION_ADDRS` tracks the
  live session address per fingerprint from status polls; connected device
  rows (Devices, Connected Computers, Settings, details) render
  `StyledText` with the in-use endpoint underlined (`<u>`; exact address
  match then host fallback; markdown-escaped, IPv4/IPv6/hostname aware).
  Multi-address LAN/Tailscale rows underline only the active endpoint;
  connected single-address rows also underline their live endpoint;
  disconnected rows remain plain. New UI tests cover host parsing,
  escaping, matching, and session address tracking (23 UI tests pass).

## Desktop priority, startup speed, stability

- **Linux:** `thekvmd.service` / `thekvm-agent.service` now Nice=-20
  (was -15) keeping OOMScoreAdjust=-900, CPU/IOWeight=10000,
  AmbientCapabilities=CAP_SYS_NICE, LimitRTPRIO=1; dropped
  `network-online.target` / deprecated `systemd-udev-settle.service`
  ordering and wait (starts immediately at boot; uinput is loaded by
  modules-load and sockets bind wildcard). `install.sh` and `.deb`
  postinst apply `setcap cap_sys_nice+ep` to `/usr/bin/kvm-ui` and
  `/usr/bin/kvm-daemon`; `.deb` depends on `libcap2-bin`. The shared
  `process::raise_priority()` uses nice -20 and capture-thread fallback no
  longer lowers priority. `kvm-ui` calls `raise_priority()` as the first
  statement of `main()`.
- **Windows:** daemon/helpers already call `raise_priority()`
  (`HIGH_PRIORITY_CLASS` + `timeBeginPeriod(1)`); UI now does too and was
  verified at High priority class (128). Windows service runtime is bounded
  to 4 workers, 32 blocking threads, 2 MiB stacks; service failure recovery
  restarts in 1 s (install-service.ps1 and Inno setup).
- **Fast first paint:** blocking startup work moved off the UI thread:
  ResumeControllers, Linux xhost grant, autostart init/query, local address
  enumeration, grid peer refresh (generation-guarded), window icon decode,
  tray creation/readiness wait, clipboard relay.
- **Daemon runtime:** both CLI and Windows service use bounded 4-worker /
  32-blocking-thread / 2 MiB-stack Tokio runtimes.

## Clipboard: all directions

- **Windows→Linux (and any dialer-side) files fixed:** the UI-supervised
  `kvm-daemon connect` child suppressed `ClipboardChanged::Files` assuming
  the UI relay was the only file sender. UI relay offers reach only the
  `serve` process, whose `handle_connection` subscribes them for inbound
  associations; `connect_topology` (outbound) never subscribed and the
  child's agent stayed silent for files, so dialer-side file copies vanished
  while text/images worked. Removed the outbound files suppression in
  `start_clipboard_agent`; inbound files remain single-applier in the UI
  relay (no second selection owner/echo).
- **Linux↔Linux native reclaim restored:** split own-injector census into
  `OwnEventCensus::Diverted` (grabbed; auto-yield) and `Echo` (ungrabbed;
  native reclaim), with Linux `inbound_echo_count()` summing X11 + evdev
  echo counters; all `NativeReclaim` sites use the echo count. Previously
  the counter only moved while a local grab was held, so on a normal
  UI-present Mint desktop local input could never reclaim from a peer.
- **Linux receiver lock-screen enforcement:** new pure gate
  `receiver_input_allowed()` + `ReceiverLockGate` + cached 250 ms
  `ReceiverLockWatcher`; gate is applied to StateSync, stream Input/TextInput,
  PointerHandoff entry warp (deferred and replayed on unlock), UDP motion,
  and motion-lane input; blocked state releases held input/native pinch
  once and skips injection; negotiated `lock_screen_enabled` is carried into
  `SessionCapabilities`/`TopologySession` with a warning when requested
  control is denied.
- **Config migration:** an explicit stored `allow_lock_screen_control:
  false` is no longer overwritten to true when `auto_connect_enabled` is
  absent; absent keys still default on via serde.
- **XDND:** driver requests `text/uri-list` then falls back to
  `x-special/gnome-copied-files`; XAUTHORITY seeding now checks readability
  and runs before XDND spawn.
- **X11 file clipboard:** handles `TIMESTAMP` (advertised only when
  captured, returned as INTEGER/32), obsolete `property=0` fallback to
  target, X selection ownership handshake before returning, real server
  timestamp captured via PropertyNotify, and 250 ms fd polling so
  superseded owners exit promptly.
- **Legacy capture stream:** added file clipboard frame handling.

## Tests

- `cargo test -p kvm-core`: 94 passed
- `cargo test -p kvm-daemon`: 136 passed
- `cargo test -p kvm-platform`: 66 passed, 3 ignored live
- `cargo test -p kvm-protocol`: 62 passed
- `cargo test -p kvm-ui`: 23 passed
- Linux cross-check (`cargo check --tests --target x86_64-unknown-linux-gnu`
  for kvm-platform/kvm-daemon) succeeded; Android release lint 0 errors.
- LVGL ctest: 6/6 (unchanged).

Live verification:
- Windows service `TheKVM` Running/Automatic; UI running at High priority
  with `renderer: winit backend with Skia CPU renderer selected`,
  `WM_SETICON` applied; screenshot `dist/_win-ui-round18.png` shows Skia
  text, 17px Devices rows, larger bullseye, and underlined active address.
- Mint service active; daemon nice -20 / oom_score_adj -900; UI nice -20
  with effective CAP_SYS_NICE; `getcap` shows `cap_sys_nice=ep` on both
  binaries; UI log shows Skia selected, `_NET_WM_ICON` set, xhost grant ok;
  zero `receiver input loop stalled` warnings; screenshot
  `dist/_mint-ui-round18.png` shows `This computer – … – 192.168.1.12:42110
  | 100.90.53.28:42110` and underlined `192.168.1.8:42110` on the connected
  peer row.
- Mint link log shows live native reclaim working:
  `native input reclaim: ending peer inbound drive (link kept)` and
  `native reclaim: daemon ended the peer inbound session`; episode caps
  log includes `peer_lock_screen=true`.
- Windows→Linux file copy: copying a test file on Windows was captured by
  the supervised child and persisted to `clipboard-queue.json`, confirming
  the outbound file leg now emits (previous builds dropped it).

## Deploys and assets

- Windows binaries (SHA-256):
  - `kvm-daemon.exe` `6a90e1a96a961b9afc01f432021f45441d27b73ffcd53365575399976f2bc7c6`
  - `kvm-ui.exe` `ff2f14e127946ae4c975fa73d8839fbf1b71746609075bfc6a6cc028ee5965a4`
  - deployed to `C:\Program Files\TheKVM`; service failure actions set to
    restart 1s/1s/5s.
- Mint binaries (SHA-256):
  - `/usr/bin/kvm-daemon` `6d87da5b939245cdb9ad9a0efd2473ce7a74d51d597e7504446a622f491e8277`
  - `/usr/bin/kvm-ui` `fcdcf9278cc537261d803a8b7d28e6ee33e29183f45a855727fe156f4b3dbdec`
- Assets:
  - `TheKVM-Windows-x86_64.zip` `4d946679bbd65cba406f0bd1c59ef372f2e13697b118d6486565e26ec97ed42b` (19,122,626 bytes)
  - `thekvm-0.9.99-setup.exe` `a9eba0afec9df8a03c2bada6215c1298508515eafbc338064ccfca4f4061ebb6` (13,532,571 bytes)
  - `TheKVM-Linux-x86_64.tar.gz` `f218a7bfdbcec1aa29e6aa30c8898295ec71334b406809f235fa095c12051206` (23,093,494 bytes)
  - `thekvm_0.9.99_amd64.deb` `902a12d1f00b8f1f634aa7bd97745be9d944c7bc20d2154837c0f581a15754a2` (17,514,074 bytes)
  - `TheKVM-Android-Material3.apk` `9b09ed42ba74829de90ea47c498bcde77b9df092dc83690303be68b7179262ce` (7,064,173 bytes)
