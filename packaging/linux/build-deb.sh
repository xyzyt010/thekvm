#!/bin/sh
# Build thekvm .deb on the target Linux machine. Run from ~/thekvm-build.
# Layout: ./in holds the release binaries; metadata is generated here.
set -eu
# THEKVM_BUILD_DIR overrides the work dir (CI runs the script under sudo,
# where ~ is /root while the binaries were staged in $HOME as the runner
# user). Default keeps the documented ~/thekvm-build layout for Mint builds.
BUILD_DIR="${THEKVM_BUILD_DIR:-$HOME/thekvm-build}"
SCRIPT_DIR=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
cd "$BUILD_DIR"
# Version and architecture are env-driven (CI passes the tag + the
# runner's dpkg arch) so one script builds amd64 and arm64 .debs; the
# defaults keep the documented Mint x86_64 build unchanged.
VER="${THEKVM_VERSION:-0.9.99}"
ARCH="${THEKVM_ARCH:-$(dpkg --print-architecture 2>/dev/null || echo amd64)}"
# glibc baseline of the release binaries built on Ubuntu 24.04. Override
# when building a .deb against an older target toolchain (e.g. Debian 12).
GLIBC_MIN="${THEKVM_GLIBC_MIN:-2.39}"
PKG=thekvm
ROOT=debroot
sudo rm -rf "$ROOT" "${PKG}_${VER}_${ARCH}.deb"
mkdir -p "$ROOT/DEBIAN" \
         "$ROOT/usr/bin" \
         "$ROOT/lib/systemd/system" \
         "$ROOT/usr/lib/systemd/user" \
         "$ROOT/etc/udev/rules.d" \
         "$ROOT/etc/modules-load.d" \
          "$ROOT/usr/share/applications" \
          "$ROOT/etc/xdg/autostart" \
          "$ROOT/usr/share/icons/hicolor/256x256/apps" \
          "$ROOT/usr/share/doc/$PKG"

install -m 0755 in/kvm-daemon "$ROOT/usr/bin/kvm-daemon"
install -m 0755 in/kvm-ui "$ROOT/usr/bin/kvm-ui"

cat > "$ROOT/lib/systemd/system/thekvmd.service" <<'EOF'
[Unit]
Description=TheKVM cross-OS KVM receiver daemon
# Start immediately at boot/login: no wait for network-online or the
# deprecated systemd-udev-settle (which can stall for up to 2 minutes).
After=local-fs.target systemd-modules-load.service systemd-udevd.service
Wants=network.target
ConditionPathExists=/dev/uinput

[Service]
Type=simple
User=thekvm
Group=thekvm
SupplementaryGroups=input
ExecStart=/usr/bin/kvm-daemon serve
Restart=always
RestartSec=1
# Input latency is the product: strongest scheduling position short of
# a process-wide RT class (nice -20, OOM -900, max CPU/IO weight), with
# CAP_SYS_NICE ambient so the capture thread can take SCHED_FIFO 1.
Nice=-20
OOMScoreAdjust=-900
CPUWeight=10000
IOWeight=10000
AmbientCapabilities=CAP_SYS_NICE
CapabilityBoundingSet=CAP_SYS_NICE
LimitRTPRIO=1
NoNewPrivileges=yes
ProtectSystem=strict
ReadWritePaths=/var/lib/thekvm
PrivateTmp=yes
ProtectHome=read-only
DeviceAllow=/dev/uinput rw
DeviceAllow=/dev/input/event* rw
UMask=0007

[Install]
WantedBy=multi-user.target
EOF

cat > "$ROOT/lib/systemd/system/thekvm-agent.service" <<'EOF'
[Unit]
Description=TheKVM physical input controller agent
After=network.target thekvmd.service
Wants=network.target

[Service]
Type=simple
User=thekvm
Group=thekvm
SupplementaryGroups=input
Environment=THEKVM_DATA_DIR=/var/lib/thekvm
ExecStart=/usr/bin/kvm-daemon connect
Restart=on-failure
RestartSec=3
Nice=-20
OOMScoreAdjust=-900
CPUWeight=10000
IOWeight=10000
AmbientCapabilities=CAP_SYS_NICE
CapabilityBoundingSet=CAP_SYS_NICE
LimitRTPRIO=1
NoNewPrivileges=yes
ProtectSystem=strict
ReadWritePaths=/var/lib/thekvm
PrivateTmp=yes
ProtectHome=yes
DeviceAllow=/dev/input/event* r
UMask=0007

[Install]
WantedBy=multi-user.target
EOF

cat > "$ROOT/usr/lib/systemd/user/thekvm-agent-user.service" <<'EOF'
[Unit]
Description=TheKVM logged-in desktop controller agent
After=graphical-session.target
PartOf=graphical-session.target

