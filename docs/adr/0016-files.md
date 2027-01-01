# 0016. Sending and browsing files

- Status: accepted
- Date: 2026-12-31
- Related: M10

## Context

The maintainer asked for sending files between paired devices and for looking through the files of another one. Decided
by the maintainer: what happens with a received file is a setting; browsing shows only folders the user picked on
that device; browsing is read-only (list, copy from).

File names, sizes and requests come from another device and end in the file system, so this is the riskiest input
after pairing.

## Decision

**Two capabilities,** `file.push` and `file.browse`, both v1. Devices without them are never asked.

**Sending (`file.push`).** An offer lists up to 128 files by name and size; the receiver answers, then *pulls* one file
at a time, from an offset. Pulling keeps the receiver in charge of order, pace, space and resuming, like the
clipboard's large items.

- Files only. No folders and no paths: a name with a separator is refused, not repaired.
- Per paired device: *save without asking* (default), *ask each time*, *do not accept*. The folder is one setting per
  device that receives, by default `Nibble Link` in the downloads folder.
- An existing file is never replaced: the new one gets a number. Until it is complete and checked, a file has a hidden
  temporary name. It is never executable.
- The BLAKE3 hash of the whole file comes after its bytes, so a large file is read once and not hashed before the offer.
- **Resuming:** after a lost connection the sender repeats its offer with the same random ID. The receiver knows it, does
  not ask the user again and requests the rest. Both sides read the part that is there again for the hash. The
  receiver keeps its partial file for 24 hours; the sender's offer lives as long as its process, so after it restarts
  the user has to send the file again.
- `FileCancel` says whose offer it means: each side chooses its own IDs, so the same ID could exist in both directions.
- An offer waits for an answer (*waiting*) while the user is asked, and an unanswered question ends after 5 minutes.
- A file that changed since the offer (size or time) is not sent.
- No size limit, but the receiver keeps 1 GiB of the disk free, checked before and while writing.

**Browsing (`file.browse`).** One bidirectional stream per request: list a folder, or read a file from an offset.

- Nothing is visible until the user picks a folder *and* turns browsing on for that device.
- A request names a shared folder by its number and the way below it as a list of names. The Linux side opens it with
  `openat2` (`RESOLVE_BENEATH`, no symlinks, no magic links) and has no fallback without it.
- Hidden names (leading dot), symlinks and everything but regular files and folders are neither listed nor opened. The
  root of the disk and the app's own folders cannot be shared.
- There is no request that writes, renames or deletes.

What building it (M10c) decided:

- **One mount only** (`RESOLVE_NO_XDEV`). What is mounted below a shared folder (an opened vault, another computer's disk, a
  bind mount of some other folder) was not there when the user picked it, or not thought of. It is neither listed nor
  opened. A mounted disk can still be shared by picking it. Subvolumes of btrfs are not mounts and stay visible.
- **One `openat2` for the whole way** below the shared folder, not one per name: nothing can be exchanged between two steps. The
  names are joined for that call only, after each was checked. A place whose path is longer than `PATH_MAX` is not available.
- **What a file is, is asked before it is opened for reading** (`O_PATH`), and again afterwards: a device or pipe is never
  opened. If the two differ, the request is refused.
- **What cannot be shared is told by identity** (device and inode), not only by path, and again at each request. The home folder
  and the app's own folders, everything that contains one, and everything inside the own ones. Also refused: a hidden part in the path,
  `/proc`, `/sys`, `/dev` and `/run` (except `/run/media`). If the home folder is not known, nothing is shared.
