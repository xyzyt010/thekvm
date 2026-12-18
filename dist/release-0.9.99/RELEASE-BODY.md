# TheKVM v0.9.99 — Final

One shared-cursor KVM for Windows, Linux Mint and an Android controller. Five assets: Windows zip and setup installer, Linux tarball and `.deb`, and the Android controller `.apk`.

## December 18, 2026 update — Android launch fix, Skia UI, priority/stability, Linux↔Linux + clipboard fixes (current assets below)

- **Android white-screen/splash hang fixed.** `Controller::emit()` in the JNI engine locked `text_result` twice in one snapshot expression; Rust kept the first `MutexGuard` temporary alive so the second `.lock()` self-deadlocked on the Android main thread inside `Application.onCreate` → `Native.nativeInit` → controller start. The splash never dismissed (ANR). The snapshot now locks once, fallback lock order is normalized, `Native.nativeInit` runs on a background thread with failures surfaced in the UI, the dark background/splash theme is restored, and `MainActivity` installs `Theme.TheKVM` and guarantees the Devices fragment appears. Verified on an API 36 AVD: cold launch reaches Devices in ~2.5 s, no ANR/crash, lint 0 errors, signed release APK.
- **Skia rendering + typography + indicators.** Slint now builds with `renderer-skia` and explicitly pins winit + Skia (CPU rasterizer via softbuffer; no OpenGL/Mesa runtime). High-quality anti-aliased text; main Devices rows raised from 16px to 17px; shared 12px hollow ring / 5px inner-dot cursor indicator (no green, no solid fill) in Devices, Settings and grid tiles.
- **Active connected IP underlined per device.** Connected rows render their address with `StyledText` markup and underline the exact address in use (exact match then host fallback; IPv4/IPv6/hostname safe; markdown escaped). Multi-address LAN/Tailscale rows underline only the live endpoint; connected single-address rows also underline their endpoint; disconnected rows stay plain. Applies to Devices, Connected Computers, Settings and details rows.
- **Priority, fast startup and load stability.** Windows daemon/helpers/UI run at `HIGH_PRIORITY_CLASS` (verified High) with 1 ms timer; Windows service runtime bounded to 4 workers / 32 blocking threads / 2 MiB stacks and recovery restarts after 1 s. Linux units run at maximum nice `-20` with OOM `-900`, max CPU/IO weights, ambient `CAP_SYS_NICE` and RT capture, and no longer wait for `network-online`/`systemd-udev-settle`; installers grant `cap_sys_nice` to `/usr/bin/kvm-ui` and `/usr/bin/kvm-daemon` so UI and user-session controllers also get nice `-20`/RT. UI startup raises priority first and defers blocking work off first paint (tray, xhost, autostart, local address, grid roster, controller resume, icon decode, clipboard relay).
- **File clipboard fixed in every direction.** Windows→Linux (and any dialer-side) files vanished because the UI-supervised `connect` child suppressed its own outbound file leg while UI-relay offers reach only `serve` inbound associations. The child now sends outbound files; inbound files stay single-applier via the UI relay (no echo/second selection owner). Linux↔Linux also gets: restored native-input reclaim (separate ungrabbed own-injector echo census feeding `NativeReclaim`, X11 + evdev), receiver-side lock-screen opt-in enforcement with cached watcher and negotiated capability propagation, config migration preserving explicit lock-screen `false`, XDND GNOME target fallback + readable session XAUTHORITY + pre-spawn seed, X11 file-clipboard `TIMESTAMP`/`property=0`/ownership handshake/prompt supersede exit, and legacy capture file-frame handling.
- **Tests:** core 94, daemon 136, platform 66 (+3 ignored live), protocol 62, UI 23; LVGL ctest 6/6; Android release lint 0 errors + emulator launch verified.

## December 18, 2026 update — smooth motion + multi-address display

