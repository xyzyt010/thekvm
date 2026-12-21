# TheKVM — Fedora/RHEL/openSUSE package spec.
#
# Build (from a release source tarball that contains packaging/linux):
#   dnf-builddep -y thekvm.spec   (or: sudo dnf install cargo rust ...)
#   cargo vendor vendor && tarball-vendor trick per Fedora Rust policy,
#   or simply: rpmbuild -bb thekvm.spec --define "_sourcedir $PWD"
# A prebuilt-binary variant for COPR can reuse the %install section with
# the release binaries staged in SOURCES.
#
# The same units/udev/desktop files ship in the .deb and the portable
# tarball; this spec is the RPM-family expression of that one layout.
# Supported release architectures: x86_64 and aarch64 (native runners).

%global debug_package %{nil}

Name:           thekvm
Version:        0.10.0
Release:        1%{?dist}
Summary:        Cross-OS keyboard/mouse sharing over QUIC (Windows + Linux)
License:        GPL-3.0-or-later
URL:            https://github.com/xyzyt010/thekvm
# Source tarball: %{url}/archive/refs/tags/v%{version}.tar.gz
# (unpacks as thekvm-%{version}; rename to %{name}-%{version}.tar.gz for rpmbuild)
Source0:        %{name}-%{version}.tar.gz
ExclusiveArch:  x86_64 aarch64
BuildRequires:  cargo
BuildRequires:  rust
BuildRequires:  gtk3-devel
BuildRequires:  fontconfig-devel
BuildRequires:  libxkbcommon-devel
BuildRequires:  libX11-devel
BuildRequires:  libXi-devel
BuildRequires:  libXtst-devel
BuildRequires:  systemd-rpm-macros
%if 0%{?suse_version}
BuildRequires:  pkg-config
BuildRequires:  wayland-devel
BuildRequires:  libayatana-appindicator3-devel
Requires:       fontconfig
Requires:       libgtk-3-0
Requires:       libayatana-appindicator3-1
Requires:       libxcb1
Requires:       libxkbcommon0
%else
BuildRequires:  pkgconf-pkg-config
BuildRequires:  libwayland-devel
BuildRequires:  libappindicator-gtk3-devel
Requires:       fontconfig
Requires:       gtk3
Requires:       libappindicator-gtk3
Requires:       libxcb
Requires:       libxkbcommon
%endif
Requires:       systemd
Requires:       udev
%{?systemd_requires}
Provides:       bundled(thekvm) = %{version}

%description
TheKVM shares one keyboard and mouse across Windows and Linux machines
over an authenticated QUIC transport, with optional lock-screen control
through a privileged receiver service and /dev/uinput virtual HID.

%prep
%autosetup -n %{name}-%{version}

%build
cargo build --release --frozen -p kvm-daemon -p kvm-ui

%install
install -Dpm0755 target/release/kvm-daemon %{buildroot}%{_bindir}/kvm-daemon
install -Dpm0755 target/release/kvm-ui %{buildroot}%{_bindir}/kvm-ui
install -Dpm0644 packaging/linux/thekvmd.service \
    %{buildroot}%{_unitdir}/thekvmd.service
install -Dpm0644 packaging/linux/thekvm-agent.service \
    %{buildroot}%{_unitdir}/thekvm-agent.service
install -Dpm0644 packaging/linux/thekvm-agent-user.service \
    %{buildroot}%{_userunitdir}/thekvm-agent-user.service
install -Dpm0644 packaging/linux/99-thekvm-uinput.rules \
    %{buildroot}%{_udevrulesdir}/99-thekvm-uinput.rules
install -Dpm0644 packaging/linux/thekvm.conf \
    %{buildroot}%{_prefix}/lib/modules-load.d/thekvm.conf
install -Dpm0644 packaging/linux/thekvm.png \
    %{buildroot}%{_datadir}/icons/hicolor/256x256/apps/thekvm.png
install -Dpm0644 packaging/linux/thekvm-ui.desktop \
    %{buildroot}%{_datadir}/applications/thekvm-ui.desktop
install -Dpm0644 packaging/linux/thekvm-ui-autostart.desktop \
    %{buildroot}%{_sysconfdir}/xdg/autostart/thekvm-ui.desktop
install -Dpm0644 LICENSE %{buildroot}%{_datadir}/doc/%{name}/LICENSE

%pre
getent group thekvm >/dev/null || groupadd --system thekvm
getent passwd thekvm >/dev/null || useradd --system --no-create-home \
    --home-dir /var/lib/thekvm --shell /usr/sbin/nologin \
    --gid thekvm thekvm
usermod -aG input thekvm || true

%post
%systemd_post thekvmd.service
install -d -o thekvm -g thekvm -m 0770 /var/lib/thekvm 2>/dev/null || true
if command -v udevadm >/dev/null 2>&1; then
    udevadm control --reload-rules >/dev/null 2>&1 || true
    udevadm trigger --name-match=uinput >/dev/null 2>&1 || true
fi

%preun
%systemd_preun thekvmd.service

%postun
%systemd_postun_with_restart thekvmd.service

%files
%license LICENSE
%doc README.md
%{_bindir}/kvm-daemon
%{_bindir}/kvm-ui
%{_unitdir}/thekvmd.service
%{_unitdir}/thekvm-agent.service
%{_userunitdir}/thekvm-agent-user.service
%{_udevrulesdir}/99-thekvm-uinput.rules
%{_prefix}/lib/modules-load.d/thekvm.conf
%{_datadir}/icons/hicolor/256x256/apps/thekvm.png
%{_datadir}/applications/thekvm-ui.desktop
%config(noreplace) %{_sysconfdir}/xdg/autostart/thekvm-ui.desktop

%changelog
* Tue Dec 22 2026 TheKVM project <https://github.com/xyzyt010/thekvm> - 0.10.0-1
- Smooth Linux crossings, exact X11 text injection, Android two-position rotation UI

* Sun Dec 13 2026 TheKVM project <https://github.com/xyzyt010/thekvm> - 0.9.99-1
- Initial RPM packaging for Fedora-family distros.
