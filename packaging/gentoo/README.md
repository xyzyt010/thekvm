# Gentoo ebuild

TheKVM **0.9.99** package for systemd-based Gentoo (X11 and Wayland sessions,
amd64 and arm64).

## Files

- `thekvm-0.9.99.ebuild` — source ebuild using `cargo.eclass`; `CRATES` is
  pinned to this tree's `Cargo.lock`, so crates are fetched from crates.io and
  builds work under Portage's network sandbox.
- `metadata.xml` — package metadata for the overlay.

## Install into an overlay

Copy both files into the overlay under `net-misc/thekvm/` and generate the
Manifest:

```sh
mkdir -p /var/db/repos/local/net-misc/thekvm
cp packaging/gentoo/thekvm-0.9.99.ebuild packaging/gentoo/metadata.xml \
   /var/db/repos/local/net-misc/thekvm/
cd /var/db/repos/local/net-misc/thekvm
ebuild thekvm-0.9.99.ebuild manifest
emerge -av net-misc/thekvm
```

The ebuild fetches the GitHub source tarball for tag `v0.9.99`
(`https://github.com/xyzyt010/thekvm/archive/refs/tags/v0.9.99.tar.gz`,
unpacked as `thekvm-0.9.99`) plus the crate tarballs from crates.io.

## Installed files

- `/usr/bin/kvm-daemon`, `/usr/bin/kvm-ui`
- `/usr/lib/systemd/system/thekvmd.service` (receiver, enabled manually)
- `/usr/lib/systemd/system/thekvm-agent.service` (optional pre-login evdev
  controller, disabled by default)
- `/usr/lib/systemd/user/thekvm-agent-user.service` (optional logged-in
  desktop controller)
- `/usr/lib/udev/rules.d/99-thekvm-uinput.rules`
- `/usr/lib/modules-load.d/thekvm.conf` (`uinput`)
- `/usr/share/applications/thekvm-ui.desktop`
- `/etc/xdg/autostart/thekvm-ui.desktop`
- `/usr/share/icons/hicolor/256x256/apps/thekvm.png`
- `/usr/share/licenses/thekvm/LICENSE`, docs under `/usr/share/doc/thekvm/`

`pkg_postinst` creates the `thekvm` system user/group, adds it to `input`,
creates `/var/lib/thekvm` with mode `0770`, and reloads udev rules. Desktop
users must be added to the `thekvm` and `input` groups and log out/in once.

## Runtime dependencies and display-server notes

- X11: `x11-libs/gtk+:3`, `x11-libs/libxcb`, `x11-libs/libX11` (Wayland and
  X11 are both compiled into the same binaries; no USE flag is required).
- Wayland: `dev-libs/wayland` plus the XDG desktop portal
  (`sys-apps/xdg-desktop-portal` and a compositor backend such as
  `xdg-desktop-portal-gnome` or `xdg-desktop-portal-kde`) for the
  input-capture portal/libei consent flow. `libei` itself is implemented by
  the pure-Rust `reis` crate; no `libei` system library is required.
- Tray icon: `dev-libs/libayatana-appindicator` (dlopened at runtime).
- Receiver service: `sys-apps/systemd` and `virtual/udev`. OpenRC/non-systemd
  systems are not covered by this ebuild (the units are not usable there);
  run `kvm-daemon serve` manually if you understand the seat/uinput
  requirements.
- `thekvm-agent-user.service` needs `x11-base/xorg-x11`/X11 headers only at
  runtime through the existing desktop session; evdev fallback needs `input`
  group membership.
