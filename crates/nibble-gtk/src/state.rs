// SPDX-License-Identifier: GPL-3.0-or-later
//! What the window shows, derived from what is known about the daemon.

use crate::client::Properties;

/// The session bus connection.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Bus {
    #[default]
    Connecting,
    Unavailable,
    Ready,
}

/// What systemd says about the unit of a daemon that is not on the bus.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unit {
    /// Starting, perhaps waiting for the keyring to be unlocked.
    Activating,
    /// It gave up because the identity is not available.
    NoIdentity,
}

/// What is known about the daemon.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Snapshot {
    pub bus: Bus,
    /// The daemon owns its name.
    pub running: bool,
    pub properties: Properties,
    /// The detail of the last `StatusChanged` (an error message for `failed`).
    pub detail: String,
    /// Asked while the daemon is not running.
    pub unit: Option<Unit>,
}

/// The screen to show.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum View {
    Connecting,
    NoBus,
    NotRunning,
    /// Not on the bus yet, but systemd is starting it.
    Activating,
    /// Not running: the keyring with its identity is locked or missing.
    NoIdentity,
    /// The daemon is there, its core not yet.
    Starting,
    Stopped,
    Failed(String),
    Running,
}

pub fn view(s: &Snapshot) -> View {
    match s.bus {
        Bus::Connecting => View::Connecting,
        Bus::Unavailable => View::NoBus,
        Bus::Ready if !s.running => match s.unit {
            Some(Unit::Activating) => View::Activating,
            Some(Unit::NoIdentity) => View::NoIdentity,
            None => View::NotRunning,
        },
        Bus::Ready => match s.properties.status.as_deref() {
            Some("running") => View::Running,
            Some("stopped") => View::Stopped,
            Some("failed") => View::Failed(s.detail.clone()),
            _ => View::Starting,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn views() {
        let mut s = Snapshot::default();
        assert_eq!(view(&s), View::Connecting);
        s.bus = Bus::Unavailable;
        assert_eq!(view(&s), View::NoBus);
        s.bus = Bus::Ready;
        assert_eq!(view(&s), View::NotRunning);
        s.unit = Some(Unit::Activating);
        assert_eq!(view(&s), View::Activating);
        s.unit = Some(Unit::NoIdentity);
        assert_eq!(view(&s), View::NoIdentity);
        // A daemon on the bus wins over what systemd said.
        s.running = true;
        assert_eq!(view(&s), View::Starting);
        for (status, want) in [
            ("starting", View::Starting),
            ("running", View::Running),
            ("stopped", View::Stopped),
            ("failed", View::Failed("why".into())),
            ("something new", View::Starting),
        ] {
            s.properties.status = Some(status.into());
            s.detail = "why".into();
            assert_eq!(view(&s), want, "{status}");
        }
        // A daemon that went away wins over its last status.
        s.running = false;
        s.unit = None;
        assert_eq!(view(&s), View::NotRunning);
    }
}
