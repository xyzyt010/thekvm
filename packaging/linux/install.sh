#!/bin/sh
set -eu

# Install the release binaries and the privileged receiver service. Run this
# script as root, either from a source checkout after `cargo build --release`
# or from an extracted release tarball (binaries beside this script).

DESKTOP_USER=${THEKVM_DESKTOP_USER:-${SUDO_USER:-}}
while [ "$#" -gt 0 ]; do
    case "$1" in
        --desktop-user)
            if [ "$#" -lt 2 ] || [ -z "$2" ]; then
                echo "--desktop-user requires an existing login name" >&2
                exit 2
            fi
            DESKTOP_USER=$2
            shift 2
            ;;
        --binary-dir)
            if [ "$#" -lt 2 ] || [ -z "$2" ]; then
                echo "--binary-dir requires a directory" >&2
                exit 2
            fi
            BINARY_DIR_OVERRIDE=$2
            shift 2
            ;;
        --no-dependencies)
            SKIP_DEPENDENCIES=1
            shift
            ;;
        --)
            shift
            break
            ;;
        *)
            echo "usage: $0 [--desktop-user LOGIN] [--binary-dir DIR] [--no-dependencies]" >&2
            exit 2
            ;;
    esac
done

if [ "$(id -u)" -ne 0 ]; then
    echo "install.sh must be run as root (try: sudo sh install.sh)" >&2
    exit 1
fi

SCRIPT_DIR=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
# Release tarballs place the binaries beside this script; a source checkout
# keeps them under target/release. Prefer an explicit override, then the
# script directory, then the checkout build output.
if [ -n "${BINARY_DIR_OVERRIDE:-}" ]; then
    RELEASE_DIR=$BINARY_DIR_OVERRIDE
elif [ -x "$SCRIPT_DIR/kvm-daemon" ]; then
    RELEASE_DIR=$SCRIPT_DIR
else
    PROJECT_DIR=$(CDPATH= cd -- "$SCRIPT_DIR/../.." && pwd)
    RELEASE_DIR=${RELEASE_DIR:-"$PROJECT_DIR/target/release"}
fi
PREFIX=/usr
DATA_DIR=/var/lib/thekvm
SERVICE_USER=thekvm
SERVICE_GROUP=thekvm

if [ ! -x "$RELEASE_DIR/kvm-daemon" ]; then
    echo "missing $RELEASE_DIR/kvm-daemon" >&2
    echo "from a source checkout, run cargo build --release first;" >&2
    echo "from a release tarball, run this script from the extracted directory" >&2
    exit 1
fi

# The desktop UI needs the system font stack plus the tray indicator
# runtime. Install them automatically when a supported package manager is
# available; pass --no-dependencies to skip.
if [ -z "${SKIP_DEPENDENCIES:-}" ] && [ -x "$RELEASE_DIR/kvm-ui" ]; then
    if [ -e /etc/debian_version ] && command -v apt-get >/dev/null 2>&1; then
        echo "installing UI dependencies with apt-get..."
        apt-get update && DEBIAN_FRONTEND=noninteractive apt-get install -y \
            libfontconfig1 libayatana-appindicator3-1 libxcb1 \
            libwayland-client0 libxkbcommon0 libcap2-bin
    elif command -v dnf >/dev/null 2>&1; then
        echo "installing UI dependencies with dnf..."
        dnf install -y fontconfig gtk3 libappindicator-gtk3 \
            libxcb libwayland-client libxkbcommon libcap
    elif command -v yum >/dev/null 2>&1; then
        echo "installing UI dependencies with yum..."
        yum install -y fontconfig gtk3 libappindicator-gtk3 \
            libxcb libwayland-client libxkbcommon libcap
    elif command -v pacman >/dev/null 2>&1; then
        echo "installing UI dependencies with pacman..."
        pacman -Sy --noconfirm --needed fontconfig gtk3 \
            libayatana-appindicator libxcb libxkbcommon libcap wayland
    elif command -v zypper >/dev/null 2>&1; then
        echo "installing UI dependencies with zypper..."
        zypper install -y fontconfig libayatana-appindicator3-1
    elif command -v apk >/dev/null 2>&1; then
        echo "installing UI dependencies with apk..."
        apk add fontconfig libayatana-appindicator
    elif command -v emerge >/dev/null 2>&1; then
        echo "installing UI dependencies with emerge (Gentoo)..."
        emerge --noreplace media-libs/fontconfig x11-libs/gtk+:3 dev-libs/libayatana-appindicator \
            || echo "warning: emerge could not install every UI dependency; install media-libs/fontconfig, x11-libs/gtk+:3 and dev-libs/libayatana-appindicator manually" >&2
    elif command -v xbps-install >/dev/null 2>&1; then
        echo "installing UI dependencies with xbps (Void)..."
        xbps-install -y fontconfig gtk+3 libayatana-appindicator \
            || echo "warning: xbps could not install every UI dependency; install fontconfig, gtk+3 and libayatana-appindicator manually" >&2
    else
        echo "warning: no supported package manager found; install the 'fontconfig', GTK3 and tray-indicator system packages manually or the UI cannot start" >&2
    fi
