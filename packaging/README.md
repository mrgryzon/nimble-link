<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
# packaging/

Distribution files for the Linux daemon `nibbled` and the window `nibble-gtk`. `install.sh` puts the
first six into a package, for every package; the `.deb` also has the firewall profiles and the rpms the
firewalld service. Every package also has
`/usr/share/doc/nibble-link/THIRD-PARTY.txt`, the licences of the libraries in the programs. The autostart
entry is in none. Nothing here is installed by `cargo`.

| File | Installs to | Purpose |
|---|---|---|
| `systemd/nibbled.service` | `/usr/lib/systemd/user/` | User unit: `Type=notify`, `PartOf`/`After`/`WantedBy=graphical-session.target`, `Restart=on-failure` (max 5 starts per 2 min), sandboxing |
| `dbus/io.github.mrgryzon.Nibble.Daemon1.service` | `/usr/share/dbus-1/services/` | Session-bus activation; `SystemdService=nibbled.service` routes it through systemd |
| `dbus/io.github.mrgryzon.Nibble.service` | `/usr/share/dbus-1/services/` | Session-bus activation of the window: the tray's "Open Nibble Link" uses it, so the window does not inherit the daemon's sandbox |
| `desktop/io.github.mrgryzon.Nibble.desktop` | `/usr/share/applications/` | Menu entry of the window |
| `icons/io.github.mrgryzon.Nibble.svg` | `/usr/share/icons/hicolor/scalable/apps/` | Icon; also the tray's, as `-linked` (a link to it), with `-waiting`, `-paused` and `-attention` variants beside it |
| `icons/io.github.mrgryzon.Nibble-symbolic.svg` | `/usr/share/icons/hicolor/symbolic/apps/` | One-colour icon, which GNOME shows in notifications |
| `autostart/nibbled.desktop` | `/etc/xdg/autostart/` | Autostart for sessions that do not run user units; pings the bus name (idempotent activation) |
| `firewalld/nibble.xml` | `/usr/lib/firewalld/services/` | firewalld service: mDNS (UDP 5353) only |
| `ufw/nibble` | `/etc/ufw/applications.d/` | ufw application profile `Nibble`: mDNS (UDP 5353) only |

## Distributions

All packages are for x86_64. "Container" means: installed in a clean container of the distribution, the
programs run, D-Bus starts the daemon, an update keeps the identity and removal leaves no file of the
package. It does **not** mean that anyone has used it on a desktop of that distribution.

| Distribution | Package of a release | Tried |
|---|---|---|
| Arch Linux | `nibble-link-X.Y.Z-1-x86_64.pkg.tar.zst`, or `PKGBUILD-git` | container; on desktops in a virtual machine (niri, KDE Plasma, GNOME) |
| Debian 13 | `nibble-link_X.Y.Z-1_amd64.deb` | container |
| Ubuntu 26.04, 26.10 | the same `.deb` | container |
| Fedora 44 | `nibble-link-X.Y.Z-1.fc44.x86_64.rpm` | container |
| Fedora 45 | `nibble-link-X.Y.Z-1.fc45.x86_64.rpm` | container |
| openSUSE Tumbleweed | `nibble-link-X.Y.Z-1.tumbleweed.x86_64.rpm` | container |

**Not supported:** Ubuntu 24.04, Linux Mint 22 and Debian 12. Their GTK and libadwaita are older than the
GTK 4.18 and libadwaita 1.7 that the programs need.

Until the first release there are no packages to download.

## Arch Linux

Until the first release, only the second and third way work. **pacman does not update a package
installed in the first two ways by itself:** to update, repeat the same command.

