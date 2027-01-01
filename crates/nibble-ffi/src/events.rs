// SPDX-License-Identifier: GPL-3.0-or-later
//! Status, pairing and diagnostic events, and their mapping from the core's.

use std::fmt;

use nibble_core as core;
use nibble_core::pairing::{self, InitiatorEvent, ResponderEvent};
use nibble_proto::v1 as proto;
use nibble_sync::engine::{Event as SyncEvent, LocalSkip};

use crate::{DeviceKind, ItemId, PairingDevice, SkipReason};

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum CoreStatus {
    Started {
        local_address: String,
        /// False: the per-install port was busy and an ephemeral one is used.
        per_install_port: bool,
    },
    StartFailed {
        error: String,
    },
    /// Running, with nothing bound (`ListenPolicy`); `Started` follows when it opens.
    Silent,
    Stopped,
}

impl From<core::CoreStatus> for CoreStatus {
    fn from(s: core::CoreStatus) -> Self {
        match s {
            core::CoreStatus::Started {
                local_addr,
                per_install_port,
            } => Self::Started {
                local_address: local_addr.to_string(),
                per_install_port,
            },
            core::CoreStatus::StartFailed { error } => Self::StartFailed { error },
            core::CoreStatus::Silent => Self::Silent,
            core::CoreStatus::Stopped => Self::Stopped,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum RejectReason {
    Unspecified,
    AuthFailed,
    UnsupportedVersion,
    BadRequest,
    Cancelled,
}

impl From<proto::PairRejectReason> for RejectReason {
    fn from(r: proto::PairRejectReason) -> Self {
        match r {
            proto::PairRejectReason::Unspecified => Self::Unspecified,
            proto::PairRejectReason::AuthFailed => Self::AuthFailed,
            proto::PairRejectReason::UnsupportedVersion => Self::UnsupportedVersion,
            proto::PairRejectReason::BadRequest => Self::BadRequest,
            proto::PairRejectReason::Cancelled => Self::Cancelled,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum WindowEnd {
    Paired,
    Expired,
    Cancelled,
    Replaced,
    Incomplete,
    Failures,
}

impl From<pairing::WindowEnd> for WindowEnd {
    fn from(w: pairing::WindowEnd) -> Self {
        match w {
            pairing::WindowEnd::Paired => Self::Paired,
            pairing::WindowEnd::Expired => Self::Expired,
            pairing::WindowEnd::Cancelled => Self::Cancelled,
            pairing::WindowEnd::Replaced => Self::Replaced,
            pairing::WindowEnd::Incomplete => Self::Incomplete,
            pairing::WindowEnd::Failures => Self::Failures,
        }
    }
}

/// Why an accepted pairing attempt failed on the side that showed the link.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum ResponderFailure {
    Timeout,
    PeerRejected,
    BadFrame,
    ConnectionLost,
    StoreFailed,
    Cancelled,
}

impl From<pairing::ResponderFailure> for ResponderFailure {
    fn from(f: pairing::ResponderFailure) -> Self {
        match f {
            pairing::ResponderFailure::Timeout => Self::Timeout,
            pairing::ResponderFailure::PeerRejected => Self::PeerRejected,
            pairing::ResponderFailure::BadFrame => Self::BadFrame,
            pairing::ResponderFailure::ConnectionLost => Self::ConnectionLost,
            pairing::ResponderFailure::StoreFailed => Self::StoreFailed,
            pairing::ResponderFailure::Cancelled => Self::Cancelled,
        }
    }
}

/// Why pairing from a link failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum PairFailure {
    InvalidLink,
    OwnLink,
    NotOnNetwork,
    Unreachable,
    WrongDevice,
    Rejected {
        reason: Option<RejectReason>,
    },
    /// The other device shows a new code now, unless that was its third.
    WrongCode,
    /// The code expired or was used up, or the other device is busy.
    CodeGone,
    /// The other device shows a QR code or link, or is too old for codes.
    CodeUnsupported,
    ResponderAuthFailed,
    BadResponse,
    Timeout,
    ConnectionLost,
    StoreFailed,
    Cancelled,
}

impl From<pairing::PairFailure> for PairFailure {
    fn from(f: pairing::PairFailure) -> Self {
        use pairing::PairFailure as F;
        match f {
            F::InvalidLink(_) => Self::InvalidLink,
            F::OwnLink => Self::OwnLink,
            F::NotOnNetwork => Self::NotOnNetwork,
            F::Unreachable => Self::Unreachable,
            F::WrongDevice => Self::WrongDevice,
            F::Rejected { reason } => Self::Rejected {
                reason: reason.map(Into::into),
            },
            F::WrongCode => Self::WrongCode,
            F::CodeGone => Self::CodeGone,
            F::CodeUnsupported => Self::CodeUnsupported,
            F::ResponderAuthFailed => Self::ResponderAuthFailed,
            F::BadResponse => Self::BadResponse,
            F::Timeout => Self::Timeout,
            F::ConnectionLost => Self::ConnectionLost,
            F::StoreFailed => Self::StoreFailed,
            F::Cancelled => Self::Cancelled,
        }
    }
}

/// A finished pairing: the user compares both short fingerprints on both screens.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct PairedInfo {
    pub device_id: String,
    /// **Untrusted** (from the peer).
    pub name: String,
    pub kind: DeviceKind,
    pub peer_fingerprint_short: String,
    pub own_fingerprint_short: String,
    /// False: the other device may not have stored us; check its screen.
    pub peer_confirmed: bool,
}

impl From<&pairing::PairedInfo> for PairedInfo {
    fn from(i: &pairing::PairedInfo) -> Self {
        Self {
            device_id: i.peer.pk.device_id().to_string(),
            name: i.peer.name.clone(),
            kind: i.peer.kind.into(),
            peer_fingerprint_short: i.peer_fingerprint.short(),
            own_fingerprint_short: i.own_fingerprint.short(),
            peer_confirmed: i.peer_confirmed,
        }
    }
}

/// Pairing progress. The link (`uri`) and the `code` are **secrets**: never log them;
/// `toString()` does not show them.
#[derive(Clone, PartialEq, Eq, uniffi::Enum)]
#[uniffi::export(Debug)]
pub enum PairingUpdate {
    /// Show `uri` as QR code and link.
    WindowOpened {
        uri: String,
        expires_in_secs: u64,
    },
    /// The link was replaced.
    NewUri {
        uri: String,
    },
    /// Show the 8-digit `code`. Sent again with `renewed` when a wrong attempt used it up.
    Code {
        /// `1234 5678`.
        code: String,
        /// Where to reach us, most likely first, for typing on the other device.
        addresses: Vec<String>,
        expires_in_secs: u64,
        renewed: bool,
    },
    WindowFailed {
        error: String,
        /// The lockout after too many wrong codes: when a code can be shown again.
        retry_in_secs: Option<u64>,
    },
    WindowClosed {
        reason: WindowEnd,
    },
    /// A request from the other device was refused.
    Rejected {
        reason: RejectReason,
    },
    /// The other device proved it has the link.
    PeerAuthenticated {
        device_id: String,
    },
    Paired {
        info: PairedInfo,
    },
    Failed {
        reason: ResponderFailure,
    },
    /// A device that shows a code, new or changed, while browsing is on. **Untrusted.**
    DeviceFound {
        device: PairingDevice,
    },
    DeviceLost {
        instance: String,
    },
    InitiatorConnected {
        handle: u64,
        device_id: String,
    },
    InitiatorAuthenticated {
        handle: u64,
        device_id: String,
    },
    InitiatorSucceeded {
        handle: u64,
        info: PairedInfo,
    },
    InitiatorFailed {
        handle: u64,
        reason: PairFailure,
        suggest_fresh_code: bool,
    },
}

impl fmt::Debug for PairingUpdate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::WindowOpened {
                expires_in_secs, ..
            } => write!(
                f,
                "WindowOpened {{ uri: <redacted>, expires_in_secs: {expires_in_secs} }}"
            ),
            Self::NewUri { .. } => f.write_str("NewUri { uri: <redacted> }"),
            Self::Code {
                addresses,
                expires_in_secs,
                renewed,
                ..
            } => write!(
                f,
                "Code {{ code: <redacted>, addresses: {addresses:?}, \
                 expires_in_secs: {expires_in_secs}, renewed: {renewed} }}"
            ),
            Self::WindowFailed {
                error,
                retry_in_secs,
            } => write!(
                f,
                "WindowFailed {{ error: {error:?}, retry_in_secs: {retry_in_secs:?} }}"
            ),
            // The name is a stranger's: not for a log.
            Self::DeviceFound { device } => {
                write!(f, "DeviceFound {{ instance: {} }}", device.instance)
            }
            Self::DeviceLost { instance } => write!(f, "DeviceLost {{ instance: {instance} }}"),
            Self::WindowClosed { reason } => write!(f, "WindowClosed {{ reason: {reason:?} }}"),
            Self::Rejected { reason } => write!(f, "Rejected {{ reason: {reason:?} }}"),
            Self::PeerAuthenticated { device_id } => {
                write!(f, "PeerAuthenticated {{ device_id: {device_id} }}")
            }
            Self::Paired { info } => write!(f, "Paired {{ info: {info:?} }}"),
            Self::Failed { reason } => write!(f, "Failed {{ reason: {reason:?} }}"),
            Self::InitiatorConnected { handle, device_id } => write!(
                f,
                "InitiatorConnected {{ handle: {handle}, device_id: {device_id} }}"
            ),
            Self::InitiatorAuthenticated { handle, device_id } => write!(
                f,
                "InitiatorAuthenticated {{ handle: {handle}, device_id: {device_id} }}"
            ),
            Self::InitiatorSucceeded { handle, info } => write!(
                f,
                "InitiatorSucceeded {{ handle: {handle}, info: {info:?} }}"
            ),
            Self::InitiatorFailed {
                handle,
                reason,
                suggest_fresh_code,
            } => write!(
                f,
                "InitiatorFailed {{ handle: {handle}, reason: {reason:?}, \
                 suggest_fresh_code: {suggest_fresh_code} }}"
            ),
        }
    }
}