[Service]
Type=simple
Environment=THEKVM_DATA_DIR=%h/.local/share/thekvm
ExecStart=/usr/bin/kvm-daemon connect
Restart=on-failure
RestartSec=3
# The installer grants /usr/bin/kvm-daemon CAP_SYS_NICE as a file
# capability, so the daemon's in-process raise_priority() and capture
# thread escalation (nice -20 / SCHED_FIFO) work in the desktop session.
CPUWeight=10000
IOWeight=10000
NoNewPrivileges=yes
PrivateTmp=yes
ProtectSystem=strict
ProtectHome=read-only

[Install]
WantedBy=graphical-session.target
EOF

cat > "$ROOT/etc/udev/rules.d/99-thekvm-uinput.rules" <<'EOF'
KERNEL=="uinput", GROUP="input", MODE="0660"
EOF

printf 'uinput\n' > "$ROOT/etc/modules-load.d/thekvm.conf"

if [ -f "$SCRIPT_DIR/thekvm-ui.desktop" ]; then
    install -m 0644 "$SCRIPT_DIR/thekvm-ui.desktop" "$ROOT/usr/share/applications/thekvm-ui.desktop"
else
    cat > "$ROOT/usr/share/applications/thekvm-ui.desktop" <<'EOF'
[Desktop Entry]
Type=Application
Name=TheKVM
GenericName=Cross-OS keyboard/mouse sharing
Comment=Pair and control nearby machines with one keyboard and mouse
Exec=/usr/bin/kvm-ui
Icon=thekvm
Terminal=false
Categories=Network;Utility;
Keywords=kvm;keyboard;mouse;synergy;deskflow;
EOF
fi

# Start the UI at graphical login so approvals can never be missed because
# the app was never opened. Use the seat-guarded autostart entry (physical
# :0 or a real Wayland session only) so virtual/remote displays do not spawn
# a competing UI/clipboard relay. The UI single-instance lock makes a manual
# launch alongside this harmless.
if [ -f "$SCRIPT_DIR/thekvm-ui-autostart.desktop" ]; then
    install -m 0644 "$SCRIPT_DIR/thekvm-ui-autostart.desktop" \
        "$ROOT/etc/xdg/autostart/thekvm-ui.desktop"
else
    cat > "$ROOT/etc/xdg/autostart/thekvm-ui.desktop" <<'DESKTOP_EOF'
[Desktop Entry]
Type=Application
Name=TheKVM
GenericName=Cross-OS keyboard/mouse sharing
Comment=Pair and control nearby machines with one keyboard and mouse
Exec=sh -c 'case "$DISPLAY" in :0|:0.0) exec /usr/bin/kvm-ui ;; *) [ -n "$WAYLAND_DISPLAY" ] && exec /usr/bin/kvm-ui ;; esac'
Icon=thekvm
Terminal=false
Categories=Network;Utility;
Keywords=kvm;keyboard;mouse;synergy;deskflow;
X-GNOME-Autostart-enabled=true
DESKTOP_EOF
fi

# Product icon (hicolor 256), shipped beside this script.
if [ -f "$SCRIPT_DIR/thekvm.png" ]; then
    install -m 0644 "$SCRIPT_DIR/thekvm.png" "$ROOT/usr/share/icons/hicolor/256x256/apps/thekvm.png"
fi

cat > "$ROOT/usr/share/doc/$PKG/copyright" <<'EOF'
TheKVM is licensed under GPL-3.0-or-later.
Upstream: https://github.com/xyzyt010/thekvm
EOF

cat > "$ROOT/DEBIAN/control" <<EOF
Package: $PKG
Version: $VER
Section: net
Priority: optional
Architecture: $ARCH
Depends: libc6 (>= ${GLIBC_MIN}), libfontconfig1 (>= 2.13), libgtk-3-0 | libgtk-3-0t64, libayatana-appindicator3-1 | libappindicator3-1, libxcb1, libwayland-client0, libxkbcommon0, libcap2-bin
Recommends: xdg-desktop-portal
Maintainer: TheKVM project
Homepage: https://github.com/xyzyt010/thekvm
Description: Cross-OS software KVM over QUIC
 Keyboard and mouse sharing between Windows and Linux machines
 over an authenticated QUIC transport, with optional lock-screen
 control and a six-digit pairing ceremony.
EOF

cat > "$ROOT/DEBIAN/preinst" <<'EOF'
#!/bin/sh
set -eu
if [ "$1" = "install" ] || [ "$1" = "upgrade" ]; then
    modprobe uinput || true
fi
EOF

