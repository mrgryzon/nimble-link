// SPDX-License-Identifier: GPL-3.0-or-later
//! Transport settings and the QUIC profile (docs/protocol/03 §3.2, 07 §7.1).

use std::fmt;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use nibble_crypto::IpPrefix;
use nibble_proto::v1::{Capability, DeviceKind, Limits};

use crate::caps::{CAP_CLIP_PULL, CAP_CLIP_TEXT};
use crate::dial::DialTiming;
use crate::preauth::PreAuthLimits;

/// The port range a per-install port is chosen from (03 §3.1).
pub const INSTALL_PORT_RANGE: std::ops::RangeInclusive<u16> = 49152..=65535;

/// Handshake transport parameters (03 §3.2): fixed before the peer is authenticated.
pub mod handshake_params {
    /// `initial_max_streams_bidi` during the handshake.
    pub const MAX_BIDI: u32 = 1;
    /// `initial_max_streams_uni` during the handshake.
    pub const MAX_UNI: u32 = 0;
    /// `initial_max_data` during the handshake.
    pub const MAX_DATA: u32 = 128 << 10;
    /// `initial_max_stream_data_*` (unchanged in a session).
    pub const STREAM_DATA: u32 = 1 << 20;
    /// `max_idle_timeout`.
    pub const IDLE_TIMEOUT_SECS: u64 = 300;
    /// `max_datagram_frame_size` (RFC 9221); received datagrams are never read in v1.0.
    pub const MAX_DATAGRAM: usize = 1200;
}

/// Session transport parameters (03 §3.2), raised on `nibble/1` after both `Hello`s.
pub mod session_params {
    /// Concurrent bidi streams the peer may open.
    pub const MAX_BIDI: u32 = 4;
    /// Concurrent uni streams the peer may open.
    pub const MAX_UNI: u32 = 16;
    /// Connection receive window.
    pub const MAX_DATA: u32 = 8 << 20;
}

/// A callback run on every fresh, **unbound** socket (UDP, the TCP listener, each outgoing TCP
/// connection) before it is used, e.g. to call `android_setsocknetwork(net_handle, fd)`. An error
/// aborts the bind or the dial: the transport never falls back to a socket the hook did not
/// accept.
pub type BindHook = Arc<dyn Fn(&socket2::Socket) -> io::Result<()> + Send + Sync>;

/// An extra filter on a source address, ANDed with the local-scope rule (e.g. a platform rule;
/// tests use it to simulate non-local sources and networks that block UDP).
pub type DatagramFilter = Arc<dyn Fn(SocketAddr) -> bool + Send + Sync>;

/// Which local address the endpoint binds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BindAddr {
    /// `[::]` dual-stack (`IPV6_V6ONLY` off), or `0.0.0.0` where IPv6 is unavailable.
    Wildcard,
    /// One specific local address (03 §3.1: the Android Wi-Fi address, rebound on change).
    Specific(IpAddr),
}

/// Where to bind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BindConfig {
    /// The address.
    pub addr: BindAddr,
    /// The persisted per-install port (0: ephemeral). If it is busy, an ephemeral port is used
    /// for this run and reported back (03 §3.1).
    pub port: u16,
}

impl Default for BindConfig {
    fn default() -> Self {
        Self {
            addr: BindAddr::Wildcard,
            port: 0,
        }
    }
}

/// The local fields of `Hello` (04 §4.3).
#[derive(Debug, Clone, PartialEq)]
pub struct LocalInfo {
    /// `Hello.app_version` (≤ 64 bytes).
    pub app_version: String,
    /// `Hello.display_name` (≤ 64 bytes).
    pub display_name: String,
    /// `Hello.kind`.
    pub kind: DeviceKind,
    /// Our receive limits (`Hello.limits`).
    pub limits: Limits,
}

impl Default for LocalInfo {
    fn default() -> Self {
        Self {
            app_version: String::new(),
            display_name: String::new(),
            kind: DeviceKind::Desktop,
            limits: Limits::default(),
        }
    }
}

