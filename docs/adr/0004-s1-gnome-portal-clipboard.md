# 0004. S1: GNOME clipboard through the RemoteDesktop + Clipboard portal

- Status: accepted
- Date: 2026-12-10
- Related: M0.3, R1; M2.4, M2.4b, M9

## Context

GNOME's Mutter has no data-control protocol, so a background daemon needs either the
`org.freedesktop.portal.Clipboard` portal (inside a RemoteDesktop session) or a GNOME Shell
extension. The portal was chosen first. R1 asks whether, on GNOME 48.7 (Debian 13) and 51.x
(Arch): `persist_mode=2` really gives consent once and survives reboot; `SelectionOwnerChanged`
fires for Wayland-native and XWayland sources; and whether a RemoteDesktop session shows a
device prompt or a persistent top-bar indicator. Pass criterion: consent once, survives reboot,
events for both app types. **Agreed fallback (2026-12-10):** if S1 fails through repeated consent,
a persistent non-cosmetic indicator, or missed events, the Shell extension (M9) becomes M2.4b in
the MVP. A cosmetic indicator is documented and the portal stays.

This ADR holds what could be measured in the dev container (no VM, no human). The VM runs that
decide the fallback are listed under "Pending verification".

## Options considered

| Option | Pros | Cons |
|---|---|---|
| Portal: RemoteDesktop session + Clipboard (this spike) | Sanctioned API, no code inside the shell, same on 48 and 51, works for XWayland and native apps | Consent is a "Remote Interaction" grant (see Evidence), session lifecycle and restore token to manage, indicator unknown |
| GNOME Shell extension (M9) | In-process `Meta.Selection` events, no consent dialog | Per-release maintenance (`shell-version`), e.g.o review of clipboard access or out-of-store install, runs inside the shell |
| Both, portal first (chosen) | Extension only if S1 fails | Two code paths if S1 fails |

## Evidence

### Setup

Dev container, Debian 13: `gnome-shell` 48.7 (`--headless --wayland`, virtual monitor 1280x720,
no GPU) on a private `dbus-run-session` plus a second private bus as "system bus" (the shell
aborts without one; no logind needed), `xdg-desktop-portal` 1.20.3, `xdg-desktop-portal-gnome`
48.0, ashpd 0.14.3 (RemoteDesktop interface v2, Clipboard v1). `gnome-remote-desktop` is **not**
installed and is **not needed**: Mutter itself provides `org.gnome.Mutter.RemoteDesktop`, which
xdp-gnome uses. The consent dialog was driven through AT-SPI (`at-spi2-core` unpacked into
scratch; nothing installed). Single run
series on 2026-12-10; timings are from an unloaded container and are indicative only.

Not possible here: screenshot or inspection of the top-bar indicator (`org.gnome.Shell.Screenshot`,
`Introspect`, `Eval` are access-denied; no GPU/PipeWire consumer), real logout/login/reboot,
screen lock (`org.gnome.ScreenSaver.Lock` needs the `ScreenShield` service of a full session), GNOME 51.
The Arch GNOME 51 container run was not attempted (a full GNOME install is large; the VM run covers it).

### What the portal accepts and asks

- The portal exposes `RemoteDesktop` and `Clipboard` in this setup. Order that worked:
  `CreateSession`, `SelectDevices`, `RequestClipboard`, `Start`. `RequestClipboard` must come
  before `Start`.
- `SelectDevices` accepts **zero device types** (types omitted) and **keyboard only**; neither
  is rejected, and `AvailableDeviceTypes` = 7.
- `Start` shows one dialog, "Remote Desktop", with: switch **Allow Remote Interaction**
  (off by default), switch **Allow Clipboard Access** (on), check box **Remember This Selection**
  (on by default; shown because `persist_mode=2` was requested), buttons Cancel and **Share**.
  **Share stays insensitive until "Allow Remote Interaction" is on**, whatever was requested
  (identical dialog for zero devices and keyboard only). There is no clipboard-only grant:
  the user must allow remote interaction (input injection), which is a heavier consent than
  the feature needs.
- What is granted depends on the request: with zero devices `Start` returned `devices=7`
  (keyboard + pointer + touch, i.e. everything); with keyboard only, `devices=1`. **Request
  keyboard only** (least privilege). Nothing forces the app to inject input afterwards.
- `Start` took 5.3 to 6.5 s in the runs where a script clicked the dialog, 2 to 10 ms without it.

### Persistence

- Restore token: 36 bytes, returned by every `Start` (`new_token=true` each time). Reusing it:
  `Start` returned within 2-10 ms with **no dialog** (dialog count 0 via AT-SPI), in a second
  process within the same shell and in a **freshly started gnome-shell** with the same `$HOME`
  (permission store under `$HOME/.local/share/flatpak/db`). So the grant lives in the
  per-user permission store, not in the shell.
