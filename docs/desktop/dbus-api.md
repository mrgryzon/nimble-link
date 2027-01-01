# nibbled D-Bus API

`nibbled` (crate `nibble-daemon`) is the headless Linux daemon. `nibble-gtk` and other local
tools talk to it over the **session bus**. The machine-readable form of this API is
[`crates/nibble-daemon/dbus/io.github.mrgryzon.Nibble.Daemon1.xml`](../../crates/nibble-daemon/dbus/io.github.mrgryzon.Nibble.Daemon1.xml).
A test compares it with the live introspection. To regenerate it, run
`NIBBLE_WRITE_DBUS_XML=1 cargo test -p nibble-daemon --test dbus single_instance`.

| | |
|---|---|
| Bus name | `io.github.mrgryzon.Nibble.Daemon1` (well-known, owned with `DO_NOT_QUEUE`) |
| Object | `/io/github/mrgryzon/Nibble/Daemon1` |
| Interface | `io.github.mrgryzon.Nibble.Daemon1` |
| Errors | `io.github.mrgryzon.Nibble.Error.*` |

The API is version 1. Later versions only add things. A breaking change gets a new interface
(`…Daemon2`).

## Rules

- **Same user only.** Every method call and property read checks the caller's UID with
  `org.freedesktop.DBus.GetConnectionUnixUser` against the daemon's own UID. A call from any
  other UID fails with `Error.AccessDenied`. zbus's `Properties.GetAll` leaves out properties
  whose getter fails, so a foreign caller gets an empty dictionary.
