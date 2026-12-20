#!/bin/sh
# TheKVM one-shot installer for Linux (systemd desktop distros:
# Ubuntu/Debian/Mint, Fedora/RHEL, Arch, openSUSE, Gentoo, Void, Alpine).
# Fast path (default): download the prebuilt package for THIS machine's
# architecture from the latest GitHub release and install it — no
# toolchain, no compiling:
#   * Debian family (dpkg present): the .deb for amd64 or arm64
#   * every other distro: the portable tarball + install.sh, which
#     resolves UI dependencies with dnf/pacman/zypper/apk/emerge/xbps
# Downloads are verified against the release SHA256SUMS.txt when the
# release publishes one (all current releases do).
# Fallback: --from-source clones this repo and builds release binaries.
#
# Usage (one paste):
#   curl -fsSL https://raw.githubusercontent.com/xyzyt010/thekvm/main/packaging/linux/install-github.sh | sudo bash
# Explicit desktop user / pinned version / source build:
#   curl -fsSL .../install-github.sh -o /tmp/thekvm-install.sh
#   sudo bash /tmp/thekvm-install.sh --desktop-user "$USER"
#   sudo bash /tmp/thekvm-install.sh --version 0.9.99
#   sudo bash /tmp/thekvm-install.sh --from-source
set -eu

REPO="xyzyt010/thekvm"
VERSION="latest"
FROM_SOURCE=0
DESKTOP_USER="${SUDO_USER:-${USER:-}}"

while [ "$#" -gt 0 ]; do
    case "$1" in
        --desktop-user)
            DESKTOP_USER="$2"
            shift 2
            ;;
        --version)
            VERSION="$2"
            shift 2
            ;;
        --from-source)
            FROM_SOURCE=1
            shift
            ;;
        --)
            shift
            break
            ;;
        *)
            echo "usage: $0 [--desktop-user LOGIN] [--version VER|latest] [--from-source]" >&2
            exit 2
            ;;
    esac
done

if [ "$(id -u)" -ne 0 ]; then
    echo "run as root (try: curl ... | sudo bash)" >&2
    exit 1
fi

# --- machine architecture -------------------------------------------------
# Release assets exist for x86_64 and ARM64; never guess: an amd64 .deb
# on an ARM machine dies in dpkg with a confusing error.
case "$(uname -m)" in
    x86_64|amd64)
        DEB_ARCH="amd64"
        TAR_ARCH="x86_64"
        ;;
    aarch64|arm64)
        DEB_ARCH="arm64"
        TAR_ARCH="arm64"
        ;;
    *)
        echo "unsupported machine architecture: $(uname -m) (TheKVM releases cover x86_64 and ARM64)" >&2
        exit 1
        ;;
esac

release_api_url() {
    if [ "$VERSION" = "latest" ]; then
        echo "https://api.github.com/repos/$REPO/releases/latest"
    else
        case "$VERSION" in
            v*) echo "https://api.github.com/repos/$REPO/releases/tags/$VERSION" ;;
            *)  echo "https://api.github.com/repos/$REPO/releases/tags/v$VERSION" ;;
        esac
    fi
}

# First browser_download_url in the release JSON matching the pattern.
asset_url() {
    # $1 = API URL, $2 = grep -E pattern (case-insensitive)
    curl -fsSL "$1" | grep browser_download_url | grep -i -E "$2" | head -n 1 | cut -d'"' -f4
}

# Verify $1 against the release SHA256SUMS.txt (when published). A
# missing sums file warns and continues (old releases); a mismatch is
# fatal — corrupted or tampered downloads must never reach dpkg/install.
verify_sha256() {
    api_url="$1"
    file="$2"
    base=$(basename "$file")
    sums_url=$(asset_url "$api_url" 'SHA256SUMS\.txt$' || true)
    if [ -z "$sums_url" ]; then
        echo "warning: this release has no SHA256SUMS.txt; skipping checksum verification" >&2
        return 0
    fi
    curl -fsSL -o /tmp/thekvm-SHA256SUMS.txt "$sums_url"
    expected=$(grep -E "[[:space:]][*]?${base}$" /tmp/thekvm-SHA256SUMS.txt | head -n 1 | awk '{print $1}')
    actual=$(sha256sum "$file" | awk '{print $1}')
    if [ -z "$expected" ]; then
        echo "warning: $base is not listed in SHA256SUMS.txt; skipping checksum verification" >&2
        return 0
    fi
    if [ "$expected" != "$actual" ]; then
        echo "error: checksum mismatch for $base (expected $expected, got $actual); refusing to install" >&2
        exit 1
    fi
    echo "checksum verified: $base"
}

