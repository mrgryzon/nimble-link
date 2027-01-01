// SPDX-License-Identifier: GPL-3.0-or-later
//! "Why is it not syncing?": the one cause that comes first, and what to do about it.

use crate::client::{Diagnostics, Peer, PeerState, RecvMode, SendMode, Settings};
use crate::state::View;
use crate::text;

/// In the order in which they are looked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Cause {
    NotRunning,
    Starting,
    /// The daemon's detail.
    Failed(String),
    Paused,
    /// Turned off in the settings, or on the daemon's command line.
    ClipboardOff {
        in_settings: bool,
    },
    /// With the portal, GNOME's question may be open.
    ClipboardConnecting {
        portal: bool,
    },
    ClipboardUnavailable {
        reason: String,
        portal: bool,
    },
    /// The user stopped or refused the access: the daemon's `BackendState`.
    ClipboardNoAccess {
        state: String,
    },
    NoDevices,
    /// "Where to sync" keeps it silent: the daemon's `Silent`.
    Silent {
        why: String,
    },
    NoneConnected,
    /// No connected device may get, or may send, anything.
    Off {
        send: bool,
        receive: bool,
    },
    /// No fault; `by_hand` and `ask` explain what may look like one.
    Fine {
        /// A connected device gets only what is sent by hand.
        by_hand: bool,
        /// Copies of a connected device wait until they are taken.
        ask: bool,
    },
}

/// `None`: the daemon runs and has not yet been asked.
pub fn cause<'a>(
    view: &View,
    diagnostics: Option<&Diagnostics>,
    settings: Option<&Settings>,
    peers: impl IntoIterator<Item = &'a Peer>,
) -> Option<Cause> {
    match view {
        View::Connecting | View::NoBus | View::NotRunning | View::NoIdentity | View::Stopped => {
            return Some(Cause::NotRunning);
        }
        View::Starting | View::Activating => return Some(Cause::Starting),
        View::Failed(detail) => return Some(Cause::Failed(detail.clone())),
        View::Running => {}
    }
    let d = diagnostics?;
    let portal = d.backend == "portal";
    if d.paused {
        return Some(Cause::Paused);
    }
    let in_settings = settings.is_some_and(|s| s.backend == "none");
    if in_settings || d.backend_state == "disabled" || d.backend == "none" {
        return Some(Cause::ClipboardOff { in_settings });
    }
    match d.backend_state.as_str() {
        "connecting" => return Some(Cause::ClipboardConnecting { portal }),
        "unavailable" => {
            return Some(Cause::ClipboardUnavailable {
                reason: d.backend_error.clone(),
                portal,
            });
        }
        state @ ("stopped" | "denied") => {
            return Some(Cause::ClipboardNoAccess {
                state: state.to_owned(),
            });
        }
        _ => {}
    }
    let peers: Vec<&Peer> = peers.into_iter().collect();
    if peers.is_empty() {
        return Some(Cause::NoDevices);
    }
    if text::silent(&d.silent).is_some() {
        return Some(Cause::Silent {
            why: d.silent.clone(),
        });
    }
    let connected = || peers.iter().filter(|p| p.state == PeerState::Connected);
    if connected().next().is_none() {
        return Some(Cause::NoneConnected);
    }
    let send = connected().all(|p| p.grants.send == SendMode::Never);
    let receive = connected().all(|p| p.grants.receive == RecvMode::Never);
    Some(if send || receive {
        Cause::Off { send, receive }
    } else {
        Cause::Fine {
            by_hand: connected().any(|p| p.grants.send == SendMode::Manual),
            ask: connected().any(|p| p.grants.receive == RecvMode::Ask),
        }
    })
}

