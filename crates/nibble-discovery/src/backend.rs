// SPDX-License-Identifier: GPL-3.0-or-later
//! The backend trait and its events.

use std::fmt;
use std::net::SocketAddr;
use std::sync::Arc;

use nibble_crypto::{DeviceId, DiscKey, DiscTag};

use crate::matcher::PeerDiscKeys;
use crate::pairing::{PairingAdvertisement, PairingDevice};

/// What a backend reports. Addresses are already local-scope filtered and capped; they are
/// untrusted hints (06 §6.3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiscoveryEvent {
    /// An instance whose name matched `peer`'s tag was resolved. A peer can have several
    /// instances at once (old and new tag around a rotation, conflict-renamed duplicates).
    Resolved {
        /// The peer whose tag matched.
        peer: DeviceId,
        /// The matched instance name (a public tag, not a secret).
        instance: DiscTag,
        /// Local-scope `ip:port` candidates, at most [`crate::MAX_ANNOUNCED_ADDRS`].
        addrs: Vec<SocketAddr>,
    },
    /// An instance that matched `peer` disappeared (goodbye or expiry). This does not mean the
    /// peer is offline: its session state is the transport's business.
    Lost {
        /// The peer whose tag matched.
        peer: DeviceId,
        /// The instance that went away.
        instance: DiscTag,
    },
    /// A device that shows a code was found, or its announcement changed (06 §6.7). Our own
    /// announcement is reported too.
    PairingFound(PairingDevice),
    /// It no longer announces.
    PairingLost {
        /// The entry.
        instance: DiscTag,
    },
}

/// Receives events; called from backend threads, so keep it cheap (send into a channel).
pub type EventSink = Arc<dyn Fn(DiscoveryEvent) + Send + Sync>;

/// This device's announcement: the key its tags derive from and its listening port (03 §3.1).
#[derive(Clone)]
pub struct Advertisement {
    /// Our own `disc_key` (01 §1.5). After a rotation (06 §6.5) the core advertises again with
    /// the new key from the epoch it announced.
    pub key: DiscKey,
    /// The endpoint's current port.
    pub port: u16,
}

impl fmt::Debug for Advertisement {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Advertisement")
            .field("key", &"<redacted>")
            .field("port", &self.port)
            .finish()
    }
}

/// Backend failures.
#[derive(Debug, thiserror::Error)]
pub enum DiscoveryError {
    /// The mDNS socket could not be bound (UDP 5353), typically because Avahi runs with
    /// `disallow-other-stacks=yes`. The core then tries the Avahi D-Bus backend (ADR 0005).
    #[error("cannot start mDNS (is Avahi running with disallow-other-stacks=yes?): {0}")]
    Bind(String),
    /// Any other backend error.
    #[error("discovery backend error: {0}")]
    Backend(String),
}

/// A discovery mechanism: advertise our instance, browse for peers' instances.
///
/// The core owns the peer list: it calls [`set_peers`](Self::set_peers) whenever peers or
/// their keys change, and [`tick`](Self::tick) about once a second and on network changes so the
/// backend can rotate the advertised name at epoch boundaries. Time is passed in as unix seconds.
pub trait DiscoveryBackend: Send {
    /// Replace the set of peers to match instance names against.
    fn set_peers(&mut self, peers: Vec<PeerDiscKeys>);

    /// Advertise (or re-advertise) our instance for the epoch of `now_unix`, replacing a
    /// previous advertisement. Idempotent for an unchanged key and port in the same epoch.
    fn advertise(&mut self, adv: Advertisement, now_unix: u64) -> Result<(), DiscoveryError>;

    /// Withdraw our advertisement (goodbye).
    fn stop_advertising(&mut self);

    /// Start browsing. Events arrive through the sink.
    fn browse(&mut self) -> Result<(), DiscoveryError>;

    /// Stop browsing.
    fn stop_browse(&mut self);

    /// Periodic maintenance: re-register under the new tag at an epoch boundary (the caller may
    /// delay the call by up to 30 s at random, 06 §6.2), or after an address change.
    fn tick(&mut self, now_unix: u64) -> Result<(), DiscoveryError>;

    /// Announce the open window with a code (06 §6.7), or stop with `None`. Backends that cannot
    /// do nothing: the user then types the address.
    fn advertise_pairing(
        &mut self,
        _adv: Option<PairingAdvertisement>,
    ) -> Result<(), DiscoveryError> {
        Ok(())
    }

    /// Look for devices that show a code, only while the user looks at the list.
    fn browse_pairing(&mut self, _on: bool) -> Result<(), DiscoveryError> {
        Ok(())
    }

    /// Stop advertising and browsing and release resources.
    fn stop(&mut self) {
        self.stop_advertising();
        self.stop_browse();
        let _ = self.advertise_pairing(None);
        let _ = self.browse_pairing(false);
    }
}