- **Clipboard content** goes over this API only for copies that wait for the user ([below](#copies-that-wait)):
  in the replies of `WaitingClipText` and `WaitingClipImage`, to the caller alone. Nothing else carries text or
  hashes, and no signal carries content. Activity signals carry only item IDs (`<origin>.<counter>`).
- **The pairing link and the 8-digit code are secrets.** Only `OpenPairingWindow` and `OpenPairingCode` return
  them, and only to the caller. The new code after a wrong one goes out as the unicast signal `PairingCode`,
  addressed to that caller's unique name. `PairingUpdate` never contains either. Clients must not log
  them, and should show a link only as a QR code or as text the user asked to see.
- **Peer names are untrusted.** A name comes from the other device. Strip control and bidi
  characters before showing it. The same goes for **names of files**, which are private too: do not log them.
- Dictionaries (`a{sv}`) use PascalCase keys. A key whose value is unknown or does not apply
  is left out, not sent empty.

## Single instance and lifecycle

- If the bus name is taken, a second `nibbled` exits with code 4 before it touches the
  clipboard. Exit code 3 means another `nibbled` uses the same data directory.
- systemd: the unit is `Type=notify`. The daemon sends `READY=1` after it owns the bus name
  and the core has started, and `STOPPING=1` when it gets SIGTERM or SIGINT. It then stops
  the clipboard glue, stops the core (peers are told) and releases the name.
- Exit codes: 0 clean stop, 1 failure, 3 data directory in use, 4 bus name taken, 78 identity
  unavailable (see [Identity loss](#identity-loss)).
- `--no-dbus` runs without this API and without the name. It is meant for tests and
  measurements.

## Properties (all read-only)

| Name | Type | Changes signalled | Meaning |
|---|---|---|---|
| `Version` | `s` | const | `nibbled` version |
| `Identity` | `a{sv}` | yes | This device: `DeviceId`, `Fingerprint`, `FingerprintShort`, `Name`, `Kind` |
| `Status` | `s` | yes | Core status: `starting`, `running`, `stopped`, `failed` |
| `ListeningPort` | `q` | yes | UDP and TCP port of the QUIC endpoint (0: not listening). This is the per-install port unless it was busy at start (then an ephemeral port, see `Diagnostics.PerInstallPort`) |
| `ListeningAddresses` | `as` | yes | Where peers can reach the endpoint: the local interface addresses that pass the interface filter, with `ListeningPort` (`192.168.1.20:54650`, `[2001:db8::20]:54650`; link-local IPv6 is left out because it needs a scope). The bound address alone if bound to a specific one. Empty while not listening |
| `Silent` | `s` | yes | Why nothing is listening although `Status` is `running`: empty (not silent, or `Paused`), `waiting-for-device` or `network-not-chosen` ("Where to sync" below) |
| `Paused` | `b` | yes | "Sync" is off: nothing is sent or received ([`Paused`](#paused)) |
| `Backend` | `s` | yes | Clipboard backend short name: `ext-data-control`, `wlr-data-control`, `x11`, `portal`, `fake`, or empty (none) |
| `BackendState` | `s` | yes | `disabled` (`--backend none`), `connecting`, `running`, `unavailable`, `stopped` (the user ended the access with GNOME's "stop sharing"), `denied` (the user did not allow it). `stopped` and `denied` last until `RetryBackend` or a change of `Backend` |

The firewall profiles from packaging open only mDNS (5353/udp). Users open `ListeningPort`/udp and /tcp
by hand, so the GUI should show it. The daemon also logs it once at start (port only).

## Methods

| Method | Signature | Errors (besides `AccessDenied`) |
|---|---|---|
| `Peers` | `() → aa{sv}` | |
| `Peer` | `(s id) → a{sv}` | `InvalidArgument`, `UnknownPeer` |
| `OpenPairingWindow` | `() → (s link, u expires_in)` | `NotRunning`, `Timeout`, `Failed` |
| `OpenPairingCode` | `() → (s code, u expires_in)` | `PairingLocked`, `NotRunning`, `Timeout`, `Failed` |
| `StartFindingDevices` | `() → u seconds` | `NotRunning` |
| `StopFindingDevices` | `() → ()` | |
| `CancelPairing` | `() → ()` | |
| `PairFromLink` | `(s link) → t handle` | `InvalidLink`, `OwnLink`, `PairingBusy`, `NotRunning` |
| `PairFromCode` | `(as addresses, s code) → t handle` | `InvalidCode`, `InvalidAddress`, `PairingBusy`, `NotRunning` |
| `Unpair` | `(s id) → ()` | `InvalidArgument`, `UnknownPeer` |
| `SetPeerGrants` | `(s id, a{sv} grants) → ()` | `InvalidArgument`, `UnknownPeer` |
| `WaitingClips` | `() → aa{sv}` | |
| `WaitingClipText` | `(s id) → s` | `UnknownClip`, `Refused`, `InvalidArgument` |
| `WaitingClipImage` | `(s id) → ay` | `UnknownClip`, `Refused`, `InvalidArgument` |
| `TakeClip` | `(s id) → ()` | `UnknownClip`, `Paused`, `ClipboardUnavailable` |
| `DiscardClip` | `(s id) → ()` | `UnknownClip` |
| `SendFiles` | `(s peer, as paths) → t transfer` | `InvalidArgument`, `UnknownPeer`, `Paused` |
| `FileTransfers` | `() → aa{sv}` | |
| `AnswerFiles` | `(t transfer, b accept) → ()` | |
| `CancelFiles` | `(t transfer) → ()` | |
| `ShareFolder` | `(s path) → a{sv} folder` | `Refused` |
| `UnshareFolder` | `(u id) → ()` | |
| `SharedFolders` | `() → aa{sv}` | |
| `Browse` | `(s peer, u folder, as path) → a{sv} listing` | `InvalidArgument`, `UnknownPeer`, `Refused`, `Paused` |
| `CopyFiles` | `(s peer, u folder, as path, a(st) files) → t transfer` | `InvalidArgument`, `UnknownPeer`, `InvalidSetting`, `Paused` |
| `GetSettings` | `() → a{sv}` | |
| `SetSettings` | `(a{sv} changes) → ()` | `InvalidArgument`, `InvalidSetting` |
| `Diagnostics` | `() → a{sv}` | |
| `SendClipboardNow` | `() → ()` | `ClipboardUnavailable`, `Refused`, `NotRunning`, `Paused` |
| `RetryBackend` | `() → ()` | |
| `SetPaused` | `(b paused) → ()` | |
| `AddManualAddress` | `(s peer, s address) → ()` | `InvalidArgument`, `UnknownPeer`, `InvalidAddress` |
| `Networks` | `() → aa{sv}` | |
| `AddNetwork` | `(s id) → ()` | `InvalidArgument`, `InvalidSetting`, `Failed` |
| `RemoveNetwork` | `(s id) → ()` | `InvalidArgument`, `Failed` |

- **`OpenPairingWindow`** opens a responder window (protocol 02) and returns the
  `nibble://pair` link and the seconds until its secret expires. A window that is already
  open is replaced. Progress arrives as `PairingUpdate` with `Role` = `responder`.
- **`OpenPairingCode`** opens such a window with an 8-digit code (protocol 02 §2.7) instead of a link, and
  returns the code as `1234 5678`. The computer then announces its name on the local network until the window closes.
  The calling connection becomes the window's owner: after a wrong code it receives the new one as `PairingCode`. After three
  wrong codes the window closes, and until the lockout ends the method fails with `PairingLocked` (the message
  says how long). `OpenPairingWindow` still works then.
- **`StartFindingDevices`** looks for devices that show a code and reports them with `PairingDeviceFound` and
  `PairingDeviceLost`. Those already known are reported again. It ends by itself after the returned number of seconds; call it again to go on, and
  **`StopFindingDevices`** when the list is no longer shown.
- **`PairFromCode`** starts an attempt with the `Addresses` of **one** found device, or with one `ip:port` that the
  user typed (at most 8), and the code. White space and dashes in the code are ignored. It is one guess: a
  wrong code is not tried again, and the other device then shows a new one. The handle is as for `PairFromLink`.
- **`CancelPairing`** closes the window and aborts a running `PairFromLink` or `PairFromCode`.
- **`PairFromLink`** starts an initiator attempt from another device's link. The link is
  validated and never echoed in an error. The returned handle matches `Handle` in the
  `PairingUpdate` signals with `Role` = `initiator`.
- **`SetPeerGrants`** takes any subset of the keys `Send`, `Receive`, `Files` (`s`), `SendSensitive`,
  `ReceiveSensitive` and `Browse` (`b`). The words are those of the peer dictionary. An unknown key or word or a wrong type fails with
  `InvalidArgument`. `Files` = `off` also stops what the device is sending now, `Browse` = false what it is reading.
- **`SendFiles`** offers 1–128 files, by absolute path, to a paired device (protocol 11). No folders. It returns at once;
  everything after that, also that a file cannot be read, arrives as `FilesChanged`. If the device is not
  connected, the files wait for it for up to 24 hours, as long as the daemon runs. At most 4 transfers to a device can
  be open. The daemon opens the files itself.
- **`AnswerFiles`** answers a transfer in the state `asking`. Without an answer it ends after 5 minutes. The
  daemon also asks with a notification (Accept, Decline).
- **`CancelFiles`** stops a transfer in either direction. Files that have arrived stay.
- **`ShareFolder`** shares a folder, by absolute path (protocol 11 §11.8): the devices with `Browse` may list it and copy files
  from it, nothing else. A symbolic link is followed once; show the `Folder` of the reply to the user. `Refused` has the
  reason as a text for the user (the home folder itself, a hidden folder, ...). At most 64. **`UnshareFolder`** ends it, also what a device
  is reading from it.
- **`Browse`** looks into another device. `folder` 0 with an empty `path` gives the list of its shared folders; else
  `folder` is an ID from that list and `path` has the names of the folders below it, one each. The reply comes when the other device has
  answered, which can take a minute: call it with a timeout above 60 s. `Refused` has the reason for the user.
- **`CopyFiles`** copies 1–128 files from such a folder; names and sizes as listed. It is an incoming transfer like any other
  (`FilesChanged`, `CancelFiles`), without a question, and goes on for 24 hours after an interruption. At most 8 from a device
  can be open.
- `AnswerFiles` and `CancelFiles` ignore a transfer that is over or unknown.
- **`SetSettings`** takes any subset of the `GetSettings` keys and applies all of them or
  none. Settings are persisted (see [Settings](#settings-dictionary-getsettings-setsettings)). A change to `Backend` reconnects
  the clipboard. A change to `ExtraLocalPrefixes` updates the interface filter before the core.
- **`SendClipboardNow`** reads the current clipboard (text, or else an image) and offers it to peers, also to those with
  `Send` = `manual`, including an
  item that was already there when the daemon started (those are otherwise not sent, as part of
  the echo rules). It is refused while `Paused`. It is also
  refused for password-manager items (unless `SyncSensitive`), for items this daemon wrote
  (received ones), for text over `TextCapBytes` or an image over 20 MiB, for an image while
  `SyncImages` is off, and before the backend has reported any
  clipboard state.
- **`RetryBackend`** drops the clipboard backend and connects it again now. After a denied
  portal consent the daemon does not ask again by itself (state `denied`), and after GNOME's
  "stop sharing" it does not reconnect (state `stopped`; the restore token is kept, so no dialog
  is needed); this call (or a change of `Backend`) connects again, and so
  does the next start of the daemon unless `StayStopped` is set. While the screen is locked on
  GNOME the state is `connecting`. A portal consent dialog does not block
  the daemon: the API, the core and `READY=1` do not wait for it.
- **`SetPaused`** is the same as `SetSettings({"Paused": b})`.
- <a id="paused"></a>**`Paused`** ("Sync" off): off means off, as on the phone. The core is silent whatever `SyncOn`
  says (protocol 03 §3.4a), also right after a restart: sessions end, nothing listens, announces or dials,
  no file goes in or out and nobody looks through the shared folders. `SendClipboardNow`, `SendFiles`, `Browse`
  and `CopyFiles` fail with `Paused`. A running transfer is interrupted and goes on once it is off again
  (11 §11.7). Local copies are not read and received ones are not written; those made here meanwhile are never
  sent. Turning it on also makes the daemon forget the latest copy it sent, so that a device which connects
  or asks later does not get it; turning `SyncSensitive` off does that for a password.
  A pairing opens the core until it ends, as on a network that is not chosen, and for that time paired devices
  connect too: files and shared folders work then, the clipboard does not.
- **`AddManualAddress`**: `peer` is a device ID, or empty for "any peer". The address is
  `ip:port`, `[ipv6]:port` or `host:port`. It must be on-link or inside `ExtraLocalPrefixes`.

### Where to sync

The setting `SyncOn` says where this computer takes part (protocol 03 §3.4a): `every`, `found` (only
where a paired device is found) or `chosen` (only on the chosen networks). While it is silent, `Status`
stays `running`, `Silent` says why, `ListeningPort` is 0 and nothing is announced or dialed. A pairing in
progress opens it until it ends.

`Networks` lists the networks this computer is on, then the other chosen ones:

| Key | Type | Meaning |
|---|---|---|
| `Id` | `s` | For `AddNetwork` and `RemoveNetwork` |
| `Name` | `s` | The Wi-Fi name, or `Wired network (interface, gateway)`. Private, and **untrusted** like peer names |
| `Interface` | `s` | The interface that is on it (empty: not on it now) |
| `Chosen`, `Current` | `b` | In the list / this computer is on it |

`AddNetwork` takes only a current network; at most 64 are kept. A Wi-Fi network is known by its name
(nl80211, no privileges), a wired one by the hardware address of the default gateway. Virtual interfaces
and networks that cannot be identified count as not chosen. With `found` or `chosen`, the daemon looks again on
every netlink event and every few seconds. Network names are not logged at info level and are not part
of `Diagnostics`.

### Peer dictionary (`Peers`, `Peer`, `PeerChanged`)

| Key | Type | Meaning |
|---|---|---|
| `Id` | `s` | Device ID (26 lower-case base32 characters) |
| `Name` | `s` | Display name from the peer (**untrusted**) |
| `Kind` | `s` | `desktop`, `laptop`, `phone`, `tablet`, `unspecified` |
| `Fingerprint`, `FingerprintShort` | `s` | Key fingerprint, full and short form |
| `State` | `s` | `connected`, `unconfirmed` (pairing not yet confirmed by the peer), `offline` |
| `LastSeen` | `t` | Last session start or end, Unix seconds (0: never) |
| `PairedAt` | `t` | Unix seconds |
| `Send` | `s` | Which of our items it gets: `auto` (every copy), `manual` (only what `SendClipboardNow` or the tray sends) or `never` |
| `Receive` | `s` | What happens with its items: `auto` (written to the clipboard), `ask` (they wait, below) or `never` |
| `SendSensitive`, `ReceiveSensitive` | `b` | The same for password-manager items (opt-in) |
| `Files` | `s` | What happens with files it sends: `save` (default), `ask` (each time) or `off` |
| `Browse` | `b` | It may look through the shared folders (default false) |
| `MayBrowse` | `b` | We may look through its shared folders. Absent: not connected, or it does not know browsing (an older one) |

### Shared folder dictionary (`ShareFolder`, `SharedFolders`)

| Key | Type | Meaning |
|---|---|---|
| `Id` | `u` | For `UnshareFolder` |
| `Name` | `s` | What other devices see |
| `Folder` | `s` | Where it is. Other devices never learn it |
| `Available` | `b` | A request would find it now. False: gone, may not be shared any more, on another disk than when it was shared, or the disk did not answer in 2 s. Always true in the reply of `ShareFolder` |

### Listing dictionary (`Browse`)

| Key | Type | Meaning |
|---|---|---|
| `Entries` | `a(sbtxu)` | Folders first, then by name: name (**untrusted**, private), whether it is a folder, bytes, last change (Unix milliseconds, 0: not known), and in the list of shared folders the ID for `Browse` and `CopyFiles` (else 0). At most 10000 |
| `More` | `b` | The folder has more |
| `LeftOut` | `u` | Files and folders that are not shown because of their names |

### Transfer dictionary (`FileTransfers`, `FilesChanged`)

| Key | Type | Meaning |
|---|---|---|
| `Id` | `t` | For `AnswerFiles` and `CancelFiles`; not used again while the daemon runs |
| `Peer` | `s` | Device ID of the other side |
| `Incoming` | `b` | We receive |
| `Names` | `as` | The names (**untrusted** if incoming, private). Empty strings until the daemon has looked at the files |
| `TotalBytes`, `DoneBytes` | `t` | All files together |
| `DoneFiles` | `u` | Files that are over, stored or not |
| `Folder` | `s` | Incoming: where they are stored |
| `State` | `s` | `asking` (`AnswerFiles`), `waiting` (for the other device or its user), `running`, `ended` |
| `Saved` | `as` | `ended`: names of the files that arrived; incoming: as they were stored, maybe with a number |
| `Failed` | `a(us)` | `ended`: index in `Names` and reason (a text for the user) of the others |

### Copies that wait

With `Receive` = `ask`, an item is kept instead of written: one for each device, the newest, in memory only (protocol
05 §5.5). `WaitingClips` lists them, the oldest first; `WaitingClipsChanged` (no arguments) says that the list changed.

| Key | Type | Meaning |
|---|---|---|
| `Id` | `s` | For the calls. It names this one item: a newer one of the same device has another |
| `Peer` | `s` | Device ID of the sender |
| `Arrived` | `t` | Unix seconds |
| `Kind` | `s` | `text` or `image` |
| `Sensitive` | `b` | A password or similar: `WaitingClipText` and `WaitingClipImage` refuse it, and it goes after its TTL |
| `Size` | `t` | Bytes. Absent if `Sensitive` |

The text and the picture are **untrusted** and private: show them as plain text, never log or store them.
`TakeClip` writes the item to the clipboard and ends the wait; without a running clipboard backend it fails and the
item stays. `DiscardClip` forgets it; the sender is not told. `Paused` drops all of them. An `Id` that does not
wait (any more) fails with `UnknownClip`, and nothing happens to another item.

The daemon shows one notification for each, with the start of the text (`NotificationText`), and the actions
"Copy" and "Discard"; a click on it opens the window. It is taken away when the item goes, and stays for at most 5
minutes.

### Settings dictionary (`GetSettings`, `SetSettings`)

| Key | Type | Default | Meaning |
|---|---|---|---|
| `Name` | `s` | host name | Device name, at most 64 bytes |
| `SyncOn` | `s` | `every` | Where to sync: `every`, `found` or `chosen` (above) |
| `ExtraLocalPrefixes` | `as` | `[]` | Extra CIDR prefixes that count as local (a VPN). They also readmit interfaces the filter hides |
| `Paused` | `b` | false | "Sync" is off |
| `SyncSensitive` | `b` | false | Capture password-manager copies (`x-kde-passwordManagerHint`). When off, they are not read at all |
| `TextCapBytes` | `u` | 1048576 | Largest local text that is read, 1024–1048576 |
| `SyncImages` | `b` | true | Send and accept PNG, JPEG, WebP and GIF images, up to 20 MiB each way (not configurable). When off, images are not read and peers are told not to offer them. Takes effect at once |
| `Backend` | `s` | `auto` | `auto`, `ext`, `wlr`, `x11`, `portal`, `fake`, `none` |
| `Notifications` | `b` | true | Desktop notifications |
| `NotificationText` | `b` | true | The notification of a waiting copy shows the start of its text. Passwords are never shown |
| `Tray` | `b` | true | Show the status-notifier tray icon (see "Tray" below). Takes effect at once |
| `FileFolder` | `s` | `Nibble Link` in the downloads folder | Where received files are stored. Set it to an existing folder, or to an empty string for the default (which is created when it is needed). A hidden folder, one in a hidden folder and a link to either is refused (`InvalidSetting`: "hidden folders cannot be used: programs start from some of them"); a stored one is not used and transfers fail with that reason. A folder in which the daemon can make no file (permissions, a read-only mount, the unit's `ProtectSystem`) is refused when it is set (`InvalidSetting`: "files cannot be saved in this folder"). Transfers that were accepted before keep theirs |
| `StayStopped` | `b` | false | After GNOME's "stop sharing": false, a new start of the daemon (the next login) shares again; true, only `RetryBackend` or a change of `Backend` does |

### Tray

`nibbled` built with the `tray` feature (default) shows a StatusNotifierItem (KDE Plasma, DMS,
waybar; GNOME needs the AppIndicator extension) while `Tray` is true. `--no-tray` turns it off
for one run. The menu has the status line (`Syncing`, `Paused`, `Clipboard unavailable`, `Not syncing: …` while silent, the
number of connected devices; never content or network names), "Send clipboard now" (same path as
`SendClipboardNow`, disabled while `Paused`; the result or refusal reason shows for a few seconds), the checkmark "Pause
syncing" (`Paused`) and "Open Nibble Link" (activates `io.github.mrgryzon.Nibble` on the session bus with the
panel's activation token, or starts `nibble-gtk` from `PATH` if it is not installed; a left click does
the same). There is no "Quit": the daemon is a service, so pausing is the way to stop it. The
tray calls the daemon in-process, not over D-Bus. Without a `org.kde.StatusNotifierWatcher` the
daemon runs normally, logs `no StatusNotifierWatcher` once, and the icon appears when a watcher
starts.

### Diagnostics dictionary

| Key | Type | Meaning |
|---|---|---|
| `Version`, `Status` | `s` | As the properties |
| `Running` | `b` | The core runs |
| `LocalAddress` | `s` | Bound socket address (`[::]:54650`) |
| `ListeningPort` | `q` | As the property |
| `ListeningAddresses` | `as` | As the property |
| `PerInstallPort` | `b` | The persisted port is in use (false: it was busy) |
| `TcpListening` | `b` | Peers can also connect over TCP on that port (false: another program has it) |
| `Sessions` | `aa{sv}` | `Peer` (s), `Remote` (s), `Via` (s: `UDP`, or `TCP` where UDP is blocked), `WeDialed` (b), `Since` (t) |
| `PeerCounters` | `aa{sv}` | `Peer` (s), `Counters` (`a{st}`: `OffersSent`, `OffersReceived`, `ForeignOffers`, `Applied`, `PullsServed`, `PullsStarted`, `Sessions`, `BrowseRequests` (how often it looked into the shared folders), `LastBrowse` (when it last did, Unix seconds)) |
| `LocalItems`, `PinFailures` | `t` | This run |
| `LastErrors` | `as` | Recent core warnings (no content, no secrets) |
| `Transport` | `a{st}` | `DroppedDatagrams`, `DroppedAttempts`, `Retries`, `InboundInflight`, `HandshakeTimeouts`, `Unauthorized`, `PairingRefused`, `TcpDialed`, `TcpAccepted`, `TcpRefused` |
| `Backend`, `BackendState`, `BackendError` | `s` | Clipboard backend, its state and last error |
| `BackendDegraded` | `b` | X11 backend inside a Wayland session |
| `Clipboard` | `a{st}` | Glue counters: `Captured`, `RejectedByCore`, `SkippedSensitive`, `EchoMarker`, `EchoHash`, `DuplicateSkipped`, `TooLarge`, `ChangedDuringRead`, `Applied`, `ApplyFailed`, `Cleared`, `Restarts`, `BackendFaults`, … |
| `Paused` | `b` | |
| `Silent` | `s` | As the property |
| `SecretStore`, `SecretStoreReason` | `s` | `secret-service` or `file`, and why the file store is used |
| `NetworkMonitor` | `b` | The netlink monitor runs |
| `InterfaceFilter` | `b` | Container, VPN and loopback interfaces are hidden (#23) |
| `Interfaces` | `as` | Addresses that count as local (`wlan0 192.168.1.20/24`) |

Treat the counter sets as open: new names may appear.

## Signals

| Signal | Arguments | When |
|---|---|---|
| `PeerChanged` | `a{sv} peer` | A peer was added or its name, grants or state changed |
| `PeerRemoved` | `s id, s reason` | `reason`: `local` (`Unpair` here) or `by-peer` |
| `PairingUpdate` | `a{sv} update` | Pairing progress (below). Never the link or code |
| `PairingCode` | `s code, u expires_in` | The new code after a wrong one, **unicast** to the window's owner |
| `PairingDeviceFound` | `a{sv} device` | A device that shows a code, or new data about it: `Id` (s), `Name` (s, **untrusted**, may be empty), `Kind` (s, may be empty), `Addresses` (as). Anyone on the network can announce anything here |
| `PairingDeviceLost` | `s id` | It is gone |
| `WaitingClipsChanged` | | The list of `WaitingClips` changed |
| `FilesChanged` | `a{sv} transfer` | Files were offered, moved on (at most a few times per second) or are over (`State` = `ended`, the last signal of a transfer) |
| `StatusChanged` | `s status, s detail` | Core status change; `detail` is an error message for `failed` |
| `ClipboardActivity` | `s direction, s peer, s item` | `sent` (peer empty) or `received`; item ID only |

Property changes go out as `org.freedesktop.DBus.Properties.PropertiesChanged`.

### `PairingUpdate` keys

`Role` (`responder` or `initiator`) and `Event` are always there. The other keys appear when
they apply: `Handle` (t, initiator), `Window` (t, responder), `Reason` (s, a code or message,
never a secret), `PeerId`, `PeerName` (untrusted), `PeerFingerprintShort`,
`OwnFingerprintShort` (s), `PeerConfirmed`, `Success`, `SuggestFreshCode` (b),
`ExpiresIn` (u), `Method` (s, responder: `link` or `code`), `RetryIn` (u, with `window-failed`: seconds until
a code can be shown again).

| Role | Events |
|---|---|
| responder | `window-opened`, `window-failed`, `code-renewed` (a wrong code was used; the new one goes only in `PairingCode`), `refused`, `rejected`, `authenticated`, `paired`, `failed`, `window-closed` |
| initiator | `connected`, `authenticated`, `finished` (`Success`; on success with the peer keys and `PeerConfirmed`; `PeerConfirmed` = false means "check the other screen"; `SuggestFreshCode` after `AUTH_FAILED`) |

After `paired` / `finished` with success, both screens should show both short fingerprints.

## Errors

All errors are `io.github.mrgryzon.Nibble.Error.<Name>` with a human-readable message that
contains no content, no link and no code.

| Name | Meaning |
|---|---|
| `AccessDenied` | The caller is another user |
| `NotRunning` | The core is not running |
| `Paused` | "Sync" is off |
| `InvalidLink` | Not a valid pairing link |
| `OwnLink` | The link is this device's own |
| `InvalidCode` | Not 8 digits |
| `PairingLocked` | Too many wrong codes; the message says when a code can be shown again |
| `PairingBusy` | A pairing attempt is already running |
| `UnknownPeer` | No such paired device |
| `InvalidAddress` | Not a valid or not an allowed (off-link) address |
| `InvalidArgument` | Malformed device ID, unknown dictionary key or wrong value type |
| `InvalidSetting` | A setting value is out of range |
| `Timeout` | The core did not answer in time |
| `ClipboardUnavailable` | No clipboard backend is running |
| `UnknownClip` | No waiting copy with that ID (any more) |
| `Refused` | Understood and refused (see the message) |
| `Failed` | Anything else |

## State on disk

All daemon state is in the core's data directory (`--data-dir`, default
`~/.local/share/nibble`, created 0700). Received files go to `FileFolder`:

| File | Content |
|---|---|
| `daemon.json` | Daemon settings (`Paused`, `SyncSensitive`, `TextCapBytes`, `SyncImages`, `Backend`, `Notifications`, `Tray`, `StayStopped`, `SyncOn`, the chosen networks, and whether the sharing is stopped). Written atomically with mode 0600, only after a change |
| `identity.json` | Identity-loss marker: the device ID and which secret store holds the key |
| `files.json` | Received files that are not complete yet, by name and folder, and offers that are over (ID and hash of the list) |
| core files | `state.json`, `addrs.json`, `lock`, `secrets/` (file store only); see `nibble-core` |

## Identity loss

The private key lives in the Secret Service if one is available, otherwise in 0600 files
under `secrets/`. `identity.json` records the device ID and the store. At start the daemon
checks the store against the marker. If a key was recorded but cannot be found (for
example, the keyring was reset or a different store is active), the daemon does **not**
create a new identity silently, because all peers would then see an unknown device.

If the marker says the Secret Service holds the key and its default collection is locked, the
daemon first asks the service to unlock it (the service shows its own prompt) and waits up to
5 minutes, extending systemd's start timeout meanwhile. In no other case does it prompt. If the
prompt is dismissed or times out, or the key is missing for another reason, it shows
a notification, logs how to recover, and exits with code 78. To recover, unlock or restore the
keyring and start again (the unit is not restarted by itself on this exit status), or run `nibbled --reset-identity` to create a new identity and pair
again.

## Notes for the security review (SR3)

- Exposure: session bus only, same UID only, checked on every call and every property
  read. The check uses the bus daemon's `GetConnectionUnixUser`, which comes from the kernel
  socket credentials, and the result is cached per unique name (at most 256 entries).
- Secrets on the bus: the pairing link and the pairing code, returned only to the caller of `OpenPairingWindow` or
  `OpenPairingCode`; a renewed code is unicast in `PairingCode`, and `PairFromCode` carries a code to the
  daemon. Any same-user process can open a window and get a link or code. That is the same trust as the user's own files.
- No content, sizes or hashes in signals, properties, diagnostics or logs. Content is handed out only for waiting
  copies that are not sensitive; any same-user process can ask, which is what it could do with the clipboard too.
- The notification of a waiting copy gives the start of its text to the notification server, which may keep a
  history (`NotificationText` turns that off). Except on GNOME and KDE, whose lists are in memory only, it is marked
  as transient, so that the server does not write it to disk.
- Peer names in `PeerChanged` / `PairingUpdate` / `PairingDeviceFound` are untrusted input for clients.
