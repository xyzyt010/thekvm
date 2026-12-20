#!/bin/sh
# Collect TheKVM input diagnostics from this machine and optionally a remote
# SSH machine. Does not read identity keys or print secrets.
#
# Usage:
#   sh tools/collect-input-diagnostics.sh [--remote user@host] [--key KEY] [--out DIR]
set -eu

# Streamed to a remote host by the launcher below: print the bundle to stdout.
if [ "${1:-}" = "--bundle-only" ]; then
    echo "=== date/uname ==="
    date -u || true
    uname -a || true
    echo "=== os-release ==="
    cat /etc/os-release 2>/dev/null || true
    echo "=== session env ==="
    echo "XDG_SESSION_TYPE=${XDG_SESSION_TYPE:-}"
    echo "DISPLAY=${DISPLAY:-}"
    echo "WAYLAND_DISPLAY=${WAYLAND_DISPLAY:-}"
    echo "XAUTHORITY=${XAUTHORITY:-}"
    echo "=== active VT / sessions ==="
    cat /sys/class/tty/tty0/active 2>/dev/null || true
    loginctl list-sessions --no-legend 2>/dev/null || true
    echo "=== X11/Wayland input devices ==="
    if command -v xinput >/dev/null 2>&1 && [ -n "${DISPLAY:-}" ]; then
        xinput list --short 2>&1 || true
    fi
    echo "=== kvm-daemon doctor ==="
    if command -v kvm-daemon >/dev/null 2>&1; then
        kvm-daemon doctor 2>&1 || true
        echo "=== kvm-daemon status ==="
        kvm-daemon status 2>&1 || true
    fi
    echo "=== systemd thekvmd ==="
    systemctl status thekvmd --no-pager 2>&1 | head -40 || true
    echo "=== journal thekvmd (last 1200 lines) ==="
    journalctl -u thekvmd -n 1200 --no-pager 2>&1 || true
    echo "=== latest link log (last 2500 lines) ==="
    LINK=$(find "${HOME:-/nonexistent}/.config/thekvm" -maxdepth 1 -name 'link-*.log' -printf '%T@ %p\n' 2>/dev/null | sort -n | tail -1 | cut -d' ' -f2- || true)
    if [ -n "${LINK:-}" ] && [ -f "$LINK" ]; then
        echo "# $LINK"
        tail -n 2500 "$LINK" 2>/dev/null || true
    fi
    echo "=== ui.log (last 700 lines) ==="
    tail -n 700 "${HOME:-/nonexistent}/.config/thekvm/ui.log" 2>/dev/null || true
    echo "=== config/peers (no identity keys) ==="
    for f in "${HOME:-/nonexistent}/.config/thekvm/config.json" \
             "${HOME:-/nonexistent}/.config/thekvm/peers.json" \
             /var/lib/thekvm/config.json /var/lib/thekvm/peers.json; do
        if [ -r "$f" ]; then echo "--- $f"; cat "$f"; echo; fi
    done
    exit 0
fi

REMOTE=""
KEY=""
OUT=""
while [ "$#" -gt 0 ]; do
    case "$1" in
        --remote) REMOTE=${2:?--remote needs user@host}; shift 2 ;;
        --key) KEY=${2:?--key needs a path}; shift 2 ;;
        --out) OUT=${2:?--out needs a directory}; shift 2 ;;
        -h|--help)
            echo "usage: $0 [--remote user@host] [--key PATH] [--out DIR]" >&2
            exit 0 ;;
        *) echo "unknown argument: $1" >&2; exit 2 ;;
    esac
done
OUT=${OUT:-"/tmp/opencode/thekvm-diag-$(date +%Y%m%d-%H%M%S)"}
mkdir -p "$OUT"
SELF_DIR=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
SELF="$SELF_DIR/$(basename -- "$0")"

DISPLAY="${DISPLAY:-:0}" XAUTHORITY="${XAUTHORITY:-$HOME/.Xauthority}" \
    sh "$SELF" --bundle-only > "$OUT/local-bundle.txt" 2>&1 || true

if [ -n "$REMOTE" ]; then
    if [ -n "$KEY" ]; then
        ssh -i "$KEY" -o IdentitiesOnly=yes -o BatchMode=yes "$REMOTE" \
            'DISPLAY=:0 XAUTHORITY=$HOME/.Xauthority bash -s -- --bundle-only' \
            < "$SELF" > "$OUT/remote-bundle.txt" 2>&1 || true
    else
        ssh -o BatchMode=yes "$REMOTE" \
            'DISPLAY=:0 XAUTHORITY=$HOME/.Xauthority bash -s -- --bundle-only' \
            < "$SELF" > "$OUT/remote-bundle.txt" 2>&1 || true
    fi
fi

echo "Diagnostics collected in $OUT"
