# TheKVM — install & first pairing

Current release: **0.9.99** (assets refreshed under the existing
`v0.9.99` GitHub tag; verify any download against `SHA256SUMS.txt` in
the same release).

## Install — 60 seconds

### Windows 10/11 (x86_64)

Download `thekvm-0.9.99-setup.exe` from
<https://github.com/xyzyt010/thekvm/releases/latest> and run it: dark-grey
modern wizard (device name + lock-screen options), then it stops any old
service, installs to Program Files, registers/starts the LocalSystem
service, and adds the firewall rules (UDP 42110–42112). Uninstall from
Add/Remove Programs (service + firewall rule removed; your identity and
peer settings stay in `%ProgramData%\TheKVM`).

One-paste alternative (PowerShell; detects x64/ARM64, verifies the
checksum, runs setup silently):

```powershell
irm https://raw.githubusercontent.com/xyzyt010/thekvm/main/packaging/windows/install-one-liner.ps1 | iex
```

Manual zip: `TheKVM-Windows-x86_64.zip` — extract and run
`install-service.ps1` from an elevated PowerShell.

### Linux (Debian/Ubuntu/Mint, Fedora, Arch, openSUSE, Gentoo, Void…)

One paste handles architecture (x86_64/ARM64) and package manager
(`.deb` on Debian family, portable tarball elsewhere):

```sh
curl -fsSL https://raw.githubusercontent.com/xyzyt010/thekvm/main/packaging/linux/install-github.sh | sudo bash
```

Or manually: `thekvm_0.9.99_amd64.deb` →
`sudo apt install ./thekvm_0.9.99_amd64.deb`; tarball →
`sudo sh install.sh`. Native source packages: `thekvm.spec` (Fedora
family) and `PKGBUILD` (Arch) in the repo root.

**Log out and back in once** after a Linux install so the `thekvm` and
`input` group memberships apply, then launch TheKVM from the start menu.

### Android

Download `TheKVM-Android-Material3.apk` from the latest release and
sideload it.

## First pairing (both machines, same LAN)

1. Launch TheKVM on both computers. The background service starts
   itself if needed (the offline banner's **Start service** button does
   it on demand).
2. The other computer appears under **Nearby devices** only while it is
   actually running and answering. Pick it (mode defaults to **Both
   ways**) and press **Connect** — or press **Scan network** to refresh.
3. Compare the **six-digit code** on both screens; approve only if they
   match. Done — push the cursor past the arranged edge to cross;
   **Disconnect** ends the link.

Roles (Settings): **Both ways** (either machine drives), **Control
other**, **Be controlled**. Layouts: place peers left/right/top/bottom
in Devices; with 3+ machines the grid is 2-D with optional wrap-around.

## Support matrix

| Platform | Architectures | Install |
|---|---|---|
| Windows 10/11 | x86_64, ARM64 | setup wizard / one-paste PowerShell / zip |
| Debian / Ubuntu / Mint | x86_64, ARM64 | `.deb` via one-paste installer |
| Fedora / RHEL / openSUSE | x86_64, ARM64 | one-paste tarball installer, or `thekvm.spec` |
| Arch Linux | x86_64, ARM64 | one-paste tarball installer, or `PKGBUILD` |
| Gentoo / Void / Alpine (systemd) | x86_64, ARM64 | one-paste tarball installer |
| Android | arm64-v8a, x86_64 | sideload APK |

Linux binaries built on Ubuntu 24.04 (glibc 2.39 baseline — Ubuntu
24.04 / Mint 22 and newer; the `.deb` declares `libc6 >= 2.34`).
Wayland sessions use the input-capture portal with an evdev fallback;
X11 sessions use XInput2 with a Core-grab fallback. Full notes:
[`docs/`](../docs/) in the repo.
