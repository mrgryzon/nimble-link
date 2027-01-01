# 11. Files

Sending files from one paired device to another, capability `file.push` (08 §8.2): 11.1 to 11.7. Looking through the
folders that another device shares, capability `file.browse`: 11.8 to 11.11.
Decisions: [ADR 0016](../adr/0016-files.md).

"Sender" is the device that offers files, "receiver" the one that stores them. Both roles can be active between two
devices at the same time, and are independent.

## 11.1 Overview

```
sender                                   receiver
  FileOffer{id, names, sizes}   ──────►  check, maybe ask the user
                                ◄──────  FileAnswer{WAITING}      (only if the user is asked)
                                ◄──────  FileAnswer{ACCEPTED}
                                ◄──────  FileRequest{index 0, offset 0, transfer_id}
  FILE stream: bytes, hash      ══════►  write, verify, store
                                ◄──────  FileDone{index 0, SAVED}
                                ◄──────  FileRequest{index 1, …}
                                  …
```

The receiver pulls: it decides the order, the pace and where to continue. The offer is over when every file has a
`FileDone`, when the answer is a refusal, or with a `FileCancel`.

## 11.2 Offers and answers

### `FileOffer` (sender → receiver)

| Field | Rule |
|---|---|
| `offer_id` | 16 random bytes. Else `Error{BAD_REQUEST}`. |
| `files` | 1–128 entries. |
| `files[].name` | 11.3. |
| `files[].size` | 0 to 2^63 − 1. |

- An offer belongs to the device that sent it: the same `offer_id` from another peer is another offer.
- Files only. There are no folders and no paths.
- The receiver answers with `FileAnswer`. It checks in this order: `offer_id`; whether it knows the offer (below); the
  rate (`RATE_LIMITED`); the list (`INVALID`); the number of open offers of this peer, at most 4 (`BUSY`); then its
  user's setting. One bad entry refuses the whole offer.
- **Repeating.** At the start of every session, as soon as `file.push` allows it, the sender **MUST** send each of its
  open offers again, unchanged. A receiver that knows the offer
  - answers as before without asking the user again, and requests what is missing, or
  - sends the final `FileAnswer`, or the `FileDone`s, again if the offer or some of its files are over for it. It
    sends the `FileDone`s again only once per session, so that a small message cannot call for many.

  A repeated offer with another list is `INVALID`, and does not change the one that is known.
- An open offer that the sender did not repeat within 60 s of a session has ended for the receiver.
- The receiver remembers the last 16 offers of each peer that are over, for 24 h, so that a repeated one does not store
  its files twice.

### `FileAnswer` (receiver → sender)

| Status | Meaning | Final |
|---|---|---|
| `ACCEPTED` | Requests follow. | no |
| `WAITING` | The user is asked, or an earlier question comes first. Another answer follows. | no |
| `DECLINED` | The user said no. | yes |
| `NO_ANSWER` | Nobody answered within 5 minutes. | yes |
| `BUSY` | Too many open offers. | yes |
| `INVALID` | See above. | yes |
| `RATE_LIMITED` | Too many offers in a short time (07 §7.1). | yes |

After a final answer the sender drops the offer. It treats an unknown status as `DECLINED`, and ignores an answer for an
offer it does not know.

## 11.3 Names

