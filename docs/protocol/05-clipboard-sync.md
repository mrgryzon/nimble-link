# 05. Clipboard sync (capabilities `clip.text` and `clip.image`)

The clipboard is a single register per device. Sync makes each device's register converge to
the most recent copy among its directly connected peers, without loops, echoes or forwarding.

## 5.1 Item identity

- An item is identified by `ClipItemId{origin, counter}`: `origin` is the device ID of the device
  where the copy happened, `counter` a per-device 64-bit counter.
- The counter starts at 1, increases by 1 for every new local item, and **MUST** be persisted
  before an item with the new value is offered (implementations may reserve blocks, e.g. persist
  `n + 1000` and hand out values up to it). It never decreases.

## 5.2 Content hash and MIME form

```
hash(mime, data) = BLAKE3-256("nibble clip v1" || mime || 0x00 || data)     (32 bytes)
```

- `mime` is the **canonical form**: ASCII, lowercase type, subtype and parameter names, no
  whitespace, parameters joined with `;`, and parameter values lowercased where the parameter
  is case-insensitive (`charset`). Text has exactly one: `text/plain;charset=utf-8`. Images
  (`clip.image`) are `image/png`, `image/jpeg`, `image/webp` or `image/gif`, without parameters.
- `data` is the exact bytes. There is **no normalisation**: no CRLF↔LF conversion, no BOM
  stripping, no Unicode normalisation, no trimming. The receiver writes the bytes it received,
  unchanged, so both sides hash the same bytes.
- For `text/plain;charset=utf-8`, `data` **MUST** be valid UTF-8 (receiver: `ClipAck{INVALID}`).
  It **MUST NOT** be empty.
- For an image type, `data` **MUST** start with the signature of that type (receiver:
  `ClipAck{INVALID}`): PNG `89 50 4E 47 0D 0A 1A 0A`; JPEG `FF D8 FF`; WebP `52 49 46 46`, four
  bytes of any value, `57 45 42 50`; GIF `GIF87a` or `GIF89a`. Nothing else is checked: neither
  side decodes or converts an image.
- `ClipRep.hash = hash(rep.mime, rep data)`, and `ClipOffer.content_hash = reps[0].hash`.
- Content hashes are **never logged**: for short or guessable content (OTPs, PINs) even a
  truncated unkeyed hash lets anyone holding the log recover the text by trying candidates.
  Logs identify items by `ClipItemId` (07 §7.6).

## 5.3 Hybrid logical clock (HLC)

Each device keeps one HLC value `L`, a 64-bit number: the upper 48 bits are Unix time in
milliseconds (`L.ms`), the lower 16 bits a logical counter (`L.c`).

```
now():                         # new local item
  pt = wall_clock_ms()
  if pt > L.ms: L = (pt, 0)
  else:         L = (L.ms, L.c + 1)        # if L.c == 0xFFFF: L = (L.ms + 1, 0)
  return L

observe(m):                    # an offer with hlc m was APPLIED (or DUPLICATE, see 5.4)
  pt = wall_clock_ms()
  ms = max(L.ms, m.ms, pt)
  c  = (ms == L.ms == m.ms) ? max(L.c, m.c) + 1
     : (ms == L.ms)         ? L.c + 1
     : (ms == m.ms)         ? m.c + 1
     :                        0
  L = (ms, c)                              # same overflow rule
```

`L` **SHOULD** be persisted (lazily) so it does not move backwards across restarts if the wall
clock does.

**Drift bound:** a receiver rejects an offer whose `hlc.ms` is more than **60 seconds** ahead of
its own wall clock with `ClipAck{INVALID}` and reports "peer clock is ahead" in diagnostics, with
the peer's device ID and the skew rounded to seconds (no content). This stops a peer with a
wrong clock from making every later item `STALE`; NTP keeps honest clocks well within the bound.

## 5.4 Ordering: last writer wins

- Each device has a **current item**: the item (local or applied from a peer) that it believes
  is in its clipboard, with its `(hlc, origin)` and hash. Initially there is none.
