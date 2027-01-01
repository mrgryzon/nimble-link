# SR3: security review of the desktop and Android code

| | |
|---|---|
| Checkpoint | SR3, task M5.1 |
| Date | 2026-12-31 |
| Reviewed | What M2–M4 added: `android/`, `crates/nibble-{ffi,daemon,platform-linux,clipboard,gtk}`, the Avahi and external backends of `nibble-discovery`, `packaging/`, and the changes in `nibble-{core,sync,transport}` since SR2 |
| Fixes | None in the review itself. Fixed since: all ten findings (SR3-10 was added after the review) |
| Reviewer | AI agent that did not write the code; not an external review |
| Verdict | **Pass, with one finding to fix before 0.1.0 (SR3-01).** No critical or high findings. Nothing found lets a device that is not paired, or one that was removed, get clipboard content. SR3-01 can send a password as normal text to the paired devices; the rest are gaps after a switch was turned off, received passwords that stay too long, and one local denial of service. All are fixed now; the findings below describe the code as reviewed. |

## Scope and method

The eight areas of the task: Android app, UniFFI, daemon and Linux services, clipboard backends,
core changes since SR2, window, logging, new dependencies. The production source of each was read,
with the spec sections and ADR entries it cites; claims in comments were checked against the code.

Adversaries: a device on the LAN; a paired device that misbehaves; a formerly paired device; another
app on the phone; someone holding the locked phone. Another program of the same PC user is outside
the threat model (it can read the daemon's files); it is mentioned only where it causes a fault that
an ordinary program could cause too.

Findings marked "test" were reproduced with small throwaway tests that assert the safe behaviour and
fail today. They are not committed; each fix should add its own.

Severity as in SR1 and SR2 (**low** includes hardening and a narrow race; **info** is a note).

## Findings

| ID | Severity | Location | Finding | Recommendation | Status |
|---|---|---|---|---|---|
| SR3-01 | medium | `crates/nibble-daemon/src/glue.rs:659`, `:712`, `:865`; `crates/nibble-clipboard/src/wayland/mod.rs:419`, `x11/mod.rs:370`, `portal/mod.rs:472` | **A password can be sent as normal text.** Whether a copy is sensitive is decided from the event, but `read_text` reads whatever the clipboard holds *now* and does not say what that was. Scenario: the user copies text and then a password before the daemon has handled the first event. The password is read, submitted as `Normal`, sent to every device with "Send" on, kept for offline ones, and never cleared there, although both password switches are off. The gap is normally milliseconds; it grows to seconds while the daemon waits for a slow program (a read may take 10 s, 20 s on X11). "Send clipboard now" has the same gap. Confirmed by test: with the fake backend the glue submits the password as `Normal`; on headless sway `read_text` returns the password after a non-sensitive event. X11 and portal: by code path. | `read_text` returns the MIME facts (`sensitive`, `own_marker`) of the offer it really read, and the glue decides again from those before it submits. Wayland and X11 have the list at hand; the portal should compare its list before and after the read and drop the result if it changed. | fixed: `read_text` returns the facts of the offer it read (X11 and portal: `Changed` if that is unclear) and the glue decides from them. Tests: `password_copied_right_after_text_is_not_sent` and `send_now_does_not_send_a_password_that_replaced_the_text` (glue), `read_reports_its_offer` (Wayland), `change_during_the_read_is_reported` (X11, portal) |
| SR3-02 | low | `crates/nibble-sync/src/engine.rs:972` | **A large item can still be fetched after "Send" or "Send passwords" was turned off.** `on_request` checks that the item was offered on this session and is at most 10 minutes old, but not the grants; `clip_text()` stays true while "Receive" is on. Scenario: a text over 16 KiB is offered (offer without content), the user turns "Send" off, and the paired device asks for it now: it gets it, up to 3 times. A normal peer fetches at once, so this needs a modified or slow one. Not in an ADR. Confirmed by test, with the capability update applied. | Use the test of `try_offer` (send, and for sensitive items both opt-ins) in `on_request`; answer `NOT_AVAILABLE`. | fixed: offers and pulls share one test (`may_send`). Tests: `no_pull_after_send_was_turned_off`, `no_pull_after_send_passwords_was_turned_off` |
| SR3-03 | low | `crates/nibble-daemon/src/daemon.rs:420`, `crates/nibble-sync/src/engine.rs` | **"Sync" off on the PC does not stop the last copy.** `Paused` and `SyncSensitive` reach only the glue; the core does not know them. Scenario: copy a text while the phone is away, turn "Sync" off, the phone connects within 10 minutes: it is offered the text (inline up to 16 KiB). The D-Bus document says only "capture and apply are paused", but the window calls the switch "Sync". On Android the switch stops the node. Confirmed by code path. | When `Paused` turns on or `SyncSensitive` turns off, tell the core to forget its latest own item (one new call). This also closes the pull of SR3-02 for these two switches. | fixed: the glue tells the core to forget its latest own item (`Core::forget_own`). Tests: `forgotten_own_item_stays_here`, `forgetting_only_sensitive_keeps_a_normal_item` (engine), `switching_sync_off_forgets_the_own_item` (glue), `forgotten_item_is_not_offered_after_a_reconnect` (core) |
| SR3-04 | low | `crates/nibble-sync/src/engine.rs:1019` | **A received password stays on the phone's clipboard when something is sent in the next 30 s.** The clear is emitted only if the received item is still `current`, and an own item takes that place. On Android sharing a text or using the text-selection entry makes an own item without touching the clipboard, so the password is never cleared. ADR 0011 lists other cases in which a clip outlives its time, not this one. Confirmed by test. | With `watches_clipboard = false` always emit the clear: the Android writer checks its marker, and the daemon's glue compares owner and content. | fixed: without a clipboard watch the clear is always asked for. Test: `ttl_clear_after_an_own_item_depends_on_the_clipboard_watch` |
| SR3-05 | low | `crates/nibble-clipboard/src/portal/mod.rs:525` | **On GNOME a received password is never cleared.** `clear` returns `Unsupported`, the glue logs that and stops. The password stays until the next copy, though 05 §5.8 asks for a clear after the TTL. ADR 0011 #14 records the return value, not this consequence, and the UI does not mention it; I do not agree with leaving it. Confirmed by code path. | While our source still owns the selection, replace it with an empty one (try an empty MIME list, else an empty text). If GNOME refuses both, say so next to "Receive passwords". Needs a test on GNOME. | fixed: `clear` replaces our item with an empty text (ADR 0011 #14). Test: `portal_clear_removes_our_text_in_headless_gnome` |
| SR3-06 | low | `crates/nibble-clipboard/src/wayland/proto.rs:246`, `crates/nibble-daemon/src/glue.rs:712` | **A burst of clipboard changes can stop sync for good (Wayland).** The event thread waits for room in the 64-entry channel; the glue waits for a read that this same thread must start. With more than 64 changes waiting, both wait forever: no copy is sent or received, and SIGTERM ends only in systemd's kill after 10 s. Any program that may set the clipboard can cause it, also by accident (setting it on every step of a selection). Confirmed by test on headless sway at the backend: with 120 and 200 quick changes the read hung in some runs and answered in others. The hang of the whole glue follows from the code. | Keep only the newest pending selection event in the event thread instead of waiting (as the X11 targets worker does). A timeout around reads and writes in the glue would cover every backend. | fixed: the event thread never waits and keeps the newest selection; the glue drops a backend that does not answer. Tests: `burst_without_draining` (Wayland), `full_event_channel_does_not_block_the_signals` (portal), `a_backend_that_never_answers_is_lost` (glue) |
| SR3-07 | info | `crates/nibble-sync/src/engine.rs:870`, `:910` | A fetch that is running when "Receive" or "Receive passwords" is turned off is still written to the clipboard. Lasts as long as one transfer (at most 1 MiB). Likewise, a payload already being sent when "Send" is turned off is finished. Receiving confirmed by test, sending by code path. | Check the grants again in `complete` (`REJECTED_POLICY`). Leave the running send. | fixed: the grants are checked again when the pull ends; the running send is left as is. Test: `pull_result_checks_the_grants_again` |
| SR3-08 | info | `android/app/src/main/kotlin/io/github/mrgryzon/nibble/Nsd.kt:394`, `:491` | A device on the LAN can put text into the app's log: `isTagName` checks the first 16 characters of a service name, and the whole name (up to 63 bytes, line breaks included if NSD passes them on) is logged. No secret is involved. Code path confirmed; line breaks only suspected. | Log only the first 16 characters. | fixed: only the first 16 characters of a service name are logged (`tag` in `NsdRules.kt`). No test (log output); build and lint only |
| SR3-09 | info | `crates/nibble-platform-linux/src/notify.rs:40` | Notifications remove control characters from a device's name but not bidi and invisible ones, which the window and the app do remove and `dbus-api.md` asks of clients. A paired device can make the text of a notification read misleadingly. | Use the character set of `nibble-gtk`'s `text::hidden`. | fixed: `clean_name` removes the set of `text::hidden`. Test: `render_drops_bidi_and_invisible_characters` |
| SR3-10 | medium | `crates/nibble-clipboard/src/portal/mod.rs` (`on_owner_changed`) | **On GNOME a password can come back as normal text.** Found while fixing SR3-05, not in the review. Mutter keeps a copy of every text. When the owner clears the clipboard or exits, it offers the copy with one text type and without the password hint. Scenario: a password manager exits after the user copied a password; the daemon skipped the password, but now sees a new, normal copy and sends it. Confirmed by test on headless GNOME 48.7. | Treat an offer of exactly that one type as sensitive unless the text before it had no hint. | fixed: as recommended, in the event and in the read (ADR 0011 #41); `shutdown` also empties a password of ours. Tests: `mutters_copy_of_a_password_is_sensitive` and `shutdown_empties_a_password_of_ours` (portal), `portal_password_copy_stays_sensitive_in_headless_gnome` |

## Can a peer get content it should not get?

Followed from the copy to the wire:

- **Offers** pass `try_offer` every time (direct, waiting for the rate limit, after a reconnect): grant,
  session capability, both opt-ins for a sensitive item. Sensitive items are never kept for offline peers.
- **After "Send" off:** no new offer. A pull of an item offered before is refused too (SR3-02, fixed).
- **After a reconnect:** a session starts with an empty list of offered items, so nothing can be
  pulled without a new, checked offer.
- **After removal:** the pin goes first, then the table entry, the engine's peer with its session, and
  the connection. The manager drops queued messages, and an inbound connection is authorized again at
  handoff (SR2-03). A failed write of the peer list is retried and reported. No path back was found.
- **Pairing again** with a known key keeps the switches, as 02 §2.4 says; after a removal they start at
  the defaults (passwords off).
- **Partial grant changes** are applied in the actor, one after the other. The window sends all four
  values, but only one call at a time. `late_caps` keeps the newest update and applies it within 1 s.

## Checked and found right

- **Android keys:** AES-256-GCM in the Keystore, random IV, version and name as AAD, atomic writes. No new
  key is made while secret files exist, so a lost key is an error. Backup and device transfer are off.
- **Android components:** only the launcher and `SendTextActivity` are open to other apps; the tile needs the
  system's permission. `PendingIntent`s are explicit and immutable. `SendTextActivity` takes text from the
  intent only. That any app can push text to the PCs this way is accepted in ADR 0011 (a toast shows it); I
  agree. `FLAG_SECURE` covers all pairing screens, and only a scan or the button starts pairing.
- **Android network:** the socket is bound to one Wi-Fi address and fails closed (SR1-23 is met); without
  Wi-Fi there is no listener. NSD results are capped and pass the tag match and the local-scope filter. That
  32 false names can crowd out a real one is accepted in ADR 0011; I agree, cached addresses remain.
- **UniFFI:** IDs and addresses are parsed strictly, callbacks that throw fail closed, and `toString()` of
  clips and pairing updates is redacted, also in the generated Kotlin.
- **D-Bus:** every method and property checks the caller's UID from the bus; unique names are not reused, so the
  cache is safe. The link goes to its caller only. That any program of the same user can open a pairing window
  and get the link is stated plainly in `dbus-api.md` and ADR 0011 #54; I agree.
- **Secrets on Linux:** never a silent switch to a new identity; a file is deleted after the migration only when
  the copy reads back equal. Files are 0600 in a 0700 directory. The portal token is in the secret store and
  never logged; no input method of the portal is called.
- **Clipboard backends:** at most the cap plus one byte is read, with idle and total timeouts, also for INCR. A
  password hint is recognised without reading content. Our own writes are recognised by marker and hash.
- **Avahi:** at most 256 entries, objects matched by path, same tag and scope filter as `mdns-sd`.
- **Window:** all texts from outside are cleaned and shown without markup; no links are opened. The copied
  pairing link carries the password hint and is removed from the clipboard afterwards. It trusts the owner of
  the daemon's bus name, which is the same user.
- **Password switches:** the window turns them on without a question (ADR 0011). I agree: a password
  goes out only with the switches on both devices and, on the PC, a third one in the settings.
- **Logging:** all log calls of the crates and the app were listed. They carry IDs, sizes, codes, addresses and
  error texts; no content, link, key or token. At trace level zbus prints only the type of a message body
  and quinn only frame lengths; rustls prints public handshake messages.
- **Dependencies:** `cargo deny check` passes (advisories, bans, licenses, sources). All workspace crates that
  declare it forbid `unsafe`. `ksni` brings a second zbus (known, ADR 0011). The enabled
  features gave no hint of surprising network code; the Android app adds CameraX and zxing core for the scanner.

## Found while fixing

- SR3-10 (table above).
- A newer received item that is dropped (paused) or cannot be written took the place of the password's
  TTL clear, so the password stayed. The daemon's glue and the Android writer now clear it. Tests:
  `a_password_goes_when_a_newer_item_is_not_written`, `aPasswordIsDueWhenANewerItemIsTooLarge`.
- The app read the description and then the text of a clip in two calls, so SR3-01 existed there for a
  moment. It now decides again from the description of the clip it read. No test: the gap cannot be forced.

## Not checked

- Nothing ran on a phone or an emulator; the Android part is code reading only.
- SR3-01 on X11 and GNOME, and SR3-05 on GNOME, were not reproduced.
- The hardened unit under a real `systemd --user`, real keyrings (KWallet, KeePassXC), a tray host and
  D-Bus activation (open since M2).
- The Gradle libraries have no advisory check (`cargo deny` does not cover them). Dependencies were judged
  by features, purpose and log calls, not read.
- No fuzzing: no parser changed in this task (M5.2).
