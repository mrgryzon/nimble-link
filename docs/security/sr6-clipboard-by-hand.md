# SR6: security review of the clipboard by hand

| | |
|---|---|
| Checkpoint | SR6 |
| Date | 2027-01-01 |
| Reviewed | Sending automatic / by hand / never and receiving automatic / ask / never, per device (protocol 05 §5.5–5.8, 09 §9.3 item 14): `crates/nibble-sync`, the parts of `nibble-{core,ffi,daemon,platform-linux,gtk,cli}` that serve it, and `android/app` |
| Fixes | SR6-01 to 04, 06 (b) and 07, right after the review; see "Status" |
| Reviewer | AI agent that did not write the code; not an external review |
| Verdict | **Pass, as SR6-01 is fixed.** No critical or high findings; one medium, two low, four notes. Nothing found sends an item that the mode of a paired device forbids, writes an item without a press of "Copy" while the device is set to *ask*, or shows a password. But a device set to *ask* could change an item after the user has read it, so "Copy" could give another text than the one shown. |

## Scope and method

The source was read with protocol 05, 07 and 09 and the D-Bus description; claims in comments were checked against the
code. Adversaries: a device on the LAN, a formerly paired device, a paired device that was taken over, another app on
the phone, someone holding the locked phone. Another program of the same PC user is outside the threat model.

This was code reading only: nothing was built or run. "Confirmed" means a complete path through the code. Severity as in
SR1–SR5 (**low** includes hardening; **info** is a note).

## Findings

