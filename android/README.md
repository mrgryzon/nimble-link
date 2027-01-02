# Android app

`:core` wraps the Rust library (`crates/nibble-ffi`): a cargo-ndk task builds it for arm64-v8a
and x86_64, and the Kotlin bindings in `core/src/main/kotlin/…/core/ffi/` are committed (after
changing a Rust export: `cargo xtask bindings`). `:app` is the application.

## Building

In the dev container (`.devcontainer/`) everything is there. Without it you need:

- JDK 21;
- the Android SDK with `platforms;android-37.0`, `build-tools;37.0.0` and `ndk;27.3.13750724`, found through
  `ANDROID_HOME` or `sdk.dir` in `android/local.properties`;
- Rust through rustup, which takes the version and the Android targets from `rust-toolchain.toml`;
- cargo-ndk (`cargo install cargo-ndk --version 4.1.2 --locked`);
- a C compiler, clang, CMake, Ninja and Perl, for the cryptography library.

```sh
cd android && ./gradlew lint testDebugUnitTest assembleDebug
```

This makes `app/build/outputs/apk/debug/app-debug.apk`. For a phone you keep using, build a release with your own
key ("Release signing" below).

## Sending from the phone

A tap on "Send clipboard" (in the sync notification or the quick settings tile), "Send clipboard" on the main page, "Send to my
devices" in the text selection menu, or sharing text or an image to the app. Opening the app also sends what
was copied in the last two minutes. On Android 13 and newer the app's "Setup" list offers to add
the tile; before that, pull down the quick settings twice, tap the pencil and drag
"Send clipboard" up.

## By hand, and copies that wait

A device's page chooses for each direction: send what is copied automatically, only on a tap, or never; and put
its copies on the clipboard, ask each time, or don't accept. What the app reads by itself (opening it, automatic
sending) does not go to a device set to "only on a tap".

A copy that waits has a notification (channel "Copies that wait") and a card on the main page, both with "Copy"
and "Discard". It is kept in memory only: it goes when sync is turned off or the app's process ends, not when
the Wi-Fi network changes. The notification shows the start of the text only
while the phone is unlocked, never a password's, and none with "Show the text in notifications" off. Android
may keep what a notification showed in its notification history, and shows it to apps with notification access.

## Images

The same ways send an image that another app copied or shared (one at a time). A copy that offers text is sent
as text. The image is read from the other app's `content://` URI (at most 20 MiB and 8 seconds) and, unless it is
a PNG or animated, converted to PNG (ADR 0013, "Android"). A received image is on the clipboard as a URI of the
app's `FileProvider`, backed by one file in the app's cache; it needs no storage permission and is not in the
gallery.

## Files

A device's page has "Send files" (the system's picker, several at once) and "Files from this device": save without
asking (default), ask each time, or don't accept. Sharing files of any type to the app sends them; for a single
picture the share menu offers "Nibble Link" (the clipboard) and "Send as file". With several paired devices you pick
one. Files for a device that is not connected wait while sync stays on. They do not survive a restart of the app's
process.

A share that names what the app can open without the sharing app (a received file, or a document in a folder
given to the app) is asked about first, with the names and the device; so is such a picture on its way to the
clipboards. Every other share stays one tap.

Received files go to `Download/Nibble Link`, or to a folder chosen on "Received files" (on the phone or
its SD card; folders of other storage apps are refused). Nothing is replaced: a taken name gets a number, and very
long names are shortened. The app never opens a received file. No storage permission is needed.

What MediaStore and the storage provider do with names (tried on API 37; `FileStoreTest`):

- A taken name is numbered, also when only the case differs. Where the number lands behind the extension
  (`b.pdf (1)`), the app renames once more.
- `: * ? " < > |` become `_`, a trailing dot is dropped, and MediaStore appends an extension if the type given does
  not match the name.
- A name near 255 bytes cannot be numbered (an exception), so the app retries with a shorter one.

A file to send is read where it is if it is a plain file that stays the same between two opens; anything else (a
pipe, a part of a file, one made anew for each open) is first copied to the cache, which needs the free space.

Transfers run in the sync service. A partial wake lock keeps the processor awake while bytes move.

## Shared folders

"Shared folders" (on the main page) lists the folders that other devices may look through; "Add folder" opens the
system's picker. Only folders on the phone or its SD card can be shared, not the whole storage, `Download` or
`Android`, and no hidden ones. Each device needs "May look through my shared folders" on its page, which is off at
first. They can list and copy, not change anything. No storage permission is needed. What protects the rest of the
phone: ADR 0016, "Sharing from Android".