- Items are ordered by `(hlc, origin)`, comparing `hlc` as an unsigned integer and then `origin`
  byte-wise. The greater one is newer. (One origin never issues the same `hlc` twice.)
- A local copy always creates a new item with `now()`, so it becomes the current item.

## 5.5 Receiving an offer

The receiver processes each `ClipOffer` in this order; the first rule that applies decides the
single, final `ClipAck`:

| # | Check | Result |
|---|---|---|
| 1 | Over the receiver's offer rate (token bucket per peer: `max_offer_burst`, refilled at `max_offer_rate`/s) | `RATE_LIMITED` |
| 2 | Structural validation (04 §4.4) | `INVALID` |
| 3 | `id.origin` ≠ the sending peer's TLS-derived device ID | `REJECTED_POLICY` |
| 4 | `id` is in the seen-set | `DUPLICATE` |
| 5 | `hlc.ms` more than 60 s ahead (5.3) | `INVALID` |
| 6 | Receiving from this peer is disabled (direction or grant; for an image, also by the local image setting) | `REJECTED_POLICY` |
| 7 | `sensitivity` ≠ `NORMAL` and the user has not opted in to receiving sensitive items from this peer (a sender that respects 5.8 never sends these) | `REJECTED_POLICY` |
| 8 | The selected rep's `size` (04 §4.4) > the receiver's `max_clip_bytes`, or for an image the `max` it advertised for `clip.image` | `TOO_LARGE` |
| 9 | `(hlc, origin)` ≤ the current item's | `STALE` |
| 10 | `content_hash` equals the current item's hash, and the receiver is told of every change of its clipboard | `DUPLICATE`; the offer becomes the current item (metadata only, nothing is written) and `observe(hlc)` runs |
| 11 | Get the selected rep's data: inline, or pull (5.6). Pull failed | `UNAVAILABLE` |
| 12 | Hash, UTF-8 or image signature check fails | `INVALID` |
| 13 | Re-check 9 (a newer item may have arrived during the pull) | `STALE` |
| 14 | Write to the clipboard (with the flags of 5.9). The offer becomes the current item, `last_applied = (hash, id)`, `observe(hlc)` | `APPLIED` |

- Check 10 does not apply to a receiver whose clipboard can change without a new item: Android
  shows an app nothing in the background, and the Linux daemon creates no item for a password, a
  copy made while paused, an image while images are turned off, or content it cannot send (too
  large, or of no type that is synced). It writes the content again (checks 11–14).
- The **seen-set** is an LRU of the last **256** `ClipItemId`s. An id is added when its final
  ack is `APPLIED`, `DUPLICATE`, `STALE`, `REJECTED_POLICY` or `TOO_LARGE`, so it is not processed
  again. After `RATE_LIMITED`, `INVALID` or `UNAVAILABLE` it is not added; the origin may offer
  it again later.
- A received item is **never offered** to anyone (5.7).
- For a pulled item, checks 6 and 7 are made again when the pull ends; if receiving was disabled
  meanwhile, the ack is `REJECTED_POLICY` and nothing is written.

**A receiver that asks.** The user may choose per device that what arrives is not written but *held* until they
take it. This is a local matter: the capabilities are those of a receiver that writes, and the peer is not told.
- Checks 1–8, 11 and 12 apply as they are, and so do the limits for pulls (5.6). Checks 9, 10 and 13 compare with the
  current item and do not apply; instead an offer that is not newer than the item held from the same peer is `STALE`.
- In place of check 14 the item is held: the clipboard, the current item and `last_applied` do not change, `observe(hlc)`
  runs, and the ack is `APPLIED`: it arrived and is kept. Whether the user takes it is never sent.
- An item is held only if its counter is above that of every item held from this peer before; otherwise the ack is
  `DUPLICATE`. An ID then never stands for two contents, which the seen-set alone does not ensure: a pull may still
  run, and many stale offers push an ID out of it.
