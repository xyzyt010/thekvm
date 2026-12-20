#!/bin/sh
# Remove every trace of TheKVM from this machine: running processes,
# the .deb package (if installed), binaries, systemd units, autostart
# entries, udev rules and the desktop entry. Run as root:
#
#   sudo sh purge-thekvm.sh              # keep identity/config/peers
#   sudo sh purge-thekvm.sh --purge-data # also wipe machine + per-user
#                                        # state (identity, pairing,
#                                        # config) for a true clean slate;
#                                        # you will need to re-pair peers
#
# Group memberships (thekvm/input) are intentionally left in place:
# they are harmless without the app and save a second logout/login
# round-trip when reinstalling.
set -eu

PURGE_DATA=0
for arg in "$@"; do
    case "$arg" in
        --purge-data) PURGE_DATA=1 ;;
        *) echo "usage: $0 [--purge-data]" >&2; exit 2 ;;
    esac
done

if [ "$(id -u)" -ne 0 ]; then
    echo "purge-thekvm.sh must be run as root (try: sudo sh purge-thekvm.sh)" >&2
    exit 1
fi

echo "stopping services and processes..."
for unit in thekvmd.service thekvm-agent.service; do
    systemctl stop "$unit" 2>/dev/null || true
    systemctl disable "$unit" 2>/dev/null || true
done
systemctl --user -M "${SUDO_USER:-root}@" stop thekvm-agent-user.service 2>/dev/null || true
pkill -f 'kvm-ui' 2>/dev/null || true
pkill -f 'kvm-daemon' 2>/dev/null || true
sleep 1
pkill -9 -f 'kvm-ui' 2>/dev/null || true
pkill -9 -f 'kvm-daemon' 2>/dev/null || true

echo "removing package (if installed)..."
if command -v dpkg >/dev/null 2>&1 && dpkg -l thekvm >/dev/null 2>&1; then
    # purge removes the package's own files; our manual fallbacks below
    # cover tarball/manual installs that dpkg knows nothing about.
    dpkg --purge thekvm 2>/dev/null || apt-get purge -y thekvm 2>/dev/null || true
fi

echo "removing binaries, units and integration files..."
rm -f /usr/bin/kvm-daemon /usr/bin/kvm-ui /usr/local/bin/kvm-daemon /usr/local/bin/kvm-ui
rm -f /etc/systemd/system/thekvmd.service /etc/systemd/system/thekvm-agent.service
rm -f /lib/systemd/system/thekvmd.service /lib/systemd/system/thekvm-agent.service
rm -f /usr/lib/systemd/system/thekvmd.service /usr/lib/systemd/system/thekvm-agent.service
rm -f /usr/lib/systemd/user/thekvm-agent-user.service ~/.config/systemd/user/thekvm-agent-user.service
rm -f /usr/share/applications/thekvm-ui.desktop /usr/share/applications/thekvm.desktop
rm -f /etc/xdg/autostart/thekvm-ui.desktop
rm -f /etc/udev/rules.d/99-thekvm-uinput.rules
rm -f /etc/modules-load.d/thekvm.conf
systemctl daemon-reload 2>/dev/null || true
systemctl reset-failed thekvmd.service thekvm-agent.service 2>/dev/null || true
udevadm control --reload-rules 2>/dev/null || true

if [ "$PURGE_DATA" = "1" ]; then
    echo "purging machine and per-user state (identity, peers, config)..."
    rm -rf /var/lib/thekvm
    for USER_NAME in $(awk -F: '$3 >= 1000 && $3 < 65534 {print $1}' /etc/passwd 2>/dev/null); do
        HOME_DIR=$(getent passwd "$USER_NAME" 2>/dev/null | cut -d: -f6)
        if [ -n "${HOME_DIR:-}" ] && [ -d "$HOME_DIR" ]; then
            rm -rf "$HOME_DIR/.local/share/thekvm" "$HOME_DIR/.config/thekvm"
        fi
    done
    rm -rf /root/.local/share/thekvm /root/.config/thekvm
else
    echo "keeping /var/lib/thekvm and per-user state (re-run with --purge-data to wipe)"
fi

echo "TheKVM removed. Reinstall cleanly with the current release:"
echo "  sudo apt-get install -y ./thekvm_0.9.99_\$(dpkg --print-architecture 2>/dev/null || echo amd64).deb"
echo "then log out and back in once so group memberships apply."
