<p align="center">
  <img src="packaging/windows/assets/logo.png" width="112" alt="TheKVM logo">
</p>

# TheKVM

[![CI](https://github.com/xyzyt010/thekvm/actions/workflows/ci.yml/badge.svg)](https://github.com/xyzyt010/thekvm/actions/workflows/ci.yml)
[![Latest release](https://img.shields.io/github/v/release/xyzyt010/thekvm)](https://github.com/xyzyt010/thekvm/releases/latest)
[![License: GPL-3.0-or-later](https://img.shields.io/badge/license-GPL--3.0--or--later-blue.svg)](LICENSE)

**One keyboard and mouse for all your computers.** Slide the cursor off
the edge of one screen and it continues on the next — Windows ↔ Linux,
Linux ↔ Linux, Windows ↔ Windows, in a line or a 2-D grid of 3+ machines,
at login screens too. Authenticated QUIC + encrypted UDP motion,
fingerprint-pinned pairing with a six-digit comparison code, clipboard
sync for text, images and files, and an Android trackpad controller.

| Windows | Linux Mint |
|---|---|
| ![TheKVM on Windows](docs/assets/windows-main.png) | ![TheKVM on Linux Mint](docs/assets/linux-mint-main.png) |

## Install

**Windows 10/11** (x86_64 / ARM64) — run `thekvm-<version>-setup.exe`
from [the latest release](https://github.com/xyzyt010/thekvm/releases/latest),
or one paste in PowerShell (verifies SHA-256, silent setup):

```powershell
irm https://raw.githubusercontent.com/xyzyt010/thekvm/main/packaging/windows/install-one-liner.ps1 | iex
```

**Linux** (x86_64 / ARM64) — one paste detects architecture and package
manager (`.deb` on Debian/Ubuntu/Mint; tarball elsewhere; checksums
verified against `SHA256SUMS.txt`):

```sh
curl -fsSL https://raw.githubusercontent.com/xyzyt010/thekvm/main/packaging/linux/install-github.sh | sudo bash
```

Native sources: [`thekvm.spec`](thekvm.spec) (Fedora/RHEL/openSUSE) ·
[`PKGBUILD`](PKGBUILD) (Arch) ·
[`packaging/gentoo/thekvm-0.10.0.ebuild`](packaging/gentoo/thekvm-0.10.0.ebuild)
(Gentoo). Log out and back in once on Linux so the `thekvm`/`input` groups
apply.

**Android** — sideload `TheKVM-Android-Material3.apk` from the release.

## Pairing

1. Launch TheKVM on both machines — the peer appears under **Nearby
   devices** only while actually running and answering.
2. Pick it (mode defaults to **Both ways**), press **Connect**.
3. Compare the **six-digit code** on both screens; approve only if they
   match. Push the cursor past the arranged edge to cross;
   **Disconnect** ends the link.

Roles: **Both ways** · **Control other** · **Be controlled**.
Layouts: place peers left/right/top/bottom in Devices; 3+ machines form
a 2-D grid with optional edge wrap-around.

Clipboard sync covers text, images and **files** (copy in Explorer /
Files, paste on the other machine — up to the Settings limit, default
16 MiB; over-limit copies are refused with a notice). OS-level
dragging a file from one desktop window onto the other is not
supported — use copy/paste.

## Support matrix

| Platform | Architectures | Install |
|---|---|---|
| Windows 10/11 | x86_64, ARM64 | setup wizard / one-paste PowerShell / zip |
| Debian / Ubuntu / Mint | x86_64, ARM64 | `.deb` via one-paste installer |
| Fedora / RHEL / openSUSE | x86_64, ARM64 | one-paste tarball, or `thekvm.spec` |
| Arch Linux | x86_64, ARM64 | one-paste tarball, or `PKGBUILD` |
| Gentoo | x86_64, ARM64 | source ebuild (or one-paste tarball) |
| Void / Alpine | x86_64, ARM64 | one-paste tarball installer |
| FreeBSD | x86_64 | source + rc.d template (experimental) |
| Android | arm64-v8a, x86_64 | sideload APK |

Linux binaries target glibc 2.39+ (Ubuntu 24.04 / Mint 22 / Debian 13 and
newer); the `.deb` declares `libc6 >= 2.39` (older glibc distros need a
source build). X11 sessions use XInput2/evdev; Wayland uses the
input-capture portal with an evdev fallback. Native packages ship systemd
units (OpenRC-only/alpine-default setups need manual service management),
and full per-distro/arch validation status is in
[`docs/PLATFORM-SUPPORT.md`](docs/PLATFORM-SUPPORT.md).

## Architecture

| Component | Runs as | Role |
|---|---|---|
| `kvm-daemon` | Windows LocalSystem service · Linux systemd unit | QUIC + UDP transport, pairing, capture/injection incl. lock screen |
| `kvm-ui` | Logged-in user | Slint GUI: pairing, status, settings, clipboard relay |

Motion rides encrypted UDP datagrams (ChaCha20-Poly1305, key derived
from the QUIC handshake) with automatic QUIC fallback; keys, buttons,
wheel, clipboard and handoff stay on the authenticated QUIC stream.
Motion is placed absolutely at the receiver (no double acceleration),
wheel travels in canonical 120ths/detent end-to-end, and edge entry is
strict with fraction-mapped landings — the input path is specified in
[`docs/CROSSING-EDGES.md`](docs/CROSSING-EDGES.md).

## Build

```sh
cargo build --workspace
kvm-daemon serve          # receiver service
kvm-daemon connect        # controller: edge-handoff per layout.json
kvm-daemon status         # local control endpoint query
```

Full user guide: [`dist/README.md`](dist/README.md) · Design notes,
audit and acceptance records: [`docs/`](docs/) · Input diagnostics and
log collection: [`docs/INPUT-DIAGNOSTICS.md`](docs/INPUT-DIAGNOSTICS.md) ·
[`CONTRIBUTING.md`](CONTRIBUTING.md) · [`SECURITY.md`](SECURITY.md)

## License

GPL-3.0-or-later — see [`LICENSE`](LICENSE).