- **Smooth Deskflow/MWB motion restored — periodic 1.5 s freezes fixed.** Live Mint logs showed thousands of `receiver input loop stalled; injected input was delayed` warnings (`stalled_ms` 1320–1870 ms) repeating every ~3.5 s during remote input. Root cause: the Linux pre-login/session supervisor woke every 2 s and ran blocking lock/session probes inline on a Tokio worker — `loginctl list-sessions` followed by `loginctl show-session` for *every* session (152 leaked `closing` sessions on the Mint host = ~1.5 s of subprocesses), plus locker commands and X11 screensaver queries. The probe now parses the STATE column from ONE `list-sessions` call, inspects only `active` sessions, spawns each locker query once, caches the combined result for 500 ms, is skipped while the app is present or pre-login is unconfigured, and runs on a blocking worker at every gate. Verified live: probe 0.04 s + 0.05 s; **zero** stall warnings since deploy; an active session applied 140 motion frames over 9 s with no stall line.
- **Windows capture-helper per-event CursorPos relay is now opt-in.** Only the Session-0 service controller needs visible-cursor truth; the normal UI-child capture backend (which parsed and discarded the frames) no longer triggers `GetCursorPos` + JSON + an extra IPC frame + pipe lock on every motion event. The helper emits CursorPos only when enabled with the new `EnableCursorPos` control frame, only while not driving, and at most ~30 Hz.
- **One device, multiple addresses joined with `" | "`.** Discovery now dedupes replies by `(fingerprint, source IP)` instead of fingerprint alone, so a computer reachable on LAN and Tailscale yields both addresses. The UI groups replies by fingerprint into one device row and merges the book/session/dialed/live addresses (LAN private first, then Tailscale/CGNAT, deduped by host) joined with `" | "` — applied to This computer, the Connect roster, Connected Computers, Settings allowed connections, details cards, Android controller rows and LAN discovery labels. "This computer" lists its LAN and Tailscale addresses (e.g. Mint `192.168.1.12:42110 | 100.90.53.28:42110`); the invite/QR keeps the default-route LAN address as primary. Virtual interfaces (docker/veth/bridge/VMnet/vEthernet/WSL/tun/tap/ZeroTier/WireGuard) are filtered from local addresses. LVGL mock carries the same dual-address labels.
- **Includes rounds 14–16 since the previously published assets:** cross-device file sharing (clipboard default 16 MiB, ceiling 128 MiB, chunk/wire caps follow it, Windows-safe staging names), login-handoff link drop fix (adoption requires a different owning PID), divert-echo revert, per-display UI single-instance lock, Linux edge/lock-screen input fixes (X11 grab refusal falls back to evdev EVIOCGRAB, receiver truth veto skipped on Linux absolute placement, out-of-order incremental UDP motion accepted), stale-layout topology adoption, lock/login-screen control defaulting ON (config v2 migration), configured listen-port address healing, and LVGL parity updates.
- **Tests:** core 93, daemon 134, platform 63 (+3 ignored live), protocol 62, UI 19; LVGL ctest 6/6.

## December 17, 2026 update

- **Canonical window and tray icons on both Windows and Linux/X11**. Two separate problems were found and fixed with live evidence:
  - The Linux tray icon was still the old keyboard-and-mouse mark because the Mint build tree carried a pre-restore `packaging/windows/assets/tray-256.png` (only `packaging/linux/thekvm.png` had been refreshed); the embedded file is now the canonical purple-arrow artwork and the Mint tree is synced from the repository before builds. In addition, `tray-icon`'s Linux backend publishes its icon as a fixed-path temp PNG (`$XDG_RUNTIME_DIR/tao/tray-icon-1.png`) on every launch, so panels that cache icons by name (Xfce status-notifier) kept showing first-seen artwork; each UI process now gets its own `$XDG_RUNTIME_DIR/thekvm-tray-<pid>/` directory so the icon name is unique per launch. Verified live: the tray PNG is 256×256 with 4369 purple / 672 teal / 59863 background pixels.
  - The native window icon is now installed directly on the platform window from the canonical embedded logo (128×128 box-downscaled): `_NET_WM_ICON` on X11 (found via `_NET_CLIENT_LIST` + `_NET_WM_NAME`/`_NET_WM_PID`, re-asserted if cleared) and `WM_SETICON` (ICON_SMALL 32 px + ICON_BIG 128 px) on Windows. Slint's `Window.icon` route was unusable here: its winit adapter skips the update for images without a cache key and then winit clears the window/taskbar icons to the generic placeholder. Verified live: Mint `_NET_WM_ICON` = 128×128 with 740 purple / 14357 background pixels; Windows title bar shows the purple arrow.