install_from_source() {
    REPO_URL="https://github.com/$REPO.git"
    WORK_DIR="/tmp/thekvm-build-src"
    if [ "$VERSION" = "latest" ]; then
        BRANCH="main"
    else
        case "$VERSION" in
            v*) BRANCH="$VERSION" ;;
            *)  BRANCH="v$VERSION" ;;
        esac
    fi
    export DEBIAN_FRONTEND=noninteractive
    # Dependency installers per package manager (source builds need the
    # -dev packages, unlike the prebuilt fast path).
    if command -v apt-get >/dev/null 2>&1; then
        apt-get update
        apt-get install -y --no-install-recommends \
            ca-certificates curl git build-essential pkg-config \
            libdbus-1-dev libfontconfig1-dev libgtk-3-dev libinput-dev libwayland-dev \
            libx11-xcb-dev libxi-dev libxkbcommon-dev libxtst-dev \
            libayatana-appindicator3-dev || apt-get install -y --no-install-recommends \
            ca-certificates curl git build-essential pkg-config \
            libdbus-1-dev libfontconfig1-dev libgtk-3-dev libinput-dev libwayland-dev \
            libx11-xcb-dev libxi-dev libxkbcommon-dev libxtst-dev
    elif command -v dnf >/dev/null 2>&1; then
        dnf install -y gcc pkgconf-pkg-config git curl \
            dbus-devel fontconfig-devel gtk3-devel libinput-devel \
            libwayland-devel libX11-devel libXi-devel libXtst-devel \
            libxkbcommon-devel libappindicator-gtk3-devel
    elif command -v pacman >/dev/null 2>&1; then
        pacman -Sy --noconfirm --needed base-devel pkgconf git curl \
            dbus fontconfig gtk3 libinput wayland libx11 libxi libxtst \
            libxkbcommon libayatana-appindicator
    elif command -v emerge >/dev/null 2>&1; then
        emerge --noreplace dev-vcs/git dev-lang/rust virtual/pkgconfig \
            sys-apps/dbus media-libs/fontconfig \
            dev-libs/libinput dev-libs/wayland x11-libs/gtk+:3 x11-libs/libxcb \
            x11-libs/libX11 x11-libs/libXi x11-libs/libXtst x11-libs/libxkbcommon \
            dev-libs/libayatana-appindicator
    elif command -v zypper >/dev/null 2>&1; then
        zypper --non-interactive install gcc pkg-config git curl \
            dbus-1-devel fontconfig-devel gtk3-devel libinput-devel \
            libwayland-devel libX11-devel libXi-devel libXtst-devel \
            libxkbcommon-devel libappindicator3-devel || \
            zypper --non-interactive install \
            gcc pkg-config git curl dbus-1-devel fontconfig-devel gtk3-devel \
            libinput-devel libwayland-devel libX11-devel libXi-devel \
            libXtst-devel libxkbcommon-devel
    elif command -v xbps-install >/dev/null 2>&1; then
        xbps-install -Sy base-devel pkg-config git curl fontconfig-devel \
            gtk+3-devel libxkbcommon-devel wayland-devel libayatana-appindicator
    elif command -v apk >/dev/null 2>&1; then
        apk add --no-cache build-base pkgconf git curl fontconfig-dev \
            gtk+3.0-dev libxkbcommon-dev wayland-dev libayatana-appindicator
    else
        echo "source builds need a supported package manager for build dependencies (apt/dnf/pacman/emerge/zypper/xbps/apk); install them manually and re-run" >&2
        exit 1
    fi
    if ! command -v cargo >/dev/null 2>&1; then
        curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs -o /tmp/rustup-init.sh
        sh /tmp/rustup-init.sh -y --profile minimal --default-toolchain stable
        export PATH="$PATH:/root/.cargo/bin"
    fi
    export PATH="$PATH:/root/.cargo/bin:$HOME/.cargo/bin"
    rm -rf "$WORK_DIR"
    git clone --depth 1 --branch "$BRANCH" "$REPO_URL" "$WORK_DIR"
    cd "$WORK_DIR"
    cargo build --release -p kvm-daemon -p kvm-ui
    if [ -n "$DESKTOP_USER" ]; then
        # install.sh reads THEKVM_DESKTOP_USER/SUDO_USER to enroll the user.
        if [ -z "${SUDO_USER:-}" ]; then
            export SUDO_USER="$DESKTOP_USER"
        fi
        THEKVM_DESKTOP_USER="$DESKTOP_USER" sh packaging/linux/install.sh --desktop-user "$DESKTOP_USER"
    else
        sh packaging/linux/install.sh
    fi
}

