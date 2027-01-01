// SPDX-License-Identifier: GPL-3.0-or-later
//! Structured input for the pairing state machines: an `arbitrary` mirror of
//! `nibble_core::pairing::sim::Step`, run through the simulation, which asserts the invariants
//! (docs/protocol/02 §2.2–2.4 and §2.7, ADR 0010 decision 4):
//! - no panic in the responder or initiator machine;
//! - nothing identifying is sent by R before `mac_I` verified (only a generic `PairReject`);
//! - `PairAccept` only for a valid `mac_I` under the current secret, each secret accepted at most
//!   once, at most one success per window;
//! - R stores only after `PairAccept` and a following `PairComplete`; I stores only after a
//!   genuine `PairAccept` (not injected, replayed or spliced);
//! - at most `max_connections` pairing connections; a failure never replaces `s`;
//! - a code is used up by exactly one wrong `mac_I`, and the third one closes the window.

use arbitrary::Arbitrary;
use nibble_core::pairing::PairingPolicy;
use nibble_core::pairing::sim::{self, FrameSel, MacSel, ShareSel, Step};

/// An injected MAC.
#[derive(Arbitrary, Debug, Clone, Copy)]
pub enum FMac {
    Random(u8),
    WrongSecret,
    Replay,
    Short,
}

/// An injected PAKE share.
#[derive(Arbitrary, Debug, Clone, Copy)]
pub enum FShare {
    Random(u8),
    Attacker,
    Replay,
    Short,
}

/// An injected frame.
#[derive(Arbitrary, Debug, Clone)]
pub enum FFrame {
    Request {
        v: u32,
        mac: FMac,
        name_len: u8,
        disc_len: u8,
    },
    Accept {
        mac: FMac,
        disc_len: u8,
    },
    Complete,
    Reject(i32),
    Empty,
    CodeRequest {
        v: u32,
        share: FShare,
    },
    Share(FShare),
    Confirm(FMac),
    CodeComplete(u8),
}

/// One step.
#[derive(Arbitrary, Debug, Clone)]
pub enum FStep {
    Open,
    Cancel,
    Advance(u16),
    Connect { client: u8, spliced: bool },
    Deliver { conn: u8, to_r: bool },
    Flush { conn: u8 },
    Drop { conn: u8, to_r: bool },
    Inject { conn: u8, to_r: bool, frame: FFrame },
    Kill { conn: u8 },
    CancelInitiator { conn: u8 },
    StoreFails(bool),
    OpenCode,
}

/// A scenario.
#[derive(Arbitrary, Debug, Clone)]
pub struct PairingScenario {
    pub steps: Vec<FStep>,
}

fn mac(m: FMac) -> MacSel {
    match m {
        FMac::Random(b) => MacSel::Random(b),
        FMac::WrongSecret => MacSel::WrongSecret,
        FMac::Replay => MacSel::Replay,
        FMac::Short => MacSel::Short,
    }
}

fn share(s: FShare) -> ShareSel {
    match s {
        FShare::Random(b) => ShareSel::Random(b),
        FShare::Attacker => ShareSel::Attacker,
        FShare::Replay => ShareSel::Replay,
        FShare::Short => ShareSel::Short,
    }
}

fn frame(f: &FFrame) -> FrameSel {
    match f {
        FFrame::Request {
            v,
            mac: m,
            name_len,
            disc_len,
        } => FrameSel::Request {
            v: *v,
            mac: mac(*m),
            name_len: *name_len,
            disc_len: *disc_len,
        },
        FFrame::Accept { mac: m, disc_len } => FrameSel::Accept {
            mac: mac(*m),
            disc_len: *disc_len,
        },
        FFrame::Complete => FrameSel::Complete,
        FFrame::Reject(r) => FrameSel::Reject(*r),
        FFrame::Empty => FrameSel::Empty,
        FFrame::CodeRequest { v, share: s } => FrameSel::CodeRequest {
            v: *v,
            share: share(*s),
        },
        FFrame::Share(s) => FrameSel::Share(share(*s)),
        FFrame::Confirm(m) => FrameSel::Confirm(mac(*m)),
        FFrame::CodeComplete(n) => FrameSel::CodeComplete(*n),
    }
}

fn step(s: &FStep) -> Step {
    match s {
        FStep::Open => Step::Open,
        FStep::Cancel => Step::Cancel,
        FStep::Advance(t) => Step::Advance(*t),
        FStep::Connect { client, spliced } => Step::Connect {
            client: *client,
            spliced: *spliced,
        },
        FStep::Deliver { conn, to_r } => Step::Deliver {
            conn: *conn,
            to_r: *to_r,
        },
        FStep::Flush { conn } => Step::Flush { conn: *conn },
        FStep::Drop { conn, to_r } => Step::Drop {
            conn: *conn,
            to_r: *to_r,
        },
        FStep::Inject {
            conn,
            to_r,
            frame: f,
        } => Step::Inject {
            conn: *conn,
            to_r: *to_r,
            frame: frame(f),
        },
        FStep::Kill { conn } => Step::Kill { conn: *conn },
        FStep::CancelInitiator { conn } => Step::CancelInitiator { conn: *conn },
        FStep::StoreFails(b) => Step::StoreFails(*b),
        FStep::OpenCode => Step::OpenCode,
    }
}

/// Run the scenario (panics on an invariant violation).
pub fn run(s: &PairingScenario) {
    let steps: Vec<Step> = s.steps.iter().take(sim::MAX_STEPS).map(step).collect();
    sim::run(PairingPolicy::default(), &steps);
}
