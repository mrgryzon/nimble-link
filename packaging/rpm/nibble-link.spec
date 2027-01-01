# SPDX-License-Identifier: GPL-3.0-or-later
#
# The rpm for Fedora and openSUSE Tumbleweed. It only packages: packaging/release/rpm.sh
# builds the programs first, passes nibble_repo and nibble_version, and adds the changelog.

# The programs are built without debug information.
%global debug_package %{nil}

Name:           nibble-link
Version:        %{nibble_version}
# Each distribution needs its own build; Tumbleweed has no %%{dist}.
%if 0%{?suse_version}
Release:        1.tumbleweed
%else
Release:        1%{?dist}
%endif
Summary:        Clipboard sync between Android phones and Linux PCs
License:        GPL-3.0-or-later
URL:            https://github.com/mrgryzon/nimble-link

# rpm finds the libraries the programs link to by itself. These it cannot see.
%if 0%{?suse_version}
Requires:       dbus-1
%else
Requires:       dbus
%endif
Requires:       hicolor-icon-theme
Suggests:       gnome-keyring
Suggests:       xdg-desktop-portal-gnome

%description
Nibble Link shares the clipboard and files between Android phones and Linux PCs
on the local network. The devices connect to each other directly and encrypted,
without an account or a server.

This package has the daemon and its window.

%install
cd %{nibble_repo}
packaging/install.sh target/release %{buildroot}
strip --strip-unneeded %{buildroot}/usr/bin/nibbled %{buildroot}/usr/bin/nibble-gtk
# Nothing is opened by this: firewalld only offers the service.
install -Dm644 -t %{buildroot}/usr/lib/firewalld/services packaging/firewalld/nibble.xml
install -Dm644 -t %{buildroot}/usr/share/licenses/nibble-link LICENSE

%files
%dir /usr/share/licenses/nibble-link
%license /usr/share/licenses/nibble-link/LICENSE
# Marked as a licence so that an installation without documentation keeps it. The window's
# About dialog links to this path.
%dir /usr/share/doc/nibble-link
%license /usr/share/doc/nibble-link/THIRD-PARTY.txt
/usr/bin/nibbled
/usr/bin/nibble-gtk
/usr/lib/systemd/user/nibbled.service
/usr/lib/firewalld/services/nibble.xml
/usr/share/dbus-1/services/io.github.mrgryzon.Nibble*.service
/usr/share/applications/io.github.mrgryzon.Nibble.desktop
/usr/share/icons/hicolor/scalable/apps/io.github.mrgryzon.Nibble*.svg
/usr/share/icons/hicolor/symbolic/apps/io.github.mrgryzon.Nibble-symbolic.svg
