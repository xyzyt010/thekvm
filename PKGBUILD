# TheKVM — Arch Linux package (AUR-style PKGBUILD).
#
# Build & install from a source checkout or release tarball:
#   makepkg -si
# (needs cargo + the make dependencies below; the runtime depends are the
# Arch names for the same stack the .deb/tarball installers resolve on
# Debian/Fedora/Gentoo.)
#
# The source tarball is the GitHub tag archive for v$pkgver (top directory
# thekvm-$pkgver). Run `updpkgsums` before submitting/updating an AUR package
# so sha256sums carries the real tarball hash instead of SKIP.

pkgname=thekvm
pkgver=0.10.0
pkgrel=1
pkgdesc="Cross-OS keyboard/mouse sharing over QUIC (Windows + Linux)"
arch=('x86_64' 'aarch64')
url="https://github.com/xyzyt010/thekvm"
license=('GPL-3.0-or-later')
depends=('fontconfig' 'gtk3' 'libayatana-appindicator' 'libxcb'
         'libxkbcommon' 'systemd' 'udev' 'wayland')
makedepends=('cargo' 'pkgconf' 'fontconfig' 'gtk3' 'libxkbcommon' 'wayland')
optdepends=('xdg-desktop-portal: Wayland input-capture portal'
            'xdg-desktop-portal-gnome: GNOME portal backend for Wayland'
            'xdg-desktop-portal-kde: KDE portal backend for Wayland'
            'xdg-desktop-portal-wlr: wlroots portal backend for Wayland')
source=("$pkgname-$pkgver.tar.gz::$url/archive/refs/tags/v$pkgver.tar.gz")
sha256sums=('SKIP')

build() {
  cd "$srcdir/$pkgname-$pkgver"
  cargo build --release --frozen -p kvm-daemon -p kvm-ui
}

package() {
  cd "$srcdir/$pkgname-$pkgver"
  install -Dm0755 target/release/kvm-daemon "$pkgdir/usr/bin/kvm-daemon"
  install -Dm0755 target/release/kvm-ui "$pkgdir/usr/bin/kvm-ui"
  install -Dm0644 packaging/linux/thekvmd.service \
    "$pkgdir/usr/lib/systemd/system/thekvmd.service"
  install -Dm0644 packaging/linux/thekvm-agent.service \
    "$pkgdir/usr/lib/systemd/system/thekvm-agent.service"
  install -Dm0644 packaging/linux/thekvm-agent-user.service \
    "$pkgdir/usr/lib/systemd/user/thekvm-agent-user.service"
  install -Dm0644 packaging/linux/99-thekvm-uinput.rules \
    "$pkgdir/usr/lib/udev/rules.d/99-thekvm-uinput.rules"
  install -Dm0644 packaging/linux/thekvm.conf \
    "$pkgdir/usr/lib/modules-load.d/thekvm.conf"
  install -Dm0644 packaging/linux/thekvm.png \
    "$pkgdir/usr/share/icons/hicolor/256x256/apps/thekvm.png"
  install -Dm0644 packaging/linux/thekvm-ui.desktop \
    "$pkgdir/usr/share/applications/thekvm-ui.desktop"
  install -Dm0644 packaging/linux/thekvm-ui-autostart.desktop \
    "$pkgdir/etc/xdg/autostart/thekvm-ui.desktop"
  install -Dm0644 LICENSE "$pkgdir/usr/share/licenses/$pkgname/LICENSE"
}

_thekvm_setup() {
  getent group thekvm >/dev/null || groupadd --system thekvm
  getent passwd thekvm >/dev/null || useradd --system --no-create-home \
    --home-dir /var/lib/thekvm --shell /usr/sbin/nologin \
    --gid thekvm thekvm
  usermod -aG input thekvm 2>/dev/null || true
  install -d -o thekvm -g thekvm -m 0770 /var/lib/thekvm 2>/dev/null || true
  udevadm control --reload-rules >/dev/null 2>&1 || true
  udevadm trigger --name-match=uinput >/dev/null 2>&1 || true
  echo "Enable the receiver with: systemctl enable --now thekvmd.service"
  echo "Log out and back in so thekvm/input group membership applies to your desktop session."
  echo "Wayland capture also needs xdg-desktop-portal plus a compositor portal backend."
}

post_install() {
  _thekvm_setup
}

post_upgrade() {
  _thekvm_setup
}

post_remove() {
  install -d -o thekvm -g thekvm -m 0770 /var/lib/thekvm 2>/dev/null || true
}
