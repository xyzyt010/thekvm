<p align="center">
  <img src="packaging/windows/assets/logo.png" width="112" alt="TheKVM logo">
</p>

# TheKVM

[![CI](https://github.com/xyzyt010/thekvm/actions/workflows/ci.yml/badge.svg)](https://github.com/xyzyt010/thekvm/actions/workflows/ci.yml)
[![Latest release](https://img.shields.io/github/v/release/xyzyt010/thekvm)](https://github.com/xyzyt010/thekvm/releases/latest)
[![License: GPL-3.0-or-later](https://img.shields.io/badge/license-GPL--3.0--or--later-blue.svg)](LICENSE)

**One keyboard and mouse for all your computers.** Slide the cursor off
the edge of one screen and it continues on the next — Windows ↔ Linux,
Linux ↔ Linux, Windows ↔ Windows, in a line or a 2-D grid of 3, 4, or
more machines, at login screens too. Authenticated QUIC transport,
fingerprint-pinned pairing with a six-digit comparison code, clipboard
sync, and a native-feel input path (strict edge entry/exit, smooth
trackpad scrolling, exact keystrokes) on every supported OS.

| Windows | Linux Mint |
|---|---|
| ![TheKVM on Windows](docs/assets/windows-main.png) | ![TheKVM on Linux Mint](docs/assets/linux-mint-main.png) |

## Install — 60 seconds

### Windows 10/11 (x86_64 or ARM64)

Download **`thekvm-<version>-setup.exe`** (or `…-setup-arm64.exe` on
ARM64) from the [latest release](https://github.com/xyzyt010/thekvm/releases/latest)
and run it — dark-grey modern wizard, device-name + lock-screen options,
service + firewall handled for you.

Or paste one line in PowerShell (it downloads the right build for your
architecture, verifies the SHA-256 checksum, and runs setup):

```powershell
irm https://raw.githubusercontent.com/xyzyt010/thekvm/main/packaging/windows/install-one-liner.ps1 | iex
```

### Linux — one paste, every major distro

```sh
curl -fsSL https://raw.githubusercontent.com/xyzyt010/thekvm/main/packaging/linux/install-github.sh | sudo bash
```

That single command detects your architecture (x86_64 / ARM64) and your
package manager: Debian/Ubuntu/Mint get the matching `.deb`; Fedora,
Arch, openSUSE, Gentoo, Void and Alpine get the portable tarball whose
installer resolves dependencies with dnf/pacman/zypper/apk/emerge/xbps.
Downloads are verified against the release `SHA256SUMS.txt`. Native
source packages also live in this repo: [`thekvm.spec`](thekvm.spec)
(Fedora/RHEL/openSUSE) and [`PKGBUILD`](PKGBUILD) (Arch/AUR).

### Android

Download **`TheKVM-Android-Material3.apk`** from the
[latest release](https://github.com/xyzyt010/thekvm/releases/latest)
and sideload it (allow installs from your browser/files app once).

### First pairing (all platforms)

1. Log out and back in once on Linux (so the `thekvm`/`input` groups apply).
2. Launch TheKVM on both machines; the peer appears under **Nearby devices**
   only while it is actually running and answering.
3. Pick it, press **Connect**, and compare the **six-digit code** on both
   screens — approve only if they match.

## Support matrix

| Platform | Architectures | Install path |
|---|---|---|
| Windows 10/11 | x86_64, ARM64 | `setup.exe` wizard (dark-grey) or one-paste PowerShell |
| Debian / Ubuntu / Mint | x86_64, ARM64 | `.deb` via the one-paste installer |
| Fedora / RHEL / openSUSE | x86_64, ARM64 | one-paste tarball installer, or `thekvm.spec` |
| Arch Linux | x86_64, ARM64 | one-paste tarball installer, or `PKGBUILD` |
| Gentoo / Void / Alpine (systemd) | x86_64, ARM64 | one-paste tarball installer (emerge/xbps/apk deps) |
| FreeBSD | x86_64 | source + rc.d template in `packaging/freebsd` (experimental) |
| Android | arm64-v8a, x86_64 | sideload APK from releases |

Full user guide (pairing, layouts, lock screens, troubleshooting) is in
[`dist/README.md`](dist/README.md); design notes and test records are in
[`docs/`](docs/).

## Current lock-screen verdict

Post-boot lock-screen and login-greeter input is feasible on Windows and on supported Ubuntu/Linux configurations, but the mechanisms are different and the behavior is not universally identical. Windows requires a LocalSystem service plus interactive-session helper processes; Linux requires a boot-start system daemon with kernel-level virtual HID injection through `/dev/uinput`.

The current code contains a buildable vertical slice: platform-neutral HID
events, framed QUIC control/key/button sessions, compact binary QUIC datagrams
for pointer motion, explicit fingerprint confirmation, Linux evdev/uinput
injection plus compositor-mediated Wayland/libei capture for topology user
sessions, Windows Raw Input plus low-level hook/SendInput backends, a live local control endpoint, a
LocalSystem SCM entry point, and the Windows interactive-session helper
bridge. The topology path now maps configured screen edges, activates the
selected peer, and can continue a handoff through another peer. UI
pairing is finalized by the daemon so the privileged service and the UI cannot
silently maintain different peer books. The deployment templates are still
starting points, and physical greeter, lock-screen, multi-session, cursor
positioning, and compositor compatibility testing remains.
See the full [project audit](docs/project-audit.md) for the evidence, limits,
and acceptance matrix.
The physical test procedure is in [docs/acceptance-runbook.md](docs/acceptance-runbook.md).

The repository CI matrix reproduces the native Windows/Linux gates and checks
the ARM64 Linux and FreeBSD platform backends on every push and pull request.
The Windows LAN integration check can be run with
`powershell -File tools/lan-integration.ps1`, and the Linux/FreeBSD-style Unix
check with `sh tools/lan-integration.sh`; both use isolated temporary state and
exercise strict controller/receiver roles, reciprocal pairing, authoritative
names, status, and revocation.

## Architecture

Two binaries per machine:

| Component | Runs as | Responsibilities |
|---|---|---|
| `kvm-daemon` | Windows: LocalSystem service · Linux: systemd system unit (`input` group) · FreeBSD: rc.d service | QUIC + UDP transports, pairing, input capture/injection incl. lock screen |
| `kvm-ui` | Logged-in user | Slint GUI: pairing UX, daemon status, settings |

## Transport

- **UDP, always** — there is no transport setting anywhere (no UI
  selector, no CLI switch). Pointer motion takes an encrypted
  low-latency fast path (ChaCha20Poly1305, key derived from the QUIC
  verify: both fingerprints + link epoch, no second pairing). No stream
  head-of-line blocking, so motion stays smooth even while keys,
  buttons, wheel, clipboard, and handoff share the link. Keys, buttons,
  wheel, clipboard, and handoff stay on the authenticated QUIC stream.
  Every motion packet falls back to QUIC automatically, so a blocked UDP
  port never breaks the link. The daemon always listens on both
  (`listen_port` for QUIC, `listen_port + 1` for UDP motion).

## Crates

- `kvm-core` — shared types, config, event model
- `kvm-protocol` — QUIC transport (quinn), UDP motion fast path,
  certificate-fingerprint pairing, wire messages
- `kvm-platform` — per-OS capture/inject backends (Linux evdev/uinput plus
  Wayland/libei and XInput2 topology capture, FreeBSD evdev/uinput, and Win32)
- `kvm-daemon` — privileged daemon binary
- `kvm-ui` — Slint desktop app

## Modes

The two orthogonal mode axes: the **connection mode** (who may drive whom)
and the **edge discipline** (which edges of each machine open and close
crossings). Connection modes:

1. **Bidirectional** — either machine may control the other when a session is connected
2. **Controller only** — configure the server/controller with `--mode
   server-client`; it initiates sessions and accepts no incoming control
3. **Receiver only** — configure the client/receiver with `--mode
   receiver-only`; it accepts paired incoming control and cannot initiate input

For a strict one-way setup, use `server-client` on the controlling machine and
`receiver-only` on the controlled machine. The handshake enforces both local
roles, so a receiver-only peer cannot quietly initiate a reverse session.

Edge disciplines — Single, Double Mirror (default) — together with the full
return path, refraction, guarantees, and a troubleshooting matrix are
specified in [Crossing edges: how modes work](docs/CROSSING-EDGES.md).

## First vertical slice

Build the workspace with `cargo build --workspace`. On two machines, set the
same `THEKVM_DATA_DIR` convention for the daemon and UI during development,
start `kvm-daemon serve`, pair each peer with `kvm-daemon pair <ip:port>`, and
enable the privileged receiver explicitly:

```text
kvm-daemon configure --mode bidirectional --allow-lock-screen-control
# optional friendly name used by LAN discovery, pairing, and session handshakes
kvm-daemon configure --device-name "Office workstation"
# optional Windows service controller peer (boot-time MWB-style path)
kvm-daemon configure --auto-connect <peer-ip:42110> --allow-lock-screen-control
# print this machine's pairing invite (address + fingerprint in one string)
kvm-daemon invite
# pair from an invite: the fingerprint is pinned before any trust is written
kvm-daemon pair thekvm://v1/<peer-ip:42110>#<fingerprint>
# optional topology import
kvm-daemon configure --layout ./layout.json
kvm-daemon capture <peer-ip:42110>
# startup/login agent: retry until the peer is available
kvm-daemon connect <peer-ip:42110>
# topology mode: edge-handoff to the peer mapped in layout.json
kvm-daemon connect
kvm-daemon doctor
```

`kvm-daemon send <peer-ip:42110>` sends a press/release test for the requested
USB HID usage (`0x04` is A). The Linux receiver and optional controller service
templates are in
`packaging/linux`; the Windows service installer is in `packaging/windows`.
For a source-checkout Linux installation, build with `cargo build --release`
and run `sudo sh packaging/linux/install.sh`; it installs and enables only the
receiver service. The optional physical-input controller remains a separate
explicit enablement step after pairing and topology configuration.
Use `kvm-daemon discover` to find responding TheKVM receivers on the local
IPv4 LAN before pairing; discovery only returns a name, QUIC port, and
certificate fingerprint, and never authorizes input.
Use `kvm-daemon peers` to inspect trusted fingerprints and
`kvm-daemon unpair <fingerprint>` to revoke one.
`kvm-daemon status` queries the running daemon over the local control endpoint.
The UI's Trusted peers panel provides the same list and revocation action.
Configuration updates are patch-like: omitting `--mode` or either lock-screen
policy switch preserves the existing value. Use
`--allow-lock-screen-control` or `--disable-lock-screen-control` when changing
that policy explicitly.
Pairing requires consent on both devices: the initiating user confirms the
displayed peer fingerprint, then the receiving UI shows the pending request.
Approve it with **Approve incoming** or
`kvm-daemon approve-pairing <fingerprint>`; inspect or reject requests with
`kvm-daemon pending-pairings` and `kvm-daemon reject-pairing <fingerprint>`.
The peer is not added to either trusted-peer book until both sides complete
this exchange. Both endpoints also derive and display the same six-digit
**pairing verification code** from the two certificate fingerprints — compare
it across the two machines before confirming, exactly like Bluetooth numeric
comparison. The receiver's challenge carries its own derivation of the code
and the initiator aborts the pairing automatically when the two derivations
disagree, which would indicate a relayed connection presenting different
certificates to each side.
To deliberately replace this machine's certificate/key identity, stop the
daemon and run `kvm-daemon rotate-identity --yes`; peers that accept this
machine must then be paired again against the new fingerprint.

The `capture` command is a fixed-peer diagnostic sender. `connect` keeps the
capture backend alive and retries the QUIC session after a peer/network
failure, making it suitable for a user-session startup entry. With no address,
`connect` uses the configured layout and paired peer addresses for edge
handoff. The layout schema and tested edge-router state machine are in
`kvm-core` and can be imported with `--layout`; topology `connect` uses that
router with relative pointer handoff and QUIC datagrams. Each newly connected
session also receives a reliable snapshot of held keys/buttons, so a reconnect
does not silently lose a modifier or preserve stale remote input. Handoff
coordinates now negotiate the configured logical screen geometry and preserve
the inclusive screen edges. X11 sessions also attempt native pointer warping
when control returns; Wayland intentionally cannot provide arbitrary pointer
warping through the portal, and runtime multi-monitor/DPI discovery is still
future work. Topology startup seeds the router from the current Windows or X11
pointer when the platform exposes that position, and restores the saved local
coordinate after a failed remote handoff. Opt-in clipboard synchronization covers text and
screenshots/images for normal logged-in sessions when both peers enable it; rich clipboard formats,
clipboard history, and file transfer remain future work. Pastes ride the authenticated episode
stream (chunked past a link cap, default 2MB); a headless receiver stashes them for the logged-in
UI, which applies them with its own session clipboard — so copy works even when the receiving
service has no desktop session.

On Windows, relative mouse motion is captured through a hidden message-only
window registered with Raw Input (`RIDEV_INPUTSINK`), so movement continues to
arrive when the pointer is parked at a local screen edge. The low-level mouse
hook remains responsible for buttons, wheel, and local-event suppression, and
is also retained as a fallback if Raw Input registration fails. Synthetic
`SendInput` events are excluded from the low-level capture path.

Each receiver admits one live input controller at a time. A second trusted peer
is rejected with an auditable busy response instead of racing virtual keyboard
and mouse state; pairing and discovery remain available while that session is
active.

The current Linux receiver backend is deliberately privileged: it writes
virtual HID devices through `/dev/uinput`, so Linux sessions require the local
`allow_lock_screen_control` opt-in. Windows also supports ordinary paired
desktop sessions without that flag; only a session requesting Winlogon access
requires the capability on both sides. For topology mode, a logged-in Linux
Wayland controller tries the compositor-mediated input-capture portal/libei
backend, then XInput2 on X11, and finally evdev. The portal is consent-based
and session-scoped; it does not provide pre-login capture. On logged-in Linux
X11 sessions, fixed-peer mode uses XInput2 without requiring `/dev/input`;
headless/pre-login fixed-peer capture retains the privileged evdev path, while
Wayland fixed-peer capture requires the compositor-mediated topology path.

The Linux evdev capture backend tracks pressed controls per physical device and
queues release events when a device disconnects. This prevents a pulled or
hot-unplugged keyboard/mouse from leaving remote state held until the network
lease expires.

Clipboard synchronization is deliberately independent of privileged input. It
is negotiated in the QUIC handshake, bounded to 48 KiB per text update, and
does not run from the LocalSystem/Linux system-daemon pre-login paths because
those processes do not own the logged-in user's clipboard session. Start the
controller from the logged-in user session when clipboard sync is required.

On Windows, `packaging/windows/install-service.ps1` can optionally configure
the LocalSystem service as a boot-time controller as well as a receiver. Pass
`-PeerAddress <peer-ip:42110> -EnableLockScreenControl` after pairing. The
service then uses desktop-bound capture helpers on Default and Winlogon; omit
the peer argument for receiver-only operation. Revoking that peer releases the
active service-controller session and stops its retry loop. A service restart is
required after changing this setting.
The installer stores service state in `%ProgramData%\TheKVM`, protects the
identity key with machine-bound DPAPI, and applies a local SYSTEM/
Administrators ACL to keep the service and CLI on one daemon identity. State
files use flushed replacement writes; Windows uses a replace-and-write-through
file move so an update cannot delete the previous valid state first.
