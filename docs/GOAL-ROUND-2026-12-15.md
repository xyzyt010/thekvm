# Goal round 2026-12-15 — service/startup, symmetry, Linux clipboard/lock, LVGL parity

## Windows service & startup (from the banner screenshot)
- **ERROR_PIPE_BUSY (231) misclassification fixed**: `classify_control_error`
  now maps raw OS error 231 to a new `ControlFailure::Busy`. The poll loop
  keeps last-known connected/session state, logs throttled, and only after
  60 s of continuous busy raises the restart banner — no more false
  "Daemon not started: All pipe instances are busy" against a healthy service.
- **Start service actually recovers**: `start_machine_service` now runs
  `sc config TheKVM start= auto` before `sc start` (a service left
  `start= disabled` by an older build's Quit could never be started —
  error 1058 was the "button does nothing"), in one elevated shell, then
  poll-waits up to 15 s for RUNNING. `restart_machine_service` poll-waits
  for STOPPED instead of a fixed 2 s sleep, same enable+start.
- **Never without the service**: `ensure_user_daemon` gained the Windows
  guard Linux already had — when the packaged `TheKVM` service is
  installed it refuses to spawn a user-session daemon (split identity,
  port 42110 fight, pipe-pool stacking). Dev machines without the service
  still spawn as before.
- **Banner alignment**: cross-axis centring was a no-op comment
  (`alignment: center` centres only the main axis). Banner now pads
  5 px top/bottom (centres the 24 px button in the 34 px strip) and both
  texts take full inner height; spinner slot full-height centred.
  Settings gear button optically centred (y 3px → 7px in its 52 px row).
- **Startup speed**: de-race jitter 250–1450 ms → 0–300 ms with 150 ms
  follow checks; poll backoff 15 s → 5 s after 10 failures; UI relink
  first retry 20 s → 2 s; daemon episode handshake bounded to 3 s
  (`open_episode_stream` wrapper) so a peer queueing approval can no
  longer hang a dial forever.

## Symmetry, shutdown detection, same-IP identity
- **UI "Live" now expires**: when a verified child's relay reports
  `waiting` (peer vanished, child in reconnect backoff forever), the UI
  clears verified state immediately — button reads "Connecting…",
  roster stops claiming Live against a powered-off peer, and re-verifies
  by itself when the peer returns. Previously nothing cleared it (child
  process never exits during backoff).
- **Fingerprint-first roster**: linked-peer matching now keys on the
  peer fingerprint learned from daemon Status sessions
  (`SESSION_PEER_FP`), falling back to dialed address only before any
  session is seen. Address-heal/DHCP flapping no longer drops the
  roster to Idle mid-link. Trust was already fingerprint-keyed
  (TLS pinning rejects a different device at the same IP; unpinned
  Hellos are rejected) — verified in code, unchanged.
- **Zombie child slot**: `child_running()` now probes `try_wait()` —
  a dead-but-unreaped child no longer blocks follow-link transitions
  and dial-backs.
- Receiver leases were already sound (QUIC idle 15 s, app lease 45 s);
  the visible stale-connected bug was the sticky UI flag above.

## Dots + button text (all four UIs)
- Status dots are now **bullseyes** everywhere (production, Alt-A,
  Alt-B, LVGL): grey outline ring + inner filled dot (white dark /
  dark-grey light) with a clear gap; idle = hollow ring alone.
  Production: 8 sites converted to nested ring+inner. Alt-A `StatusDot`,
  Alt-B `Dot`, LVGL `ui_widgets_dot_state` likewise. Verified live in
  production screenshot and Alt captures.
- Connect/Disconnect button: `session-active && !session-verified`
  now reads **"Connecting…"** (production + LVGL mock settle state);
  "Disconnect" only once verified.

## Linux: clipboard files, double-click, lock/greeter
- **Baseline-eating bug (root cause of first-copy/file-copy loss)**:
  clipboard polls consumed their CB-01 baseline on first *sighting* —
  when the clipboard was empty at spawn prime (Linux polls error with
  no owner), the first real user copy became the baseline and its
  fingerprint then suppressed it forever. All three flavour polls
  (text/image/files) now consume the baseline on first *poll*.