install_deb() {
    api_url="$1"
    deb_url=$(asset_url "$api_url" "${DEB_ARCH}\.deb$" || true)
    if [ -z "$deb_url" ]; then
        echo "no ${DEB_ARCH} .deb found in release $VERSION" >&2
        exit 1
    fi
    echo "downloading $deb_url ..."
    curl -fsSL -o /tmp/thekvm.deb "$deb_url"
    verify_sha256 "$api_url" /tmp/thekvm.deb
    export DEBIAN_FRONTEND=noninteractive
    if command -v apt-get >/dev/null 2>&1; then
        apt-get update
        # The .deb postinst creates the service account, enrolls desktop
        # users, loads uinput, and enables the receiver service.
        apt-get install -y /tmp/thekvm.deb
    else
        dpkg -i /tmp/thekvm.deb
    fi
    rm -f /tmp/thekvm.deb
}

install_tarball() {
    api_url="$1"
    tar_url=$(asset_url "$api_url" "linux-${TAR_ARCH}\.tar\.gz$" || true)
    if [ -z "$tar_url" ]; then
        echo "no linux-${TAR_ARCH} tarball found in release $VERSION" >&2
        exit 1
    fi
    echo "downloading $tar_url ..."
    curl -fsSL -o /tmp/thekvm.tar.gz "$tar_url"
    verify_sha256 "$api_url" /tmp/thekvm.tar.gz
    WORK_DIR=$(mktemp -d)
    tar xzf /tmp/thekvm.tar.gz -C "$WORK_DIR"
    rm -f /tmp/thekvm.tar.gz
    INSTALL_DIR=$(find "$WORK_DIR" -maxdepth 2 -name install.sh -exec dirname {} \; | head -n 1)
    if [ -z "$INSTALL_DIR" ]; then
        echo "the downloaded tarball does not contain install.sh" >&2
        exit 1
    fi
    cd "$INSTALL_DIR"
    if [ -n "$DESKTOP_USER" ]; then
        sh ./install.sh --desktop-user "$DESKTOP_USER"
    else
        sh ./install.sh
    fi
}

install_from_release() {
    API_URL=$(release_api_url)
    echo "fetching release metadata from $API_URL ..."
    # Debian family gets the .deb (service account, groups, units via
    # maintainer scripts); everyone else gets the portable tarball,
    # whose install.sh handles dnf/pacman/zypper/apk/emerge/xbps.
    if command -v dpkg >/dev/null 2>&1; then
        install_deb "$API_URL"
    else
        install_tarball "$API_URL"
    fi
}

if [ "$FROM_SOURCE" = "1" ]; then
    install_from_source
else
    install_from_release
fi

echo ""
echo "TheKVM installed."
echo "Log out and back in once so group membership applies, then launch"
echo "TheKVM from the start menu, pair with your other machine, Connect."
