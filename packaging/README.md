<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
# packaging/

Distribution files for the Linux daemon `nibbled` and the window `nibble-gtk`. The Arch `PKGBUILD`
installs the first six, not the autostart entry and the firewall profiles; there is no `.deb` yet. Nothing here is installed by `cargo`.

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

## Arch package

Build it from a Git clone (not a downloaded archive) on an x86_64 Arch system with `base-devel` and `git`;
`makepkg -s` installs the other dependencies. A Rust from rustup takes the version in `rust-toolchain.toml`,
any other one has to be at least `rust-version` in `Cargo.toml`.

```sh
cd packaging/arch && makepkg -si            # install or update; builds what is committed, not your edits
systemctl --user daemon-reload && systemctl --user restart nibbled   # after an update: the old daemon still runs
sudo pacman -R nibble-link                  # remove; paired devices stay in ~/.local/share/nibble
```

Then start "Nibble Link" from the menu and turn on "Start with your session" in its Settings. The version is the
number of commits, so a newer checkout is always a newer package. `CARGO_BUILD_JOBS=8 makepkg` limits the build.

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

The package does not install the profiles, so copy the one you need first (all of this as root):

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
namcap packaging/arch/PKGBUILD   # Arch
xmllint --noout packaging/firewalld/nibble.xml
systemd-analyze --user verify packaging/systemd/nibbled.service   # complains if /usr/bin/nibbled is absent
```
