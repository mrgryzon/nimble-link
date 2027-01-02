# Nibble Link

Nibble Link shares the clipboard and files between Android phones and Linux PCs on
your own network. Copy on the PC, paste on the phone, and the other way round. Your
devices connect to each other directly and encrypted: no account, no cloud, no server.

Packages and the Android app are on the [releases page](https://github.com/mrgryzon/nimble-link/releases), see [Installing](#installing).
Nibble Link works in everyday use on the maintainer's devices, but it is young, and much of
it has been tested on few phones and PCs ([what is tested](#what-is-tested)).

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/overview-dark.png">
  <img alt="The window on a Linux PC and the app on a phone, connected with each other" src="docs/screenshots/overview-light.png">
</picture>

## What it does

- **Clipboard.** Text, and images up to 20 MiB, between all your devices.
- **You choose per device.** Send what you copy by itself, only when you press "Send
  clipboard", or never. Put what arrives on the clipboard, be asked each time, or
  don't accept it.
- **Files.** Send files of any size, from the app, the share menu or the window. A
  transfer that was interrupted goes on where it stopped.
- **Shared folders.** Let a device look through folders that you pick, and copy from
  them. Read-only, and off until you turn it on.
- **Pairing** with a QR code, a link or an 8-digit code.
- **Passwords stay where they are.** A copy that a password manager marks as secret is
  not sent unless you allow it for that device.
- **Where to sync.** On every network, only where a paired device is found, or only on
  networks that you choose.

| A phone, seen from the PC | Copies that wait on the PC | A PC, seen from the phone | A copy that waits on the phone |
|---|---|---|---|
| ![The page of a device in the window: send and browse files, and what is done with copies](docs/screenshots/window-device-light.png) | ![Two cards in the window with Copy and Discard, in the dark style](docs/screenshots/window-waiting-dark.png) | ![The page of a device in the app, with the choices for each direction](docs/screenshots/phone-device-light.png) | ![A card in the app with Copy, Share and Discard, in the dark style](docs/screenshots/phone-waiting-dark.png) |

### From the phone to the PC

Android does not let an app read the clipboard in the background. So on the phone,
sending takes one tap: in the notification, on a quick settings tile, in the text
selection menu or in the share menu. Opening the app sends what you just copied. An
experimental mode, off by default, does it without a tap; it must be set up once from a
PC ([how](android/README.md#automatic-sending-experimental)). Everything that arrives on
the phone goes to its clipboard by itself.

## What you need

- **Linux:** GTK 4.18 and libadwaita 1.7 or newer, such as Arch or Debian 13. KDE Plasma,
  GNOME and niri on Wayland, or an X11 session. GNOME asks once for permission.
- **Android 11 or newer**, 64-bit.
- All devices on the same network, or reachable by address. They connect directly;
  nothing is passed on through a third device.

## Installing

**Arch Linux:** build the newest source, without a clone (needs `base-devel` and `git`)

```sh
mkdir nibble-link-git && cd nibble-link-git
curl -fLO https://raw.githubusercontent.com/mrgryzon/nimble-link/master/packaging/arch/PKGBUILD-git
makepkg -si -p PKGBUILD-git
```

pacman does not update it by itself: to update, run the same again. Then start "Nibble Link" from the menu.

**Ready-made packages** are on the [releases page](https://github.com/mrgryzon/nimble-link/releases):

| Distribution | Package | Tried |
|---|---|---|
| Arch Linux | Arch package | on desktops in a virtual machine (niri, KDE Plasma, GNOME) |
| Debian 13; Ubuntu 26.04 and 26.10 | `.deb` | only installs and starts in a clean container |
| Fedora 44 and 45 | rpm | only installs and starts in a clean container |
| openSUSE Tumbleweed | rpm | only installs and starts in a clean container |

Ubuntu 24.04, Linux Mint 22 and Debian 12 are not supported: their GTK and libadwaita are too old. All ways
to install, and the firewall: [packaging/README.md](packaging/README.md).

**Android:** download `nibble-link-X.Y.Z.apk` from the [releases page](https://github.com/mrgryzon/nimble-link/releases) on the phone and open it;
Android asks once whether to allow apps from there. Or build it and sign it with your own key:
[android/README.md](android/README.md#release-signing).

**Pair them:** choose "Add device" on one of the two, and scan or type its code on the other.

## How it protects you

- Devices know each other by a key that each makes for itself when it is installed. A
  connection uses TLS 1.3 (over QUIC), and only paired keys are accepted.
- On the network, devices announce themselves under names that change and that only
  paired devices recognise.
- Clipboard content, file names and codes are never written to logs.
- The protocol is [written down](docs/protocol/00-overview.md), with its
  [limits and open risks](docs/protocol/09-security-considerations.md).

The code and the protocol had [security reviews](docs/security/README.md), all made by
AI. No person or company from outside has audited them. To report a problem, see
[SECURITY.md](SECURITY.md).

## What is tested

| | Tested | Not yet |
|---|---|---|
| Linux | Arch in a virtual machine with KDE Plasma, GNOME and niri; automated tests on headless desktops | Debian's own desktops, an X11 session |
| Android | one phone with Android 11; emulators with Android 11, 16 and 17 | phones with Android 12 or newer, two phones with each other |
| Together | that phone and a PC on Wi-Fi | two separate PCs |

## Use of AI

Nibble Link is a one-person project made in limited spare time, so AI was used heavily
to build it: it wrote most of the code, the tests and the documentation, and made the
security reviews. The ideas and decisions are the maintainer's, who also tries the apps
by hand. The code is not systematically reviewed by a human.

## Documentation

- [Android app](android/README.md) and [Linux packages](packaging/README.md)
- [Protocol](docs/protocol/00-overview.md)
- [D-Bus API of the daemon](docs/desktop/dbus-api.md)
- [Decisions and the reasons for them](docs/adr/README.md)
- [Contributing](CONTRIBUTING.md): how the code is laid out, built and tested

## License

Nibble Link is free software under the GNU General Public License, version 3 or (at your
option) any later version; see [LICENSE](LICENSE).