| ID | Severity | Location | Finding | Recommendation | Status |
|---|---|---|---|---|---|
| SR6-01 | medium | `crates/nibble-sync/src/engine.rs:1341` (`complete`); shown by `daemon.rs:1328` (`on_waiting`), `nibble-gtk/src/waiting.rs:88` (`show`), `ClipNotices.kt:133`, `WaitingCards.kt:56, 74, 111` | **A waiting item can be replaced by another one with the same ID, and no screen shows it.** The sender chooses the ID. Everything that shows an item takes the same ID for the same content: notification and card stay as they are, and "Copy" takes the new content. The seen-set is meant to prevent this, but there are two ways around it. **(a)** At once: the device offers ID 5 without inline data and holds back the payload, so the ID is not in the seen-set yet. Then it offers ID 5 again, with an older time and a harmless inline text, which is held and shown. When it lets the payload finish, `complete` checks only the time, and the second text takes the place of the first. **(b)** In about two minutes: 256 offers older than the held one are answered `STALE`; each enters the seen-set and pushes ID 5 out. Then ID 5 is offered again with a newer time. Scenario: a taken-over device set to *ask* shows `git status`; the user reads it, presses "Copy" and pastes a different command into a terminal. 09 §9.3 item 14 relies on the ID to prevent exactly this. Confirmed by code path. | Per device, remember the highest counter that was ever held, and in `complete` refuse an item that would be held with a counter not above it (`DUPLICATE`). Honest counters only grow (05 §5.1). Comparing only with the item held *now* is not enough: 5 → 6 → 5 can reach a screen as one change. Tests: both ways above, and 5 → 6 → 5. Add the rule to 05 §5.5. |**fixed**, with a test for each way |
| SR6-02 | low | `crates/nibble-daemon/src/daemon.rs:1362` (`show_waiting`), `crates/nibble-platform-linux/src/notify.rs:127` (`clean_preview`) | **The preview on the PC can hide that there is more text.** The daemon passes on the first 400 characters; the notifier then drops hidden characters, joins white space and adds "…" only if more than 100 characters are left. Nobody says that the text was cut at 400. Scenario: a taken-over device sends `ls -la`, 400 spaces, and then `; …` with another command. The notification shows `ls -la` and nothing else, and "Copy" takes all of it. With 400 zero-width characters in front, the body is empty. The window and the phone are right: both go through the whole text and mark a cut. Confirmed by code path. | If characters remain after the 400, say so to the notifier, which then always ends with "…". Or give `clean_preview` the whole text: it stops by itself after 100 visible characters. Test: the text above. |**fixed**: the notifier gets the whole text; tested |
| SR6-03 | low | `crates/nibble-sync/src/engine.rs:774` (`set_peer_policy`), `:806` (`remove_peer`), `:816` (`peer_connected`) | **A newly paired device gets what was copied before the pairing.** What a mode holds back is remembered with the device and forgotten when it is removed; a new device starts with nothing held back and with "automatic". The latest copy, up to 10 minutes old, is then offered at the first connection. Scenario 1: all devices are set to *by hand*, the user copies something private and pairs a new phone: it arrives there. Scenario 2: a device set to *by hand* or *never* is removed and paired again within 10 minutes: it gets what 05 §5.7 says it never gets. Items marked as passwords are not affected. Confirmed by code path. | For a device that the engine does not know yet, start with `stopped` = the last counter used. At the start of the program this changes nothing, as no own item exists. If a copy made just before pairing is meant to arrive, say so in 05 §5.7 instead. Test: copy, remove, pair, connect: no offer. |**fixed**: a device starts with nothing from before its pairing; tested |
| SR6-04 | info | `crates/nibble-daemon/src/daemon.rs:867`, `:1328` (`on_waiting`) | **While "Sync" is off, a copy can still arrive and be announced.** Waiting items are dropped once, at the moment of the switch; `on_waiting` does not look at it. Scenario: "Sync" is off and the user pairs another device, which opens the network for that time. A device set to *ask* connects and sends: a notification shows its text, although automatic items are dropped then. Its "Copy" says "no longer there", yet the item waits until it is discarded or "Sync" is turned on and off. The same can happen in the moment between dropping the items and closing the connections. Confirmed by code path. | In `on_waiting`: if paused and the list is not empty, call `discard_waiting_clips` and show nothing. |**fixed**; the scenario has no test |
| SR6-05 | info | `crates/nibble-platform-linux/src/notify.rs:435` (`worker`), `:367` (`Limiter::allow`) | **Many notifications.** (a) Only 32 notifications with buttons are followed at a time. Of any further one, "Copy" and "Discard" do nothing, and it is not taken away when its item goes, so its text can stay on the screen or in the list. "Files received" counts too and has no time limit of its own; with files saved without asking, a device can fill the places with 32 small transfers, if the desktop does not report those notifications as closed. Confirmed by code path; suspected for the desktops, as that depends on their server. (b) Notifications of waiting copies have no rate limit: a taken-over device can show a new one twice a second (after a burst of 10), and one can change under the pointer just before the click. | (a) Keep places for waiting copies (at most one per device), or do not follow "Files received" for longer than some minutes. (b) At most one new notification per device in 10 s, as for received copies; the one for the newest item follows when that time is over. |accepted: it takes a paired device that was taken over, and shows nothing wrong |
| SR6-06 | info | `android/app`: `ClipNotices.kt:109` (`init`), `:160` (`lookAgain`), `:235` (`write`) | **Text can stay in a notification on the locked phone.** The app itself replaces the text when the screen goes off. That does not happen (a) if the process was killed while the text was up: it stays until the service runs again, which some makers' systems prevent; (b) if Android drops the update because of many others: the later check is put off by each new item, so a device that sends all the time can put it off again and again. Someone holding the phone can then read up to 100 characters, if the lock screen is set to show all content; otherwise the public version without text is shown. Path confirmed; whether it happens on a phone is suspected. | `setTimeoutAfter` (some minutes) on a notification that shows text: the system applies it without the app. For (b), do not put off a check that is already planned. |(b) **fixed**, not seen on a phone; (a) accepted: it needs a lock screen that the user set to show everything |
| SR6-07 | info | `android/app`: `SendActivities.kt` (`SendTextActivity`), `NodeRunner.kt:339` | **Another app can send its own text to devices set to *by hand*.** The share target is exported, and what comes through it counts as sent by the user. Scenario: an app in the foreground starts it with a text; the text goes to those devices with only a toast. It is the app's own text, never what is on the clipboard, and pictures that only we can read are asked about (SR5-01). Confirmed by code path. | None in the code: a share cannot be told from it, and ADR 0011 accepts the same for automatic sending. One sentence in 05 §5.7 or 09 §9.3 item 14. |**documented** in 05 §5.7 |