cat > "$ROOT/DEBIAN/postinst" <<'EOF'
#!/bin/sh
set -eu
case "$1" in
  configure)
    # Service account: system user/group with uinput access.
    if ! getent group thekvm >/dev/null; then
        groupadd --system thekvm
    fi
    if ! id thekvm >/dev/null 2>&1; then
        useradd --system --no-create-home --home-dir /var/lib/thekvm \
            --shell /usr/sbin/nologin --gid thekvm thekvm
    fi
    usermod --append --groups input thekvm 2>/dev/null || true

    # Enroll desktop users so the UI can reach control.sock and the Connect
    # button's controller can read physical devices. Enroll EVERY human
    # account (uid >= 1000), not just $SUDO_USER: installs run under
    # `sudo -i`, su, or a root shell leave SUDO_USER empty/wrong, and the
    # result — UI forever reporting the daemon missing on an otherwise
    # healthy install — was the classic "works on one Mint box, dead on
    # the next" failure. Group adds are idempotent; takes effect on next
    # login for each user.
    enroll_user() {
        if [ -n "$1" ] && id "$1" >/dev/null 2>&1; then
            usermod --append --groups thekvm "$1" 2>/dev/null || true
            usermod --append --groups input "$1" 2>/dev/null || true
        fi
    }
    enroll_user "${SUDO_USER:-}"
    if [ -f /root/.thekvm-install-user ]; then
        enroll_user "$(cat /root/.thekvm-install-user)"
    fi
    for USER_NAME in $(awk -F: '$3 >= 1000 && $3 < 65534 {print $1}' /etc/passwd); do
        enroll_user "$USER_NAME"
    done

    install -d -o thekvm -g thekvm -m 0770 /var/lib/thekvm

    # CAP_SYS_NICE lets the desktop UI and user-session controller agents
    # take nice -20 / SCHED_FIFO even though they are launched outside
    # systemd units; re-applied on every upgrade because dpkg replaces the
    # file (and its xattrs). Best effort on filesystems without xattrs.
    if command -v setcap >/dev/null 2>&1; then
        setcap cap_sys_nice+ep /usr/bin/kvm-daemon 2>/dev/null || true
        setcap cap_sys_nice+ep /usr/bin/kvm-ui 2>/dev/null || true
    fi

    # Station-side edge control runs as the desktop user (thekvm group) and
    # reads the system identity and peer book to dial with the trusted
    # identity. Additive only: the group gains read, nothing is removed.
    for f in identity.key peers.json config.json; do
        [ -e "/var/lib/thekvm/$f" ] && chmod g+r "/var/lib/thekvm/$f" || true
    done

    # Fresh machines get the same seeded policy install.sh creates:
    # bidirectional mode with BOTH lock-screen opt-ins. Without this the
    # .deb path silently produced prelogin=OFF defaults — the machine
    # worked after login but was unreachable at the login screen and
    # could not drive its peer from there, i.e. "installed fine, does
    # not work properly". An existing operator config is preserved.
    if [ ! -e /var/lib/thekvm/config.json ]; then
        THEKVM_DATA_DIR=/var/lib/thekvm /usr/bin/kvm-daemon configure \
            --mode bidirectional \
            --allow-lock-screen-control \
            --allow-prelogin-auto-connect 2>/dev/null || true
        [ -e /var/lib/thekvm/config.json ] && chown thekvm:thekvm /var/lib/thekvm/config.json || true
    fi

    udevadm control --reload-rules || true
    udevadm trigger --name-match=uinput || true

    if [ ! -e /dev/uinput ]; then
        echo "TheKVM: /dev/uinput is not available; lock-screen input will not work until the kernel module loads." >&2
    fi

    # Only touch systemd when it is actually PID 1: installs inside
    # Docker/WSL/chroot provisioning must succeed (files + account +
    # config) and simply defer the enable to the next real boot.
    if [ -d /run/systemd/system ] && command -v systemctl >/dev/null 2>&1; then
        systemctl daemon-reload
        if systemctl is-active --quiet thekvmd.service 2>/dev/null; then
            # Upgrade: the running daemon still executes the replaced binary.
            systemctl restart thekvmd.service
        else
            systemctl enable --now thekvmd.service
        fi
        echo "TheKVM receiver service installed and running."
    else
        echo "TheKVM receiver installed; systemd is not running here, so the service was not enabled (it will start on next boot on a systemd system)."
    fi
    echo "Log out and back in so the 'thekvm' group applies to your desktop session, then launch TheKVM from the start menu."
    ;;
esac
EOF

cat > "$ROOT/DEBIAN/prerm" <<'EOF'
#!/bin/sh
set -eu
if [ "$1" = "remove" ] || [ "$1" = "purge" ]; then
    systemctl stop thekvmd.service 2>/dev/null || true
    systemctl disable thekvmd.service 2>/dev/null || true
fi
EOF

cat > "$ROOT/DEBIAN/postrm" <<'EOF'
#!/bin/sh
set -eu
if [ "$1" = "purge" ]; then
    systemctl daemon-reload 2>/dev/null || true
    rm -rf /var/lib/thekvm
fi
EOF

chmod 0755 "$ROOT/DEBIAN/preinst" "$ROOT/DEBIAN/postinst" "$ROOT/DEBIAN/prerm" "$ROOT/DEBIAN/postrm"

# dpkg-deb needs root-owned files for correct ownership; fakeroot is not
# guaranteed, and we run this under sudo on the target anyway.
sudo chown -R root:root "$ROOT"
sudo dpkg-deb --build --root-owner-group "$ROOT" "${PKG}_${VER}_${ARCH}.deb"
echo "BUILT: $BUILD_DIR/${PKG}_${VER}_${ARCH}.deb"