"Browse files" on a device's page shows what that device shares, while it is connected and allows it. Folders open,
files are chosen, and "Copy to this device" saves them like received files. Names are not saved: after the app's
process ends, the page starts at the top. Nothing is opened or previewed.

Tried on API 37 only: `BrowseTest` (against a second node in the test process).

## Pairing with an 8-digit code

Instead of the QR code, "Show my code" can show 8 digits ("Show 8-digit code"). "Enter 8-digit code" lists the devices
that show one (looked for only while the list is on the screen; an address can be typed instead) and takes the
code. The code is kept in memory only, and both pages are kept out of screenshots (docs/protocol/02 §2.7).

## Where to sync

The page "Where to sync" (docs/protocol/03 §3.4a): every network (default), only where a paired device is found, or
chosen Wi-Fi networks. While the phone is silent nothing listens or is announced; pairing still works.

Chosen networks go by the Wi-Fi name, and Android tells it only to an app with location access. The app asks for it
only after this choice, never reads a location, and keeps the names on the phone:

| | Android 11 (API 30) | Android 12 and newer |
|---|---|---|
| Permissions | `ACCESS_FINE_LOCATION`, `ACCESS_BACKGROUND_LOCATION`, `ACCESS_WIFI_STATE` | `ACCESS_FINE_LOCATION` (asked together with `COARSE`), `ACCESS_BACKGROUND_LOCATION` |
| Location in the system | on | on |
| Read with | `WifiManager.connectionInfo` | a `NetworkCallback` with `FLAG_INCLUDE_LOCATION_INFO` |

"Allow all the time" is needed because the service reads the name while no window is open, also after a restart of
the phone; its `connectedDevice` type does not need `location` added. Without it, or with location off, the phone
stays silent and says which of the two it is. Tried on the API 37 emulator, and a chosen network and Wi-Fi off and
on also on an Android 11 (API 30) phone; the versions in between follow Android's documentation.

## Automatic sending (experimental)

Sends what you copy in any app without a tap (ADR 0006). Off by default; the page "Automatic sending" (menu, "Advanced")
explains it, shows what is missing and has the test that must pass before it can be switched on. Once, from a PC
with USB debugging on:

```sh
adb shell pm grant io.github.mrgryzon.nibble android.permission.READ_LOGS
adb shell appops set io.github.mrgryzon.nibble SYSTEM_ALERT_WINDOW allow
adb shell am force-stop io.github.mrgryzon.nibble
```

The last command is needed: the log permission only takes effect in a new process. On Xiaomi phones the first one
also needs "USB debugging (Security settings)". Then open the app, tap "Test", allow access to the logs when Android
asks, and copy something in another app.

From Android 13 the system asks again each time the app starts anew (after a restart of the phone, an update or
when the system has ended it). Until then the notification says that automatic sending is paused. To remove the
permissions: `adb shell pm revoke io.github.mrgryzon.nibble android.permission.READ_LOGS` and
`adb shell appops set io.github.mrgryzon.nibble SYSTEM_ALERT_WINDOW default`.

The app's page says how to take the log permission back, and that a password is held back only if the app
it is copied from marks it.

Its instrumented tests (`AutoSendTest`) are skipped unless `READ_LOGS` was granted before the run.

## Release signing

Release APKs are signed with one permanent key, so that updates install over each other.
**If the key is lost** (or changed), the app has to be uninstalled before a new build installs,
which deletes its identity: every device has to be paired again. Keep a backup of the keystore
and its password.

Keep both files outside the repository. Create the key once (keytool asks for the password):

```sh
keytool -genkeypair -keystore nibble-release.jks -storetype PKCS12 -alias nibble \
  -keyalg RSA -keysize 4096 -validity 36500 -dname "CN=Nibble Link"
```

Next to it, a properties file readable only by you (`chmod 600`):

```properties
storeFile=nibble-release.jks
storePassword=...
keyAlias=nibble
keyPassword=...
```

A relative `storeFile` is relative to the properties file. With PKCS12, `keyPassword` is the same
as `storePassword`.

Point the build to the properties file with its absolute path, either in
`~/.gradle/gradle.properties` as `nibble.signingProperties=<path>` or in the environment variable
`NIBBLE_SIGNING_PROPERTIES` (the Gradle property wins). The path and the files must be visible
where Gradle runs, so inside the container if you build there.

```sh
cd android && ./gradlew assembleRelease
apksigner verify --print-certs app/build/outputs/apk/release/app-release.apk
```

Install it with `adb install -r app/build/outputs/apk/release/app-release.apk`, or copy the file to the phone and
open it there.

`apksigner` is in the SDK's `build-tools/<version>/`. Without the property the build still
succeeds, but writes `app-release-unsigned.apk`, which cannot be installed.