Order: SR6-01 first and on its own; then SR6-02 with SR6-04 and SR6-05 (daemon and notifier); SR6-03; SR6-06; the sentence for
SR6-07.

## Checked and found right

**Sending**
- Offers, repeated offers, the offline queue and answers to pulls all take the item from one place (`Peer::latest`) and
  pass `may_send` with the mode, direction and password grants of that moment. I went through the changes between all
  three modes, connected and offline, with a copy before, between and after.
- *By hand → automatic*: copies from before the change stay back; what was sent by hand and still waits goes. *Never →*
  anything: nothing from before goes, also not what was sent by hand, and a pull of it is refused. An item that waits for a
  retry is chosen again when its time comes, so a change meanwhile counts.
- A payload that is already being sent when the mode changes to *never* is finished. The device had been allowed
  to have it, and 05 §5.7 speaks of offers and pulls; accepted.
- Pictures follow the same rules. Passwords need the grants of both sides in every mode and are never queued.
- "By hand" is given only to: "Send clipboard" in the window, the tray and the app, its tile and notification, sharing and
  the text menu, and `--by-hand` of the command line. Opening the app and automatic sending are marked as automatic, and the
  clipboard is not even read then if no device is set to automatic.
- A stored mode that is not understood means *never*, and so does one that the window does not know.

**Receiving with "ask"**
- All checks before the write (origin, rate, size, format, grants) apply as for automatic. What counts for a pull is the
  mode when it ends. A change from *ask* to *automatic* writes nothing that waits.
- "Copy" and "Discard" name one ID everywhere; the engine looks it up again, so a double tap, an old notification and
  an old `PendingIntent` do nothing, apart from SR6-01. Taking gives the item a new time and does not send it back.
- A waiting item goes when its device is removed or set to *never*, pictures when they are turned off, and passwords when that grant is
  turned off, their time is over (also checked at "Copy") or the core stops. Nothing of it is written to disk; after a
  restart it is gone. When the daemon ends properly it takes its notifications away.
- **Memory:** one item per device, at most 1 MiB of text or 20 MiB of picture; the lists share the bytes.

**Passwords**
- Neither text nor length is in notifications, cards or D-Bus, and the calls for text and picture refuse them. In the FFI the text is
  left out. On the clipboard they carry the sensitive mark, and the time until they are cleared starts again. Only the development
  command line prints the length.
- `Debug` of all types that hold content leaves it out, also in the generated Kotlin. No log call with content was found.

**What is shown**
- Control, bidi and zero-width characters are removed; the window uses no markup. Long texts are cut and marked (apart from
  SR6-02). "Open link" appears only if the whole text is one http(s) address without hidden characters, and needs a tap.
- Pictures are decoded only after "Show picture", not over 50 megapixels.
- **Entities:** `inert` runs after hidden characters are gone and after the text was cut, so neither can put an entity together
  later. Every `&` that starts a named or numeric entity with `;` becomes `+`, and `<` and `>` are replaced, so nothing is
  left to decode a second or third time. Titles, which are plain text, lose every `&`.
- The text is marked as transient except on GNOME and KDE; if the desktop is not known, it is marked too.

**The phone**
- The window for "Copy" and the service for "Discard" are not exported, and the intents are explicit, immutable and different for
  each item. "Copy" needs an unlocked phone: from Android 12 by the flag, before that because it starts a window. "Discard" works
  on a locked phone and loses at most that item. "Discard" does not turn "Sync" on.
- Text is left out of the notification while the phone is locked or its screen is off, and the window is kept out of the recent
  apps from Android 13.

**D-Bus:** every new call checks the caller's user. The signal carries neither content nor ID.

## Not checked

- Nothing was run: no tests, phone, emulator or desktop. SR6-01, 02, 03 and 04 should each get the test named above, or one
  for the scenario, which fails today.
- How notification servers treat "closed", transient notifications and addresses in the text, and how Android 11 handles the
  "Copy" button on a locked phone.
- Android's limit for updates of notifications, and what the systems of different makers do after a process was killed.
- Whether `gdk-pixbuf` stops before it unpacks a picture that is too large, for every format.
- Notifications that Android passes on to a watch or to apps with access to notifications.
