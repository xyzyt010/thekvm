# Round 17 (2026-12-18) — smooth motion restored + multi-address display

Request: newer builds felt glitchy/slow/unsmooth compared with the older
Deskflow/MWB-like motion build, and one device reachable on LAN and
Tailscale must show both addresses joined with `" | "` (including
"This computer"). Everything newer must stay, and a new release goes out.

## Smoothness regression: root causes and fixes

### 1. Linux session/lock probe was blocking the Tokio runtime (primary cause)

Live evidence on the Mint receiver (deployed round 13b):

- `journalctl -u thekvmd` contained **2735** `receiver input loop
  stalled; injected input was delayed` warnings since Dec 17 00:00,
  recurring every ~3.5 s with `stalled_ms` 1320–1870 ms, including
  during an active remote drive (e.g. 2026-12-17T20:35:15…20:36:18 and
  20:52:29/32/36 UTC).
- Cause: the Linux pre-login supervisor loop wakes every 2 s and
  called `interactive_session_active()` and `screen_locked()` inline on
  a Tokio worker. Both called `loginctl list-sessions --no-legend` and
  then spawned `loginctl show-session` for **every** session. This Mint
  host had accumulated 132 (later 152) leaked `closing` sessions:
  measured 1.26 s just for the per-session `show-session` loop
  (`132` subprocesses), plus locker queries and X11 screensaver checks
  ≈ 1.5 s. The 2 s sleep + ~1.5 s block is the exact 3.5 s stall
  cadence, starving the receiver input task and freezing injected
  motion for 1.5 s each cycle.
- Fix in `kvm-daemon/src/service.rs`:
  - `linux_logind_active_sessions()` parses the STATE column from ONE
    `loginctl list-sessions --no-legend` call; only `active` sessions
    are inspected with `show-session` (2 on Mint).
  - One combined `linux_session_state_now()` returns both
    `interactive_human` and `locked` (logind LockedHint, locker commands
    with a single spawn each, X11 MIT-SCREEN-SAVER), cached 500 ms.
  - The pre-login supervisor only probes when pre-login control is
    configured AND the app is absent; the probe runs in
    `tokio::task::spawn_blocking`. Admission gates use the same
    blocking-worker call.
- Live verification after deploy: Mint `loginctl` probe is 0.04 s
  (`list-sessions`) + 0.05 s (`show-session` for active sessions);
  **zero** `receiver input loop stalled` warnings since the deploy; an
  input session on the new daemon applied 140 motion frames over 9 s
  with no stall line.

### 2. Windows capture-helper CursorPos relay taxed every motion event

Round 14 added a per-event `CursorPos` frame to the Windows SYSTEM
capture helper (GetCursorPos + DPI math + JSON + extra IPC frame +
mutex lock before every `Input` frame). Only the Session-0 service
controller consumes it; the normal UI-child reader parsed and dropped
it, so normal Windows→peer motion paid double IPC frames and extra
syscalls per event (a regression on top of the smoothness round).

Fix in `kvm-daemon/src/windows_helper.rs`:

- New `HelperMessage::EnableCursorPos { enabled }` control frame.
  `ServiceCaptureProxy::create()` (service controller) opts in; the
  normal UI-child capture backend never does.
- The helper emits `CursorPos` only when opted in, only while NOT
  driving (`exclusive == false`; the controller ignores it mid-drive),
  and at most ~30 Hz. Normal desktop capture pays nothing again.

### Preserved smoothness machinery (unchanged, verified in source)

- Banked sub-pixel physical→logical hook deltas at 125% DPI
  (`kvm-platform/src/capture.rs`, untouched since the smoothness
  round), `timeBeginPeriod(1)`, token-bucket/overflow travel banking,
  3-move fold cap, absolute receiver placement, 700 ms stall detector
  with truthful logs, watchdog suppression gating, 5/5 neutral speed
  sliders.

## Multi-address display

- `kvm-protocol/src/discovery.rs`:
  - `scan()` dedupes replies by `(fingerprint, source IP)` instead of
    fingerprint alone — one device answering on LAN and Tailscale
    returns an entry per address.
  - `local_ipv4_addresses()` enumerates non-loopback, non-link-local
    IPv4 addresses on real interfaces (skips docker/veth/bridge/VMnet/
    vEthernet/WSL/tun/tap/ZeroTier/WireGuard), ordered LAN private
    (10/8, 172.16/12, 192.168/16) first, then Tailscale/CGNAT
    (100.64.0.0/10).
  - `ordered_unique_addresses()` dedupes by host, orders LAN first then
    CGNAT, stable numeric inside a class.