- **Service auto-start**: on Windows, when the packaged `TheKVM` service is installed but not answering, the app now fires a prompt-free `sc.exe config TheKVM start= auto` + `sc.exe start TheKVM` attempt (poll adopts the service within seconds); the offline banner's Start service button remains the one-click UAC recovery path (enable → start → wait for RUNNING → verify control endpoint → restart if wedged).
- **Truthful stall logs**: the receiver's hot-path stall detector warned whenever a loop iteration took over 100 ms, but the loop owns a 250 ms drag-bridge timer — so every idle tick logged "receiver input loop stalled; injected input was delayed" four times a second, for the whole session, on *both* machines. The threshold now sits above the timer period (700 ms), so only genuine injector/clipboard stalls are recorded. Verified: an active link now logs zero of them while idle.
- **Watchdog gating**: the local-input suppression watchdog only acts on a stale heartbeat while a task actually holds suppression. Previously an idle daemon "recovered" from a wedge every 30 s, forcing a release of local input on a healthy desktop.
- **Speed sliders neutral by default**: per-peer pointer/scroll speeds left at the round-12 probe values (7 / 6) on both machines' peer books were reset to 5 / 5 (native 1.0x) through the live `SetPeerSpeeds` control request, which also re-proved last-writer-wins (a stale revision was rejected).
- **Devices / Connect junctions**: name–IP separators in the production Devices and Connect rosters use the centred en dash `–` (Android connected rows and LAN discovery labels too).
- **LVGL (design C) parity pass**: real system fonts now load through TinyTTF at the requested px/weights (the `lv_fs` loader had no registered driver, so every font silently fell back to Montserrat); keyboard-style dropdown chevron from the symbol font; stray textarea scrollbar removed; devices note and card heights fixed so nothing clips; role dropdown widened with vertically centred rows; screen-arrangement wrap note shows both lines; mock peers carry the `:42110` port and the Connect dropdown uses the production discovery label (`name | both ways – ip:port`); en-dash labels throughout.
- **Tests**: daemon 133, platform 63 (+3 ignored live), protocol 60, UI 17; LVGL screenshot suite 6/6 on the fresh build.

## December 10, 2026 update

- **Precise Deskflow-style motion**: sender sampling now uses the OS-accelerated hook point in the daemon's logical pixel space (the physical/logical DPI mix previously added a constant drift that fired instant returns). Centre-park sampling with pre-warp discard and bogus-zone guard; receiver places the tracked cursor absolutely, so acceleration never desyncs visible and routed cursors.
- **Elevated foregrounds no longer blind crossings**: Windows sender capture runs in a SYSTEM helper, so edge crossings work while an elevated terminal (or any high-integrity window) is focused — no need to foreground TheKVM. `THEKVM_SYSTEM_CAPTURE=0` restores in-process capture.
- **Startup & lock screen**: the pre-login service controller yields within a second of login (even before the UI lease lands) instead of holding the machine until the peer disconnects. Native input reclaims the machine from a peer drive at the desktop and at the lock screen (soft session end, link kept) — BothWays no longer ignores the native user.
- **Cursor rest**: the sender's parked centre cursor is hidden while driving (Deskflow parity); on return it rests at its landing edge — never adopted centre. Peer entry still lands at the respective edge.
- **GUI**: one cursor light everywhere (green on the computer holding the cursor, static grey elsewhere); true light theme (grey-white, black text, green highlights) and `#1c1c1c` dark theme.

## December 11, 2026 update — fresh-Mint installs, top priority, load smoothness