- Tokens were **not single-use** in practice: an already-consumed token still restored the grant
  (spec says single-use; we store the newest anyway). A token issued for keyboard-only also
  restored when the next request asked for zero devices (returned `devices=1`).
- Unsandboxed apps have an empty app ID, so the grant is shared by all host processes that
  present the token.
- Not tested: real logout/login, reboot, GDM; "Remember This Selection" unticked (expected: no
  token, consent every launch); a revoked permission.

### Events (SelectionOwnerChanged)

- Fired for a **Wayland-native** source (GTK4 `Gdk.Clipboard.set`: MIMEs `text/plain`,
  `text/plain;charset=utf-8`) and an **XWayland** source (`xclip`: MIMEs
  `text/plain;charset=utf-8`, `UTF8_STRING`, `TARGETS`; Mutter translates X targets). Every copy
  made while the session was running produced an event: 2 of 2 xclip copies and 1 of 1 GTK copy
  in the final scenario run, plus the earlier runs (no event was missed in about 10 copies).
  This is a headless shell with synthetic input, so it does not replace the VM run with real apps.
- `session_is_owner=true` and the offered MIME list (including the marker MIME) come back for our
  own `SetSelection`, so own-echo detection works with either.
- When the owning client goes away, there are **two** events in the same millisecond: an empty one
  (no keys), then one with `session_is_owner=false` and MIME `text/plain;charset=utf-8` whose
  `SelectionRead` returns the **previous content again** (same hash) or `EAGAIN`. Receivers must
  drop events whose hash equals the last applied or last seen item (as the engine does) and treat a
  read error as non-fatal.
- `wl-copy` cannot take the selection on GNOME (needs a focused surface; bare wl-clipboard hangs
  or fails with "This seat has no keyboard"). Test sources must be real windows or XWayland.

### Latency

`SelectionRead`: fd returned in 0-4 ms, 11-19 bytes read in 0-7 ms total. `SetSelection` returned in
0-1 ms; Mutter requested the data **immediately** (`SelectionTransfer` 1-3 ms later, before any
app pasted, apparently for the XWayland bridge) and `SelectionWrite` completed in 0-3 ms.
The writer must serve a transfer request at any time after `SetSelection`.

### ashpd 0.14.3 interop problem

`Clipboard::receive_selection_owner_changed` delivered no item although the signal was sent. The
raw message has the dict value `mime_types` with signature `(as)` (a one-field struct), where
ashpd declares `as`; deserialisation fails and `filter_map` drops the signal silently. The spike
parses the raw message and accepts both shapes. Product code (M2.4) must do the same, or we
patch/upstream ashpd; and it needs a test that fails loudly if the typed stream yields nothing.
ashpd's `remote_desktop` feature also needs `screencast` enabled to compile (0.14.3).

### Not determined

- The top-bar indicator: whether Mutter's remote-access handle for a RemoteDesktop session without
  ScreenCast shows a persistent icon, and if so whether it is cosmetic. Unknown until the VM
  screenshot.
- Consent surviving a real logout/login and reboot; behaviour across screen lock; GNOME 51.

## Decision

**Provisional go for the portal as the GNOME backend; the agreed fallback is NOT triggered by the
evidence so far. The overall verdict is "undecided, pending VM runs".**

Reasoning: nothing measured meets a fallback trigger. There was no repeated consent (restore
without a dialog, also across a new shell), no missed event, and the indicator is unobserved.
But the pass criterion ("survives reboot", both app types with real apps) and the indicator
question are exactly what this environment cannot show, so S1 stays open.

Implementation notes that follow either way (M2.4):

1. Request **keyboard only** with `persist_mode=2`; parse `SelectionOwnerChanged` from the raw
   message; store the newest token in `SecretStore` after every `Start`.
2. Never inject input. Tell the user in our own UI beforehand that GNOME words the permission as
   "Allow Remote Interaction" and why it appears.
3. Serve `SelectionTransfer` immediately; ignore stale/duplicate events by hash.

**Open for the user (not a fallback trigger under the agreed criteria):** the dialog forces the
grant of remote interaction (keyboard injection) for a clipboard feature. R1's wording
only names repeated consent, indicator and missed events. If this consent wording is unacceptable
for a clipboard sync app, that is a separate decision (it would favour the extension).

## Fallback

As agreed: if the VM runs show **repeated consent** (dialog again after
restart/logout/reboot with the stored token), a **persistent indicator that is not merely cosmetic**
(for example one that cannot be dismissed and implies screen sharing), or **missed events**
for either app type, then the GNOME Shell extension moves into the MVP as **M2.4b**,
shipped in the package and outside e.g.o. A purely cosmetic indicator is documented
and the portal stays.

