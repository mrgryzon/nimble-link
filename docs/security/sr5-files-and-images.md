# SR5: security review of files, shared folders, pictures and automatic sending

| | |
|---|---|
| Checkpoint | SR5 |
| Date | 2027-01-01 |
| Reviewed | Sending files (M10a/b), shared folders (M10c/d), pictures (M6) and automatic sending (M3.8): `crates/nibble-core/src/{files,share}/`, the parts of `nibble-{core,transport,proto,daemon,platform-linux,gtk}` that serve them, and `android/app` |
| Fixes | None in the review itself |
| Reviewer | AI agent that did not write the code; not an external review |
| Verdict | **Pass.** No critical, high or medium findings; five low ones and three notes. Nothing found lets a device that is not paired, or was removed, send or read a file; lets a paired one choose where a file goes, replace one or leave a shared folder; or passes the settings "ask" and "don't accept". |

## Scope and method

The source was read together with protocol 11, 07 and 09 and ADRs 0006, 0013 and 0016; claims in comments were checked
against the code. Adversaries: a device on the LAN, a removed device, a paired device that was taken over, another
app on the phone, someone holding the locked phone. Another program of the same PC user is outside the threat model.

"Test" means a small throwaway test that asserts the safe behaviour and fails today. These are not committed; each fix
should add its own. Severity as in SR3 (**low** includes hardening; **info** is a note).

## Findings

