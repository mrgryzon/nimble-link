# 0003. S4: Linux clipboard backends (ext/wlr data-control, X11) and the ClipboardBackend abstraction

- Status: accepted
- Date: 2026-12-10
- Related: M0.6 (spike S4), R4, M2.1, M2.2, M2.3

## Context

Risk R4: KWin is wlr-only on 6.3 (Debian 13), has both on 6.4 and ext-only from 6.5 (Arch has
6.8); niri has both. The spike measured 6.3.6 and 6.8.4 only. Background clipboard access on
Wayland needs one of them, and X11 needs XFixes. The spike checks that one small backend per
protocol can read, write and watch, that our own writes can be told apart from foreign ones (echo),
and what happens to the selection when our process exits, so that M2.1's `ClipboardBackend` trait
and its detection order are right before M2.2/M2.3 build on it. Pass criterion: read +
write + change events on ext, wlr and X11, with niri covering both Wayland protocols.

## Options considered

| Option | Pros | Cons |
|---|---|---|
| Own backend on `wayland-client` + `wayland-protocols` + `wayland-protocols-wlr`, generic over ext/wlr (**spiked**) | Watch with change events, marker MIME, full control of source lifetime; ext and wlr need one code path (a macro plus two enum wrappers in the spike) | We maintain it; XWayland and exit handling are ours to design |
| `wl-clipboard-rs` / `arboard` | Less code | No watch API; the daemon needs a watcher anyway |
| `wl-paste --watch` subprocesses | Trivial | Extra process, no source control, wl-clipboard 2.2.1 lacks ext (Debian) |
| `x11rb` XFixes (**spiked**) | Pure Rust, no polling | INCR and `SAVE_TARGETS` are ours (M2.3) |

## Evidence

Measured with the spike's `s4` CLI and reproduction scripts. Clipboard content is never printed, only MIME lists, lengths and a 64-bit FNV-1a hash.
"Other application" = `wl-copy`/`wl-paste` and `xclip`. Compositors ran headless, in the dev container
(Debian 13) and in a throwaway `archlinux` container (`run-arch.sh`, packages from 2026-12-10).

| Cell | Version | ext | wlr | Notes |
|---|---|---|---|---|
| sway headless (`WLR_BACKENDS=headless`) | 1.10.1 (Debian 13) | not advertised | v2 | |
| sway headless | 1.12 (Arch) | v1 | v2 | |
| `kwin_wayland --virtual` | 6.3.6 (Debian 13) | not advertised | v2 | no Plasma shell, no Klipper |
| `kwin_wayland --virtual` | 6.8.4 (Arch) | v1 | **not advertised** | ext only, needs wl-clipboard 2.3.0 as the other app |
| niri nested (winit on Xvfb, software GL) | 26.04 (Debian 13 build and Arch) | v1 | v2 | niri has no headless backend |
| Xvfb (XFixes 5.0) | 21.1.16 (Debian 13), 21.1.26 (Arch) | n/a | n/a | |

Results per protocol cell (every Wayland cell: read, events, write, own echo, source cancel, 1 MiB
both ways, sensitive hint, PRIMARY all `ok`; the table shows the cells that differ or are of interest):

| Cell | Protocol | read | change events | write | own echo via marker MIME | after writer exits | PRIMARY |
|---|---|---|---|---|---|---|---|
| sway 1.10.1 | wlr | ok | ok | ok | ok | cleared | ok |
| sway 1.12 | ext | ok | ok | ok | ok | cleared | ok |
| sway 1.12 | wlr | ok | ok | ok | ok | cleared | ok |
| kwin 6.3.6 | wlr | ok | ok | ok | ok | cleared | ok |
| kwin 6.8.4 | ext | ok | ok | ok | ok | cleared | ok |
| niri 26.04 | ext | ok | ok | ok | ok | cleared | ok |
| niri 26.04 | wlr | ok | ok | ok | ok | cleared | ok |
| Xvfb | X11 | ok | ok | ok | ok (TARGETS + owner window) | cleared | ok |

XWayland propagation (the `xwayland[nowin|win]` group; `win` = a mapped, focused X window exists):

| Cell | X to Wayland (event + read) | Wayland to X (read, XFixes event) | Marker MIME across the bridge (X writer to Wayland reader) |
|---|---|---|---|
| kwin 6.3.6 | ok, with or without X window | **only with an X window** (fails without) | preserved |
| kwin 6.8.4 | same as 6.3.6 | same as 6.3.6 | preserved |
| sway 1.10.1 / 1.12 | not testable: wlroots logs "no seat assigned to xwayland" for a headless sway without input devices (tried a virtual keyboard and seat config) | not testable | not testable |
| niri 26.04 + xwayland-satellite 0.8.3 (Arch only) | not shown (no keyboard focus in a nested headless niri) | not shown | not shown |

Other measurements:

- Latency: event to finished read of a small text 0 to 1 ms; read of 1 MiB about 1.2 to 2.5 ms; X11 read about 2 ms. Not a concern.
- Marker MIME `application/x-nibble-origin` and the hint `x-kde-passwordManagerHint` (written with `s4 write --sensitive`) are visible in the MIME list to other clients on every Wayland compositor and in X11 TARGETS.
- A data-control client receives an event for its **own** `set_selection` too. It carries a new offer object that cannot be linked to the source object. Without the marker the only hint is event order (the first event after our `set_selection`), which is fragile. With the marker it is exact, and foreign sources never carry it.
- When another app replaces our selection, our source gets `cancelled` on every compositor.
- On creating the data device, the compositor immediately sends the current selection and PRIMARY as events. These are initial state, not changes.
- Exit: the selection is **empty** after the writer process exits (also after a `wl-copy` is killed) on all compositors and on X11. No compositor or X server keeps the data. Headless runs have no clipboard manager (Klipper, DMS history, `SAVE_TARGETS` handler), so this is the floor.
- PRIMARY works on ext and wlr (wlr needs manager version 2) and does not disturb CLIPBOARD. Not synced.
- Serving a send request with a blocking `write` into the pipe works for 1 MiB when the other side reads, but blocks the event loop. The real backend must serve `send` on a separate thread or non-blockingly.
- X11 INCR was not needed for a 300000-byte read from `xclip` on Xvfb (the server allows large requests); INCR in either direction is unmeasured (M2.3).
- niri runs as a nested winit window on Xvfb with `LIBGL_ALWAYS_SOFTWARE=1` (logs a harmless `EGL_EXT_device_drm` error). On Arch it needs `libx11 libxcursor libxi libxrandr libxkbcommon-x11`. Arch ships kwin, sway and niri with `cap_sys_nice` file capabilities, which an unprivileged container cannot exec; `run-arch.sh` strips them.

## Decision

1. **Detection order** is by advertised global, not by desktop name: `ext_data_control_manager_v1` (bind v1), else `zwlr_data_control_manager_v1` (bind v2 for PRIMARY), else, on GNOME (neither global, Mutter), the portal backend (S1, ADR 0004), else X11 (XFixes). If `WAYLAND_DISPLAY` is set but no protocol exists and the portal is not usable, fall back to X11 through XWayland only as a degraded mode (see Fallback). This matches M2.1 and the Debian 13 (wlr), Arch KDE (ext) and niri/sway (both, prefer ext) split measured here.
2. **One Wayland backend, generic over ext and wlr** (M2.2): same events, same requests; the spike does it with one macro. Prefer ext when both exist.
3. **Echo detection uses the marker MIME `application/x-nibble-origin`**, not source identity, because data-control gives the owning client no source identity in the event. The first idea, "on Wayland by source object identity", does not work; instead: ignore a selection whose offer carries the marker, plus the existing `(hash, id)` last-applied/last-written check. Foreign sources never carry the marker, so a second Nibble instance on the same machine is also ignored (acceptable: the loop-prevention goal).
4. **The daemon owns the selection for as long as the item should be pasteable.** Exit clears it everywhere, so: (a) the writer keeps its source alive and handles `cancelled` by dropping the source; (b) `nibbled` must not exit on its own while an applied item is current; (c) on a clean stop or restart the item is gone unless a clipboard manager keeps it. Re-applying the last received item on daemon start is an open design option (not decided here; it changes what users see after a restart). The rule "ignore initial events at attach" must treat the first events after creating the device as state, not change.
5. **Sensitive hint** `x-kde-passwordManagerHint` is checked on every selection event via the MIME list (works on data-control and X11 TARGETS), before any content is read.
6. **X11 backend** (M2.3): XFixes `SelectSelectionInput` on root, TARGETS then the best text target, own writes carry the marker target and are recognised by owner window and marker. INCR and `SAVE_TARGETS` handoff stay in M2.3.
7. **XWayland** is not a path we rely on. Under KWin an X11-only backend sees Wayland copies only while an X window exists, so on Wayland the X11 backend is only the degraded last resort, and it is never run next to a data-control backend (they would see the same selection twice).

## Fallback

- A compositor with neither data-control global and no usable portal (for example Mutter if S1 fails): the GNOME Shell extension agreed for S1, otherwise degraded X11-through-XWayland (works only while an X window exists on KWin, untested on Mutter).
- If a compositor ever drops the marker MIME from the offered list, fall back to hash plus last-written comparison and event order; this is unmeasured and only a risk assumption.
- If exit clearing turns out to annoy users in real sessions without a clipboard manager, add the re-apply-on-start behaviour, or `SAVE_TARGETS` handoff on X11.

## Consequences

- M2.1: `ClipboardBackend` needs `watch` (events with MIME list, initial state flagged), `read_text` (bounded, off the event thread), `write_text(text, marker, sensitive)` that keeps the source and reports `Cancelled`, and `mimes()`. Detection per Decision 1, implemented by globals.
- M2.2: ext and wlr share code; binding v2 for wlr is required for PRIMARY (unused in the MVP, still bind to ignore it cleanly).
- M2.3: as Decision 6; the spike's X11 code is a starting point.
- For CI: containers can run kwin `--virtual`, sway headless and Xvfb as written; **niri works nested on Xvfb with software GL** (not `--headless`), which answers the open point for M2.9; Arch containers need the capability stripping and the X libraries above; the CI "other application" for ext-only compositors must be wl-clipboard 2.3.0.
- The spike's reproduction scripts can be reused by the CI containers.

## Pending verification

Not measured here; each needs a real session or more setup.

- Real Debian 13 KDE Plasma 6.3.6 session (the spike used `kwin_wayland --virtual` 6.3.6 without Plasma/Klipper): Klipper's interaction with our source after we exit, with our marker MIME, and with `x-kde-passwordManagerHint`.
- XWayland propagation on sway (headless sway has no seat for XWayland) and on niri through xwayland-satellite (needs a focused X client); whether sway and niri behave like KWin in a real session.
- Marker MIME across XWayland in the Wayland-to-X direction.
- Real password managers other than KeePassXC (Bitwarden) setting the hint MIME.
- X11: INCR for large values, `SAVE_TARGETS` handoff to a clipboard manager, PRIMARY ownership on timestamps, real X11 session with a clipboard manager.
- aarch64 and Wayland compositors outside the list (Hyprland, COSMIC, labwc).