- **Fresh Linux installs actually work**: the `.deb` now seeds the machine config (bidirectional + pre-login/lock-screen opt-ins) on first install like the tarball installer always did, and both installers enroll every human user (uid >= 1000) in the `thekvm`/`input` groups instead of only `$SUDO_USER` — installs via `sudo -i`/root shells no longer produce a UI that can never reach the daemon. `.deb` version string corrected to 0.9.99.
- **Highest scheduling priority**: system services run at nice -15 with OOM score -900, maximum CPU/IO weight (10000), and CAP_SYS_NICE so the Linux capture thread takes SCHED_FIFO priority 1 (it blocks in poll/read, so it cannot spin-starve the machine; unprivileged launches fall back gracefully). The user-session agent gets maximum cgroup weights. Previously only the receiver had nice -5 and the Linux capture-thread priority raise was a no-op.
- **No more dropped motion under load**: overflowed mouse/smooth-wheel deltas now accumulate and merge into the next send instead of vanishing when the motion queue fills behind a busy drive task — total displacement is conserved under CPU/RAM pressure, which was the "glitch/lag after a couple of moves" feel. All modes, edges and directions unchanged.
- **Window**: opens at 1200x640 and can now shrink vertically to 320px (pages scroll); width unchanged.
- **Cleanup**: this is now the only published release (the old Android-controller release and its tag were deleted). `purge-thekvm.sh` in the Linux tarball removes every previous install from a machine (`--purge-data` also wipes identity/pairing/config).
- **Spatial multi-edge + scroll overhaul + multi-monitor phase 1**: multi-node grids now cross in all four directions (2x2 spatial: 1/2 top, 3/4 bottom) with independent Horizontal/Vertical edge toggles and a Wrap-around toggle (bare outer edges wrap by row/column, or clamp when off); direct crossings to any placed pinned neighbour, mesh name/address/self-apply fixes, and vertical facing-return landing fixed. Scrolling rebuilt loss-free at native 1:1 feel: subtractive Windows wheel dedup (no more eaten ticks at trackpad rates), stall-debt banking (scroll distance never lost), X11 core-grab smooth scroll, evdev span normalization + gate removal, PTP horizontal direction + pinch-pan banking, receiver debt carry. Multi-monitor detection landed (enumeration + signed origins logged and published in the sidecar; per-monitor routing is the next phase). Guide page 5 redrawn as a real 2x2 spatial diagram, page 6 relabelled, contrast fixed on green controls, gear restored to its original minimal shape rotating on hover only, logs viewer gains a proper scrollbar + bigger text and a concise important-only feed, dropdown text enlarged.
- **GUI, guide, logs and Android round**: the Settings gear now turns 20° clockwise on press and springs back; main-page headings are larger (Nearby devices, Connected Computers); the role dropdown is wide with a plain-language sentence per role plus a hover tip and a permanent one-line explanation under it — Both ways / Server / Client at a glance. Settings > General gains a Deskflow-style **Logs** viewer (above Advanced): level-filtered tail of the daemon/UI/link journals in a small scrollable canvas with Refresh and Open-log-folder. Every page now touch-scrolls with a finger drag. A one-time graphical **Guide** (6 pages: connecting, roles, Single vs Double edge, multi-node, tips) opens on first run and reopens from Settings > General > Guide. Android: density-independent (dp) pointer mapping with velocity acceleration, **two-finger sideways swipe crosses control to the next connected computer** (plus Prev/Next buttons), text send keeps your characters when nothing is live and the desktop injectors were hardened (Windows per-unit SendInput recovery, Linux X11-synced remaps), uniform 48dp buttons, and a new **Watch** tab: simplex movie/TV search with poster grid, Play-best-match, Live TV, and YouTube first-result playback through simplex — the site itself is unchanged, the app opens its own pages.
- **Fast-fling centre re-entry (Dec 12, later still)**: at fling speed the verified warp often reported failure (strict readback vs a still-moving hand) and synthetic park-relative mega-deltas re-crossed instantly from the landing. Fixes: two-tier warp acceptance (exact, or far-from-park-and-closer-to-target; a relapse to park fails both and keeps retrying) and a post-pin delta clamp (+/-96px from OS truth). Permanent scaffolding added: every homecoming warp and every executed helper park warp (with BLOCK_LOCAL captured at warp time) is journaled in the link log (grep "crossing record") plus a post-warp relapse probe — if centre re-entry ever recurs, the culprit line names itself. Verified with a scripted fast-fling harness: 8/8 cycles, all warps verified, zero relapses.
- **Edge entry/exit depth (Dec 12, later)**: exits no longer fire before the visible cursor touches the edge. Root causes fixed: receiver edge-snap deleted the sender 96px entry buffer (now Deskflow overshoot entries: wire=edge pixel, remainder carries tracked cursor to the overshoot landing, sender-virtual == receiver-tracked exactly; legacy peers get a -96 hop debit instead); the Mint receiver truth veto queried a DISPLAY the headless daemon does not have (now queries the session sidecar display; slack 32px -> 4px) plus phantom credit caps and hop-state resets at every handoff; refused crossings pin ON the border pixel instead of stepping 8px inside; coordinate mapping uses the pixel-centre fraction (exact round-trips). Windows park is now invisible end-to-end: concealment installs BEFORE the centre warp (previously the arrow flashed at centre on every crossing), and a shield hold keeps the cursor hidden until the landing warp completes, then shows it AT the landing (previously it appeared at centre during the return awaits). See docs/EDGE-ENTRY-DEPTH.md.
- **Centre re-entry residual race + hot-path slimming (Dec 12)**: homecoming warps now wait for the SYSTEM capture helper to ACKNOWLEDGE suppression release before warping (the previous verified warp could read back 'landed' and still be glued back to the drive park milliseconds later — the residual mid-screen re-entry, worst under load); the drive loop no longer clones/hashes multi-MB clipboard payloads per motion event/crossing or snapshots input state per packet; Windows near-edge pointer truth re-pins every event for exact fast-flick fractions. See docs/EDGE-CENTRE-ACK-HOTPATH.md.
- **Strict edge entry/exit + centre-start fix (later Dec 11)**: re-entry to Windows no longer starts mid-screen — homecoming warps are now verified with readback (they previously raced the SYSTEM capture helper's release glue, which re-parked the cursor at the drive centre), park residue at the real virtual-desktop centre is refused at every truth-adoption site, and capture samplers no longer re-park after release. Linux receivers now also enter exactly on the edge pixel and rest exactly on the exit edge (previously Windows-only). The Mint X11 edge cage no longer swallows up to 3 genuine motion events on every recenter. Deskflow/Mouse-Without-Borders mechanisms were studied from source; our absolute-first receiver placement (no double acceleration) was confirmed equivalent on the normal path.

## Downloads
- **Windows** — `TheKVM-Windows-x86_64.zip` (`kvm-ui.exe`, `kvm-daemon.exe`, service install script).
- **Linux** — `TheKVM-Linux-x86_64.tar.gz` (binaries + installer + systemd units), or `thekvm_0.9.99_amd64.deb` for Mint/Ubuntu.
- **Android** — `TheKVM-Android-Material3.apk` (Java/XML Material 3 controller). No `.aab`.

## What's in this build
- **Cross-device control**: gapped grid columns now resolve to the nearest neighbour, and a saved arrangement whose self slot is named by fingerprint is repaired at startup so both Mirror facing edges lead to the linked peer instead of a stale offline machine. A handoff that names the real device (e.g. Mint → Windows) lands instead of being rejected as an unknown screen.
- **Clipboard**: bidirectional text, images and file lists. The OS change feed is no longer trusted alone — a short timed fallback keeps copies flowing on sessions where XFixes/WM_CLIPBOARDUPDATE is silent. Re-copying identical text or files is forwarded again; empty selections are ignored. Text and arbitrary file types (pdf, images, `.key`, `.pub`, `.txt`, …) are supported; files over the configured MB cap are refused with a toast on the copying machine. On Linux the file selection is kept owned until another app takes it, and both `text/uri-list` and the GNOME `x-special/gnome-copied-files` target are served, so Thunar/Nautilus paste the file instead of reporting "clipboard is empty".
- **Android controller**: sub-pixel touch deltas are accumulated instead of truncated, so slow and repeated drags keep moving the cursor; two-finger gesture state is cleared cleanly between gestures.
- **GUI**: uniform +1px type scale, larger outline-only home gear, aligned Settings back arrow, larger 3-dot glyph in allowed-connection rows, and the scrollbar pinned to the right window edge with a clear content gutter on every page.
- **Instant switching**: `Ctrl+Shift+1` returns control here, `Ctrl+Shift+2…` drives that computer (Devices order). Toggle in Settings.
- **Pre-login**: opt-in control of the Windows lock screen and Mint greeter in both directions, respecting both machines' modes and both opt-in flags. At the Mint login edge the daemon now keeps the pre-login link until the desktop app adopts its epoch — the app arms on that same epoch instead of minting a competing one, so the peer never sees a drop.
- **Driving indicator**: Computers rows and the multi-node grid show a green dot when linked but idle and a purple dot on the peer this computer is actively driving.

## SHA-256
| Asset | SHA-256 |
| --- | --- |
| TheKVM-Windows-x86_64.zip | `4d946679bbd65cba406f0bd1c59ef372f2e13697b118d6486565e26ec97ed42b` |
| thekvm-0.9.99-setup.exe | `a9eba0afec9df8a03c2bada6215c1298508515eafbc338064ccfca4f4061ebb6` |
| TheKVM-Linux-x86_64.tar.gz | `f218a7bfdbcec1aa29e6aa30c8898295ec71334b406809f235fa095c12051206` |
| thekvm_0.9.99_amd64.deb | `902a12d1f00b8f1f634aa7bd97745be9d944c7bc20d2154837c0f581a15754a2` |
| TheKVM-Android-Material3.apk | `9b09ed42ba74829de90ea47c498bcde77b9df092dc83690303be68b7179262ce` |

## Notes
- This is the only published release. Older releases (including the former Android-controller release and its tag) and stale assets were removed.
- Android clipboard is intentionally not advertised until file/text paste is verified on physical hardware.

### Pass 11 (shipped)
- Clipboard delivery no longer floods the control pipe: identical bytes are
  re-offered only on a real ownership change and at most every 600 ms. The
  first copy after launch is offered (seeded baseline), text and file polls
  are faster, and the X11 file read can no longer stall text.
- Android trackpad reworked: tap = click, press-and-hold = drag/select,
  two-finger tap = right click, two-finger drag = scroll with sub-pixel
  carry. New persistent pointer speed, scroll speed, natural scrolling and
  0/90/180/270 rotation.
- Motion between machines folds 2 events per packet instead of 4, so the
  remote cursor glides instead of stepping.

### Pass 12 (shipped)
- Desktop UI: scrollbar pinned to the right window edge with a clear
  gutter; one Scan control (arrow + text) that turns into the donut in
  place while scanning; no grey "N allowed" count or stray spinner.
- Computed details open per row (only the clicked computer expands).
- Settings > Devices: "This computer · name · ip" caption, Computers shows
  only live desktops, Android controllers appear below, and the saved book
  is retitled "Allowed connections". Larger index numbers and a tighter
  index/name gap on both lists.
- Clipboard: fixed the remaining reversion. The initial packet used to
  carry the last text AND the last file list (files sent last), so crossing
  re-applied stale files over newer text. It now sends only the current
  flavor, and skips entirely when unchanged. Identical content is never
  re-offered.
### Pass 13 (shipped)
- Scrollbar now lives in its own 16px column BESIDE the content, so it
  can never overlap or clip the right edge of any card, row or control on
  any screen.
- Scan button: 18px refresh glyph, vertically centred with the label.
- "This computer · name · ip" captions are 15px; the duplicate "This
  computer" row is removed from the Computers list; inline detail text is
  raised to match the surrounding rows.
### Pass 14 (shipped)
- Computers lists now number from 1 (their own list index, not the
  Ctrl+Shift index), and the "This computer . name . ip" caption is 16px,
  the same size as the listed computer rows.
- PageScroll pins viewport-x to 0 so a horizontal wheel/trackpad delta can
  never shift the page and clip a sliver off the left of the content.

### Pass 15-16 (shipped)
- Mesh grid and handoff routing resolve gapped columns to the nearest
  neighbour; a saved arrangement whose self slot is fingerprint-named is
  repaired at startup.
- Clipboard text/image/file flows survive sessions where XFixes and
  WM_CLIPBOARDUPDATE are silent; identical-content re-copies are forwarded.
- Lock-screen control works both ways: the persisted controller pause no
  longer strands a station, the control endpoint recycles a wedged handler
  instead of dying, light-locker lock state is detected, and the pre-login
  and lock-screen opt-ins always move together.

### Pass 17 (shipped)
- The Mint login handoff no longer drops the peer. The daemon mints the
  pre-login link epoch and keeps the child until the desktop app's same-epoch
  dial-back replaces its lease; the app learns that epoch from
  `DaemonStatus.prelogin_link_id`, skips its own competing auto-connect, and
  arms on it. A remote ban ends a daemon-spawned child so the daemon
  respawns one with a fresh epoch it can track.
- Computers rows and the mesh grid show a yellow dot when linked and a
  green dot only while this computer is driving that peer; the old green
  driving text is gone.
- Verified on Mint: `desktop app adopted the pre-login link; stopping the
  child`, then `input session accepted` with no teardown of the pre-login
  epoch. Windows and Mint both run the new builds:
  Windows daemon `7e7deb1b6207dc443fba140e46867fa20a088556c7f60b510db4eab4102583b6`,
  Windows UI `d9b26a925afe26e239b2b43f4a362fb86950fdc54aa2eb83a047be17b4f6d689`,
  Mint daemon `06e69a445279fd9193ea9ba8d14c379c8fbaffce439ce8eade10846bf3b491d5`,
  Mint UI `fcdb3cffcb3e2e20fd01654e0846a96c4085fe0adeb5d8ab44f194716de09a0c`.
### Pass 18 (shipped)
- File copy/paste in Thunar/Nautilus was fixed on Linux. The X11
  file-selection owner captured the pre-increment generation counter and
  failed its first loop check, so it released CLIPBOARD the instant it took
  it: the bytes arrived and were staged, but every paste reported "clipboard
  is empty". Capturing the post-increment generation keeps the owner alive
  until another app takes the selection.
- The owner now advertises and serves `x-special/gnome-copied-files` (the
  target Thunar/Nautilus paste from) alongside `text/uri-list`, and the
  reader falls back to it when another app offers only that target.
- Verified on Mint: after a Windows file copy the staged file appears under
  `clipboard-relay`, CLIPBOARD has an owner, and TARGETS lists text/uri-list
  and x-special/gnome-copied-files, both serving the file URI. The reverse
  direction lands as CF_HDROP on Windows (`applied peer files paste`).

### Pass 19 (shipped)
- Status lights: a peer this machine is driving is now purple; a peer that
  is linked but idle is green.
- The 10-second idle auto-home is off by default (config schema revision 1
  migrates the old default to 0), so reading on the peer screen never yanks
  the cursor home. The effective value shows in `kvm-daemon status`.
- Edge crossings now require the visible pointer on the very edge.
- Dual-scroll hardening on both the Windows precision-touchpad path and the
  Linux own-injector echo filter.
- Windows suppression is race-free across drive/return transitions: the
  wake-up re-reads the atomic state under a lock instead of trusting its
  payload, so a reordered post can no longer leave the hooks forwarding one
  input while also delivering it locally (the live 250 ms dual scroll/click
  window). The guard-pixel retry also has its own message, so a retry queued
  before a return-home cannot park the scroll guard after control returned.

### Pass 20 (shipped)
- Single-edge return lands on the FACING local edge: exiting local Right
  enters the peer's Left, so returning out of the peer's Left comes home to
  the local Right instead of teleporting to the far edge (the reported
  single-side glitch). Covered by
  `single_mode_returns_through_the_facing_edge`.
- Input latency: the daemon runs in the OS high-priority class (Windows
  `HIGH_PRIORITY_CLASS` plus the hook thread at `THREAD_PRIORITY_HIGHEST`;
  Mint `Nice=-5`, `OOMScoreAdjust=-500`). Stuck-edge telemetry is now
  rate-limited by `(reason, edge)`, not cursor position: a held push used to
  write ~140 INFO lines per second on the input path.
- Devices UI: both section titles read "Connected Computers"; Scan and +
  sit on the "Allowed connections" heading; allowed rows are vertically
  centered and show a green dot beside the IP while that peer is connected.
- Android controller: the Devices header shows `This controller · <LAN IP>`
  and remembered rows show their last connected address. The list still
  prefers a discovered LAN address over a saved loopback address.

### Pass 21 (shipped)
- Windows local scroll is now caught by a full-virtual-screen layered
  shield while driving, not a 1x1 pixel under the cursor: PTP translation is
  swallowed anywhere on the desktop, and the shield dies with the drive or
  the process. `scroll_shield_covers_the_screen_and_lifts` proves the
  coverage and cleanup.
- Devices settings: the duplicate Connected Computers block is gone; the
  allowed-connection text is larger; its rows are optically centred
  vertically; the arrangement chevrons have no boxes and are centred; the
  three-dot menus use the same overlay scrollbar as the pages.
- Android controller: a two-finger gesture becomes a pinch only after a 15%
  span change, so scrolling no longer zooms webpages; text entry disables
  IME autocorrect/capitalisation and hides the keyboard after Send; every
  batched touch sample is delivered; the trackpad is larger and keeps its
  size while typing (`adjustPan`); the pinch span is floored.

### New Android controller (Java + XML Views + Material 3 + Rust core via JNI)
- `TheKVM-Android-Material3.apk`
  (`11a532175b417e13d194937252bce0a0d55929fba6d51cef8ecf2ca54c249899`):
  a rewritten Android controller with a Material 3 UI in Java/XML over the
  same Rust QUIC core reached by JNI. Smaller JVM footprint (no Compose), same
  gestures and pairing. Verified end-to-end on an emulator: discovery, QUIC
  pairing, and live input to a Windows desktop.
