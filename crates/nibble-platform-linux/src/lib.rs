// SPDX-License-Identifier: GPL-3.0-or-later
//! Linux platform services for the daemon: the Secret Service
//! [`SecretStore`](nibble_core::SecretStore) with a file fallback, desktop notifications,
//! the netlink network monitor with interface filtering, and which network we are on.
//!
//! No `unsafe`, no clipboard content anywhere (a [`nibble_core::Notification`] has no field for
//! it).
//!
//! # Wiring in the daemon
//!
//! ```no_run
//! use std::sync::Arc;
//! use nibble_core::{NetworkEvent, Notification, Notifier};
//! use nibble_platform_linux::{open_secret_store, DesktopNotifier, NetworkMonitor};
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! # let data_dir = std::path::PathBuf::from("/tmp/x");
//! // 1. Before `Core::new` (it loads the identity through the store); blocks at most ~5 s once.
//! let secrets = open_secret_store(&data_dir)?;
//! // 2. A notifier: queues, never blocks, drops when flooded.
//! let notifier = DesktopNotifier::new();
//! notifier.notify(Notification::PortalReconsentNeeded);
//! // 3. The monitor owns a thread; the callback runs on it, so keep it short
//! //    (`core.on_network(NetworkEvent::Changed)` only queues a command).
//! let monitor = NetworkMonitor::start(move |_ev: NetworkEvent| { /* core.on_network(ev) */ })?;
//! # drop((secrets, monitor));
//! # Ok(()) }
//! ```

#![forbid(unsafe_code)]

mod iface;
mod netmon;
mod networks;
mod notify;
mod secrets;

pub use iface::{IfaceAddr, filter_interfaces, is_virtual, local_prefixes, system_interfaces};
pub use netmon::{Debouncer, NetworkMonitor};
pub use networks::{Network, current_networks};
pub use notify::{DesktopNotifier, Limiter, Rendered, render};
pub use secrets::{
    APP_ID, SecretBackend, SecretServiceStore, open_secret_store, open_secret_store_at,
    open_secret_store_with, unlock_default_collection,
};