fi

# The receiver's virtual HID devices are created at the kernel input layer,
# including before a graphical login. Load uinput now and persist the module
# load for subsequent boots; silently installing without this device would
# produce a service that appears active but cannot control a greeter.
if command -v modprobe >/dev/null 2>&1; then
    if ! modprobe uinput; then
        echo "cannot load the Linux uinput module; pre-login input is unavailable" >&2
        exit 1
    fi
else
    echo "modprobe is required to load Linux uinput" >&2
    exit 1
fi

install -d -m 0755 "$PREFIX/bin"
install -m 0755 "$RELEASE_DIR/kvm-daemon" "$PREFIX/bin/kvm-daemon"
if [ -x "$RELEASE_DIR/kvm-ui" ]; then
    install -m 0755 "$RELEASE_DIR/kvm-ui" "$PREFIX/bin/kvm-ui"
    install -d -m 0755 /usr/share/applications /etc/xdg/autostart
    if [ -f "$SCRIPT_DIR/thekvm-ui.desktop" ]; then
        install -D -m 0644 "$SCRIPT_DIR/thekvm-ui.desktop" \
            /usr/share/applications/thekvm-ui.desktop
    else
        cat > /usr/share/applications/thekvm-ui.desktop <<'DESKTOP_EOF'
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
DESKTOP_EOF
    fi
    # Seat-guarded login autostart (physical :0 or real Wayland only).
    if [ -f "$SCRIPT_DIR/thekvm-ui-autostart.desktop" ]; then
        install -D -m 0644 "$SCRIPT_DIR/thekvm-ui-autostart.desktop" \
            /etc/xdg/autostart/thekvm-ui.desktop
    else
        cat > /etc/xdg/autostart/thekvm-ui.desktop <<'DESKTOP_EOF'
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
    # Product icon (hicolor 256). Optional: tarballs that omit the icon
    # keep the old stock-icon fallback behaviour.
    if [ -f "$SCRIPT_DIR/thekvm.png" ]; then
        install -D -m 0644 "$SCRIPT_DIR/thekvm.png" \
            /usr/share/icons/hicolor/256x256/apps/thekvm.png
    fi
fi

# CAP_SYS_NICE lets the desktop UI and user-session controller agents take
# nice -20 / SCHED_FIFO even though they are not started by the systemd
# service units (which grant it via AmbientCapabilities). Best effort on
# filesystems without xattr support.
if command -v setcap >/dev/null 2>&1; then
    setcap cap_sys_nice+ep "$PREFIX/bin/kvm-daemon" 2>/dev/null || true
    if [ -x "$PREFIX/bin/kvm-ui" ]; then
        setcap cap_sys_nice+ep "$PREFIX/bin/kvm-ui" 2>/dev/null || true
    fi
else
    echo "warning: setcap not found (install libcap2-bin for full UI priority)" >&2
fi

if ! getent group "$SERVICE_GROUP" >/dev/null 2>&1; then
    groupadd --system "$SERVICE_GROUP"
fi
if ! id "$SERVICE_USER" >/dev/null 2>&1; then
    useradd --system --no-create-home --home-dir "$DATA_DIR" \
        --shell /usr/sbin/nologin --gid "$SERVICE_GROUP" "$SERVICE_USER"
fi
if getent group input >/dev/null 2>&1; then
    usermod --append --groups input "$SERVICE_USER"
else
    echo "warning: input group does not exist; /dev/input and /dev/uinput access must be configured manually" >&2
fi
if [ -n "$DESKTOP_USER" ]; then
    if ! id "$DESKTOP_USER" >/dev/null 2>&1; then
        echo "desktop user '$DESKTOP_USER' does not exist" >&2
        exit 1
    fi
    usermod --append --groups "$SERVICE_GROUP" "$DESKTOP_USER"
    # The Connect button supervises a user-session controller that reads the
    # physical devices directly, so the desktop user needs input access too.
    # Takes effect on next login, same session as the service-group membership.
    if getent group input >/dev/null 2>&1; then
        usermod --append --groups input "$DESKTOP_USER"
    fi
else
    echo "warning: no desktop user selected; pass --desktop-user LOGIN or set THEKVM_DESKTOP_USER so the UI can access control.sock" >&2