impl PairingUpdate {
    /// `None` for updates a UI has no use for.
    pub(crate) fn from_core(u: core::PairingUpdate) -> Option<Self> {
        Some(match u {
            core::PairingUpdate::WindowOpened { uri, expires_in } => Self::WindowOpened {
                uri: uri.expose().to_owned(),
                expires_in_secs: expires_in.as_secs(),
            },
            core::PairingUpdate::WindowFailed { error, retry_in } => Self::WindowFailed {
                error,
                // Rounded up: not one second too early.
                retry_in_secs: retry_in.map(|d| d.as_secs() + u64::from(d.subsec_nanos() > 0)),
            },
            core::PairingUpdate::Code {
                code,
                addrs,
                expires_in,
                renewed,
            } => Self::Code {
                code: code.to_display().as_str().to_owned(),
                addresses: addrs.iter().map(ToString::to_string).collect(),
                expires_in_secs: expires_in.as_secs(),
                renewed,
            },
            core::PairingUpdate::DeviceFound(d) => Self::DeviceFound { device: d.into() },
            core::PairingUpdate::DeviceLost { instance } => Self::DeviceLost {
                instance: instance.to_string(),
            },
            core::PairingUpdate::Responder(e) => match e {
                // The core sends `PairingUpdate::WindowOpened`, which has the link.
                ResponderEvent::WindowOpened { .. } => return None,
                ResponderEvent::Refused { .. } => return None,
                ResponderEvent::NewCode { .. } => return None,
                ResponderEvent::Rejected { reason, .. } => Self::Rejected {
                    reason: reason.into(),
                },
                ResponderEvent::Authenticated { peer, .. } => Self::PeerAuthenticated {
                    device_id: peer.device_id().to_string(),
                },
                ResponderEvent::Paired { info, .. } => Self::Paired {
                    info: (&*info).into(),
                },
                ResponderEvent::Failed { reason, .. } => Self::Failed {
                    reason: reason.into(),
                },
                ResponderEvent::WindowClosed { reason, .. } => Self::WindowClosed {
                    reason: reason.into(),
                },
            },
            core::PairingUpdate::Initiator { handle, event } => {
                let handle = handle.0;
                match event {
                    InitiatorEvent::Connected { peer } => Self::InitiatorConnected {
                        handle,
                        device_id: peer.to_string(),
                    },
                    InitiatorEvent::Authenticated { peer } => Self::InitiatorAuthenticated {
                        handle,
                        device_id: peer.to_string(),
                    },
                    InitiatorEvent::Finished(Ok(info)) => Self::InitiatorSucceeded {
                        handle,
                        info: (&*info).into(),
                    },
                    InitiatorEvent::Finished(Err(e)) => Self::InitiatorFailed {
                        handle,
                        suggest_fresh_code: e.suggest_fresh_code(),
                        reason: e.into(),
                    },
                }
            }
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum SessionEnd {
    Replaced,
    PeerClosed,
    LocalClosed,
    ControlStreamEnded,
    TimedOut,
    /// The peer does not (or no longer) have us paired.
    PinRejected,
    Error,
}

impl From<core::SessionEnd> for SessionEnd {
    fn from(e: core::SessionEnd) -> Self {
        match e {
            core::SessionEnd::Replaced => Self::Replaced,
            core::SessionEnd::PeerClosed(_) => Self::PeerClosed,
            core::SessionEnd::LocalClosed(_) => Self::LocalClosed,
            core::SessionEnd::ControlStreamEnded => Self::ControlStreamEnded,
            core::SessionEnd::TimedOut => Self::TimedOut,
            core::SessionEnd::PinRejected => Self::PinRejected,
            core::SessionEnd::Error => Self::Error,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum PinFailureKind {
    UnknownClient,
    WrongServerKey,
    RejectedByPeer,
}

impl From<core::PinFailure> for PinFailureKind {
    fn from(p: core::PinFailure) -> Self {
        match p {
            core::PinFailure::UnknownClient => Self::UnknownClient,
            core::PinFailure::WrongServerKey => Self::WrongServerKey,
            core::PinFailure::RejectedByPeer => Self::RejectedByPeer,
        }
    }
}

/// The diagnostic events the app acts on. The rest of the core's are covered by its log lines.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum DiagnosticEvent {
    SessionUp {
        peer: String,
        remote: String,
        we_dialed: bool,
    },
    SessionDown {
        peer: String,
        reason: SessionEnd,
    },
    PinFailed {
        peer: Option<String>,
        remote: String,
        kind: PinFailureKind,
    },
    PeerClockAhead {
        peer: String,
        skew_secs: u64,
    },
    StorageProblem {
        problem: String,
    },
    /// The removed peer would come back after a restart.
    UnpairNotPersisted {
        peer: String,
        problem: String,
    },
    LocalItemCreated {
        id: ItemId,
        /// The connected peers it is offered to: those that take this item.
        offered: u32,
    },
    LocalSkipped {
        reason: SkipReason,
    },
}

fn sync_id(id: nibble_sync::DeviceId) -> String {
    core::DeviceId::from_bytes(&id.0).map_or_else(String::new, |d| d.to_string())
}

impl DiagnosticEvent {
    pub(crate) fn from_core(e: core::DiagnosticEvent) -> Option<Self> {
        Some(match e {
            core::DiagnosticEvent::Sync(e) => return Self::from_sync(e),
            core::DiagnosticEvent::SessionUp {
                peer,
                remote,
                we_dialed,
            } => Self::SessionUp {
                peer: peer.to_string(),
                remote: remote.to_string(),
                we_dialed,
            },
            core::DiagnosticEvent::SessionDown { peer, reason } => Self::SessionDown {
                peer: peer.to_string(),
                reason: reason.into(),
            },
            core::DiagnosticEvent::PinFailure { peer, remote, kind } => Self::PinFailed {
                peer: peer.map(|p| p.to_string()),
                remote: remote.to_string(),
                kind: kind.into(),
            },
            core::DiagnosticEvent::Storage { problem } => Self::StorageProblem { problem },
            core::DiagnosticEvent::UnpairNotPersisted { peer, problem } => {
                Self::UnpairNotPersisted {
                    peer: peer.to_string(),
                    problem,
                }
            }
        })
    }

    fn from_sync(e: SyncEvent) -> Option<Self> {
        Some(match e {
            SyncEvent::LocalItemCreated { id, offered } => Self::LocalItemCreated {
                id: core::ItemId::from(id).into(),
                offered,
            },
            SyncEvent::LocalSkipped { reason } => Self::LocalSkipped {
                reason: match reason {
                    LocalSkip::Empty => SkipReason::Empty,
                    LocalSkip::OwnWrite => SkipReason::OwnWrite,
                    LocalSkip::NotText => SkipReason::NotText,
                    LocalSkip::NotImage => SkipReason::NotAnImage,
                    LocalSkip::ImagesOff => SkipReason::ImagesOff,
                    LocalSkip::Echo => SkipReason::Echo,
                    LocalSkip::PairingUri => SkipReason::PairingUri,
                    LocalSkip::Sensitive => SkipReason::Sensitive,
                    LocalSkip::TooLarge { size } => SkipReason::TooLarge { size },
                    LocalSkip::CounterExhausted => SkipReason::CounterExhausted,
                },
            },
            SyncEvent::PeerClockAhead { peer, skew_secs } => Self::PeerClockAhead {
                peer: sync_id(peer),
                skew_secs,
            },
            SyncEvent::OfferDecided { .. }
            | SyncEvent::NotOffered { .. }
            | SyncEvent::AckReceived { .. }
            | SyncEvent::AckIgnored { .. } => return None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_pairing_link_is_never_shown() {
        let uri = "nibble://pair?k=abc&s=topsecret".to_owned();
        for u in [
            PairingUpdate::WindowOpened {
                uri: uri.clone(),
                expires_in_secs: 120,
            },
            PairingUpdate::NewUri { uri: uri.clone() },
        ] {
            let s = format!("{u:?} {u:#?}");
            assert!(s.contains("<redacted>"), "{s}");
            assert!(!s.contains("topsecret") && !s.contains("nibble://"), "{s}");
        }
    }

    #[test]
    fn the_pairing_code_is_never_shown() {
        let u = PairingUpdate::Code {
            code: "1234 5678".into(),
            addresses: vec!["192.0.2.1:5".into()],
            expires_in_secs: 120,
            renewed: false,
        };
        let s = format!("{u:?} {u:#?}");
        assert!(s.contains("<redacted>"), "{s}");
        assert!(!s.contains("1234") && !s.contains("5678"), "{s}");
    }

    #[test]
    fn sync_events_map_to_what_the_app_acts_on() {
        let skipped = core::DiagnosticEvent::Sync(SyncEvent::LocalSkipped {
            reason: LocalSkip::Echo,
        });
        assert_eq!(
            DiagnosticEvent::from_core(skipped),
            Some(DiagnosticEvent::LocalSkipped {
                reason: SkipReason::Echo
            })
        );
        let ignored = core::DiagnosticEvent::Sync(SyncEvent::AckIgnored {
            peer: nibble_sync::DeviceId([1; 16]),
        });
        assert_eq!(DiagnosticEvent::from_core(ignored), None);
    }
}