- `kvm-ui/src/main.rs`:
  - `scan_lan_devices_full()` groups replies by fingerprint into ONE
    row; label shows `name | role – addr1 | addr2`; updates the
    discovered-address map used by the roster.
  - `merged_display_address()` merges the book/session address, the
    discovered addresses, and the live dialed session address for the
    same fingerprint, joined with `" | "`.
  - Applied to: This computer (`local_display_addresses`, default-route
    LAN pinned primary for the invite/QR), Connect roster, Connected
    Computers, Settings allowed connections, details card, Android
    controller rows, and discovery labels. Pure helpers unit-tested.
- LVGL mock (`uis/lvgl/src/backend_stub.c`): This computer and Studio-PC
  carry dual addresses for parity; rebuilt, ctest 6/6.

## Tests

- `cargo test -p kvm-core`: 93 passed.
- `cargo test -p kvm-protocol`: 62 passed (incl. new ordering/filter
  tests).
- `cargo test -p kvm-ui`: 19 passed (incl. merge + primary ordering).
- `cargo test -p kvm-daemon`: 134 passed (incl. loginctl active-session
  parser test).
- `cargo test -p kvm-platform`: 63 passed, 3 ignored live tests.
- LVGL ctest: 6/6 on `build-fresh` Release.

## Deploys

- Mint final binaries (SHA-256):
  - `/usr/bin/kvm-daemon` `efa147511821df9c39c13f0a27d25928f2bbb8276a9998ec7ab0fd8827b9b45e`
  - `/usr/bin/kvm-ui` `257c1aab6f260155782b5300db043a47cf534e30fa2bd7951eaaf4488217208b`
  - Post-deploy live screenshot (`dist/_mint-ui-round17b.png`): This computer
    row reads
    `0. This computer – hs01-Lenovo-YOGA-730-15IKB – 192.168.1.12:42110 | 100.90.53.28:42110`
    (LAN first, Tailscale second; the ZeroTier `zt*` virtual interface
    `10.134.47.142` is filtered out), with LAPTOP-A1JUOKI0 connected both
    ways. Zero `receiver input loop stalled` warnings after deploy.
  - Initial post-build screenshot (`dist/_mint-ui-round17.png`) caught the
    ZeroTier address leaking through the pre-filter build; the
    `zt`/`zerotier`/`wireguard`/`wg`/`tun`/`tap`/`utun` virtual-name filters
    and its unit test were added in response.
- Linux assets built on Mint from the same final binaries:
  - `TheKVM-Linux-x86_64.tar.gz` `448b0983e2a3166becdd15de72a582086fef094c991c6b521ecc5c890b815850`
  - `thekvm_0.9.99_amd64.deb` `5b1342d0c2e44c8a922ae8e2b8191f029e5e94f7f1b7ee8d47a9d31d80694876`
- Windows final binaries (SHA-256):
  - `kvm-daemon.exe` `93ca4362b6d9477833fca2ea341d4c4d68a464fa3cfd5d695603d10931c9c3fd`
  - `kvm-ui.exe` `6dc845e872a669136c2db0a98596cd331382ba7aa1a4ef9e18039202c23412fa`
  - Installed to `C:\Program Files\TheKVM` via elevated
    `dist/_deploy-round17b.ps1` (hashes verified); service `TheKVM`
    Running/Automatic; UI launched 04:55 local, `WM_SETICON applied (small
    32px + big 128px)` logged. Link established both sides at epoch
    `13969293166122196389`; Windows link log shows edge-ready and healthy
    60 s census, Mint link log shows the same epoch with X11 capture armed.
    Inbound links were correctly refused while the UI was closed
    (`incoming link refused: the local TheKVM app is not running`), then
    accepted once the UI lease landed.
- Windows assets:
  - `TheKVM-Windows-x86_64.zip` `726d657ec4b194d2c73d0bd03be167eba567972f32d74b9824ce1ee964ea1b39`
  - `thekvm-0.9.99-setup.exe` `c61ee897705f40e9c84c15d7cadab81794ba5c9c93dc185d84526ccb8ad0f491`

## Remaining physical verification (user hardware)

- Feel of Windows↔Mint slow/fast motion (should now have no periodic
  1.5 s freezes), edge crossings both ways.
- Mint UI "This computer" row shows `LAN:42110 | Tailscale-IP:42110`
  (e.g. `192.168.1.12:42110 | 100.90.53.28:42110`); Windows UI shows
  the single LAN address.
- Same checks after restart/sleep/lock screen as previously listed.