fi
# Also enroll EVERY human account (uid >= 1000): installs run under
# `sudo -i`/su/root shells leave SUDO_USER empty, and a desktop user
# outside the thekvm/input groups gets a UI that can never reach the
# daemon — the "second Mint machine doesn't work" trap. Idempotent.
for USER_NAME in $(awk -F: '$3 >= 1000 && $3 < 65534 {print $1}' /etc/passwd 2>/dev/null); do
    if id "$USER_NAME" >/dev/null 2>&1; then
        usermod --append --groups "$SERVICE_GROUP" "$USER_NAME" 2>/dev/null || true
        if getent group input >/dev/null 2>&1; then
            usermod --append --groups input "$USER_NAME" 2>/dev/null || true
        fi
    fi
done

install -d -o "$SERVICE_USER" -g "$SERVICE_GROUP" -m 0770 "$DATA_DIR"

# A fresh system installation is both-ways (MWB parity: either computer
# drives the other over one link, whichever dials). Receiver-only as a
# default silently killed reverse drive AND Mint-initiated Connect while
# Windows-initiated links worked — the exact one-way trap. Preserve an
# existing operator-managed configuration on reinstall; an explicit
# configure command can still select receiver-only or controller-only.
if [ ! -e "$DATA_DIR/config.json" ]; then
    # Both lock-screen opt-ins together. A receiver should be drivable from
    # the peer while its own screen is locked, and should be able to drive
    # the peer from its own lock screen: the daemon's inbound admission
    # requires allow_prelogin_auto_connect AND allow_lock_screen_control
    # (see prelogin_inbound_allowed), so setting only one of them yields
    # the one-way trap this product exists to avoid.
    THEKVM_DATA_DIR="$DATA_DIR" "$PREFIX/bin/kvm-daemon" configure \
        --mode bidirectional \
        --allow-lock-screen-control \
        --allow-prelogin-auto-connect
    chown "$SERVICE_USER:$SERVICE_GROUP" "$DATA_DIR/config.json"
fi

install -D -m 0644 "$SCRIPT_DIR/99-thekvm-uinput.rules" \
    /etc/udev/rules.d/99-thekvm-uinput.rules
# The modules-load entry is optional in tarballs that omit it; the running
# modprobe above already covers the current boot.
if [ -f "$SCRIPT_DIR/thekvm.conf" ]; then
    install -D -m 0644 "$SCRIPT_DIR/thekvm.conf" \
        /etc/modules-load.d/thekvm.conf
fi
install -D -m 0644 "$SCRIPT_DIR/thekvmd.service" \
    /etc/systemd/system/thekvmd.service
# Optional like the user unit below: a --binary-dir tree that lacks the
# system agent unit must not abort the whole install under set -eu.
if [ -f "$SCRIPT_DIR/thekvm-agent.service" ]; then
    install -D -m 0644 "$SCRIPT_DIR/thekvm-agent.service" \
        /etc/systemd/system/thekvm-agent.service
fi
if [ -f "$SCRIPT_DIR/thekvm-agent-user.service" ]; then
    install -D -m 0644 "$SCRIPT_DIR/thekvm-agent-user.service" \
        /usr/lib/systemd/user/thekvm-agent-user.service
fi

if command -v udevadm >/dev/null 2>&1; then
    udevadm control --reload-rules || true
    udevadm trigger --subsystem-match=input || true
    udevadm trigger --name-match=uinput || true
fi
if [ ! -e /dev/uinput ]; then
    echo "Linux uinput did not create /dev/uinput; refusing incomplete receiver installation" >&2
    exit 1
fi
# systemd is the supported init for the receiver service. On systems
# where systemd is absent or not PID 1 (containers, WSL, OpenRC-first
# distros) the files are still installed; only the enable/start step is
# skipped with a clear warning instead of aborting the whole install.
SERVICE_STATE="not enabled (systemd unavailable — enable thekvmd.service manually)"
if command -v systemctl >/dev/null 2>&1 && [ -d /run/systemd/system ]; then
    systemctl daemon-reload
    if systemctl is-active --quiet thekvmd.service 2>/dev/null; then
        # Upgrade: the running daemon still executes the replaced binary.
        systemctl restart thekvmd.service
    else
        systemctl enable --now thekvmd.service
    fi
    SERVICE_STATE="thekvmd.service (enabled and running)"
else
    echo "warning: systemd is not running on this system; thekvmd.service was installed but not enabled" >&2
fi

cat <<EOF
TheKVM receiver installed.
  binary:  $PREFIX/bin/kvm-daemon
  state:   $DATA_DIR
  service: $SERVICE_STATE

The desktop user must be in the '$SERVICE_GROUP' group to use the UI/control
socket, and in 'input' to drive other computers with the Connect button.
Start a new login session after adding that user to the groups.

The optional physical-input controller remains disabled. Pair peers and
configure a layout first, then enable it explicitly with:
  systemctl enable --now thekvm-agent.service
EOF