| ID | Severity | Location | Finding | Recommendation | Status |
|---|---|---|---|---|---|
| SR5-01 | low | `android/app`: `SendFileActivity.kt:41`, `Images.kt` (`mayRead`), `SendActivities.kt` (`SendTextActivity`) | **Another app can have us send files that only we can read.** `mayRead` refuses our own providers, but files we received belong to MediaStore (`content://media/…`), and our folders to the system's storage provider, where we hold lasting permissions. Scenario: an app without storage permission starts the exported activity with such a URI. With one paired device the file is sent there at once, with only a toast; a picture also goes to the clipboard of all devices through `SendTextActivity`. The app itself learns nothing. It matters if that device was taken over: it then gets files of a shared folder although "May look through my shared folders" is off for it. Confirmed by code path, not run on a phone. | Ask first (device and file name, one tap), but only for what we can read without the other app's help: a MediaStore item whose `OWNER_PACKAGE_NAME` is ours, or a document of the storage provider while we hold a lasting permission that covers it. Ordinary shares stay one tap. The same check in `SendTextActivity`. | fixed; tested on the API 30 and 37 emulators, not on a phone. Through the clipboard: Android 37 refuses the URI from an app that cannot read it, Android 11 takes it, so below 37 a picture of ours from the clipboard is asked about too (automatic sending leaves it) |
| SR5-02 | low | `crates/nibble-core/src/files/local.rs:63` (`open_folder`), `runtime.rs:799` | **A folder that programs start from can be the folder for received files.** Any existing folder is accepted. Scenario: the user picks `~/.config/autostart` (or a folder linked to it); a taken-over device sends `x.desktop`, which is saved without a question and runs at the next login. Mode 0600 does not help: autostart entries, systemd user units and shell snippets need no execute bit. The user has to make an odd choice first, but 09 §9.3 item 12 promises that a device cannot "start anything". Confirmed by test: `a.desktop` is stored there. | Refuse what sharing refuses already: after resolving links, a path with a hidden part (`plain_path` in `share/local.rs`). That covers the usual places. Check when it is set and at each `open_folder`, and say why in the window. | fixed |
| SR5-03 | low | `crates/nibble-core/src/share/local.rs:61` (`root`) | **A shared place on a removable disk shares whatever disk is there.** Only the path is stored. Scenario: the user shares `/run/media/<user>/USB`; weeks later another stick with the same label is mounted there, and every device that may look can read it. The same goes for anything mounted later *onto* a shared folder; what is mounted *below* one is covered. ADR 0016 does not mention it. Confirmed by test with another folder moved to the same path; with real disks by code path. Android is not affected (the volume's ID is part of the tree). | Store the folder's inode and the file system's ID (`statfs` `f_fsid`) when it is picked and compare them at each request; if they differ, it is "not available" until the user shares it again. Where the ID is not stable (FAT takes it from the device number), that fails on the safe side. | fixed by the ID on the disk, as `f_fsid` is not enough for FAT and XFS (ADR 0016 names what is left) |
| SR5-04 | low | `crates/nibble-core/src/files/state.rs:1366`, `jobs.rs` (`delete`) | **The list of unfinished files grows without a limit while the folder is missing.** Each file that fails is noted for deletion, also if it was never created; while the folder cannot be opened the note stays, for 30 days. Scenario: the chosen folder is on a disk that is not plugged in, and a taken-over device keeps offering 128 small files. Up to 20 notes a second are added, and `files.json` is written again in full, with `fsync`, before each file. After about 4.5 hours it passes 32 MiB; after the next restart it is ignored, and real unfinished files are never cleaned up. Confirmed by test: 40 offers (255 s) leave 5120 notes, 530 kB. | Note a file only once it was created (or may have been), and end the whole offer at the first `FolderMissing`. | fixed |
| SR5-05 | low | `crates/nibble-daemon/src/dbus.rs`, `glue.rs:1069`; `crates/nibble-gtk/src/devices.rs:100` | **"Sync" off on the PC does not stop files and shared folders.** `Paused` reaches only the clipboard. Scenario: the user turns "Sync" off and reads "Paused"; paired devices can still save files there and look through the shared folders. On the phone the same switch stops everything. `dbus-api.md` says "`Paused` does not affect files", but the window does not. Confirmed by code path. | Smallest: say it under the switch ("Clipboard paused. Files can still arrive"). Better: let it also refuse new offers and requests to shared folders. The maintainer decides what "Sync" means. | fixed: "Sync" off makes the core silent, as on the phone; while a pairing is in progress files still work (dbus-api.md, `Paused`) |
| SR5-06 | info | `android/app`: `AutoScreen.kt`, `strings.xml` (`auto_what`, `auto_costs`) | **The page for automatic sending does not warn about passwords.** Only copies that the other app marks as sensitive are held back. A password from an app that does not mark it, or selected on a web page, goes to every device with "Send" on, without a tap. Also, the two permissions stay after the feature is turned off: nothing reads the log then, but the app still could. Confirmed by code path. | One line: "Passwords are held back only if the app you copy from marks them", and the adb command that takes `READ_LOGS` back. | fixed |
| SR5-07 | info | `android/app`: `SyncService.kt` (`keepAwakeWhileTransferring`) | A taken-over device can keep the phone's processor awake: each bit of progress renews the wake lock for 60 s, and one byte every 25 s is enough to avoid the stall limit. The user sees the transfer and can cancel it, but with "save without asking" the next one starts by itself. Confirmed by code path; the cost in battery was not measured. | Renew the lock only if a minimum arrived since the last time (for example 1 MiB a minute). | fixed: 1 MiB since the last renewal; without it a new start wakes at most once in 10 minutes |
| SR5-08 | info | `android/app`: `FileNotices.kt` (`action`) | On Android 11 "Accept" may work on a locked phone: `setAuthenticationRequired` exists from Android 12 on, and the button starts a service. Only if the lock screen shows all notification content; otherwise the public version without buttons is shown. Whoever holds the phone could accept files from a device that is paired anyway. Suspected, not tried. | Below API 31, ignore `ACTION_ACCEPT` while `KeyguardManager.isDeviceLocked`; the question stays. | fixed; the rule is tested, not tried on Android 11 |

SR5-02 and SR5-03 share their code (checks on a picked folder) and belong in one change; so do SR5-01 and SR5-08, and
SR5-06 and SR5-07 are small additions to that one. Order: SR5-01, SR5-02 with SR5-03, SR5-05, SR5-04, the notes.

## The two known questions

- **`SendFileActivity` is exported:** SR5-01. That any app can push *its own* files to the user's devices is the same
  as for text, which ADR 0011 accepts; I agree, with the PC's rules for storing.
- **Autostart as the folder:** SR5-02. Worth closing, because the fix exists already for shared folders.

## Checked and found right

**Receiving files**
- **Names:** one bad name refuses the whole offer: separators, `.`/`..`, control and bidi characters, line separators,
  over 255 bytes. Checked in the state machine and again before the rename. A leading dot gets `_`. Zero-width characters are
  allowed in a name; notifications, window and app remove them for display. Whether two spellings are the same name is left to the file
  system, whose "exists" decides.
- **Folder:** opened once; everything goes through that handle with names of our own form. The partial file is opened with
  `O_EXCL` or `O_NOFOLLOW`, and one with a second hard link is refused. The final step is `RENAME_NOREPLACE` or a hard
  link, with no other way. Files are 0600.
- **Resuming:** the partial file is named by our own random tag and the index, so a peer can only continue its own file of that
  offer. What is there is hashed again. A changed list under a known ID is refused.
- **Size and space:** never a byte beyond the offered size (checked in the transport and in the writer); 1 GiB stays free,
  checked at the start and every 64 MiB.
- **Settings:** "ask" stores nothing before the answer; "don't accept" refuses offers, also from records after a restart, and
  cancels what runs. Files accepted before a change to "ask" go on, which is right.
- **Removal:** ends transfers, questions and running reads, and deletes partial files. A late job cannot bring one back:
  its file is deleted when it reports.
- **Sending:** only files of an open offer to this peer; size, inode and both times are compared before and after (size and time
  of change on Android). Served 3 times per session and 100 in all.
- **Android storage:** only MediaStore items of our own and trees of the system's provider with a lasting grant. The missing atomic
  rename is accepted in ADR 0016; I agree. Received files lie in shared storage, where apps with storage access
  can read them, as any download.

**Shared folders**
- **Leaving the folder (Linux):** one `openat2` with `BENEATH`, `NO_SYMLINKS`, `NO_MAGICLINKS` and `NO_XDEV`, no fallback. The
  existing test that swaps a folder for a link while it is read passes. Special files are looked at with `O_PATH` and never opened.
  Home and the app's folder are recognised by inode at each request.
- **Leaving the folder (Android):** no document ID is built from a peer's name; each step needs an exact listed name, and the provider
  checks that the document is below the tree.
- **Refused or missing:** every refusal is the same reset, and "busy" is decided before the request is looked at. Different
  times are accepted in ADR 0016; I agree, since hidden names are refused without asking the disk.
- **Grant:** checked in the transport, again when the request was read, and again in the actor. Turning it off, removing the folder,
  unpairing and the end of the session stop running answers. A failed write of "off" is repeated.
- **Cost:** 3 requests per device, 1 file, 16 in all, 30 a second, and 30 s per list. Threads that hang keep their own
  slots, also after a reconnect. A device that may look can keep the disk busy (reading a large file again only for its hash, or
  on Android asking for missing names in a huge folder); 09 §9.3 item 13 accepts it, and I agree.
- **`may_browse`** says only whether the grant is on, not whether anything is shared.

**Pictures**
- The announced size is checked before anything is reserved, and the first bytes must match the type, on both sides. The PC never decodes.
- `ImageLoader` counts while it reads, polls instead of blocking, and gives a provider 8 s. Over 50 megapixels nothing is decoded in
  full. Sends run one after the other, so an app that starts many does not multiply the memory. The decoder is the system's and runs in
  our process, on pictures that another app can choose; accepted in ADR 0013, I agree.
- The `FileProvider` is not exported and serves one cache folder; the system gives the right to read only with the clip. A
  sensitive picture's file goes when its time is up, when sync is turned off and at the next start.

**Automatic sending**
- `logcat` is limited to the tag `ClipboardService`; lines are cut, compared and dropped. Another app can forge the line, but that
  only leads to reading a clip under 2 minutes old that was not looked at yet, at most 10 times a minute.
- Marked passwords, excluded clips and our own writes are dropped by their description before the content is read, and again
  after it. Nothing is read while the screen is off or locked. The test sends nothing. The window is not exported and goes after 3 s.
- Turning it off kills the child and removes the listener.

**Logging**
- All log calls of these parts were listed. They carry IDs, counts, sizes and kinds of errors. `Debug` of offers, requests, entries,
  transfers, shared folders and records hides names and paths, also in the generated Kotlin. File errors keep only their kind,
  and D-Bus errors go to the caller alone. `files.json` holds names, in a 0600 file.
- Notifications clean, shorten and escape names; on a locked phone the public version shows none. Only folders are ever opened.

## Run for this review

In the container, on loopback, all passing: the `files` and `share` tests of `nibble-core`, the `files` and `browse` tests of
`nibble-testkit` (hostile sender, viewer and sharer among them), the library tests of `nibble-transport`, and the D-Bus tests of
`nibble-daemon`.

## Not checked

- Nothing ran on a phone or an emulator; the Android part is code reading. SR5-01 and SR5-08 should be tried when they are fixed.
- How Android's own providers behave on API 30–36, and on cards with other file systems.
- Real removable disks, FAT, network and FUSE file systems, a disk that is really full.
- Copies that Android mirrors between a work profile and the personal one: whether automatic sending sees them.
- No fuzzing: no parser was changed in this task.