A name is acceptable if it
- is 1–255 bytes of UTF-8,
- is not `.` or `..`,
- contains no `/` or `\`, no control character (Unicode category Cc, which includes NUL), no line or paragraph separator
  (U+2028, U+2029) and no bidirectional formatting character (U+061C, U+200E, U+200F, U+202A–U+202E, U+2066–U+2069).

A receiver **MUST** refuse an offer with any other name, and **MUST NOT** repair it. A sender replaces such
characters in its own names before it offers them.

A receiver changes a name only when it stores the file (11.6), and shows names as plain text.

## 11.4 Requests

### `FileRequest` (receiver → sender)

- `offer_id` is an open offer made to this peer, and `index` one of its files; else `Error{NOT_AVAILABLE}`.
- `offset` is at most the offered size, else `Error{BAD_REQUEST}`. It may equal the size: then only the hash is missing.
- `transfer_id` is nonzero and greater than every `transfer_id` in a `FileRequest` before it on this connection, else
  `Error{BAD_REQUEST}`. The IDs of `ClipRequest` are counted separately.
- One file at a time: a request while another file is being sent replaces it, and its stream is reset with `CANCELLED`.
- The sender serves each file at most 3 times per session and 100 times in all; more: `Error{NOT_AVAILABLE}`.
- The sender compares the file's size and time of change with those it saw when it made the offer. If they
  differ, or the file cannot be read: `Error{NOT_AVAILABLE}`.
- Every request is answered with a `FILE` stream (11.5) or an `Error` that names it in `ref_msg_id`. This `Error` is not
  a mere diagnostic: if the limit of 04 §4.1 does not allow it now, the sender sends it later.

A receiver starts at most 20 files per second, so that many small files do not look like a flood (07 §7.2).

### `FileDone` (receiver → sender)

Sent once for each file when the receiver is done with it, whether it worked or not:

| Status | Meaning |
|---|---|
| `SAVED` | Stored, and the hash was right. |
| `UNAVAILABLE` | The sender did not deliver it: `Error`, reset or stall, also after further tries. |
| `CORRUPT` | The hash was wrong twice. |
| `NO_SPACE` | It does not fit (11.6). |
| `STORAGE` | It could not be stored for another reason. |

The sender does not serve the file again. An unknown status counts as `STORAGE`. A lost connection does not end a file.

### `FileCancel` (both directions)

Ends the whole offer at once. `own` = true: the offer was made by the device that sends this message; false: it was
made to it. Both sides stop the transfer, and the receiver deletes what is unfinished. Files that are already stored
stay. A `FileCancel` for an unknown offer is ignored.

## 11.5 `FILE` streams

```
StreamHeader{kind = FILE, transfer_id, size} || size raw bytes || hash (32 bytes) || FIN
```

- One unidirectional stream per request, opened by the sender. `size` is the number of raw bytes that follow without the
  hash: the offered size minus `offset`.
- `hash` is the plain BLAKE3 hash of the **whole** file, from its first byte, also if `offset` > 0. The sender
  therefore reads the first part again before it can finish, and the receiver hashes the part it has.
- Receiver checks: `transfer_id` is that of its running request (else `STOP_SENDING(CANCELLED)`); `size` is what it expects
  (else `TOO_LARGE` if bigger, `CANCELLED` if smaller); not one byte follows the hash (else `TOO_LARGE`). It **MUST NOT**
  write a byte beyond the offered size.
- The sender checks size and time of change once more after it read the last byte, before it sends the hash. If they
  changed: `RESET_STREAM(NOT_AVAILABLE)`.
- **Stall.** The receiver gives up (`STOP_SENDING(CANCELLED)`) after 30 s without a new byte. Before the first one it waits
  1 s longer for every 32 MiB of `offset`. The time in which the receiver itself does not read, because its disk
  is slow, does not count. The sender gives up after 30 s without progress.
- Priority: below everything else (03 §3.7).

If the hash is wrong, the receiver deletes what it has and tries once more from offset 0.

## 11.6 Storing

What the receiver has to guarantee, whatever the sender does:

1. **Only the chosen folder.** Nothing is created, changed or deleted outside it, also if a name in it is a link.
2. **Nothing is replaced.** If the name is taken, the file gets a number before its extension: `a.pdf`, `a (1).pdf`,
   `a (2).pdf`. Checking and naming are one step of the file system. If the file system has no such step, the file is
   not stored.
3. **Unfinished files are recognisable.** Until the hash was right, the file has a hidden name of the receiver's own
   making. It appears under its real name complete or not at all.
4. **Not executable,** and readable by the user only.
5. **Not hidden.** A leading `.` gets a `_` in front.
6. **The disk does not fill up.** A file is only started if it leaves 1 GiB free; the receiver looks again while it writes.
7. A name that is too long for the file system together with its number is shortened, and keeps its extension.
8. **Not where programs start from.** On Linux the chosen folder is not hidden and not in a hidden folder, by its path
   and by the one it leads to; only the default folder is taken as it is. A folder refused for this counts as missing.

A receiver whose folder is missing **SHOULD NOT** try the other files of the offer: it sends `FileDone{STORAGE}` for each
of them at once, and then does not start another file for as long as they would have taken (11.4).

## 11.7 Interruptions

- **Connection lost, or a device restarted.** The receiver keeps the partial file and the offer. When the sender repeats the
  offer, it requests the rest from the first byte it does not have. A receiver keeps both for 24 h after the last
  byte. Offers live only as long as the process of the sender: afterwards it does not repeat them.
- **The user of the receiver chooses "do not accept"** for the peer: running and waiting offers end with
  `FileCancel{own = false}`, then follows a `CapabilityUpdate` without `recv`.
- **Unpairing** ends everything between the two devices and deletes the partial files.

## 11.8 Looking through shared folders

"Sharer" is the device whose user picked folders, "viewer" the one that looks. Both roles are independent.

A viewer can list a shared folder, or a folder below it, and copy files from there. **There is no request that creates,
changes, renames or deletes anything.** A sharer

1. shows nothing but the folders its user picked, and only to the devices its user turned this on for. Both are off at
   the start;
2. tells every other device nothing: `file.browse` with `share` = `0` (08 §8.2) looks the same whether or not there are
   shared folders;
3. gives **one and the same answer to everything it does not show**: `RESET_STREAM(NOT_AVAILABLE)`. A place that does not
   exist, one that is hidden, outside the shared folder, of another kind or not readable, a name that breaks a rule, a
   shared folder that was removed: a viewer cannot tell them apart.

## 11.9 `FS_RPC` streams

One bidirectional stream per request, opened by the viewer:

```
viewer:  StreamHeader{kind = FS_RPC} || FsRequest || FIN
sharer:  list:  FsReply … FsReply{end = true} || FIN
         file:  FsReply{size} || raw bytes from `offset` on || hash (32 bytes) || FIN
