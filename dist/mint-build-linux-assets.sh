#!/bin/bash
set -e
cd /home/hs01/thekvm-build
ARCH="${THEKVM_ARCH:-$(dpkg --print-architecture)}"
case "$ARCH" in
    amd64) TAR_ARCH="x86_64" ;;
    arm64) TAR_ARCH="arm64" ;;
    *) echo "unsupported architecture: $ARCH" >&2; exit 1 ;;
esac
cp /home/hs01/thekvm/target/release/kvm-daemon in/
cp /home/hs01/thekvm/target/release/kvm-ui in/
# Always build the .deb from the repo's packaging script (single source
# of truth for units, priority settings, postinst enrollment and config
# seeding). A stale scratch copy previously shipped Nice=-5 units and a
# postinst that never seeded the machine config.
cp /home/hs01/thekvm/packaging/linux/build-deb.sh build-deb-099.sh
SUDO_ASKPASS=/home/hs01/.qstt-askpass sudo -A env \
    THEKVM_BUILD_DIR=/home/hs01/thekvm-build THEKVM_ARCH="$ARCH" \
    bash /home/hs01/thekvm-build/build-deb-099.sh
rm -rf stage
mkdir -p "stage/TheKVM-Linux-${TAR_ARCH}"
cp in/kvm-ui in/kvm-daemon "stage/TheKVM-Linux-${TAR_ARCH}/"
cp /home/hs01/thekvm/packaging/linux/install.sh \
   /home/hs01/thekvm/packaging/linux/thekvmd.service \
   /home/hs01/thekvm/packaging/linux/thekvm-agent.service \
   /home/hs01/thekvm/packaging/linux/thekvm-agent-user.service \
   /home/hs01/thekvm/packaging/linux/99-thekvm-uinput.rules \
   /home/hs01/thekvm/packaging/linux/thekvm.conf \
   /home/hs01/thekvm/packaging/linux/purge-thekvm.sh \
   /home/hs01/thekvm/packaging/linux/thekvm-ui.desktop \
   /home/hs01/thekvm/packaging/linux/thekvm-ui-autostart.desktop \
   /home/hs01/thekvm/packaging/linux/thekvm.png \
   "stage/TheKVM-Linux-${TAR_ARCH}/"
tar czf "TheKVM-Linux-${TAR_ARCH}.tar.gz" -C stage "TheKVM-Linux-${TAR_ARCH}"
echo "=== hashes ==="
sha256sum in/kvm-ui in/kvm-daemon "thekvm_0.9.99_${ARCH}.deb" "TheKVM-Linux-${TAR_ARCH}.tar.gz"
