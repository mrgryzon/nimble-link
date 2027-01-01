// SPDX-License-Identifier: GPL-3.0-or-later
//! The setting "Where to sync" (docs/protocol/03 §3.4a): what the choice and the network we are
//! on mean for the core. Network names are private: nothing here logs them.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use nibble_core::ListenPolicy;
pub use nibble_platform_linux::Network;
use nibble_platform_linux::{current_networks, is_virtual};
use serde::{Deserialize, Serialize};

/// The most networks that can be saved (the settings file is small).
pub const MAX_NETWORKS: usize = 64;

/// Where to sync.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WhereToSync {
    /// Every network.
    #[default]
    Every,
    /// Silent until a paired device is seen on the network.
    Found,
    /// Only the networks in the list.
    Chosen,
}

impl WhereToSync {
    /// The name used on D-Bus.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Every => "every",
            Self::Found => "found",
            Self::Chosen => "chosen",
        }
    }

    /// Parse [`WhereToSync::as_str`].
    pub fn parse(s: &str) -> Option<Self> {
        [Self::Every, Self::Found, Self::Chosen]
            .into_iter()
            .find(|c| c.as_str() == s)
    }
}

/// A network the user chose.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedNetwork {
    /// [`Network::id`].
    pub id: String,
    /// [`Network::name`] when it was added.
    pub name: String,
}

impl std::fmt::Debug for SavedNetwork {
    /// Without the name and the id, which are private.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SavedNetwork")
    }
}

/// Where the current networks come from: the kernel, or a test's list.
#[derive(Clone)]
pub struct NetworkSource(pub Arc<dyn Fn() -> Vec<Network> + Send + Sync>);

impl std::fmt::Debug for NetworkSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("NetworkSource")
    }
}

impl Default for NetworkSource {
    fn default() -> Self {
        Self(Arc::new(|| {
            current_networks().unwrap_or_else(|e| {
                // Unknown counts as not chosen.
                tracing::debug!(error = %e, "cannot tell which network this is");
                Vec::new()
            })
        }))
    }
}

/// What the core is told.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decision {
    /// The policy.
    pub policy: ListenPolicy,
    /// The interfaces to restrict to (`None`: all).
    pub interfaces: Option<Vec<String>>,
}

/// `ifaces` are the interfaces that count (after the interface filter), `current` the networks
/// they are on.
pub fn decide(
    choice: WhereToSync,
    saved: &[SavedNetwork],
    current: &[Network],
    ifaces: &[String],
) -> Decision {
    let open = |policy| Decision {
        policy,
        interfaces: None,
    };
    match choice {
        WhereToSync::Every => open(ListenPolicy::Open),
        WhereToSync::Found => open(ListenPolicy::OpenWhenSeen),
        WhereToSync::Chosen => {
            let mut chosen: Vec<String> = current
                .iter()
                .filter(|n| saved.iter().any(|s| s.id == n.id))
                .map(|n| n.interface.clone())
                .collect();
            if chosen.is_empty() {
                // Also as a restriction: the core may look at the interfaces before it gets the
                // policy, and must not open for everything in between.
                return Decision {
                    policy: ListenPolicy::Silent,
                    interfaces: Some(Vec::new()),
                };
            }
            // A VPN or bridge that the user let in by its prefix is not a network of its own:
            // it goes along with a chosen one.
            chosen.extend(ifaces.iter().filter(|i| is_virtual(i)).cloned());
            if ifaces.iter().all(|i| chosen.contains(i)) {
                return open(ListenPolicy::Open);
            }
            chosen.sort();
            chosen.dedup();
            Decision {
                policy: ListenPolicy::Open,
                interfaces: Some(chosen),
            }
        }
    }
}

/// Remembers which network each interface was last on, to notice another one.
#[derive(Debug, Default)]
pub struct Seen(Mutex<HashMap<String, String>>);

impl Seen {
    /// Whether an interface is on another network than the last time it was on one.
    pub fn moved(&self, current: &[Network]) -> bool {
        let mut last = self.0.lock().unwrap_or_else(|p| p.into_inner());
        let mut moved = false;
        for n in current {
            let old = last.insert(n.interface.clone(), n.id.clone());
            moved |= old.is_some_and(|o| o != n.id);
        }
        moved
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn net(interface: &str, id: &str) -> Network {
        Network {
            id: id.into(),
            name: id.into(),
            interface: interface.into(),
        }
    }

    fn saved(id: &str) -> SavedNetwork {
        SavedNetwork {
            id: id.into(),
            name: id.into(),
        }
    }

    fn names(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn the_choice_becomes_a_policy() {
        let current = [net("wlan0", "wifi:aa"), net("enp3s0", "wired:bb")];
        let ifaces = names(&["wlan0", "enp3s0"]);
        let d = |choice, list: &[SavedNetwork]| decide(choice, list, &current, &ifaces);
        assert_eq!(d(WhereToSync::Every, &[]).policy, ListenPolicy::Open);
        assert_eq!(
            d(WhereToSync::Found, &[]).policy,
            ListenPolicy::OpenWhenSeen
        );
        // Nothing chosen, or not the network we are on: silent.
        for list in [&[][..], &[saved("wifi:cc")]] {
            let d = d(WhereToSync::Chosen, list);
            assert_eq!(d.policy, ListenPolicy::Silent);
            assert_eq!(d.interfaces, Some(Vec::new()));
        }
        // One of two: only that one. Both: everything.
        assert_eq!(
            d(WhereToSync::Chosen, &[saved("wifi:aa")]),
            Decision {
                policy: ListenPolicy::Open,
                interfaces: Some(names(&["wlan0"])),
            }
        );
        let both = [saved("wifi:aa"), saved("wired:bb")];
        assert_eq!(d(WhereToSync::Chosen, &both).interfaces, None);
        // A network we cannot name is not chosen.
        let d = decide(
            WhereToSync::Chosen,
            &[saved("wifi:aa")],
            &[],
            &names(&["wlan0"]),
        );
        assert_eq!(d.policy, ListenPolicy::Silent);
    }

    #[test]
    fn a_vpn_goes_along_with_a_chosen_network_only() {
        let ifaces = names(&["wlan0", "enp3s0", "tailscale0"]);
        let current = [net("wlan0", "wifi:aa")];
        let d = decide(WhereToSync::Chosen, &[saved("wifi:aa")], &current, &ifaces);
        assert_eq!(d.interfaces, Some(names(&["tailscale0", "wlan0"])));
        let d = decide(WhereToSync::Chosen, &[], &current, &ifaces);
        assert_eq!(d.policy, ListenPolicy::Silent);
    }

    #[test]
    fn another_network_on_the_same_interface_is_noticed() {
        let s = Seen::default();
        assert!(!s.moved(&[net("wlan0", "wifi:aa")]));
        assert!(!s.moved(&[]), "gone for a moment");
        assert!(!s.moved(&[net("wlan0", "wifi:aa")]));
        assert!(s.moved(&[net("wlan0", "wifi:cc")]));
        assert!(!s.moved(&[net("wlan0", "wifi:cc"), net("enp3s0", "wired:bb")]));
    }
}
