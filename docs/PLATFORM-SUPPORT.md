# Platform and packaging support matrix (0.9.99)

This page separates what this repository **builds/checks in CI** from what has
been **physically verified** on hardware. "Builds in CI" is not a promise that
every display manager, compositor, seat, or Windows session variant works
without validation on that machine.

## Linux (systemd)

| Distro family | Architectures | Package / install path | CI / build evidence | Physical validation status |
|---|---|---|---|---|
| Debian / Ubuntu / Mint | x86_64 (`amd64`), ARM64 (`arm64`) | `packaging/linux/build-deb.sh`, `.deb` from release, or `install-github.sh` | Linux x86_64 CI (`ubuntu-24.04`) tests/builds/release; native ARM64 CI (`ubuntu-24.04-arm`) checks/builds/release | x86_64 X11 validated on Linux Mint during development; Wayland portal flow and ARM64 desktop need hardware validation |
| Fedora / RHEL / openSUSE | x86_64, aarch64 | `thekvm.spec` or portable tarball via `install-github.sh` | Same native Linux CI/release builds | RPM build itself not run in this sandbox; package names are conditionalized for Fedora/openSUSE; physical validation pending |
| Arch Linux | x86_64, aarch64 (`arch=('x86_64' 'aarch64')`) | `PKGBUILD` or portable tarball | Native CI compiles the same sources for x86_64 and ARM64 | `PKGBUILD` has not been run with `makepkg` here; run `updpkgsums` to replace `sha256sums=('SKIP')` with the tag tarball hash |
| Gentoo | ~amd64, ~arm64 | `packaging/gentoo/thekvm-0.9.99.ebuild` + `metadata.xml`, or portable tarball | Ebuild is syntax-checked only in this environment (no Portage/crates fetch here); `CRATES` is generated from `Cargo.lock` for offline sandboxed builds | Needs `emerge` validation on a real Gentoo system; requires systemd + udev |
| Void / Alpine | x86_64, ARM64 (Void) | portable tarball via `install-github.sh` | Same compiled release binaries | Not a turnkey systemd package: Alpine's default init is OpenRC and Void may use runit. The packaged units require systemd; on non-systemd systems install manually and run `kvm-daemon serve`/`connect` under your init. |

### glibc baseline and architecture notes

- Release binaries are built on **Ubuntu 24.04** and need **glibc >= 2.39**.
  The `.deb` declares `libc6 (>= 2.39)` unless overridden at build time with
  `THEKVM_GLIBC_MIN`. Prebuilt releases therefore target Ubuntu 24.04+,
  Debian 13+ and Mint 22+; older releases (for example Debian 12 or Ubuntu
  22.04) must build from source on that machine or rebuild the `.deb`.
- The `.deb` is architecture-parameterized (`THEKVM_ARCH=amd64|arm64`, and it
  defaults to `dpkg --print-architecture`). `install-github.sh` picks
  `_amd64.deb`/`_arm64.deb` or `linux-x86_64`/`linux-arm64` tarballs from
  `uname -m`; x86_64 and aarch64 are the only machine arches it accepts.
- Linux desktop runtime libraries: GTK3 (direct gtk-rs dependency and tray
  backend), fontconfig (Slint Skia), a tray-indicator library (`libayatana-
  appindicator3` / `libappindicator3`; dlopened), `libxcb` (x11rb), and
  `libxkbcommon`/`libwayland-client` for the Wayland/GTK stack. `libei` is
  **not** a system-library dependency: the Rust `input-capture` crate uses the
  pure-Rust `reis` implementation over the XDG portal D-Bus API.
- Native packages install the receiver unit, optional agent/user units,
  uinput udev rule, `modules-load.d/thekvm.conf`, desktop entry, seat-guarded
  autostart entry, icon, and LICENSE. `thekvm.spec`, `PKGBUILD`, and the
  Gentoo ebuild install the same layout; the `.deb` also carries the optional
  user unit. The receiver is not enabled automatically by the RPM/Arch/Gentoo
  packages; enable `thekvmd.service` explicitly. The device `.deb` postinst
  creates the service account and enables `thekvmd.service` when systemd is
  running.

### X11 vs Wayland

