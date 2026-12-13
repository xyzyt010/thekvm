# TheKVM — Arch Linux package (AUR-style PKGBUILD).
#
# Build & install from a source checkout or release tarball:
#   makepkg -si
# (needs cargo + the -dev equivalent packages in makedepends; the
# runtime depends below are the Arch names for the same stack the
# .deb/tarball installers resolve on Debian/Fedora.)

pkgname=thekvm
pkgver=0.9.99
pkgrel=1
pkgdesc="Cross-OS keyboard/mouse sharing over QUIC (Windows + Linux)"
arch=('x86_64' 'aarch64')
url="https://github.com/xyzyt010/thekvm"
license=('GPL-3.0-or-later')
depends=('fontconfig' 'libayatana-appindicator' 'systemd' 'udev')
makedepends=('cargo' 'pkgconf' 'dbus' 'fontconfig' 'libinput' 'wayland'
             'libx11' 'libxi' 'libxtst' 'libxkbcommon')
source=("$pkgname-$pkgver.tar.gz")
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
  install -Dm0644 packaging/linux/thekvm.png \
    "$pkgdir/usr/share/icons/hicolor/256x256/apps/thekvm.png"
  install -Dm0644 packaging/linux/thekvm-ui.desktop \
    "$pkgdir/usr/share/applications/thekvm-ui.desktop"
  install -Dm0644 LICENSE "$pkgdir/usr/share/licenses/$pkgname/LICENSE"
}

post_install() {
  getent group thekvm >/dev/null || groupadd --system thekvm
  getent passwd thekvm >/dev/null || useradd --system --no-create-home \
    --home-dir /var/lib/thekvm --shell /usr/sbin/nologin \
    --gid thekvm thekvm
  usermod -aG input thekvm || true
  install -d -o thekvm -g thekvm -m 0770 /var/lib/thekvm 2>/dev/null || true
  echo "Enable the receiver with: systemctl enable --now thekvmd.service"
  echo "Log out and back in so group membership applies to your session."
}

post_remove() {
  install -d -o thekvm -g thekvm -m 0770 /var/lib/thekvm 2>/dev/null || true
}