/// Timeouts (07 §7.1). Defaults are the spec values; tests shorten them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timeouts {
    /// A handshake not complete after this is abandoned, inbound and outbound (07 §7.3).
    pub handshake: Duration,
    /// The peer's `Hello` must arrive within this after handshake completion (03 §3.5).
    pub hello: Duration,
    /// A non-control stream's `StreamHeader` must arrive within this (03 §3.7).
    pub stream_header: Duration,
    /// A pull without progress for this long is cancelled (03 §3.7).
    pub payload_stall: Duration,
    /// `max_idle_timeout` (03 §3.2).
    pub idle: Duration,
    /// `Unpair` acknowledgement wait before closing with `UNPAIRED` (02 §2.5).
    pub unpair_ack: Duration,
    /// A probed connection that receives nothing for this long is closed (03 §3.4).
    pub probe: Duration,
    /// The probe's `Ping` is repeated at this interval.
    pub probe_interval: Duration,
}

impl Default for Timeouts {
    fn default() -> Self {
        Self {
            handshake: Duration::from_secs(10),
            hello: Duration::from_secs(5),
            stream_header: Duration::from_secs(5),
            payload_stall: Duration::from_secs(30),
            idle: Duration::from_secs(handshake_params::IDLE_TIMEOUT_SECS),
            unpair_ack: Duration::from_secs(1),
            probe: Duration::from_secs(6),
            probe_interval: Duration::from_secs(2),
        }
    }
}

/// Transport settings.
#[derive(Clone)]
pub struct TransportConfig {
    /// Bind address and per-install port.
    pub bind: BindConfig,
    /// Run on the socket before binding (Android network binding).
    pub bind_hook: Option<BindHook>,
    /// Additional filter of received UDP datagrams.
    pub datagram_filter: Option<DatagramFilter>,
    /// The same for accepted TCP connections (03 §3.9).
    pub tcp_filter: Option<DatagramFilter>,
    /// `extra_local_prefixes` (03 §3.1, default empty).
    pub extra_local_prefixes: Vec<IpPrefix>,
    /// The interfaces that count for local scope (default `None`: every OS interface).
    pub interfaces: Option<crate::scope::InterfaceSource>,
    /// The local `Hello` fields.
    pub local: LocalInfo,
    /// Our `Hello.proto_minor`.
    pub proto_minor: u32,
    /// The smallest peer `proto_minor` we accept (03 §3.5).
    pub min_proto_minor: u32,
    /// Capabilities advertised to peers without their own list ([`crate::Transport::set_peer`]).
    pub default_caps: Vec<Capability>,
    /// Pre-auth limits (07 §7.1).
    pub preauth: PreAuthLimits,
    /// Only the on-link prefixes of [`TransportConfig::interfaces`] and the extra local
    /// prefixes (and loopback) count as local, not the private ranges as such, and IPv6
    /// link-local addresses do not (their prefix is on every interface). With a wildcard bind, TCP
    /// then listens on the addresses of these interfaces only, and follows them; UDP stays on every
    /// address, but answers nobody else. For a device that syncs on some of the networks it is on.
    pub only_on_link: bool,
    /// Dial-rule timing (03 §3.4).
    pub dial: DialTiming,
    /// Timeouts.
    pub timeouts: Timeouts,
    /// Send an application `Ping` after this long without sending anything on a session
    /// (keep-alive, 03 §3.2: 25 s on PCs / screen on, 240 s with the phone screen off).
    /// Changeable at run time with [`crate::Transport::set_keep_alive`].
    pub keep_alive: Duration,
    /// At most this many authenticated `nibble/1` connections at once (07 §7.1).
    pub max_connections: usize,
    /// At most this many outgoing handshakes in flight over UDP, and as many over TCP (budgets
    /// separate from inbound ones, and from each other: with UDP blocked, its attempts hold their
    /// places until the deadline).
    pub max_outgoing_handshakes: usize,
    /// At most this many `nibble-pair/1` connections at once (02 §2.2).
    pub max_pairing_connections: usize,
    /// Capacity of the event channel.
    pub event_capacity: usize,
}

