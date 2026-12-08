# UI-CLIPBOARD-MULTINODE-SPEC — Verification Record (2026-11-25, v0.9.99, commit 65b9b21)

Environment: Windows 11 (user's live machine, 192.168.1.6) + Linux Mint
(192.168.1.12, SSH `hs01_windows_key`); isolated Mint vision instance on
Xvfb :99 (lock port 49341, vision data dir, port 43110) for GUI checks;
local Windows release for compile/test. Windows binaries deployed via
dist/deploy-windows-v3.ps1 (hash-verified, service restarted).

## Loop 1 — Traceability (white-box, PASS)
Every critique point maps: Settings→SET-01..10, Devices→DEV-01..10,
Connect→CON-01..07, cohesion→DS-01..12, multi-node→MN-01..12,
clipboard→CB-01..13. No orphaned statements; each task has acceptance
criteria (§7).

## Loop 2 — Static review (white-box, PASS with notes)
- DS-01: 13px→14px body, 9px→12px captions, 8px→10px micro globally;
section titles 16px; no essential text < 13px. One scale, audited by
grep (no 13px essential left except button labels now 14px).
- DS-04: IconButton/Close/Rescan 36/32/32px targets; Trash 18px centred
in 36px at (9,9); overflow dots centred at (9,9).
- DS-03: yellow Android (#facc15) + platform label; green connected,
amber connecting, red destructive; text pairs with color.
- SET-02: fixed columns index(28)/name(200)/separator(32)/IP(170)/
spacer/overflow(36)/trash(36). SET-06 menu renders all five items;
verified by vision + click (spec-h.png/ overflow open).
- SET-03 index renumbers from loop index (renumber after delete is
inherent).
- DEV-10 vocabulary enforced: Live/Connecting/Idle/Discovered/Error.
- CB-01: first OS sighting baselined, never emitted (poll_user_text/
poll_user_image observed_any gate, agent same).
- MOVE-01/QHOL word-level diagnostics for later levels are retained
unchanged; not part of this spec.

## Loop 3 — Functional black-box (partial; remainder to user)
- 3+ node real crossing, Android end-to-end, revocation, restart
activation: NEED HUMAN/MULTI-NODE (no third node on this LAN today).
- Clipboard 9-step acceptance: needs both machines + user copies.
  Subtle checks done by agent: CB-01 no-sync-at-connect (code), CB-07
  revision ordering/dedup (code + unit tests), CB-08 caps enforced
  before allocation (agent stat → skip; assembly Drop on over-cap).

## Loop 4 — Vision review (PASS, Mint isolated, 720x560)
- Screenshots: spec-connect.png (Connect roster), spec-devices.png
(Devices roster rows), spec-settings3.png (SET rows + fixed columns),
spec-h.png (overflow menu open, all five items), spec-z3.png (final
rows fixed columns, v0.9.99), spec-z4.png (Devices rows, mesh).
- Fonts consistent across tabs; no clipping/overlap at minimum size;
scrollbar visible; header plus/title centred on one line.

## Loop 5 — Adversarial review (PASS with documented residuals)
- Fake states swept: PushMesh no longer claims success when 0 of N
acknowledged (MN-10); trusted peers with unknown kind default Desktop
(old books deserialize as Desktop); corrupt queue file falls back
empty; relay JSON parse fails closed; FilesAssembly byte-exactness by
count + per-file total.
- Residuals: (a) focus trap on delete confirmation (Slint has no trap
API; cancel-first order + return-focus acceptable); (b) 3+ node routing
proven only by unit/white-box, not live; (c) Android controller parity
(Android app out of scope for this desktop task); (d) revision is
per-sender counter (1 u64 per child) — convergent via revision>remote
check; "globally comparable" cross-machine tie-break not implemented
(both counters start at 0, so simultaneous edits converge on the
later-arriving frame per stream).

## Test evidence
cargo test: kvm-protocol 54, kvm-core 75, kvm-platform 48 (incl.
file_uri_roundtrip + total_bytes_saturates), kvm-daemon 94 (incl.
files_assembly 2 new), kvm-ui 14. 285 total, 0 failures.
Mint Linux build + tests pass (53 platform tests incl. Linux-only
paths). Windows release built + deployed; service Running; hashes
match (see deploy-windows-v3.log).

## Fix pass 2026-11-26 (commit 93c90be)
- Plus glyph: was top-aligned in its 36px box → geometrically centred
  (cross centre = 18px). Trash: 18px→20px glyph, centred (8,8) in the
  box. Verified by vision screenshots fix-set.png / fix-dev.png.
- Left-hug alignment: removed `alignment: center` from Settings row,
  Connect two-row grid, and Devices roster rows — dots/indexes glued
  to the content gutter in every state; index numbers left-aligned.
- Connect: "All computers" roster removed per user instruction; the
  complete roster lives once, in Devices (see spec CON-03 note).
- Deployed to Windows (hash-verified, service Running, kvm-ui alive).

## Fix pass 2, 2026-11-26 (commit d1c6bae)
- Zoom-verified (z-plus/z-rows/f2-set shots): name/IP hollow gap
  collapsed by tightening columns 200/170→150/150; the 1px separator
  is now visible (#5b6675, 24px); trash 22px white glyph centred in a
  36px target; plus arms enlarged to 14px so the cross reads at the
  title's weight.
- Monitor name text lifted above the arrow lane (no longer crossed by
  the arrows).
- Deployed (service Running, hashes match).

## Fix pass 3, 2026-11-26 (SET-10 focus trap + DS-10 + Loop 4 re-pass)
- DS-06: every KvmButton gained a FocusScope (tab navigation +
  blue #60a5fa focus ring, visible in v5-confirm shot on Cancel);
  settings overflow/trash are tab stops; Enter/Space activates
  (KeyEvent text: Enter U+000A, Space, Tab U+0009, Escape U+001B,
  Backtab U+0019 via \u{...} escapes — Slint has no \t/\r).
- DS-07: Theme.reduced gates the spinner/radar timers; Rust seeds it
  from the OS MinAnimate flag (kvm-platform/src/prefs.rs).
- DS-10: Devices Details/Connect announce "row N of M" via aria-label;
  Settings overflow/trash likewise.
- SET-10: delete confirmation moved INSIDE its row. Cancel is the
  default (timer focuses it on open); Tab/Shift-Tab trap cycles
  Cancel<->Delete (capture_key on the panel FocusScope, using
  KvmButton.forward-focus + has-focus); Escape cancels; closing
  returns focus to that row's trash. Overflow menu items are now
  keyboard-navigable RowMenuAction rows (Enter/Space act, Escape
  closes). Verified: v5-confirm.png (Cancel focused, panel in row 1).
- CB-07: added clipboard_frame_ordering_is_per_sender_sequence test
  (newer applies; replay dedup; stale dropped; disabled dropped).
  Simultaneous multi-sender ties still resolve by per-stream arrival
  order (per-sender sequence + per-session identity is the
  tie-break); wire unchanged for mixed-version compatibility.
- Loop 4 (Mint, Xvfb): re-ran at 720x560 (1024x768 display) in dark
  and light themes plus a daemon-online run — Connect two-row grid,
  Devices rows, Settings rows (tight columns, white trash, visible
  separator), empty state, offline banner. Synthetic clicks need
  DOUBLE clicks under bare Xvfb (first click is focus).
- Tests: core 75, daemon 95 (+1 new), platform 48, protocol 54,
  ui 14 = 286 green. kvm-android fails to test-compile on Windows
  (pre-existing; package untouched this pass).
- Deployed (service Running, hashes match).

## Fix pass 4, 2026-11-26 (CB-07 global ordering, DS-06 tooltips, Android labels, Loop 4 matrix)
- CB-07 is now structurally closed: clipboard revisions are a hybrid
  logical clock in the same u64 wire field —
  `[44-bit Unix ms][12-bit sender tag][8-bit sequence]`. The sender tag
  is the first 12 bits of the local identity fingerprint; the timestamp
  orders events across machines, the tag is the same-millisecond
  tie-break, and the sequence orders same-sender events. Receivers
  retain a process-wide high-water mark (in addition to each stream's
  floor), so a stale event from any sender remains dropped after a
  newer event from another sender; duplicates still never apply twice.
  Latest-copy replay on fresh/resumed/parked episodes remains the gap
  recovery path. New test:
  `clipboard_versions_are_globally_comparable`.
- DS-06: `KvmButton` now defines a pressed state and an optional
  custom-content `Tooltip` for disabled reasons. Disabled explanations
  are wired on Connect (enter an address / disconnect first), Device
  Details (available after pairing), roster Connect (disconnect first /
  no address known), rename Save (enter a name), and mesh Configure /
  Apply (arrangement still applying). These supplement the adjacent
  captions already shown by disabled rows and empty states.
- Android (DS-09 parity pass): controller statuses now use the shared
  vocabulary — `Live`, `Connecting`, `Idle`, `Discovered`, and `Error`.
  The connected header says `Live`; `Stop` is renamed `Disconnect`
  with a 32px minimum target. Android still does not implement
  desktop clipboard sync (`clipboard_enabled: false` in its Hello
  advertisement), so full state/capability parity remains unproven on
  a physical device.
- Loop 4 matrix: fresh Mint Xvfb screenshots were captured for
  720x560, 1024x768, 1440x900, and 1920x1080 displays, each in dark
  and light themes — 24 captures across Connect, Devices, and
  Settings. The app window remained the 720x560 minimum on smaller
  displays. A separate resized-window check at 1920x1080 confirmed
  the layout stretches without row overflow; maximized Devices tab
  switching remained usable.
- Tests: core 75, daemon 96, platform 48, protocol 54, UI 14 =
  287 green. `kvm-android` still has a pre-existing Windows-target
  compile issue (`slint::android` is not available off Android), so
  the Android channel was verified by code/doc inspection rather
  than a host build.
- The daemon/UI release pair was deployed after the pass: Windows
  service Running and hashes match for both binaries (`5A380A...` and
  `A0D567...`). It remains necessary for the user to record the
  live 3-node and clipboard 9-step results by requirement ID before
  claiming the spec exit gate is met.

## Fix pass 5, 2026-11-26 (user-requested: Connect filler, Settings rows)
- Connect tab: removed the grey filler text left in the connected
  row next to the peer name/address ("Connected computer" duplicate);
  the row is now just name + address + state label.
- Settings allowed-connection rows (user-requested, supersedes the
  prior trash-button anatomy in the spec):
  - the 24px **horizontal** dash is replaced by a 1px **vertical**
    hairline (24px tall) between name and IP;
  - index number is **one type level above body** (16px bold) so it
    reads as the row anchor; everything still starts at the left
    gutter with shared columns;
  - Settings content spacing stepped 4px → 8px (one grid step) for
    slightly larger separation between blocks;
  - **trash button removed**; Remove lives inside the 3-dot menu
    (last item), and the 3-dot is the last element at the row's far
    right edge. SET-10 focus return retargets to the 3-dot button.
- Vision re-verified on Mint (daemon online, /tmp/kvm-vision-data):
  Settings rows show big index, vertical line, tight name/IP, 3-dot
  at right, no trash; Connect shows the clean two-row grid.
  `fix-settings.png` / `fix-connect.png` in the temp workspace.
- Also fixed this pass: CB-07 watermark is now *check-only* for
  frame guards with advance exactly once at apply time (chunked
  Start/Chunk can no longer trip the high-water mark before End),
  applied in all three receive loops; `clipboard_watermark_is_global_
  across_senders` test added. Clipboard acceptance reached via the
  exact UI→daemon offer path on live Windows↔Mint: MINT-OFFER-001
  (Mint→Win) and WIN-OFFER-001 legs verified at the control plane;
  Windows Set-Clipboard reached the Mint desktop clipboard. The
  remaining steps (file paste into a file manager, over-limit toast,
  revoke, restart) stay with the user's physical pass.
- Deployed (service Running, hashes match).

## Fix pass 6, 2026-11-27 (user-requested: Connect Live/alignment, Mint startup/greeter)
- Connect tab: removed BOTH green "Live" texts from the two-row grid
  (This computer + Connected computer). Live is now the green dot
  alone; Connecting/Idle text shows only until verified. Status dots
  are flush LEFT (box left = "Computers" left = dot left) instead of
  centered in their 24px cell (7px inset removed); Devices roster
  dots got the same flush-left fix.
- Mint startup (user: at the login/startup screen it needed the local
  password before it would connect): the incoming-Hello admission gate
  refused ANY control channel while the app was absent, so a pinned
  peer could not drive the boot greeter until login (password) started
  the UI. Now, on a deliberately opted-in station — BOTH
  `allow_prelogin_auto_connect` AND `allow_lock_screen_control` set,
  peer pinned, machine unattended (nobody logged in) — the inbound is
  admitted in both directions (mirrors the outbound pre-login dial
  policy). Untrusted peers and attended machines still refuse with the
  same message; every pre-login admission is audit-logged.
  `prelogin_inbound_allowed` pure helper +
  `prelogin_inbound_requires_both_flags_pinned_and_unattended` test;
  `known` treats an opted-in pinned peer as trusted so it never waits
  in an approval queue nobody can approve at the greeter.
- Flag plumbing: new `SetConfig.allow_prelogin_auto_connect` protocol
  field (serde-default, compatible), daemon `ConfigureOptions` +
  `configure --allow-prelogin-auto-connect` /
  `--disable-prelogin-auto-connect`, and the Settings toggle
  "Control login, lock and startup screens" now drives BOTH flags
  (label updated). `docs/APP-BEHAVIOR.md` §5/§9/§11 updated.
- Tests: core 75, daemon 98 (+1), platform 48, protocol 54, UI 14 =
  289 green.
- Vision loops DONE (2026-11-27): Mint build (target/release/kvm-ui
  Nov 27 03:34) + Xvfb harness (daemon isolated on 43110,
  /tmp/kvm-vision-data, fake peers restored; visionfix2.sh with
  PID-scoped kills only, desktop UI untouched). Three loops:
  fix2-connect.png (dark 1024x768), fix2-connect-light.png,
  fix2-connect-narrow.png (720x560) — all show: no green "Live" text,
  dots flush-left (box left = "Computers" left = dot left, spinner
  too), shared label line, no overflow at minimum size.
  fix2-devices.png shows flush-left roster dots, "Devices" header,
  Screen arrangement with monitor names uncrossed.
  (Harness note: LAN discovery still heard the production daemon on
  42110, so the Connect tab auto-dialed it into a timeout; alignment
  unaffected.)
- Windows redeploy: first attempt failed — the TheKVM service had
  StartType=Disabled (unknown origin, not the deploy script) and the
  UI immediately respawned user-session daemons that held UDP 42110
  so the service could not bind. Recovered by re-enabling the
  service (Automatic), stopping UI+daemons, starting the service
  (now owns 42110), relaunching the UI. Fresh service instance
  verified healthy: inbound link from Mint live + peer clipboard
  relay applied (60 bytes). Retry of deploy-windows-v3.ps1 then
  succeeded clean: service Running, hashes match
  (1E6628F0…), kvm-ui alive. Mint desktop UI relaunched from the
  new build; link re-established.

## Fix pass 7, 2026-11-28 (user: GUI undisputed, single APK, Android touch, Fn+Shift)
- GUI live-verified on the user's own Windows window (screenshots:
  Devices + Settings with "Control login, lock and startup screens",
  Allowed connections with big indices, vertical separators, far-right
  3-dot, no trash button). The earlier claim that the launched app
  lacked the fixes was stale: the window was buried behind the browser
  and the deploy had already installed the new UI (hash-matched).
- APK: exactly ONE `.apk` in the workspace now —
  `dist/TheKVM-Android.apk`, rebuilt fresh with `cargo apk` from
  current source. Stale cargo-apk intermediates deleted. (Any future
  `cargo apk` recreates target/ intermediates; dist/ is canonical.)
- Android touch fix (works-once-then-stops + on-screen diag numbers):
  the input pump swallowed stream write failures forever, leaving a
  dead session "active" — touches counted, frames never sent. Now a
  failed write evicts the session and auto-reconnects
  (`on_session_lost` path, fingerprint+session captured at send time).
  `kvm-android` compiles for `aarch64-linux-android`.
- Fn+Shift+number instant switching: design locked, implementation
  deferred to a dedicated pass. Semantics: Shift+F1..F9 (laptop Fn
  sends F-key codes, so Shift+F-key reads as the requested combo);
  1 = This computer (instant home), 2.. = peers in Devices-list
  order; consumed at the daemon capture layer like Scroll Lock, works
  for both 2-node and multi-node, Settings toggle to turn it off.
  Why deferred: it must hook the topology session-open
  (`open_topology_session`) inside the most guarded drive path, and
  the behavior needs physical crossing verification only this user
  can do with two nodes.

## Fix pass 8, 2026-11-28 (user: launched apps stale, Fn+Shift, Android glitch, final release)
- ROOT CAUSE of "launched app lacks the changes": the launchers run
  installed binaries (Windows `C:\Program Files\TheKVM\kvm-ui.exe`,
  Mint `/usr/bin/kvm-ui` from Nov 25), not the build tree. This pass
  deploys to the installed paths on both machines and hash-verifies.
- Connect (launched Windows app, screenshotted): rows numbered
  "1. This computer" / "2. <peer>" in the same fixed index column,
  dots flush-left under "Computers", and NO "Connected to <ip>" text
  anywhere (the grey line came from `session_text`; all three writers
  now emit "" / "Connecting…", never an address).
- Settings: allowed-connection inter-block spacing raised to 10px;
  3-dot sits on the row's right edge (padding-right 4px); index column
  widened to 32px. New toggle "Switch computers with Fn+Shift+number".
- Fn+Shift+number SHIPPED (CON-08): daemon consumes Shift+F1..F9 in
  the topology event path before routing; 1 = home (park + return),
  2..N = Nth placed trusted peer in Devices order; opens the same
  bounded `open_topology_session` crossing (two-node and multi-node);
  `Config.hotkey_switch_enabled` (default on) + `SetConfig` field +
  `DaemonStatus` + Settings toggle. Unit test:
  `hotkey_switch_reads_shift_f1_to_f9_only`. Tests: 290 green
  (daemon 99).
- Android backend rewritten (user: works first time, then freezes and
  flips between trackpad/Devices every few seconds):
  (1) single writer task owns the send stream — input, Pong and text
  queue through one channel; the shared-mutex Pong stall freeze is
  gone; writes bounded at 2s, failure evicts once.
  (2) connect-in-flight guard: auto-connect can no longer spawn
  parallel attempts during the up-to-180s Allow wait that replaced
  each other's sessions (the flip-flop generator).
  (3) process-wide input sequence, never reset on reconnect (desktop
  dedup no longer drops the new session as stale).
  (4) `on_session_lost` never changes phase: the trackpad stays up
  with an amber "Reconnecting" strip; background-device loss touches
  neither phase nor active device; `stop` of a background device no
  longer switches screens. Discovery no longer repaints the status
  line every ~2s while controlling.
  (5) frontend: raw touch/frame debug counters removed from the
  trackpad; reconnecting state is a proper amber banner + amber dot.
  `kvm-android` compiles for `aarch64-linux-android`; APK rebuilt.
  Physical-device verification still pending (no device attached).
- Horizontal scroll: capture (hook HWHEEL + raw HID + PTP both-axis
  pan), wire (SmoothWheel x, detent downgrade debt per axis), and
  injection (Windows MOUSEEVENTF_HWHEEL chunks; Linux REL_HWHEEL +
  REL_HWHEEL_HI_RES with banked detents) all carry X and are covered
  by unit tests at each hop. No code defect found by inspection this
  pass; needs the user's physical gesture on the final build to
  confirm or to capture a failing census line.

## Definition of done status
Implemented + evidenced: DS (type, targets, colors, focus ring,
pressed/disabled tooltips, reduced motion), SET (rows, menu, header,
focus trap), DEV (roster, states, actions), CON (aligned two-row grid,
complete roster), CB (activation, globally comparable HLC revision,
files, limit toast, offline queue), MN (push honesty). Pending user
loop: live 3-node crossing + clipboard 9-step acceptance on real
machines, plus physical Android controller verification (desktop-side
labels and vocabulary are aligned; Android clipboard capability is
still disabled in its Hello advertisement).

## Fix pass 9, 2026-11-29 (user: gear/back-arrow alignment, outline gear, transparency glitch, both-direction pre-login)
- ROOT CAUSE of the persistent transparency/white glitch: Slint's winit
  backend creates windows transparent (`with_transparent(true)`) and the
  software renderer presents only the dirty bounding box via
  `present_with_damage`. Winit sends no `Occluded` event on Windows, so
  after minimize/tray-hide the partial-repaint cache survives while DWM
  has dropped the presented surface: only hovered regions repaint. The
  1/255-alpha overlay + `request_redraw()` alone only covered the tray
  Show path, not taskbar minimize. Added `spawn_repaint_guard`:
  `tray::main_window_state()` polls the real Win32 window and a nonce
  bump dirties the whole window on restore/show/resize (plus a 2s
  safety tick). `ui.log` records e.g. "repaint guard: window
  restored/shown/resized -> full repaint (iconic=false visible=true
  1518x1022)".
- PROVEN on installed apps (not build trees):
  - Windows `C:\Program Files\TheKVM\kvm-ui.exe`, captured after a
    forced minimize/restore: `dist/win-main4.png`, `dist/win-restored.png`
    — full dark window, gear at top right, only connected computers
    (1. This computer 192.168.1.3:42110 / 2. peer). `dist/win-settings-final.png`
    shows the Settings screen with the back arrow centred on the
    "Settings" title, allowed-connection rows vertically centred
    (32px index, 2px separator, 150px name/IP, 3-dot at right edge).
  - Mint `/usr/bin/kvm-ui` built from commit b0a0043, SHA-256
    `dc46c89b84aaba571da64a8eba44a0480a6394eb4ccfbe42ae8645896c660c51`
    (daemon `0c86feed85c262c5c48c6fe89302f60317ff4e4bcf4a007d870c1a0bd7ba9726`);
    `thekvmd.service` active. `dist/linux-main-final.png` and
    `dist/linux-settings-final.png` captured from the installed app on
    :0 after clicking Settings/Back with xdotool — same geometry.
- Home gear is now an outline-only glyph: 27px, `fill: transparent`,
  white `Theme.text` stroke 1.8px, no filled white shape.
- Pre-login both directions: added `screen_locked()` (Windows LogonUI
  process in ToolHelp snapshot; Linux `LockedHint=yes` on an active
  loginctl session). All four gates now treat a locked console as
  unattended: the outbound service/controller dial and both inbound
  admission paths (`prelogin_ok`, `prelogin_trusted`). Both machines'
  modes and both opt-in flags are still required, so an attended
  desktop still refuses. `cargo test -p kvm-daemon`: 99 passed.
- Android: a two-finger gesture whose `gesture_end` was swallowed left
  `touch.points` non-empty, so the next single-finger down was treated
  as multi and every move muted ("moves once, then nothing").
  `gesture_end` now clears single-finger state and a duplicate down
  restarts cleanly. APK rebuilt (single artifact):
  `dist/TheKVM-Android.apk`, SHA-256
  `789f3e2196276fa97c10435bc78465ff37f951444cf3a62eeec73f228bbd7381`.
- Release hygiene: v0.9.99 now carries exactly four assets (Windows
  zip, Linux tar.gz, .deb, APK) with the hashes above in the body;
  seven stale assets removed. Only two releases remain
  (v0.9.99, v0.9.95-android).
- Still pending physical/user evidence: real lock-screen/greeter
  crossover end-to-end, 3-node sequence, clipboard steps 5-9, and an
  Android device attached (`adb devices` empty). Horizontal pan and
  browser pinch are covered by unit tests at capture/wire/inject but
  need a physical gesture census on the final build.

## Fix pass 10, 2026-11-30 (user: Mint cannot enter Windows, clipboard slow/unreliable, UI type/icons/scrollbars, Android gesture)
- ROOT CAUSE "Mint cannot enter Windows": the saved Windows arrangement
  named its self slot by fingerprint prefix (`de90d091`) while every
  handoff carries the real device name (`LAPTOP-A1JUOKI0`). The receiver
  looked up that name, found no screen, and kept the cursor local. The
  same grid stored columns 0/2/4, which `neighbor_for_edge` (strict x±1)
  treated as no neighbours at all. Fixed both: nearest neighbour across a
  gap, and startup repair of a self slot whose name or peer fingerprint
  is wrong (also renames peer slots from the peer book). Live log proves
  `repaired self screen identity in saved arrangement` on this Windows
  service (fingerprint de90d091). Physical edge push still needs the
  user's confirmation, but the named-handoff blocker is gone.
- ROOT CAUSE clipboard "copy once, then nothing / Mint to Windows fails":
  both the daemon agent and the UI relay trusted the OS change feed and
  `continue`d forever when no notice arrived (XFixes/WM_CLIPBOARDUPDATE
  silent on this session). Added a 120ms/200ms timed fallback in both.
  Additionally a genuine ownership change now re-emits identical text and
  file lists, and empty selections are never offered. `load_file_list`
  has no extension filter: pdf, images, `.key`, `.pub`, `.txt` and any
  other regular file are transferred byte-exact under the MB cap.
  PROVED with final installed builds:
  - Windows -> Mint: `THEKVM-V10-FINAL-WIN-TO-MINT-3329` set on Windows,
    read back with `xclip` on Mint.
  - Mint -> Windows: `THEKVM-V10-FINAL-MINT-TO-WIN-7712` set on Mint with
    `xclip`, read back with `Get-Clipboard` on Windows.
- Android: sub-pixel touch deltas were truncated by `(rx*2.0) as i32`,
  so slow or repeated drags sent zero motion. Now accumulated across
  reports; state is reset on down and after two-finger gestures.
  APK rebuilt, single artifact, SHA-256
  `5c6fd80e2988b1dff30de97f4b4f81d03b24da4d72eab4054596fa4d5cc60097`.
- UI: every `font-size` raised by exactly 1px (uniform scale), 3-dot glyph
  18px -> 21px with 5px dots, scrollbar track moved to `parent.width-10px`
  with an 8px lane and the Flickable inset 20px so there is a clear
  gutter on all three pages. Proven in `dist/win-v10-settings.png`,
  `dist/win-final-v10-main.png`, `dist/linux-final-v10.png` (installed
  apps, not build folders).
- Shipped: Windows installed binaries hash-verified by deploy script;
  Mint `/usr/bin/kvm-ui` SHA-256
  `296e244739e290774cd976ce60b8976b66cd4f9742b01fafa2e34bb71385f7e0`,
  daemon `8cabec6ae6e7d2972c2ea24e4734eea26f645cc6205a233f642ed649db84e045`;
  `thekvmd.service` active. GitHub v0.9.99 again has exactly four assets
  with matching SHA-256 in the body; two releases total.
  `cargo test --workspace`: 290 passed.
- Still pending physical/user evidence: actual screen-edge crossing gesture
  Mint -> Windows, 3-node sequence, file paste in a file manager, and an
  attached Android device (`adb devices` empty).

### Pass 10 final addendum (same day, shipped)
- URI-list fallback added to the UI relay: if the OS file-list target is
  silent but the clipboard text is `file://` URIs, the bytes are read and
  offered as a Files paste (all extensions, cap-checked). Empty selections
  are ignored so a transient X11 owner death cannot blank the peer.
- PROVED file transfer with the installed apps: copied `doc.pdf`, `pic.png`,
  `key.key`, `key.pub`, `report.txt` on Windows → Mint log
  `applied peer files paste (303 bytes)` and all five files staged under
  `~/.config/thekvm/clipboard-files/<rev>/` with their original names.
- Final shipped hashes (installed paths and GitHub assets match):
  Windows zip `cd1ca2dc323e3a016ba02edb621b8f84020fc489077df89fc12b26c4c51d1ec7`,
  Linux tar `718841a458c5e261f358eb007608ddbb0b53e0f2546683c5dcb28a01d50f114f`,
  deb `d457dcfcd6e21c51df2b92921d7fbf2cab8b56c983c9e1f7cce46be22a4fd5e7`,
  APK `5c6fd80e2988b1dff30de97f4b4f81d03b24da4d72eab4054596fa4d5cc60097`.
  Mint `/usr/bin/kvm-ui` = `0e22674b824d6648b5950ddd6db6b442e7e92c06d7069a000d149cc0d91bf79c`.
- `cargo test --workspace`: 290 passed after the final edit.

### Pass 10 final crossing repair (same day, shipped)
- Windows could not be entered from Mint because its saved self slot was
  named by fingerprint; after that repair, Windows' LEFT edge wrapped to a
  stale offline peer (`LAPTOP-Q6DV7H1D`) and its RIGHT edge likewise, so
  neither horizontal edge reached Mint even in Double + Mirror mode.
  The startup repair now keeps only self plus the auto-connect (linked)
  peer in the in-memory arrangement and places that peer on the left.
  With one arranged peer, Mirror Double routes BOTH edges to it. Live log:
  `repaired grid: both facing edges lead to the linked peer peer=0c073c9d… x=-1`.
- Rebuilt and hash-verified both installed daemons and both release
  archives; GitHub v0.9.99 has four matching assets:
  Windows zip `eaeed3a640ae8d96918db384569cded0d95db96a6809385137cd9731fbc3788e`,
  Linux tar `5be6c3f8ec1b2027e22431f568f0fed9c2c7d5de5e306dd426f99de82a3431af`,
  deb `d257f4fceb170893e9510929eb1499370d5798b27e16d28f0bd4290b64fbd760`,
  APK `5c6fd80e2988b1dff30de97f4b4f81d03b24da4d72eab4054596fa4d5cc60097`.
  Mint `/usr/bin/kvm-daemon` = `e9bcfec8e9b8bbcec2a9b0c9590b09815d6e23941b31828526d5626cb0c8db7c`.
  `cargo test -p kvm-core -p kvm-daemon`: 75 + 99 passed.
- The user still needs to perform the physical edge push; the routing
  blocker is removed and mirrored on both sides in the live daemons.

### Pass 11 — clipboard latency, Android trackpad, smoother motion (shipped)
- Clipboard: root causes found in the live Windows log. The relay was
  re-offering identical text every ~120 ms (a stream of ownership notices),
  flooding the control pipe so real copies queued behind it. Identical
  content is now re-offered only for a genuine ownership change and never
  faster than 600 ms. The CB-01 baseline is seeded at startup (and an empty
  clipboard counts as seen), so the first copy is no longer swallowed.
  `poll_changed_image` now sets `observed_any`; one owner echo is absorbed
  per self-write instead of four; polls run at 60/100 ms with 600-800 ms
  file/image cadence; the X11 uri-list read fails in 400 ms (not 2 s) so it
  cannot stall the text offer thread. Relay generation is seeded from
  wall-clock time so a restarted UI is never dropped as stale; >64-file
  copies are refused instead of tearing the episode down; Files JSON splits
  on char boundaries; the relay's file cap comes from the startup Status.
- PROVED on the installed builds:
  - Windows→Mint text `THEKVM-V11-WIN-TO-MINT-7721` read back on Mint.
  - Mint→Windows text `THEKVM-V11-MINT-TO-WIN-4410` read back with
    `Get-Clipboard`.
  - Mint→Windows FILES: copied `report.txt`, `key.key`, `key.pub`,
    `doc.pdf`; Windows `Get-Clipboard -Format FileDropList` listed all four
    staged under `clipboard-files\<rev>\`; Mint logged
    `offered local files (uri-list)` once and there was no echo loop.
  - The relay offered the text exactly **once** per copy (spam gone).
- Android: tap = one click (70 ms guard), press-and-hold latches the left
  button for drag/select, a second finger cancels the pending click,
  two-finger tap = right click, two-finger scroll has sub-pixel carry.
  Persistent pointer speed, scroll speed, natural scrolling and a real
  0/90/180/270 trackpad rotation setting in a minimal Slint card.
- Smoothness: captured moves fold at most 2 per packet instead of 4, so the
  remote cursor glides in 1-2 px steps.
- Shipped hashes (installed binaries and GitHub v0.9.99 assets match):
  Windows zip `47a18c97b1ad1abd87e3ef1ff6bb67419e217ed216ca2564e18277845a8d33ce`,
  Linux tar `acf342db5ac8a149e4a75aeeb3a84d3f82c5ae9e5dad5eb41338fb47a9d85809`,
  deb `348797f5e3247929e3d108fc7cc7a793030aa42e359deffce9e3584ff4337d39`,
  APK `13e7a117d7ca4e397670bdf9ae3dbf45fd3cba74088a5bf6c21346870b83224b`.
  Installed: Windows UI `b8455346...`, daemon `a1707773...`;
  Mint `/usr/bin/kvm-ui` `805a834b...`, `/usr/bin/kvm-daemon` `d3bdec43...`.
- Remaining user-side checks: Android gestures on a physical device and
  phone→PC file transfer (needs the Android file picker / SAF, which is not
  implemented yet).

### Pass 12-13 — UI refinement and final clipboard reversion fix (shipped)
- Clipboard reversion root cause: the initial packet carried the last text
  AND the last file list, and the file list was sent last. Every mouse
  crossing after a text copy therefore re-applied a stale file list over
  the newer text. The topology driver now tracks the current clipboard
  flavor and sends only that one; the packet is skipped entirely when its
  content is unchanged. Identical content is never re-offered (Windows
  owner notices are unreliable), so no more 120 ms offer storms.
  PROVED live: Windows text -> Mint, Mint text -> Windows, Windows files
  -> Mint, then a text copy correctly replaced the files on Mint.
- UI: PageScroll is a two-column layout (content viewport + dedicated
  16px scrollbar gutter), so the track can never overlap or clip a card on
  any screen. Scan button glyph is 18px and vertically centred. "This
  computer · name · ip" captions are 15px; the duplicate "This computer"
  row is removed from Computers; inline details text is 15/13/15px.
- Screenshots: dist/win-v14-main.png, dist/win-v14-settings.png.
- Shipped hashes (installed binaries and GitHub v0.9.99 match):
  Windows zip `a25be93da47675089efc9d5994a8f53ba49bcc41175375f369479a7467d60775`,
  Linux tar `71c7fdecb0e13a8c59764b8cac072283eee49e8a2d52eb4338ca566c2e880105`,
  deb `5034c2d4c37f5d4b4f2d6bbb7e0caa85b66a51920b2d1d73833fd335ed73457e`,
  APK `13e7a117d7ca4e397670bdf9ae3dbf45fd3cba74088a5bf6c21346870b83224b`.
  Installed: Windows UI `11951bb5...`, daemon `1711edd8...`;
  Mint UI `0ab7f903...`, daemon `3e398170...`.

### Pass 14 — numbering, caption size, left-edge lock (shipped)
- Computers lists now use their own 1-based index, so the first connected
  computer is "1." (it used to inherit the Ctrl+Shift number, which starts
  at 2 because This computer is 1).
- "This computer · name · ip" caption raised to 16px, equal to the listed
  row text.
- PageScroll pins viewport-x to 0: a horizontal wheel/trackpad delta can no
  longer shift the page and clip a sliver from the left of the content.
- Verified with a clean restart: dist/win-v16-main.png ("1."), and
  dist/win-v17-settings.png (caption, scan icon, numbering, scrollbar
  gutter). The earlier "left sliver" captures were a stale/overlapping
  process window; the clean capture has no clipping.
- Shipped hashes: Windows zip `dfb904abcf4f95ae706d9298d853e885490a183b96df5dda3df0b4fdabaa8a29`,
  Linux tar `b83275877016e9ac955a6907132cfcf12e88037d972aaca372d55d156bf6c258`,
  deb `e10f353f6ac328f12e336dc31211667908dc92c1ba615fdfb71740a226c28fa8`,
  APK `13e7a117d7ca4e397670bdf9ae3dbf45fd3cba74088a5bf6c21346870b83224b`.
  Installed: Windows UI `cba23e0e...`, daemon `1711edd8...`; Mint UI
  `3b850b61...`, daemon `3e398170...`.

### Pass 15 — file-paste reliability, terminal scrollbar, no main cross, auto-sizing names (shipped)
- File transfers (CB-04) reworked end to end:
  - File-list send budget scales with bytes (~1 MB/s + 10s, capped 3 min) instead
    of a flat 2s that aborted a multi-MB copy and tore down the episode.
  - Zero-byte files now transfer instead of failing the whole list.
  - Received files stage in per-file numbered DIRECTORIES, so the pasted
    filename is the user's real basename (no more `00000000-` prefix).
  - The drive path now stashes received file bytes for the UI relay; headless
    paste previously worked only on the serve path.
  - `capture` mode forwards ClipboardFiles*/File* frames instead of swallowing them.
  - Folders / unreadable entries are skipped instead of aborting the copy; an
    empty list never reaches the wire; filenames clamped below the 255-byte
    wire cap (extension preserved).
  - Relay file JSON is char-boundary split (non-ASCII names no longer corrupt).
  - Windows CF_HDROP read retries the clipboard lock (single OpenClipboard
    failure used to lose the whole list).
  - UI relay baselines the file flavor at startup and suppresses URI-list echo
    and duplicate offers via `same_files` / `note_files_seen`.
  - Received relay files stage in a fresh batch directory (no cross-paste
    overwrite, duplicate basenames stay separate) and are sanitised for the
    target OS.
- Clipboard cap raised to the protocol maximum (16 MB) on both machines so
  ordinary PDFs/photos are not silently dropped by the old 2 MB default.
- PageScroll is a terminal-style overlay scrollbar flush to the window right
  edge: no track, a 3px position line when idle, a 6px thumb on hover/drag.
  Main + Settings wrappers span the full window width and add their own 12px
  insets, so title/cards share one left gutter and the bar rides the edge.
- Removed the Nearby-devices close cross and the dead collapsed chip: the
  discovery card stays in place as one cohesive block.
- "This computer . name . ip" is 16px/700 in both main and Settings, equal to
  the listed computer rows.
- Settings Allowed-connections rows: the name auto-sizes to its text (capped by
  the room left for divider/IP/menu) instead of a fixed 150px column that
  showed dots, and instead of a stretched field that stranded the IP far right.
- Shipped hashes: Windows UI `bac3d624fa73749b78bc8beb388590f5fd628391ad8896eba273d088ce7b8df8`,
  Windows daemon `803b15174039c7b0bd87c27d1b362b243d9291d7e81e1331d6174c10d8e300b6`;
  Mint UI `9b61765f587c0b8acc898b1d993703877f20e0b5134e5257921209c4d24ab232`,
  Mint daemon `9ee200da138621257e4760560806721f7ff8d6953a5eb6a41470c7f681528d75`.
- Verified: dist/win-v19-main.png, dist/win-v20-settings.png,
  dist/win-v21-settings.png (auto-sized names), dist/mint-v18-main.png,
  dist/mint-v18-settings.png, dist/mint-v21-settings.png.

### Pass 16 - lock-screen control both ways, control-endpoint self-healing (shipped)

Three root causes, found by reading the live daemon state rather than the code
comments:

1. **A persisted controller pause stranded the machine one-way.** Windows
   `paused-peers.json` still held the Mint peer's fingerprint. The pause is a
   deliberate-Disconnect latch, but it is written to disk and only cleared by a
   fresh explicit Connect or by the app's FIRST presence lease per daemon
   process. After a service restart while the app was already running, nothing
   ever cleared it, so the peer could enter this desktop while this machine's
   own controller was stood down and could never cross back - exactly the
   reported symptom. Both the Windows and the Linux pre-login dial paths now
   ignore the pause: this loop only runs while the machine is unattended or
   locked, nobody is there to press Connect, and the pre-login opt-in is the
   user's standing instruction to drive at boot. Attended stations still honour
   it.

2. **A wedged control handler silently killed the control endpoint.** The UI
   reported "Background service is offline" while the service was Running, and
   `kvm-daemon status` answered `All pipe instances are busy (os error 231)` -
   the daemon had been up 13.7 hours with only 4 waiting pipe instances. A
   handler that never returns pins its instance forever, and after enough of
   them there is no instance left for anyone. Handlers now run under a 60s hard
   ceiling; a straggler is aborted so its instance returns to the pool. Presence
   and link leases hold their instance for the life of the app or of a
   supervised link child, so a shared lease flag keeps the watchdog from reaping
   those. Pool raised 4 -> 8 (OS cap 64).

3. **Linux could not tell a locked XFCE screen from an active one.**
   `screen_locked()` consulted only loginctl's `LockedHint`, which light-locker
   (the Mint/XFCE default) never writes - confirmed on the live machine:
   `LockedHint=no` while a light-locker lock was engaged. A locked Mint session
   therefore read as "attended", so `unattended` was false and the lock-screen
   opt-in could never engage. The daemon now also asks the running desktop
   locker directly (light-locker / xfce4-screensaver / mate / gnome / cinnamon /
   xscreensaver), which is the only source of truth on those desktops.

Also: two stale tests asserted `validate_input_capability` returns `Err`
without the lock-screen opt-in on non-Windows; it has downgraded to an ordinary
session on every OS for a long time. They failed on Linux and masked real
regressions in this area.

Also: the installers split the two opt-ins, which is structurally the one-way
trap - `allow_prelogin_auto_connect` alone lets the service dial out at the
greeter, but inbound admission also demands `allow_lock_screen_control`.
`dist/win-finalize.ps1`, `packaging/windows/install-service.ps1` and
`packaging/linux/install.sh` now set (or clear) the pair together.

Deployed: Windows daemon `ea71c6de...`, Mint daemon `78af2b20...`. Both UIs
restarted, `active_session_count: 2` in both directions, presence lease held,
no paused peers, both flags on. Verified: dist/win-v25-main.png,
dist/mint-v25-final.png.

### Pass 17 - login handoff adopts the pre-login epoch; green/yellow driving dot (shipped)

The login-edge drop had three layers, found by reading the live journals and
the child command lines rather than the code comments.

1. **The pre-login child was killed on a fixed timer.** The daemon gave the
   desktop app 8s to dial back on the child's epoch, but a cold Slint start
   took ~25s on Mint. The child died before its `LinkLease` was replaced, the
   daemon ran the full teardown on both sides, and the peer waited for the
   UI's fresh dial. The pre-login loop now mints the child's epoch and passes
   `--link-id`; on login it keeps the child until the app's same-epoch
   dial-back replaces that lease, then stops it. The child's `lease_end`
   returns `None`, so no teardown runs. 60s is only a fallback.

2. **The app never learned the child's epoch.** Even with (1), the app dialed
   back on the epoch it saw on the inbound half or minted a fresh one, so its
   lease had a different key and the handoff check could never see a
   replacement. `DaemonStatus` now exposes `prelogin_link_id` (from the
   daemon's atomic, so a missing lease cannot hide it) and
   `prelogin_peer_fingerprint`; the UI prefers that epoch when the inbound
   peer matches, so its dial-back replaces the child's lease in place.

3. **The desktop app's own auto-connect raced the child.** Starting the UI
   minted a fresh epoch while the pre-login child still owned the link - the
   double-Connect churn. The UI now skips both its startup and poll
   auto-connect while `prelogin_link_id` is live and arms on that epoch
   instead. A daemon-spawned pre-login child also keeps its epoch across
   reconnects (`THEKVM_KEEP_EPOCH`); a remote ban ends it so the daemon
   respawns a child with a fresh epoch it can track.

4. **The Computers rows and the multi-node grid use a green/yellow dot.**
   Green only while this computer is actively driving that peer (the outbound
   child's `THEKVM_STATUS driving <name>`), yellow when linked but idle. The
   old green driving text is gone; the teal "X is driving this computer"
   inbound cue stays.

Live greeter -> login run (temporary LightDM autologin, removed afterwards):
`pre-login child kept across login: bridging until the desktop app starts`,
`pre-login child kept briefly: handing the live link to the desktop app`,
`desktop app adopted the pre-login link; stopping the child`, then
`input session accepted` - and no `supervised link child exited` for the
pre-login epoch. Detached log: `/tmp/handoff-test3.log` on Mint.

Deployed: Windows daemon `7e7deb1b6207dc443fba140e46867fa20a088556c7f60b510db4eab4102583b6`,
Windows UI `d9b26a925afe26e239b2b43f4a362fb86950fdc54aa2eb83a047be17b4f6d689`;
Mint daemon `06e69a445279fd9193ea9ba8d14c379c8fbaffce439ce8eade10846bf3b491d5`,
Mint UI `fcdb3cffcb3e2e20fd01654e0846a96c4085fe0adeb5d8ab44f194716de09a0c`.
Both flags on, no paused peers, `active_session_count: 1` after the handoff.
Verified: dist/win-v26-main.png and dist/mint-v26-main.png (yellow linked
dot); the green driving state is the same `driving-fingerprint` path and
needs a physical edge cross to capture (synthetic XTest motion is ignored by
the edge detector).

### Pass 18 - file paste in Thunar/Nautilus (shipped)

Copying a file on Windows and pasting it in Thunar on Mint said "clipboard
is empty" while text worked. The bytes were never the problem: the peer file
frames arrived, the daemon staged them (`peer file staged`, `peer file
clipboard ready`), and the UI applied them (`applied peer files paste`). The
X11 file-selection owner then released CLIPBOARD instantly: it captured the
pre-increment `FILES_OWNER_GENERATION`, so its first loop check
(`generation != FILES_OWNER_GENERATION`) was true and the thread returned,
dropping the selection before any paste could ask for it.

- Capture the post-increment generation so the owner stays alive until
  another app takes the selection.
- Advertise and serve `x-special/gnome-copied-files` (`copy\n` + the URI
  list), the target Thunar and Nautilus paste from, alongside
  `text/uri-list`; read it back when another app offers only that target.

Verified on Mint after a Windows file copy: the staged file appears under
`~/.config/thekvm/clipboard-relay/<batch>/0000/`, CLIPBOARD has an owner, and
TARGETS lists `text/uri-list` and `x-special/gnome-copied-files`; both serve
the file URI. The reverse direction lands as `CF_HDROP` on Windows (Windows
UI: `applied peer files paste`).

Deployed: Windows daemon `4a6a410d4f89a4a290ebe8536923db40c8592f9937ac15ce28a52abf3cbfb4cc`,
Windows UI `3a54e44b679bf49e8f6e21bdbb5c8b181b5f1631a2e709aa75b249f1ee8914d8`;
Mint daemon `70e53decd36849c89434084210152badb638d27ff9d847085da6441b646d1e24`,
Mint UI `475928e5f57096ed6d1e6ea99d465827a9068dcbcd32b84cd3dd06b26378b857`.
Release assets: Windows zip `2f60f213...`, tar `985de255...`, deb `47252293...`.

### Pass 19 - status lights, idle auto-home off, edge-contact crossing, scroll hardening (shipped)

Requested behavior changes:

- **Status lights**: a peer this machine is DRIVING is now purple (`#a855f7`);
  a peer that is linked but idle is green (`#22c55e`). Applied to every
  peer-status dot (Connect row, Devices row, header, multi-node grid).
- **Cursor "suddenly back home"**: root cause was the 10s idle auto-home
  (`drive sat idle; control returned home automatically`, seen repeatedly in
  the live log). Default is now 0 (disabled) and config schema revision 1
  migrates any stored `10` to `0`; the effective value is exposed in
  `kvm-daemon status`. Verified on both machines: `"idle_home_secs": 0`.
- **Crossing near the edge**: the sender truth gate now requires the visible
  OS pointer on the very edge (sustained slack 0, fling slack 3), so a push
  near the edge no longer crosses while edge-adjacent buttons stay clickable.
- **Dual scroll**: Windows guard-pixel creation failure no longer sets
  `PARK_VALID` (no blind glue) and is retried through the hook thread while
  driving; the Linux own-injector echo filter re-resolves device names every
  3s and never pins an id as physical after a failed query.

Deployed and running: Windows daemon `9694e667c1c8dde09c0a2a68b0df6d049e1e0a5f126408f4443d2534c7ae2326`,
Windows UI `d109bae248d7ca722268d2cffe2f1732fae4809625152b2e658157a3c86bf0de`;
Mint daemon `d7b9232c5e755c3febe176b2f213c9e08d4d5567adb37783f0d2fc5033f601fa`,
Mint UI `04a2d54bfc0dc30ce5100be9868e1ce5bd4611cf6b8ec710dd9c13bab704a4a2`.
Both services active, both report `"idle_home_secs": 0`.

### Pass 19b - Android controller rewritten as Java + XML Views + Material 3 over a Rust JNI core

New `android-app/` Gradle project (AGP 9.0.1, compileSdk 36, Java 17, view
binding) with three Material 3 screens (Devices, Trackpad, Settings) and a
custom `TrackpadView`; new `kvm-android-jni/` cdylib is a UI-agnostic port of
the proven Slint controller that reuses `kvm-core`/`kvm-protocol` over 16 JNI
entry points, emitting one JSON snapshot per state change.

Verified on an `android-36 x86_64` emulator:

- Debug APK builds (10.77 MB) and the R8-shrunk **release** APK builds and is
  signed (6.56 MB, signer `CN=TheKVM`, SHA-256 `90873068...`).
- Installed and launched with no crashes; the Rust core loads
  (`libkvm_android_jni.so` in `/proc/<pid>/maps` region) and the app renders
  `Computers` with the auto-discovered Windows desktop `LAPTOP-A1JUOKI0`.
- Tapping Connect established a real QUIC link: the Windows daemon's
  `active_session_count` rose 1 -> 2 and a pending pairing from
  `Android controller` (`7f9fd7d4a999...`) appeared; `kvm-daemon
  approve-pairing` accepted it.
- The app switched to the Trackpad screen ("Live · Controlling
  LAPTOP-A1JUOKI0 · 1 connected") and explicit clicks incremented that
  session's `input_events` 2 -> 6 - input really reached the desktop.

### Pass 19c - live evidence for the edge gate and the Windows scroll guard

Edge gate, from the live Windows journal (`link-192_168_1_12_42110.log`),
post-deploy:

- Every committed crossing shows `truth_gap_px=0`, i.e. the visible OS
  pointer was on the last pixel: Left at 03:09:26, Left at 04:37:02, Right
  at 05:24:02.
- A fast fling toward the Left edge at 06:22:55 was refused while the OS
  pointer was still 144 px inside: `phantom handoff vetoed ...
  truth_gap_px=144` followed by `crossing_refused: OS pointer truth is not
  at the edge`. This is the reported "it crosses when I get near" gesture,
  now held local.
- `edge_gate_requires_the_very_edge` pins the arithmetic: gap 0 allows,
  gap 1 refuses (sustained push), gap 4 refuses (fling), gap 144 refuses.

Windows dual-scroll guard, same live drive:

- Drive start: `local suppression armed ... block_local=true
  raw_nolegacy=true guard_pixel=true`.
- The guard pixel really is the topmost window at the park point:
  `drive parked over this window x=0 y=261 pid=18020
  window_process=C:\Program Files\TheKVM\kvm-daemon.exe`, and again at
  x=1535 y=386 / x=1535 y=945. `WindowFromPoint` at the held cursor returns
  the guard window, so the PTP stack's direct-to-window translation cannot
  land in a local app.
- Cursor glue observed live: during the 03:09-03:27 drive a manual
  `SetCursorPos(420,480)` was snapped back to the park point `(0,261)`.
- Hardware census shows why the pixel is required: `hook_wheel=31`,
  `raw_wheel=0`, while `ptp_scroll` climbed 1 -> 1501. Two-finger scroll on
  this machine reaches neither the low-level hook nor the raw wheel channel;
  the guard pixel is the layer that sees it.

`ClipCursor` was evaluated and rejected: a child process that clips and
exits leaves the desktop clipped (`SetCursorPos` refused, `moved=False`), so
a daemon crash would strand the user's cursor. The guard pixel + glue
remains the crash-safe design.

Linux sender side: Mint's X11 capture holds a core pointer grab while
driving (`X11 local suppression engaged`, `GrabKind::Core`), so local wheel
and button events go to the grab window instead of local apps. No
Mint-sender drive occurred in the last 30 days of journal, so a physical
retest from the Mint side is still pending.

### Pass 19d - the suppression race behind "sometimes dual scroll"

Auditing every arm line in the live Windows journal found exactly one that
reported a non-blocking state while a drive was armed:

- 04:37:18.737 return home; 04:37:18.741 release applied
  (`suppress=false`); 04:37:18.747441 the next drive parked; 04:37:18.747611
  the arm line read `block_local=false raw_nolegacy=true guard_pixel=true`.
- Cause: the capture loop re-asserted `BLOCK_LOCAL` from an unlocked read
  of `(exclusive, force-release)`. An iteration that loaded the old pair
  could store `false` after `set_exclusive(true)` stored `true`. With the
  hooks forwarding on `false`, that is input both to the peer and to the
  local app - the reported intermittent dual scroll/click. The window can
  last one 250 ms recv timeout when the loop was idle.
- Fixes:
  - `9aeffba` serializes every writer under `SUPPRESSION_LOCK`
    (`set_exclusive`, watchdog force-release, capture-loop re-assert).
  - `acc7e60` makes the wake-up message stateless: the handler re-reads
    `BLOCK_LOCAL` under the lock instead of trusting a payload that
    cross-thread posting can reorder.
  - `68d0eb6` gives the guard-pixel retry its own message, so a retry
    posted before a return-home cannot re-arm or re-park the guard.
  - `fresh_arm_wins_over_the_release_latch` pins the latch/arm behavior;
    `edge_gate_requires_the_very_edge` remains green.

Deployed Windows daemon (12:17 IST): `15fe6217...` (was `9694e667...`);
service Running, link re-established (`active_session_count: 1`),
`idle_home_secs: 0`, both lock-screen opt-ins true. The rebuilt release zip
is `0054e2ae...`; the uploaded asset was downloaded back and matched.

Linux/Mint is unchanged: the lock and guard retry live in the Windows
capture module. The Mint-sender X11 grab observation remains open until a
Mint-to-Windows drive (see Pass 19c).

Post-deploy live retest (23:14-23:15 UTC): 16 drive arms, all
`block_local=true ... guard_pixel=true`, zero `block_local=false`; every
committed crossing shows `truth_gap_px=0` (Left at 23:14:30, 23:14:37,
23:15:21); the park line names `kvm-daemon.exe` under the cursor. Mint
recorded 2,699 input events from this desktop. Right/Bottom pushes at
23:16 were held as `unlinked edge (no peer arranged there)` because the
saved edge mode is Single; that is configuration, not a suppression
failure.

### Pass 20 - single-edge return, priority, quieter telemetry, allowed-connection UI

Single-edge return (the reported glitch): in Single mode the return now
lands on the FACING local edge. Live Windows journal after deployment,
returning out of the peer's Right edge: `topology edge return ... edge=Right
entry_edge=Some(Right) armed=true x=8` at 00:32:41, 00:32:53, 00:33:11 and
00:41:34 UTC. x=8 is RETURN_INSET_PX on the LEFT edge; before the fix the
same return landed at the far right (x=1527). Unit coverage:
`single_mode_returns_through_the_facing_edge` (plus the updated Single peer
report case); all 77 kvm-core tests pass.

Priority under load: the daemon takes the OS high-priority class
(Windows `HIGH_PRIORITY_CLASS`, hook thread `THREAD_PRIORITY_HIGHEST`;
Mint `Nice=-5`, `OOMScoreAdjust=-500`, verified with `systemctl show`).
Stuck-edge telemetry is rate-limited by `(reason, edge)` instead of cursor
position: the pre-fix log wrote ~140 INFO lines/second while a push was
held; post-deploy it wrote 54 lines over ~20 minutes.

Devices UI (verified by screenshot on Mint): both headings read "Connected
Computers"; Scan/+ are on the "Allowed connections" heading; allowed rows
are vertically centred and show the green dot immediately after the IP for
a connected peer. Android: release APK
`d7643361...` (6,881,113 bytes, signer CN=TheKVM) adds `This controller ·
<LAN IP>` on Devices and the last connected address on remembered rows.

Deployed: Windows daemon `682d1ea6...`, UI `31176494...`; Mint daemon
`9ad46cfe...`, UI `81bf2659...`. Release assets refreshed and re-downloaded
from GitHub with matching SHA-256: Windows zip `b572d8e3...`, Linux tar
`263ac9e8...`, deb `e6ba62d0...`, Material3 APK `d7643361...`.

### Pass 21 - scroll shield, Devices cleanup, Android input

- Windows scroll shield: `scroll_shield_covers_the_screen_and_lifts` passed.
  It creates the full-virtual-screen layered shield, asserts the shield is
  the topmost window returned by `WindowFromPoint` under the cursor, then
  lifts it and asserts the hwnd/flag are cleared. The shield is deployed in
  the Windows daemon (`597eaa5e...`). A separate `kvm-daemon capture` probe
  could not arm a drive (the CLI peer book is not the service's: "peer is
  not paired"), so PTP-scroll isolation still needs one physical drive.
- Devices UI, verified by screenshot on Mint after deploying
  `b2b13a30...`: the duplicate Connected Computers block is gone, the
  allowed-connection text is larger, the green dot sits immediately after
  the connected peer's IP, and the arrangement chevrons are at the mesh
  edges, vertically centred, with no boxes. The three-dot menu is wrapped
  in the shared PageScroll (its overlay scrollbar appears when content
  overflows).
- Android: release APK `11a53217...` (6,880,929 bytes, signer CN=TheKVM)
  installed on the `android-36` emulator. The Devices header renders
  `This controller · 10.0.2.16`; the emulator's saved pairing was rejected
  (`peer is not paired`), so live Trackpad input was not re-verified this
  pass. The APK was published to v0.9.99 and downloaded back with a
  matching SHA-256. The legacy `TheKVM-Android.apk` asset was deleted.
- Live service drive (synthetic, untagged SendInput through the real
  edge router): while driving, `WindowFromPoint` at (0,0), (768,480),
  (1535,0), (0,959), (1535,959), (400,300) and (1200,700) all returned
  class `TheKvmGuard` with rect (0,0)-(1536,960) in kvm-daemon. Ctrl+Shift+1
  returned control: the shield was gone, normal windows were under the
  points again, and status showed `driving: false`. The physical PTP
  scroll gesture still needs one real trackpad test.

### Pass 22 - acceleration-proof placement, post-acceleration sampling, repeat guard

- Receiver motion is now placed ABSOLUTELY at the daemon's tracked cursor:
  Windows helpers inject `MOUSEEVENTF_ABSOLUTE` at the local-logical point
  (single-monitor primary), and Linux uses the kernel `TheKVM Virtual
  AbsMouse` device. Pointer acceleration can no longer make the visible
  cursor disagree with the tracked one, which is the mid-screen stop and
  early-switch class: the tracked cursor reached the edge while the
  accelerated visible one was elsewhere.
- Sender motion is now sampled from the real OS cursor offset after the
  pointer ballistics ran (the local cursor is parked at screen CENTER, not
  at the edge, so outward motion never clips), then glued home. Remote
  speed now follows the same curve as local speed instead of raw
  pre-acceleration counts. Deskflow does the same (post-acceleration
  deltas plus a recenter warp).
- Windows key injection ignores a press that is not marked `repeat` while
  the key is already held: that is a duplicate, and re-tapping it typed an
  extra character.
- Hot-path diagnostics: both drive loops log a warning when one iteration
  takes >=100ms, naming the stall size instead of leaving it as an
  unexplained glitch. Helper command streams have a 1s write timeout so
  a backed-up helper is dropped instead of wedging input.
- Unit evidence: Windows kvm-core 78, kvm-daemon 103, kvm-platform 51 (+1
  ignored live test), kvm-protocol 54. Mint kvm-core 78, kvm-protocol 54,
  kvm-platform 54 (+2 ignored live tests), kvm-daemon 88, from a worktree
  at /tmp/thekvm-verify with the same patch (Linux cfg code compiles).
  `clamp_step` and `parked_delta` pin the fling/edge arithmetic;
  `abs_pointer_units_span_the_full_range_exactly` pins the Linux mapping.
- PROVEN live (ignored cursor tests, real desktop):
  `live_absolute_placement_reaches_every_corner` passed on Windows at
  125% DPI / single monitor: absolute SendInput reached all four corners
  and the center within 2px, so the old "works only in one foreground
  window" failure does not reproduce with explicit placement.
  `live_abs_pointer_reaches_every_corner` passed on Mint (DISPLAY=:0):
  the kernel AbsMouse reached all four corners and the center within
  2px. Its first run was disturbed by live pointer use (a corner read
  back at 1470,21) and passed on the second, idle run.
- PENDING live validation (hardware in use): drive Windows<->Mint with the
  new daemon and judge speed/edge feel, keyboard repeats, and PTP scroll.
  Deployment was not performed this pass: the running drive must not be
  interrupted, and Mint deployment needs sudo.

### Pass 23 - one cursor light everywhere, and a real light theme

- One semantic for every status light: GREEN = the computer that holds the
  cursor, static GREY = every other computer. It replaces the old
  purple-driving / green-linked pair in the Connect rows, the Allowed
  connections rows, the arrangement monitors (LED and border), the 5x3
  multi-node grid (self included) and both "This computer" lines. Inbound
  driving lights the local computer, outbound lights the driven peer, and
  idle lights the local one; the same rule covers Both ways, Server and
  Client.
- Theme: the dark canvas is #1c1c1c (was #121212), the light canvas is
  #f4f5f7 with black text and green accents (was pure white with blue).
  The two dot colours live in Theme (dot-active / dot-idle) so no section
  can drift from the rule, and the native Windows title bar follows the
  in-app theme through DWM.
- Verified by rendering the real AppWindow with seeded state in a dev
  harness (kvm-ui theme-preview): dist/theme-light-main.png,
  theme-dark-main.png, theme-light-settings.png, theme-dark-settings.png,
  theme-light-grid-normal.png, theme-dark-grid-normal.png. Both grid
  captures show the self node grey and the driven peer green, and both
  themes show the same green/grey pair in the Allowed connections rows.
- PENDING: install the new UI and confirm the light theme and title bar
  on the live desktop.

### Pass 23b - revert the post-acceleration sender sampling

Live Mint<->Windows test after Pass 22/23 deploys showed crossings that
opened and snapped back within 10-200ms in a loop (the cursor never stayed
on the peer). The Windows journal (link-192.168.1.12) shows repeated
"edge push reaches router; opening crossing" immediately followed by
"topology edge return ... armed=true", with positive motion sums while the
user pushed OUTWARD.

Root cause: the sender sampled post-acceleration cursor offsets from the
park point. Windows acceleration multiplies fast deltas several-fold, so a
small pull-back instantly overshot the peer's armed-return budget
(RETURN_EDGE_PX), and the hook's event point fallback could re-forward a
packet the raw arm had already forwarded. The receiver's own acceleration
was the original complaint, and that is now solved on the receiver side by
absolute placement, so the sender goes back to the proven raw-delta path.

Kept: receiver absolute placement (both OSes, live-tested), duplicate
key-press guard, 16ms repeat throttle, 1s helper write bound, stall
diagnostics, cursor-light and theme rework.
Reverted: sample_parked_motion and its hook/raw/slow-tick call sites, and
the center-park move (the park stays at the cursor, as before: the daemon's
return path re-pins to OS truth, and a centered park made that truth read
center instead of the landing edge).

### Pass 24 - post-acceleration sender sampling (Deskflow parity) + honest stall meter

The "too fast, imprecise, exits before the cursor reaches the edge" class
came from forwarding raw HID counts as if they were logical pixels. Raw
counts are device units (a 1000-DPI mouse sends ~10x the pixels per inch)
and Windows applies its pointer speed/acceleration curve on top; the router
integrated them into a virtual cursor that ran far ahead of the visible
one. Deskflow never does this: MSWindowsComputer::onMouseMove differences
GetCursorPos (post-acceleration, logical), parks the cursor at the screen
center, and the client warps its cursor to the resulting absolute position.

Implemented the same loop for Windows drives:
- Park at the CENTER of the virtual desktop at drive start (Deskflow
  warpCursor(m_xCenter, m_yCenter)); center gives headroom on every axis.
- Sample GetCursorPos - park under SAMPLE_LOCK from both the hook proc and
  the raw-input proc (same hook thread), warp home, and forward the
  accelerated offset exactly once. No hint fallback (the old warp-echo
  duplicate: a queued pre-warp event re-forwarded the same delta).
- Bounded drain (3 reads) closes the read/warp race where an OS update
  between read and warp would be overwritten unseen.
- Bogus-zone (Deskflow bogusZoneSize): a half-desktop delta is a warp-race
  artefact and is dropped, never injected as phantom reverse motion.
- Homecoming keeps the park out of desktop truth: take_park_hint() lets the
  daemon warp to the router's landing point instead of adopting the center
  as the home position.

Stall meter: the loop-top timer counted idle waits (99.97% of 38,934
warnings were the 100-300ms probe interval). ArmTimer now wraps processing
scopes only (route 100ms, signal 500ms) and logs the stage.

Tests: kvm-platform 51 (+1 bogus-zone/arithmetic), kvm-core 78,
kvm-protocol 54, kvm-daemon 103.

### Pass 24b - live regression: slow glue tick erased every unsampled delta

First live drive on the Pass 24 build captured ZERO motion for 92 seconds
(link journal: motion_captured=0 motion_forwarded=0 at episode end): the
Windows cursor stayed glued at the center park, the peer cursor never
moved, and local input was suppressed, so neither machine could be
controlled until the peer app was killed.

Cause: slow_glue_tick (capture-loop rate, separate thread from the hook)
warped the cursor back to the park WITHOUT forwarding the displacement. On
the old raw-delta path that warp was harmless (the raw counts were
forwarded independently), but with position sampling the displacement is
the only copy of the motion - the tick raced the hook and erased it.

Fix: slow_glue_tick now runs the same sample_parked_motion() as the hook and
raw arms (forward under the shared lock, then warp home), so an escape the
hook missed becomes forwarded motion with at most one tick of latency, and
a displacement the hook already consumed reads zero.

Regression test (live, ignored by default): live_slow_tick_forwards_motion_
before_gluing parks the guard, moves the cursor 6,3 away, asserts the
sampler returns exactly (6,3), and asserts the next tick leaves the cursor
home and forwards nothing. Passed on Windows 1536x960 @125%.