- At most **one** item is held per peer; a newer one replaces it. It is kept in memory only and never logged. It goes when
  the user takes or discards it, when the user pauses sync, when the program ends, when the peer is removed or receiving from it (for an image: images at all) is disabled,
  and, if it is sensitive, when its TTL (5.8) has passed since it arrived or the user no longer accepts sensitive items
  from the peer.
- Taking it is the user's own action, so it then becomes the current item with `now()` as its time, and is written with
  the flags of 5.9 and `last_applied` set, so that it is not sent back. The TTL of a sensitive item starts again.
- What counts for a pulled item is the choice when the pull ends. If the user changes from asking to writing, a held
  item still waits.

## 5.6 Inline data and pull

- The origin includes `inline_data` if the data is at most the receiver's `max_inline_bytes`
  (default 16 KiB). Otherwise the receiver pulls it.
- **Images are never inline**, whatever their size; an image offer with `inline_data` is `INVALID`.
- A receiver runs at most **one image pull per peer** and **two in all**. An offer from the same
  peer that passes checks 1–10 and is newer ends the running image pull (that item: `UNAVAILABLE`).
  When a third peer's image would need a pull, the oldest running one ends if the new item is
  newer than it; else the new offer is acked `UNAVAILABLE`.
- Pull: the receiver sends `ClipRequest{id, mime, transfer_id, offset = 0}`, the origin answers
  with a `CLIP_PAYLOAD` stream (03 §3.7), and the receiver acks after the transfer.
- Receivers pull immediately after checks 1–10 pass. (Later image receivers may defer the
  pull until paste; the protocol allows it, because the ack is sent only when the pull ends.)
- The origin keeps its **latest own item's** data (5.7: also that of the latest one sent by hand) available for pulls
  while it is the latest and at most 10 minutes old. Requests for anything else get `Error{NOT_AVAILABLE}`, after
  which the receiver acks `UNAVAILABLE`.
- The same answer is given if the item may no longer be offered to the requester: sending to it,
  or sending it sensitive items (5.8), was disabled after the offer, or it gets only what is sent by hand (5.7) now.

## 5.7 Sending: local changes, direct only, offline queue

When the local clipboard changes, the origin creates and offers a new item unless any of these
holds:
- the content is empty, or neither text (`text/plain;charset=utf-8`) nor one of the image types
  of 5.2;
- the change is our own write (backend source identity, or the marker MIME of 5.9);
- its hash equals `last_applied.hash` or the hash of the last item this device wrote (echo),
  and no other local copy was offered since. This does not apply on Android, where every
  submitted text is sent by the user on purpose;
- it contains `nibble://pair`, ASCII case-insensitive (02 §2.1);
- it is sensitive (5.8) and the user has not opted in to sending sensitive items;
- it is an image and images are turned off locally, or its bytes lack the signature of its type;
- it is larger than the local send limit (text: 1 MiB by default, and the user is told; images:
  20 MiB by default).

**Which content of a copy:** text wins, except that a copy of files (as file managers make it: a list of
files, and their local paths as text) **SHOULD NOT** be sent by itself. If the clipboard offers a text type, the copy is a text
copy. Otherwise it is an image of the first offered type out of PNG, JPEG, WebP, GIF. (Spreadsheets
offer text and a picture and mean the text; browsers copy a picture without
`text/plain`.)

Otherwise: `counter += 1`, `hlc = now()`, the item becomes the current item, and the origin offers
it to every peer with a session whose effective `clip.text` (for an image: `clip.image`) allows
sending to it, respecting each peer's `Limits` (for an image: the `max` of its `clip.image`). A
peer without `clip.image` is not offered images.

**By hand.** The user may choose per device that it gets only what they send on purpose: an item with
`source = MANUAL`. This is a local matter too: the peer sees a device that sends (08) and seldom does.
- The *latest own item for a peer* is the latest one of any source, or for such a peer the latest one sent by hand.
  The origin therefore keeps up to two items, so that a copy made later does not take the place of one that the user sent
  and that still waits. The rules for offering, offering again, serving pulls (5.6) and the offline queue below all mean
  this item, and nothing else is offered or served to the peer.