impl Cause {
    /// The cause in a few words, and one sentence what to do (after the daemon's reason, if
    /// there is one).
    pub fn words(&self) -> (&'static str, String) {
        let with = |reason: &str, then: &str| {
            let reason = text::detail(reason);
            if reason.is_empty() {
                then.to_owned()
            } else {
                format!("{reason}\n{then}")
            }
        };
        match self {
            Self::NotRunning => (
                "The background service is not running",
                "Start it on the main page.".into(),
            ),
            Self::Starting => (
                "The background service is starting",
                "Wait a moment.".into(),
            ),
            Self::Failed(detail) => (
                "Sync could not start",
                with(
                    detail,
                    "Check the network, then run “systemctl --user restart nibbled.service”.",
                ),
            ),
            Self::Paused => ("Sync is paused", "Turn on “Sync” on the main page.".into()),
            Self::ClipboardOff { in_settings } => (
                "The clipboard is turned off",
                if *in_settings {
                    "Choose “Automatic” under Settings, Advanced.".into()
                } else {
                    "Restart the background service without “--backend none”.".into()
                },
            ),
            Self::ClipboardConnecting { portal } => (
                "Waiting for the clipboard",
                if *portal {
                    "Answer GNOME’s question on the screen.".into()
                } else {
                    "Wait a moment.".into()
                },
            ),
            Self::ClipboardUnavailable { reason, .. } => (
                "Clipboard not available",
                with(reason, "Press “Try again” below."),
            ),
            Self::ClipboardNoAccess { state } => {
                let (title, what) = text::no_access(state).unwrap_or_default();
                (title, what.to_owned())
            }
            Self::NoDevices => (
                "No devices paired",
                "Pair one with “Add device” on the main page.".into(),
            ),
            Self::Silent { why } => {
                let (title, what) = text::silent(why).unwrap_or_default();
                (
                    title,
                    format!("{what}\nYou can change this under Settings, Where to sync."),
                )
            }
            Self::NoneConnected => (
                "No device is connected",
                "Check that the other device is on the same network and runs Nibble Link, and \
                 that no firewall here blocks the port below."
                    .into(),
            ),
            Self::Off { send, receive } => (
                match (send, receive) {
                    (true, true) => "Sending and receiving are off",
                    (true, false) => "Sending is off",
                    _ => "Receiving is off",
                },
                "Turn it on on the page of a connected device.".into(),
            ),
            Self::Fine { by_hand, ask } => {
                let mut what = String::new();
                if *by_hand {
                    what.push_str(
                        "Some devices get a copy only when you press “Send clipboard”.\n",
                    );
                }
                if *ask {
                    what.push_str(
                        "Copies from some devices wait on the main page until you press “Copy”.\n",
                    );
                }
                what.push_str("If a copy still does not arrive, check the other device.");
                ("Everything looks fine", what)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::Grants;

    #[test]
    fn causes_in_order() {
        let mut d = Diagnostics {
            paused: true,
            backend: "portal".into(),
            backend_state: "unavailable".into(),
            backend_error: "denied".into(),
            ..Diagnostics::default()
        };
        let off = Settings {
            backend: "none".into(),
            ..Settings::default()
        };
        let on = Settings::default();
        let get = |d: &Diagnostics, s: &Settings, peers: &[Peer]| {
            cause(&View::Running, Some(d), Some(s), peers).unwrap()
        };
        // What the service says wins over everything known before.
        for (view, want) in [
            (View::NotRunning, Cause::NotRunning),
            (View::NoBus, Cause::NotRunning),
            (View::Stopped, Cause::NotRunning),
            (View::Starting, Cause::Starting),
            (View::Failed("why".into()), Cause::Failed("why".into())),
        ] {
            assert_eq!(cause(&view, Some(&d), Some(&off), []), Some(want));
        }
        assert_eq!(cause(&View::Running, None, Some(&on), []), None);

        assert_eq!(get(&d, &off, &[]), Cause::Paused);
        d.paused = false;
        assert_eq!(
            get(&d, &off, &[]),
            Cause::ClipboardOff { in_settings: true }
        );
        d.backend_state = "disabled".into();
        assert_eq!(
            get(&d, &on, &[]),
            Cause::ClipboardOff { in_settings: false }
        );
        d.backend_state = "connecting".into();
        assert_eq!(
            get(&d, &on, &[]),
            Cause::ClipboardConnecting { portal: true }
        );
        d.backend_state = "unavailable".into();
        assert_eq!(
            get(&d, &on, &[]),
            Cause::ClipboardUnavailable {
                reason: "denied".into(),
                portal: true
            }
        );
        for state in ["stopped", "denied"] {
            d.backend_state = state.into();
            let cause = get(&d, &on, &[]);
            assert_eq!(
                cause,
                Cause::ClipboardNoAccess {
                    state: state.into()
                }
            );
            assert!(!cause.words().1.contains("RetryBackend"));
        }
        d.backend_state = "running".into();
        assert_eq!(get(&d, &on, &[]), Cause::NoDevices);

        let modes = |state, send, receive| Peer {
            state,
            grants: Grants {
                send,
                receive,
                ..Grants::default()
            },
            ..Peer::default()
        };
        let peer = |state, send: bool, receive: bool| {
            modes(
                state,
                if send {
                    SendMode::Auto
                } else {
                    SendMode::Never
                },
                if receive {
                    RecvMode::Auto
                } else {
                    RecvMode::Never
                },
            )
        };
        let offline = peer(PeerState::Offline, true, true);
        let unconfirmed = peer(PeerState::Unconfirmed, true, true);
        assert_eq!(
            get(&d, &on, &[offline.clone(), unconfirmed]),
            Cause::NoneConnected
        );
        // Silent comes before "not connected", which it explains.
        d.silent = "network-not-chosen".into();
        let silent = get(&d, &on, std::slice::from_ref(&offline));
        assert_eq!(
            silent,
            Cause::Silent {
                why: "network-not-chosen".into()
            }
        );
        assert!(silent.words().1.contains("Where to sync"));
        assert_eq!(get(&d, &on, &[]), Cause::NoDevices);
        d.silent.clear();
        // The grants of devices that are not there do not count.
        let connected = |send, receive| {
            get(
                &d,
                &on,
                &[offline.clone(), peer(PeerState::Connected, send, receive)],
            )
        };
        assert_eq!(
            connected(false, false),
            Cause::Off {
                send: true,
                receive: true
            }
        );
        assert_eq!(
            connected(false, true),
            Cause::Off {
                send: true,
                receive: false
            }
        );
        assert_eq!(
            connected(true, false),
            Cause::Off {
                send: false,
                receive: true
            }
        );
        let fine = |by_hand, ask| Cause::Fine { by_hand, ask };
        assert_eq!(connected(true, true), fine(false, false));
        // By hand and asked first are no faults, and are explained.
        let by_choice = get(
            &d,
            &on,
            &[modes(PeerState::Connected, SendMode::Manual, RecvMode::Ask)],
        );
        assert_eq!(by_choice, fine(true, true));
        let (title, words) = by_choice.words();
        assert_eq!(title, "Everything looks fine");
        assert!(
            words.contains("Send clipboard") && words.contains("wait"),
            "{words}"
        );
    }

    #[test]
    fn the_daemons_reason_is_cleaned() {
        let cause = Cause::ClipboardUnavailable {
            reason: format!("<b>\u{202e}\n{}", "x".repeat(1000)),
            portal: false,
        };
        let (_, words) = cause.words();
        let (reason, then) = words.split_once('\n').unwrap();
        assert!(reason.starts_with("<b>x") && reason.len() == 200);
        assert_eq!(then, "Press “Try again” below.");
    }
}