What decides it (all from the VM procedure below): rows R-3 to R-6 (consent after restart,
logout/login, reboot), R-9 (indicator), R-7/R-8 (events for both app types), R-10 (lock).

## Consequences

- M2.4 builds on this design; it should reuse the spike's raw owner parsing, marker MIME and
  immediate transfer handling, and add a re-consent notification.
- R1 stays open until the table below is filled in; then update this ADR and set the
  status to accepted (or supersede it with the M2.4b decision).
- Backend tests for M2.4 need a native Wayland source and an XWayland source; `wl-copy` is not usable on GNOME.
- The headless GNOME Shell with AT-SPI (spike scripts) is a usable base for a future CI/dev-container
  integration test of the portal backend, but only for the consent-restore path, not the indicator.

## Pending verification

Run on both VMs with an **unmodified default install** (GDM, default extensions, a normal user,
a real login, Wayland session):

- **Debian 13 (trixie), GNOME Shell 48.7**, xdg-desktop-portal 1.20.3, xdp-gnome 48.0.
- **Arch, GNOME 51.x** (record `gnome-shell --version`, `pacman -Q xdg-desktop-portal xdg-desktop-portal-gnome`).

Build the spike program once (or copy the binary).
Use a terminal in the session; keep the token file between runs (default `./restore-token`,
copy the working directory path into the table). Copy only dummy text. Record the binary's output
timestamps, not the content.

| ID | Step | How |
|---|---|---|
| R-1 | Environment | Record the package versions above and `echo $XDG_SESSION_TYPE` (must be `wayland`) |
| R-2 | First run | `nibble-spike-s1 --devices keyboard --duration 120`. Photograph/screenshot the dialog. Turn on "Allow Remote Interaction", leave "Remember" on, press Share. Record: dialog text, Start duration, `devices=`, `clipboard_enabled` |
| R-2b | Zero devices | Fresh state (`rm restore-token`, and revoke via Settings > Apps/Privacy if present or `flatpak permission-reset ""`): repeat with `--devices none`; record `devices=` |
| R-3 | App restart | Run again: expect Start in under 100 ms and no dialog |
| R-4 | Same session, wait | Leave it running 30 min with periodic copies; record events |
| R-5 | Logout/login | Log out, log in, run again: dialog? |
| R-6 | Reboot | Reboot, log in, run again: dialog? Repeat a second reboot to see token rotation effects |
| R-7 | Wayland-native sources | With the spike running: copy text in GNOME Text Editor, Files (name), Firefox, GNOME Terminal (Wayland-native), Epiphany; note each event's MIME list, `session_is_owner`, and read bytes |
| R-8 | XWayland sources | `xclip`/`xsel`, an Electron or Java app forced to X11 (e.g. `--ozone-platform=x11`), `GDK_BACKEND=x11 gnome-text-editor`; same notes. Count copies versus events: any copy without an event is a miss |
| R-8b | Writing | `--write-after 5`: after SetSelection paste in a native and an X11 app; record transfer latency and whether the paste works; also read what happens when the paste happens a minute later |
| R-9 | Top-bar indicator | While the spike runs (session started): screenshot the top bar and open the quick settings menu. Record: icon present? colour? tooltip/menu text? can the user dismiss it? present only during Start or the whole session? present for `--devices keyboard` vs `none`? Then stop the program and screenshot again |
| R-10 | Screen lock | Spike running, `loginctl lock-session` (or Super+L), copy something via a second device/`xclip` over ssh if possible, unlock; record events during lock and after unlock; does the session survive? |
| R-11 | Suspend/resume | Suspend 1 min, resume: session closed? events resume? |
| R-12 | "Remember" off | Fresh state, untick "Remember This Selection", Share; re-run: dialog again? token returned? |
| R-13 | Revocation | Revoke in Settings (or `flatpak permission-reset ""`): next run asks again; does the old token fail cleanly? |
| R-14 | Another host process | Different binary/user process with the same token file: accepted (expected per empty app ID)? Note for the security review |

Results (fill in; one column per VM; use pass/fail plus a short note, attach screenshots to the PR or `docs/`):

| ID | Debian 13 / GNOME 48.7 | Arch / GNOME 51.x |
|---|---|---|
| R-1 | | |
| R-2 | | |
| R-2b | | |
| R-3 | | |
| R-4 | | |
| R-5 | | |
| R-6 | | |
| R-7 | | |
| R-8 | | |
| R-8b | | |
| R-9 | | |
| R-10 | | |
| R-11 | | |
| R-12 | | |
| R-13 | | |
| R-14 | | |

Decision rule after the runs: any of R-3/R-5/R-6 showing a dialog with a valid stored token,
R-7/R-8 showing a copy without an event, or R-9 showing a persistent indicator that is not
cosmetic on **either** VM, triggers M2.4b. All pass, indicator absent or cosmetic: accept the
portal and set this ADR to accepted.