- **Another disk at the same place** is not shared. If the folder is on another file system than the home folder when it
  is picked, that file system's ID is stored and compared at each request and in the user's list; on the home folder's
  file system the folder is then not available either. No inode check: a folder that the user deletes and makes again
  stays shared. The user removes the folder and adds it again to accept a new disk. Shares stored before this have no ID
  and are not checked.
  - The ID is the one on the disk (UUID, or FAT's serial number), found through udev's links in `/dev/disk/by-uuid`, and where
    there is none (btrfs, network, no udev) `f_fsid` of `statfs`. That alone is not enough: FAT, exFAT and XFS fill it
    with the device number, which a second USB stick in the same slot gets too (checked in the kernel's source).
  - Not told apart: network file systems over FUSE (sshfs), which report no ID, and FAT, exFAT and XFS disks without udev.
  - What is mounted later *onto* a folder that was on the home folder's file system is not noticed.
- **Every refusal is the same reset.** Only "busy" differs, and that is decided before the place is looked at.
- **A slot is held by the thread, not by the request.** A disk that hangs cannot be interrupted; so a peer uses up its own three
  slots and nothing else, also if it connects again.
- **A copy is an incoming transfer** without an offer: the same code stores it, one file at a time per peer together with
  files that are sent to us. It is not affected by the setting for received files, because the user asked for it.
- The platform side (`FolderSharing`) sees names and blocks of entries or bytes, no descriptors and no paths from the
  peer, so Android's document trees fit (M10d).

Left as it is: a hard link in a shared folder is an ordinary file, wherever else it has a name. A folder of the app
that is *bind-mounted in part* somewhere else is not recognised there. And how long a refusal takes can differ by what is
there: a device that may look could learn that a link or a special file has some name. Hidden names are refused before the
disk is asked.

**Storing on Linux.** The folder is opened once and everything goes through that handle, with names of our own making until
the file is complete. The last step is a rename that fails if the name exists (`RENAME_NOREPLACE`). On a file system without it, a
hard link does the same; without either the file is not saved, and the user is told. There is no fallback that could replace a file.

**Which folder may receive on Linux.** Files are stored without asking by default, and desktops start programs from
some hidden folders (autostart entries, user units), where no execute bit is needed. A folder with a hidden part in its
path is refused, by the rule that sharing has: both the chosen path and the one it leads to, as dotfile tools often link
`~/.config/...` to a folder that is not hidden. It is checked when the folder is set and each time it is opened, and the
resolved path is opened without following links. The default folder is the exception, whatever its path: the system
says where downloads go. Nothing else is refused (`/`, `/proc`, `/tmp` and the like): the system says what may be written
there. A folder that is not hidden and from which something starts programs (set up by the user) is not recognised.

**Notes of unfinished files.** A file that has to be deleted later is noted only if it was created or may have been:
while its job runs, and after a restart (the offer is on disk before the file is made), it may have been. If the folder
for received files cannot be used, all remaining files of the offer are given up at once, as slowly followed by the next
as if they had been one by one, so that the control stream is not flooded. At most 256 notes are kept; the oldest is
forgotten, and that file then stays.

**Storing on Android.** The default folder `Download/Nibble Link` is written through MediaStore, a folder the user picks
through its SAF tree. The unfinished file lies in the folder itself (a pending MediaStore item, without the dot in front
of its name, which Android 11 would change to `_.`; a `.part` document), so a large file needs its space only once, and is renamed by the provider when the hash is right. Both providers give a taken
name a number instead of replacing (tried on API 37), but they look and then rename: Android has no atomic step for it,
so another app that creates the same name in that instant is not guarded against. Only trees of the system's own storage
provider are accepted, as no other provider's behaviour can be known.

**Sharing from Android** (M10d). Android has no `openat2` and the app holds no paths: a shared folder is a tree of the
system's storage provider (shared storage or an SD card) that the user picked in the system's picker, with a read
permission that lasts. What protects against what:

| Against | What |
|---|---|
| A storage app whose behaviour cannot be known | Only the system's storage provider is accepted |
| Sharing far more than meant | The picker refuses the whole storage, `Download` and `Android` (tried on API 37); the app refuses the top of a volume and a hidden part in the path itself |
| A way out of the shared folder | Each call starts at the tree and goes down by names the provider listed exactly so, and asks for the document through the tree, where the provider refuses what is not below it. Shared storage refused to make a symbolic link (API 37) |
| Another spelling that reaches something else | No document ID is made up from a name: the file system ignores case, and may ignore unseen characters, so `SUB` or a name with a soft hyphen in it must find nothing |
| Hidden files | Names with a leading dot and virtual documents are neither listed nor opened, which covers MediaStore's unfinished `.pending-*` |
| A grant taken back, a folder deleted, a card removed | Checked at each call; the other device gets "not available", and "Shared folders" says so |

The ID that a listing gave is remembered (20,000 at most) and that document is asked anew, as listing a large folder for
each file took too long (10 of 5,000 files: 23 s, against 0.1 s). A file is opened for reading only and must be a
regular file. Unsharing gives back the read permission only, and choosing another folder for received files the write
permission only, since one folder can be both.

**"Sync" off stops files and browsing** (2027-01, SR5-05), on the PC as on the phone: the daemon makes the core silent
(03 §3.4a), and running transfers go on later.

**Platforms without storage.** `file.push` is only advertised where the platform gives the core a place to store files.

**Keeping a transfer alive on Android.** It runs in the existing `connectedDevice` foreground service, which has no time
limit (`dataSync` has one), with a partial wake lock while bytes move.

**Priority:** file data gives way to control messages and the clipboard. At most one file in each direction per peer.

## Options considered

| Option | Why not |
|---|---|
| Verified streaming (`bao`) as first intended | TLS already protects each byte on the way. One hash per file finds the remaining faults (disk, a changed source); a new dependency would only find them earlier |
| SFTP, WebDAV or a FUSE mount | A second server or parser with far more operations than list and read; a mount adds a system dependency |
| Sender pushes the bytes at once | The receiver could not refuse, wait for the user or resume |
| Folders in an offer | Needs paths from the peer. Can come later as a new version |

## Consequences

- Protocol chapters 03, 04, 07, 08, 09 and a new chapter 11.
- The daemon's systemd unit can no longer keep the whole disk read-only (`ProtectSystem=strict`): it has to write to a
  folder the user picks. It becomes `full`.
- A paired device that turned hostile can fill the disk up to the reserve with files, where saving without asking is on.
  It cannot replace a file, choose a folder or start anything.
- Needs its own security review.
