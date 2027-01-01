// SPDX-License-Identifier: GPL-3.0-or-later
//! The daemon's [`PlatformHooks`]: the interface filter of `nibble-platform-linux` (ADR 0011
//! #23: no container bridges, VPNs, loopback or down interfaces unless an
//! `extra_local_prefixes` entry readmits them) as the core's local interface list.

use std::path::Path;
use std::sync::{Arc, RwLock};

use nibble_core::{
    FileStorage, FolderSharing, IpPrefix, LocalFiles, LocalInterface, LocalShares, PlatformHooks,
};
use nibble_platform_linux::{IfaceAddr, NetworkMonitor, filter_interfaces, system_interfaces};

/// Hooks with the interface filter. Without a running monitor every call reads the OS list.
#[derive(Debug)]
pub struct DaemonHooks {
    monitor: RwLock<Option<Arc<NetworkMonitor>>>,
    extra: RwLock<Vec<IpPrefix>>,
    /// [`PlatformHooks::chosen_interfaces`].
    chosen: RwLock<Option<Vec<String>>>,
    /// `false`: no filter (every OS interface, as without hooks). For loopback tests.
    filter: bool,
}

impl DaemonHooks {
    /// Hooks that filter (`filter` false: the core's default behaviour).
    pub fn new(filter: bool) -> Self {
        Self {
            monitor: RwLock::new(None),
            extra: RwLock::new(Vec::new()),
            chosen: RwLock::new(None),
            filter,
        }
    }

    /// Use the monitor's snapshot (refreshed on every netlink change).
    pub fn set_monitor(&self, m: Option<Arc<NetworkMonitor>>) {
        if let Some(m) = &m {
            m.set_extra_prefixes(self.extra());
        }
        *self.monitor.write().unwrap_or_else(|p| p.into_inner()) = m;
    }

    /// The user's `extra_local_prefixes` (they readmit filtered interfaces). Call it at start
    /// and on every settings change.
    pub fn set_extra_prefixes(&self, extra: Vec<IpPrefix>) {
        if let Some(m) = self
            .monitor
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
        {
            m.set_extra_prefixes(extra.clone());
        }
        *self.extra.write().unwrap_or_else(|p| p.into_inner()) = extra;
    }

    /// Restrict to the interfaces of the chosen networks (`None`: all). Returns whether this
    /// changed anything.
    pub fn set_chosen(&self, chosen: Option<Vec<String>>) -> bool {
        let mut c = self.chosen.write().unwrap_or_else(|p| p.into_inner());
        let changed = *c != chosen;
        *c = chosen;
        changed
    }

    fn extra(&self) -> Vec<IpPrefix> {
        self.extra.read().unwrap_or_else(|p| p.into_inner()).clone()
    }

    /// The interface addresses that count (for diagnostics too).
    pub fn interfaces(&self) -> Vec<IfaceAddr> {
        if let Some(m) = self
            .monitor
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
        {
            return m.interfaces();
        }
        filter_interfaces(&system_interfaces().unwrap_or_default(), &self.extra())
    }

    /// Whether the filter is on.
    pub fn filtering(&self) -> bool {
        self.filter
    }
}

impl PlatformHooks for DaemonHooks {
    fn file_storage(&self) -> Option<Arc<dyn FileStorage>> {
        Some(Arc::new(LocalFiles::new()))
    }

    // The data directory is the only place where the daemon keeps anything.
    fn folder_sharing(&self, own: &Path) -> Option<Arc<dyn FolderSharing>> {
        Some(Arc::new(LocalShares::new([own.to_owned()])))
    }

    fn chosen_interfaces(&self) -> Option<Vec<String>> {
        self.chosen
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    fn local_interfaces(&self) -> Option<Vec<LocalInterface>> {
        if !self.filter {
            return None;
        }
        Some(
            self.interfaces()
                .into_iter()
                .map(|a| LocalInterface {
                    name: a.name,
                    ip: a.ip,
                    prefix_len: a.prefix_len,
                })
                .collect(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filter_off_is_the_core_default() {
        assert_eq!(DaemonHooks::new(false).local_interfaces(), None);
    }

    #[test]
    fn filter_on_never_lists_loopback() {
        let h = DaemonHooks::new(true);
        let l = h.local_interfaces().unwrap();
        assert!(l.iter().all(|i| !i.ip.is_loopback()), "{l:?}");
        assert!(
            l.iter().all(|i| !i.name.starts_with("docker")),
            "container bridges are filtered: {l:?}"
        );
    }
}