| Session | Capture (controller side) | Injection (receiver side) | Caveats |
|---|---|---|---|
| X11 | XInput2 raw capture with Core-grab and evdev fallbacks | `/dev/uinput` virtual HID from the system service (also reaches greeters/lock screens subject to seat policy) | X11 grab refusal can fall back to evdev; old-core grabs quantize scroll |
| Wayland | XDG InputCapture/RemoteDesktop portal + libei (via `reis`), consent dialog required, edge-based stream; libei fixed-peer capture is portal/topology only | `/dev/uinput` from the privileged system daemon (works across X11/Wayland/greeter stacks; requires uinput/seat policy) | Portal support is compositor-dependent (GNOME/KDE portals; wlroots needs a compatible input-capture portal), cursor warping is compositor-controlled, and the `Begin` seeding limitation is documented in `docs/RELIABILITY-SCALABILITY-PACKAGING.md`. Physical GNOME/KDE validation is still required. |

The `thekvm-agent-user.service` user unit uses the compositor's portal/libei
backend when available, then XInput2 on X11, then evdev. The system
`thekvm-agent.service` is the optional pre-login evdev controller; do not
enable both on one seat.

## Windows 10/11

| Target | Build/package | CI/release evidence | Honest status |
|---|---|---|---|
| Windows x86_64 | Inno Setup (`thekvm-<ver>-setup.exe`), portable zip, `install-service.ps1`, `install-agent.ps1`, one-liner | `windows-latest` CI: formatting, workspace tests, strict clippy, release build, isolated LAN integration. Release workflow builds setup + zip. | Core implementation and helper architecture are covered by tests; physical sign-in/lock/UAC/RDP/fast-user-switch validation is still required on hardware. |
| Windows ARM64 | Inno Setup `/DMyAppArch=arm64` (`-setup-arm64.exe`), `thekvm-<ver>-windows-arm64.zip`, one-liner detects native `OSArchitecture` and selects the `-arm64` asset | `windows-arm64` CI/release jobs compile on GitHub-hosted `windows-11-arm` (public preview; requires repo/plan access or a self-hosted ARM64 runner) and install LLVM `clang-cl` for `ring`; Inno Setup runs under Windows ARM64 emulation | CI compile-check only in CI; no physical ARM64 Windows validation was possible in this sandbox. |

### Windows packaging and service notes

- `install-service.ps1` defaults to **bidirectional** mode and clears any
  saved boot-time auto-peer when no `-PeerAddress` is given. Supplying
  `-PeerAddress` implies controller-only (`server-client`) unless
  `-Mode bidirectional` is passed; `-Mode receiver-only` cannot be combined
  with `-PeerAddress`. `-EnableLockScreenControl` sets both the lock-screen and
  pre-login auto-connect opt-ins.
- The service runs as LocalSystem in Session 0 and spawns authenticated
  loopback helpers in the active console session (`winsta0\default`, plus
  `winsta0\winlogon` when lock-screen capture is requested). Firewall rules
  cover UDP 42110, 42111 and 42112 for the daemon executable.
- Physical validation remains required for Windows sign-in/lock screens, UAC
  elevation, RDP/fast-user switch, multi-monitor mixed-DPI setups, and
  Windows↔Windows handoff edge cases (several input-state and helper lifecycle
  fixes are present in this tree; remaining items are tracked in the input
  path audit notes).

## Cross-checks available in this sandbox

- Linux host: `x86_64`, Rust targets installed: `x86_64-unknown-linux-gnu`
  and `x86_64-pc-windows-gnu`; no MSVC linker/SDK and no
  `x86_64-pc-windows-msvc` std target. `cargo check --target
  x86_64-pc-windows-msvc` is therefore **not possible here** without
  downloading toolchains, which was intentionally not done. Windows builds
  are validated by the Windows CI jobs.
- The packaging/audit pass that produced this matrix was read-only for
  runtime code and did not deploy binaries. Live Linux↔Linux validation done
  during the release round is recorded in `CHANGELOG.md` and
  `docs/INPUT-DIAGNOSTICS.md`; distro package installs and hardware-specific
  checks listed in the tables above still need target-host validation.

## Other targets

- **FreeBSD** (x86_64): experimental evdev/uinput backend + rc.d template in
  `packaging/freebsd/`; CI checks compilation with
  `cargo check -p kvm-platform --tests --target x86_64-unknown-freebsd`.
  Not a supported turnkey release target yet.
- **Android** (arm64-v8a, x86_64): separate Gradle app + JNI crates and APK
  release asset; not covered by the Linux/Windows desktop packaging here.