impl fmt::Debug for TransportConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TransportConfig")
            .field("bind", &self.bind)
            .field("bind_hook", &self.bind_hook.is_some())
            .field("datagram_filter", &self.datagram_filter.is_some())
            .field("tcp_filter", &self.tcp_filter.is_some())
            .field("extra_local_prefixes", &self.extra_local_prefixes)
            .field("interfaces", &self.interfaces.is_some())
            .field("local", &self.local)
            .field("proto_minor", &self.proto_minor)
            .field("min_proto_minor", &self.min_proto_minor)
            .field("default_caps", &self.default_caps)
            .field("preauth", &self.preauth)
            .field("dial", &self.dial)
            .field("timeouts", &self.timeouts)
            .field("keep_alive", &self.keep_alive)
            .field("max_connections", &self.max_connections)
            .field("max_outgoing_handshakes", &self.max_outgoing_handshakes)
            .field("max_pairing_connections", &self.max_pairing_connections)
            .finish()
    }
}

/// The v1.0 capabilities every implementation advertises by default: `clip.text` (both
/// directions, no sensitive items) and `clip.pull` (08 §8.2).
pub fn default_caps() -> Vec<Capability> {
    let mut text = Capability {
        name: CAP_CLIP_TEXT.to_owned(),
        version: 1,
        params: Default::default(),
    };
    text.params.insert("dir".into(), "both".into());
    text.params.insert("sensitive".into(), "0".into());
    vec![
        text,
        Capability {
            name: CAP_CLIP_PULL.to_owned(),
            version: 1,
            params: Default::default(),
        },
    ]
}

impl Default for TransportConfig {
    fn default() -> Self {
        Self {
            bind: BindConfig::default(),
            bind_hook: None,
            datagram_filter: None,
            tcp_filter: None,
            extra_local_prefixes: Vec::new(),
            interfaces: None,
            local: LocalInfo::default(),
            proto_minor: 0,
            min_proto_minor: 0,
            default_caps: default_caps(),
            preauth: PreAuthLimits::default(),
            only_on_link: false,
            dial: DialTiming::default(),
            timeouts: Timeouts::default(),
            keep_alive: Duration::from_secs(25),
            max_connections: 8,
            max_outgoing_handshakes: 8,
            max_pairing_connections: 2,
            event_capacity: 1024,
        }
    }
}

/// The transport parameters every connection starts with (handshake values of 03 §3.2), for
/// both client and server. Keep-alive is done with application `Ping`s (see
/// [`TransportConfig::keep_alive`]), so QUIC keep-alive is off.
pub fn handshake_transport_config(t: &Timeouts) -> quinn::TransportConfig {
    let mut c = quinn::TransportConfig::default();
    let idle = quinn::IdleTimeout::try_from(t.idle)
        .unwrap_or_else(|_| quinn::IdleTimeout::from(quinn::VarInt::from_u32(300_000)));
    c.max_idle_timeout(Some(idle))
        .max_concurrent_bidi_streams(handshake_params::MAX_BIDI.into())
        .max_concurrent_uni_streams(handshake_params::MAX_UNI.into())
        .stream_receive_window(handshake_params::STREAM_DATA.into())
        .receive_window(handshake_params::MAX_DATA.into())
        .keep_alive_interval(None)
        .datagram_receive_buffer_size(Some(handshake_params::MAX_DATAGRAM))
        .congestion_controller_factory(Arc::<crate::closing::UntilClosedConfig>::default());
    c
}

/// [`handshake_transport_config`] for connections inside TCP (03 §3.9): a fixed packet size. TCP
/// cuts packets as the path needs, so there is nothing to discover, and a loss says nothing about
/// their size.
pub fn tcp_transport_config(t: &Timeouts) -> quinn::TransportConfig {
    let mut c = handshake_transport_config(t);
    c.initial_mtu(crate::tcp::SEND_PACKET)
        .min_mtu(crate::tcp::SEND_PACKET)
        .mtu_discovery_config(None);
    c
}

/// A random per-install port in 49152–65535 (03 §3.1). The caller persists it.
pub fn random_install_port() -> u16 {
    let mut rng = crate::dial::SplitMix::from_entropy();
    let span = u64::from(INSTALL_PORT_RANGE.end() - INSTALL_PORT_RANGE.start()) + 1;
    INSTALL_PORT_RANGE.start() + crate::dial::Rng::below(&mut rng, span) as u16
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn install_port_in_range() {
        for _ in 0..100 {
            assert!(INSTALL_PORT_RANGE.contains(&random_install_port()));
        }
    }

    #[test]
    fn default_caps_are_v1() {
        let caps = default_caps();
        assert_eq!(caps.len(), 2);
        assert!(nibble_proto::message::check_caps(&caps).is_ok());
    }
}