```

- Header and `FsRequest` **MUST** arrive within the 5 s of 03 §3.7. The viewer sends nothing else.
- If the viewer may not look (08 §8.3): `UNKNOWN_STREAM_KIND`, as without the capability.
- Above a limit of 07 §7.1: `BUSY`. The sharer decides that before it looks at the request, so the code says nothing about
  it. The viewer may ask again later.
- A viewer that no longer wants the answer sends `STOP_SENDING(CANCELLED)`.
- The end of the permission (turned off, folder removed, unpaired) ends running answers at once, with `NOT_AVAILABLE`.
- Priority: a list goes before file data and after clip payloads; a file is file data (03 §3.7).

### `FsRequest`

| Field | Rule |
|---|---|
| `folder` | ID of a shared folder, from the list of shared folders. 0: that list; then all other fields are empty. |
| `path` | The names below the shared folder, at most 64, outermost first. Each by 11.3 and without a leading dot. Never a path in one string. |
| `read` | false: list the folder at that place (an empty `path`: the shared folder itself). true: send the file at that place. |
| `offset` | Only with `read`: 0 to the size of the file. |

IDs of shared folders are random and mean nothing. A folder that is removed and shared again gets another one.

## 11.10 Lists

An `FsReply` has any number of entries. The last one has `end`; a stream that ends without it has failed.

- `FsEntry.name`: 11.3, and no leading dot. `kind`: file or folder. `size` (files) and `modified_ms` are what the sharer saw at
  that moment, for showing.
- **What is listed:** regular files and folders. Not listed, and not counted either: hidden names (a leading dot), symbolic
  links, everything else that is neither file nor folder, and folders on which another file system is mounted.
- `left_out` counts the files and folders whose names break 11.3. They cannot be asked for.
- At most 10000 entries in all. If there are more, or the sharer runs out of time (30 s): `more` = true.
- The order is that of the file system. The viewer sorts.
- In the list of shared folders every entry is a folder and has its ID in `folder`. Its name is the sharer's choice; it
  is not where the folder is.

The viewer trusts none of it: it checks every entry again and leaves out and counts what breaks a rule, stops
(`STOP_SENDING(CANCELLED)`, `more` = true) after 10000 entries, and gives up after 60 s.

## 11.11 Copying a file

- `FsReply.size` is the size of the whole file. If it is not what the viewer expects, or below `offset`, the file changed: the
  viewer cancels and does not store it.
- For the bytes, the hash of the whole file, the check that the file did not change while it was read, the stall time
  and resuming with `offset`, the rules of `FILE` streams apply (11.5). A viewer that resumes has to get the same size as before;
  if the file changed otherwise, the hash is wrong and it starts once more from 0.
- The viewer stores the file by the rules of 11.6, like one that was sent to it.
- A viewer copies one file at a time from a sharer, and counts the files sent to it (`file.push`) into that.
- An interrupted copy goes on where it stopped when the devices are connected again. The viewer keeps the partial file for
  24 h.

### What a sharer guarantees

1. **Only regular files and folders below a picked folder.** Every request starts at the picked folder and
   goes down one name at a time, never up, never through a symbolic link and never onto another mounted file system. This is one
   step of the operating system, so nothing can be exchanged in between. Where the system has no such step, nothing is shared.
2. **Opening has no effect.** What is not a regular file or a folder (a pipe, a device) is not opened for reading at all.
3. **Not everything can be picked:** not the root of the disk, not the home folder itself, not a folder with a hidden
   part in its path, not the app's own folders, and no folder that contains or is inside one of these. This is
   checked when the folder is picked and again at each request. A folder that was picked on another file system than
   the home folder's is not served from a file system with another ID, as far as the ID tells them apart.
4. **Requests are counted.** The user can see how often a device looked and when it last did.