- A change of the choice takes effect at once. What was copied while the peer was set to *by hand* is not sent to it
  afterwards, whatever the user chooses then. After *never*, nothing from before the change is sent or served to it, also
  not what was sent by hand.
- An app that other apps can share to cannot tell whether the user or one of those apps did it: such a text counts as sent by
  hand. It is that app's own text, never what is on the clipboard.

**After pairing** a device gets only what is copied or sent from then on, also if it was paired before.

**Direct only:** a device offers **only** items with `id.origin` = its own device ID. Applied
remote items are never offered, re-offered or queued. Receivers enforce it (5.5 check 3).
So an item reaches exactly the peers that are directly connected to its origin.

**Offline queue:** per peer, the origin remembers only its **latest own item** for that peer, in memory. When
a session with that peer is established, it offers that item if all of these hold:
- it is at most 10 minutes old (by local monotonic time since creation);
- it is not sensitive (sensitive items are never queued);
- that peer has not already sent a final `ClipAck` for it with a status other than
  `UNAVAILABLE` or `RATE_LIMITED`.

During a session, an `UNAVAILABLE` for the latest own item is a pull that failed: for example the last of many quick
copies, whose request was one more than may be outstanding (04 §4.4). The origin **SHOULD** offer the item again after
about 1 s, at most twice per session.

When the user pauses sync or turns off sending sensitive items, the origin **SHOULD** forget its
latest own items (the second case: only a sensitive one), so that it is neither offered nor served.

## 5.8 Sensitive items

Detection, at the origin:

| Platform | Sensitive if |
|---|---|
| Android | `ClipDescription` extras `EXTRA_IS_SENSITIVE` is true, or (API ≥ 37.2) `isExcludedFromRemoteClipboard()` |
| Linux | the offered MIME list (data-control, X11 `TARGETS` or portal) contains `x-kde-passwordManagerHint` |
| Windows (later) | `ExcludeClipboardContentFromMonitorProcessing` or `CanUploadToCloudClipboard` = 0 present |

- By default sensitive items are **not offered**. If the user opts in (per peer), the origin offers
  them with `sensitivity = SENSITIVE` (or `USER_MARKED`) and `ttl_seconds` (default 30), but
  **only** to a peer that advertised `clip.text` param `sensitive` = `1` (08 §8.2), i.e. whose user
  opted in to receiving sensitive items from this device (for an image: the param of
  `clip.image`). So the data (often inline) never
  reaches a peer that would reject it.
- The receiver accepts them only if its user opted in too (5.5 check 7). It sets its platform's
  sensitive flag (5.9), keeps the item out of any history, and when `ttl_seconds` elapse it
  clears the clipboard **only if** it still holds that item (hash comparison). For a sensitive
  item, `ttl_seconds = 0` or a value above the receiver's own sensitive TTL (default 30 s) is
  replaced by the receiver's own value. A receiver that is not told of every change of its
  clipboard (5.5) does this even if it created an item of its own since; a newer received item
  replaces the pending clear.
- Non-sensitive items **SHOULD** have `ttl_seconds = 0`; receivers honour a non-zero value the
  same way.

## 5.9 Receiver flags (local conventions, not on the wire)

| Platform | When writing a received item |
|---|---|
| Android | Set `EXTRA_IS_REMOTE_DEVICE`; on API ≥ 37.2 also `setExcludedFromRemoteClipboard(true)` (once the app is built against that SDK). Sensitive: `EXTRA_IS_SENSITIVE`. The extra `<package>.item` = `<origin base32>.<counter>` marks the item; the clear of 5.8 compares it instead of the hash, as the text cannot be read without a notice to the user. |
| Linux | Offer the extra MIME type `application/x-nibble-origin` with content `<origin base32>.<counter>` (ASCII). Sensitive: also offer `x-kde-passwordManagerHint` = `secret`. |

A device's own clipboard watcher ignores changes that carry `application/x-nibble-origin`
(written by any Nibble Link process on this machine).

## 5.10 Never synced

PRIMARY selection (X11/Wayland), empty clipboards, Android auto-clear events, pairing URIs,
and our own writes.
