// SPDX-License-Identifier: GPL-3.0-or-later
//! Backend detection: a pure decision over observed facts (ADR 0003 #1, #7; ADR 0004).

use std::fmt;

/// Which backend implementation to run.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BackendKind {
    /// `ext_data_control_manager_v1` (Arch Plasma >= 6.5, niri, sway >= 1.12). Preferred.
    ExtDataControl,
    /// `zwlr_data_control_manager_v1` (Debian Plasma 6.3, niri, sway).
    WlrDataControl,
    /// xdg-desktop-portal RemoteDesktop + Clipboard (GNOME).
    Portal,
    /// X11 XFixes (an X11 session, or XWayland as the degraded last resort).
    X11,
}

impl fmt::Display for BackendKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::ExtDataControl => "ext-data-control",
            Self::WlrDataControl => "wlr-data-control",
            Self::Portal => "portal",
            Self::X11 => "x11",
        })
    }
}

/// Wayland global interface names we look for.
pub const EXT_GLOBAL: &str = "ext_data_control_manager_v1";
/// See [`EXT_GLOBAL`].
pub const WLR_GLOBAL: &str = "zwlr_data_control_manager_v1";

/// What the Wayland probe saw.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub enum WaylandProbe {
    /// No `WAYLAND_DISPLAY`: not a Wayland session.
    #[default]
    NotConfigured,
    /// `WAYLAND_DISPLAY` is set but the connection or registry roundtrip failed or timed out.
    Unreachable,
    /// Connected; the advertised global interface names.
    Globals(Vec<String>),
}

impl WaylandProbe {
    fn has(&self, name: &str) -> bool {
        matches!(self, Self::Globals(g) if g.iter().any(|x| x == name))
    }
}

/// Observed facts about the session. Build it with [`crate::probe`] or by hand in tests.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct Probe {
    /// Wayland session facts.
    pub wayland: WaylandProbe,
    /// The portal exposes RemoteDesktop (version >= 2) and the Clipboard interface.
    pub portal: bool,
    /// `DISPLAY` is set and an X server answered with XFixes.
    pub x11: bool,
}

/// The decision: a backend and whether it is a degraded mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Detection {
    /// Backend to start.
    pub kind: BackendKind,
    /// `true` for X11 inside a Wayland session (XWayland): Wayland copies are only seen while an
    /// X window exists on KWin and the behaviour is untested elsewhere. The UI should warn.
    pub degraded: bool,
}

/// Decides the backend. Order (ADR 0003 #1):
///
/// 1. Wayland with `ext_data_control_manager_v1` -> ext (preferred over wlr when both exist).
/// 2. Wayland with `zwlr_data_control_manager_v1` -> wlr.
/// 3. Wayland (or unreachable Wayland) with the portal usable -> portal (GNOME).
/// 4. Wayland (or unreachable Wayland) with X11 -> X11, **degraded**.
/// 5. No Wayland session: X11 if usable, else the portal if usable.
/// 6. Nothing -> `None`.
///
/// Exactly one backend is returned, so X11 never runs next to a data-control backend (they would
/// see the same selection twice, ADR 0003 #7).
pub fn detect(p: &Probe) -> Option<Detection> {
    let ok = |kind| {
        Some(Detection {
            kind,
            degraded: false,
        })
    };
    match &p.wayland {
        w if w.has(EXT_GLOBAL) => ok(BackendKind::ExtDataControl),
        w if w.has(WLR_GLOBAL) => ok(BackendKind::WlrDataControl),
        WaylandProbe::NotConfigured => {
            if p.x11 {
                ok(BackendKind::X11)
            } else if p.portal {
                ok(BackendKind::Portal)
            } else {
                None
            }
        }
        _ => {
            if p.portal {
                ok(BackendKind::Portal)
            } else if p.x11 {
                Some(Detection {
                    kind: BackendKind::X11,
                    degraded: true,
                })
            } else {
                None
            }
        }
    }
}

/// [`detect`] without the degraded flag.
pub fn choose_backend(p: &Probe) -> Option<BackendKind> {
    detect(p).map(|d| d.kind)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn globals(names: &[&str]) -> WaylandProbe {
        let mut v: Vec<String> = vec!["wl_compositor".into(), "wl_seat".into()];
        v.extend(names.iter().map(|s| s.to_string()));
        WaylandProbe::Globals(v)
    }

    fn d(kind: BackendKind, degraded: bool) -> Option<Detection> {
        Some(Detection { kind, degraded })
    }

    #[test]
    fn matrix() {
        use BackendKind::*;
        let cases = [
            (
                "ext only",
                globals(&[EXT_GLOBAL]),
                false,
                false,
                d(ExtDataControl, false),
            ),
            (
                "wlr only",
                globals(&[WLR_GLOBAL]),
                false,
                false,
                d(WlrDataControl, false),
            ),
            (
                "both prefers ext",
                globals(&[WLR_GLOBAL, EXT_GLOBAL]),
                true,
                true,
                d(ExtDataControl, false),
            ),
            (
                "ext, X11 also up: never both",
                globals(&[EXT_GLOBAL]),
                false,
                true,
                d(ExtDataControl, false),
            ),
            ("none + portal", globals(&[]), true, true, d(Portal, false)),
            (
                "none, no portal, X11",
                globals(&[]),
                false,
                true,
                d(X11, true),
            ),
            ("none, nothing else", globals(&[]), false, false, None),
            (
                "wayland unreachable + portal",
                WaylandProbe::Unreachable,
                true,
                false,
                d(Portal, false),
            ),
            (
                "wayland unreachable + X11",
                WaylandProbe::Unreachable,
                false,
                true,
                d(X11, true),
            ),
            (
                "X11 session",
                WaylandProbe::NotConfigured,
                false,
                true,
                d(X11, false),
            ),
            (
                "X11 session with portal prefers X11",
                WaylandProbe::NotConfigured,
                true,
                true,
                d(X11, false),
            ),
            (
                "no display, portal only",
                WaylandProbe::NotConfigured,
                true,
                false,
                d(Portal, false),
            ),
            ("nothing", WaylandProbe::NotConfigured, false, false, None),
        ];
        for (name, wayland, portal, x11, want) in cases {
            let p = Probe {
                wayland,
                portal,
                x11,
            };
            assert_eq!(detect(&p), want, "{name}");
            assert_eq!(choose_backend(&p), want.map(|w| w.kind), "{name}");
        }
    }

    #[test]
    fn global_names_must_match_exactly() {
        let p = Probe {
            wayland: globals(&[
                "ext_data_control_manager_v1_x",
                "zwlr_data_control_device_v1",
            ]),
            ..Probe::default()
        };
        assert_eq!(choose_backend(&p), None);
    }
}
