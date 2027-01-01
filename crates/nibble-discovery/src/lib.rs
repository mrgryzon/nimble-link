// SPDX-License-Identifier: GPL-3.0-or-later
//! Discovery (docs/protocol/06): where might peer X be right now?
//!
//! A discovery result never changes state; it only gives the dial logic an address to try. The
//! pieces:
//!
//! - [`TagMatcher`] / [`PeerDiscKeys`]: matching browsed instance names against every peer's
//!   rotating tags (epochs -1/0/+1, plus the previous key during a rotation overlap, 06 §6.3,
//!   §6.5). The core owns the peer list and hands the keys in.
//! - [`Resolver`]: matcher plus the local-scope filter for announced addresses, shared by all
//!   backends.
//! - [`DiscoveryBackend`]: the platform trait. [`ExternalFeed`] is fed by the platform (Android
//!   `NsdManager`); `MdnsBackend` (feature `mdns`) uses `mdns-sd` on Linux, `AvahiBackend`
//!   (feature `avahi`) talks to Avahi over D-Bus when 5353 cannot be shared.
//! - [`PairingAdvertisement`] / [`PairingDevice`]: the second service, which a device announces
//!   only while it shows an 8-digit code (06 §6.7).
//! - [`AddressCache`]: per-peer candidate addresses (bounded, local scope only, add-only for
//!   discovery, most recently successful first), manual addresses and the backoff-reset signal
//!   of 03 §3.4 rule 6.
//!
//! Time is always an input (unix seconds), never read inside the sans-I/O parts. Nothing here
//! logs secrets; [`PeerDiscKeys`] debug-prints its keys redacted.
#![forbid(unsafe_code)]

#[cfg(feature = "avahi")]
mod avahi;
mod backend;
mod cache;
mod external;
mod matcher;
#[cfg(feature = "mdns")]
mod mdns;
#[cfg(any(feature = "mdns", feature = "avahi"))]
mod netif;
mod pairing;
mod resolver;

#[cfg(feature = "avahi")]
pub use avahi::{AvahiBackend, AvahiConfig};
pub use backend::{Advertisement, DiscoveryBackend, DiscoveryError, DiscoveryEvent, EventSink};
pub use cache::{
    AddOutcome, AddrSource, AddressCache, BACKOFF_RESET_INTERVAL_SECS, CacheError, CacheSnapshot,
    CachedAddress, MAX_CANDIDATES_PER_PEER, ManualAddress, ManualAddressError,
};
pub use external::{AdvertisedInstance, ExternalFeed, PlatformControl};
pub use matcher::{PeerDiscKeys, PreviousKey, TagMatcher};
#[cfg(feature = "mdns")]
pub use mdns::{MdnsBackend, MdnsConfig, SERVICE_TYPE};
pub use pairing::{PAIRING_SERVICE_TYPE, PairingAdvertisement, PairingDevice};
pub use resolver::{MAX_ANNOUNCED_ADDRS, RawEvent, Resolver};