**The package of a release** (from the [releases page](https://github.com/mrgryzon/nimble-link/releases)):

```sh
curl -fLO https://github.com/mrgryzon/nimble-link/releases/download/vX.Y.Z/nibble-link-X.Y.Z-1-x86_64.pkg.tar.zst
sudo pacman -U ./nibble-link-X.Y.Z-1-x86_64.pkg.tar.zst
```

The download is a step of its own because the package is not signed: pacman, as Arch sets it up, installs an
unsigned package from a file but refuses one straight from a URL. `SHA256SUMS` of the release has its checksum.

**The newest source**, as `nibble-link-git`. Needs `base-devel` and `git`; only one file is fetched, into an
empty folder:

```sh
mkdir nibble-link-git && cd nibble-link-git
curl -fLO https://raw.githubusercontent.com/mrgryzon/nimble-link/master/packaging/arch/PKGBUILD-git
makepkg -si -p PKGBUILD-git
```

**A clone of your own**, building what is committed, not your edits:

```sh
cd packaging/arch && makepkg -si
```

A Rust from rustup takes the version in `rust-toolchain.toml`, any other one has to be at least
`rust-version` in `Cargo.toml`. `CARGO_BUILD_JOBS=8 makepkg` limits the build. The version is the number
of commits, so a newer checkout is always a newer package.

`nibble-link-git` replaces `nibble-link` and the other way round; pacman asks before it removes the one.

## Debian and Ubuntu

The `.deb` of a release installs on Debian 13 and later and Ubuntu 25.04 and later (x86_64). To update,
install the newer one the same way.

```sh
sudo apt install ./nibble-link_X.Y.Z-1_amd64.deb
```

## Fedora and openSUSE

Download the rpm of your distribution from the [releases page](https://github.com/mrgryzon/nimble-link/releases)
and install the file. The packages are not signed, and no repository updates them: to update, install the
newer one the same way.

```sh
sudo dnf install ./nibble-link-X.Y.Z-1.fc45.x86_64.rpm                              # Fedora (fc44 on Fedora 44)
sudo zypper install --allow-unsigned-rpm ./nibble-link-X.Y.Z-1.tumbleweed.x86_64.rpm   # openSUSE Tumbleweed
```

dnf, as Fedora sets it up, installs an unsigned file without a word. zypper refuses it unless you give that
option, or answer "ignore" when it asks. Check the download against `SHA256SUMS` of the release.

## After installing

Start "Nibble Link" from the menu and turn on "Start with your session" in its Settings; no package enables
the daemon. After an update the old daemon still runs until you log in again, or run

```sh
systemctl --user daemon-reload && systemctl --user restart nibbled
```

Removing the package (`sudo pacman -R`, `sudo apt remove`, `sudo dnf remove` or `sudo zypper remove`, then `nibble-link`) keeps paired devices in
`~/.local/share/nibble`.

## Enable

```sh
systemctl --user enable --now nibbled.service   # starts with every graphical session
```

Without systemd user sessions the XDG autostart entry starts it at login, if you install it. If both are
present nothing starts twice: the autostart entry only activates the bus name, and the
daemon refuses a second owner of that name.

The unit expects `WAYLAND_DISPLAY`/`DISPLAY` in the user manager's environment; desktop
sessions import it (`dbus-update-activation-environment --systemd`). For the unit `/usr`, `/boot` and `/etc` are
read-only; everything else is not restricted, because received files go to a folder that the
user picks. Reading was never restricted: the daemon can read what the user can, and it checks by itself that other
devices get only what is in a shared folder.

## Firewall

Nothing is enabled automatically, and the profiles do not open the QUIC port, because
that port is random per install (49152-65535, docs/protocol/03 §3.1) and a static
service file cannot name it. Outbound dialing needs no rule. To let peers dial this PC,
open its port (shown by the daemon) for UDP and TCP in a local zone only. TCP is used where a network
blocks UDP (03 §3.9); without that rule everything works except being dialed on such a network:

The Arch package does not install the profiles, so copy the one you need first. The rpms and the `.deb`
install the firewalld service (`firewall-cmd --reload` makes it known); the `.deb` has the ufw profile in `/usr/share/doc/nibble-link/ufw-profile`. All of this as root:

```sh
# firewalld
cp packaging/firewalld/nibble.xml /etc/firewalld/services/
firewall-cmd --reload
firewall-cmd --permanent --zone=home --add-service=nibble --add-port=<port>/udp --add-port=<port>/tcp
firewall-cmd --reload
# ufw
cp packaging/ufw/nibble /etc/ufw/applications.d/
ufw allow from 192.168.0.0/16 to any app Nibble
ufw allow from 192.168.0.0/16 to any port <port> proto udp
ufw allow from 192.168.0.0/16 to any port <port> proto tcp
```

Adjust the source range to your LAN (also fd00::/8 for IPv6). mDNS on UDP 5353 is
only needed if no Avahi or resolved responder is open already.

## Validate

```sh
desktop-file-validate packaging/autostart/nibbled.desktop packaging/desktop/*.desktop
namcap packaging/arch/PKGBUILD packaging/arch/PKGBUILD-git   # Arch
xmllint --noout packaging/firewalld/nibble.xml
systemd-analyze --user verify packaging/systemd/nibbled.service   # complains if /usr/bin/nibbled is absent
```

The packages of a release are built by `release/` ([docs/releasing.md](../docs/releasing.md)).
