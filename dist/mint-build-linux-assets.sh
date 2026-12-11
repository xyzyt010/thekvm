#!/bin/bash
set -e
cd /home/hs01/thekvm-build
cp /home/hs01/thekvm/target/release/kvm-daemon in/
cp /home/hs01/thekvm/target/release/kvm-ui in/
# Always build the .deb from the repo's packaging script (single source
# of truth for units, priority settings, postinst enrollment and config
# seeding). A stale scratch copy previously shipped Nice=-5 units and a
# postinst that never seeded the machine config.
cp /home/hs01/thekvm/packaging/linux/build-deb.sh build-deb-099.sh
SUDO_ASKPASS=/home/hs01/.qstt-askpass sudo -A env THEKVM_BUILD_DIR=/home/hs01/thekvm-build bash /home/hs01/thekvm-build/build-deb-099.sh
rm -rf stage
mkdir -p stage/TheKVM-Linux-x86_64
cp in/kvm-ui in/kvm-daemon stage/TheKVM-Linux-x86_64/
cp /home/hs01/thekvm/packaging/linux/install.sh \
   /home/hs01/thekvm/packaging/linux/thekvmd.service \
   /home/hs01/thekvm/packaging/linux/thekvm-agent.service \
   /home/hs01/thekvm/packaging/linux/thekvm-agent-user.service \
   /home/hs01/thekvm/packaging/linux/99-thekvm-uinput.rules \
   /home/hs01/thekvm/packaging/linux/thekvm.conf \
   /home/hs01/thekvm/packaging/linux/purge-thekvm.sh \
   stage/TheKVM-Linux-x86_64/
tar czf TheKVM-Linux-x86_64.tar.gz -C stage TheKVM-Linux-x86_64
echo "=== hashes ==="
sha256sum in/kvm-ui in/kvm-daemon thekvm_0.9.99_amd64.deb TheKVM-Linux-x86_64.tar.gz