- **Single-leg election (files)**: when the UI supervises a connect
  child, the child agent skips the files leg both ways — the UI relay
  is sole sender, sole applier (fixes the live-verified echo where Mint
  re-offered Windows' own staged file back). Text keeps both legs
  (identical content dedups on the wire). Unsupervised (greeter/headless)
  children keep the agent leg.
- **gnome-target refusal burn**: `read_file_list_os` now settles a
  target immediately on a `property == None` SelectionNotify refusal
  instead of burning the full 400 ms — Thunar/Nautilus
  `x-special/gnome-copied-files`-only owners read on the first try.
- **Pending file copy**: a suppressed URI-list text now arms a pending
  state that polls the files leg every tick (3 s expiry, loud warn)
  instead of losing the copy when the first conversion lags.
- **Folder copies** no longer vanish silently: they log a clear warn
  (folders are not transferred as files yet) and leave the peer
  clipboard untouched. Recursive folder transfer is future work.
- **Relay URI decoder deduplicated** onto the platform decoder
  (localhost/comment handling).
- **Serve-forward drops are loud** (WARN with generation/kind/cap).
- **Double-click**: Linux uinput injector no longer de-duplicates
  button transitions against held state — a lost release upstream made
  it deterministically eat the second press (one click seen). No
  debounce/coalescing existed anywhere else (verified by audit).
  Sender-side motion-drain time-slicing remains a noted follow-up;
  arrival-time double-click windows (250 ms GTK) are the residual risk.
- **Lock detection (Mint/Xfce)**: exact-phrase locker matching
  ("is active" but never "is inactive" — the substring bug read the
  unlocked state as locked). Added MIT-SCREEN-SAVER query
  (`kvm_platform::clipboard::x11_screensaver_active`) as the signal
  that works from the `thekvm` service user (light-locker never sets
  logind LockedHint and answers only on the session bus); the UI's
  existing `xhost +SI:localuser:thekvm` grant enables it, including
  after sleep/resume with the UI closed. Saver ON reads as locked.
- **Greeter child observability**: pre-login child stderr now pipes to
  the journal instead of `/dev/null` (boot failures were invisible).
  Note: outbound greeter clicks still need the user's physical test
  (restart → LightDM greeter → push edge to Windows), as does
  lock-with-UI-closed admission and sleep/resume.

## Drag-and-drop (honest status)
- Held-button edge crossing already carries state: `PointerHandoff` +
  `StateSync` at handoff presses the held button on the peer, so
  window drags and text-selection drags continue across the edge;
  return home sends `ReleaseAll`. Verified in code; physical drag
  test is the user's.
- **True file drag-and-drop is NOT implemented** (no OLE↔XDND bridge
  exists). A file dragged from Explorer/Thunar cannot complete a
  native drop on the peer. File *copy/paste* (the working path,
  confirmed by the user Win→Linux and now fixed Mint→Win) is the
  supported transfer. A real bridge needs new wire messages
  (drag-enter/motion/drop + file bytes via the existing Files
  channel) — designed here as future work, not faked.

## LVGL (DESIGN C) parity pass
- **Fonts**: TinyTTF system sans (Segoe UI / Consolas / Segoe UI
  Symbol) at exact Slint px sizes and true weights via `th_font()`
  (cached, Montserrat fallback). DPI event-density correction
  (SDL multiplies Win32 coords by display density — clicks drifted
  bottom-right; now divided out, fonts scale by drawable ratio).
- **Shell**: tab bar + permanent status bar replaced by the Slint
  navigation — 52 px title (27/800) + Settings button header on main,
  Settings as a pushed view with back header (26/800) + centred
  264×36 Devices|General segmented pill, Guide as pushed view with
  back chevron (returns to its opener), transient 7 s notice strip.
  `--screen=devices` opens Settings on the Devices segment.
- **Theme**: exact Slint tokens (#1c1c1c one canvas, #323232 borders,
  #262626 hover, #4a4a4a strong, accent family), no card shadows.
- **Connect**: 36 px control family (Scan 86×36, dropdowns 36, role
  140×36, Connect 118×36), 13 px scan/explainer lines → arrow,
  "Connecting…" interim state, scan "…" cycle fixed, demo button
  removed, bullseye dots (10 px, bold numbers, left-packed address),
  Android dash rows already present.
- **Settings**: flat Slint layout — 36 px toggle rows at 17 px,
  48×28 switches, flat name/clipboard rows, Allowed devices 48 px
  rows (22/700 index, 17/600 name, 32×32 overflow), renumbered 1..3.
- **Devices/MonitorCard**: 160×118 Slint anatomy (title 11/800 ls1,
  name 15/700, 3 px bars + chevrons, bottom-centre LED, dimmed =
  55% opacity), sticky selection paint removed.
- **Pairing**: sentence-case amber headers, code 29/800 ls6,
  Allow 96 primary / Deny 96 secondary (no red), outgoing
  Codes-match/Cancel 110, checkbox default-checked, content-height card.
- **Input**: wheel scrolls the scrollable ancestor directly (LVGL's
  enc_diff path no-ops until first press); keyboard indev with default
  focus group (Tab/arrows/Enter, TEXTINPUT typing into textareas,
  accent focus borders) — verified via posted-message probes
  (Tab focus + notice + scroll-to-focus all fire).
- **Guide**: 27/800 titles, 15 px bodies, 36 px footer
  (Back 84 disabled on p0 / Skip 92 / Next 84→150), radar timer paused
  off page 0.
- Still deferred (audit items, next segments): custom dropdown popup
  with captions/icons, arrangement mesh arrows/chevrons/settle
  animation, inline pairing surfaces + floating banners, guide
  numbered-circle steps + MonitorCard diagrams, spinner arcs in
  Connect/Scan slots, overflow menu/details/delete/rename, discovery
  sheet, hover cursor shaping, light theme, custom overlay scrollbars.

## Deploys this round
- Windows: daemon `C4B00F15…`, UI `BF5CF40F…` (setup-verified).
- Mint: daemon `2E1F387F…`, UI `3A2EB4FB…` (deploy-script verified),
  then a clipboard-baseline rebuild on top of those (see below).
- Assets refreshed under tag `v0.9.99`: zip `5238b18c…`, setup
  `0904cbc2…`, tarball `07ccbbdc…`, deb `9af5e605…`, APK unchanged
  `54cc6e3c…`; `SHA256SUMS.txt` regenerated and uploaded.
- Pre-existing test fix: `live_topology_config_hot_applies_mode_and_placement`
  expected Single to round-trip through config load; Double-only
  forcing (earlier round) broke it — updated to Double-only reality.
  Daemon tests 114/114, LVGL ctest 5/5.
