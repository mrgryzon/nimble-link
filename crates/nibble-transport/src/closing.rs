// SPDX-License-Identifier: GPL-3.0-or-later
//! Closing a connection that is sending. quinn 0.11 holds `CONNECTION_CLOSE` back while the
//! congestion window is full, and a closed connection takes no more ACKs, so the peer would never
//! hear of it and keep the session until the idle timeout (quinn issue 2785, fixed after 0.11.19;
//! this module can go then).

use std::any::Any;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use quinn::Connection;
use quinn::congestion::{Controller, ControllerFactory, ControllerMetrics, CubicConfig};
use quinn_proto::RttEstimator;

use crate::codes::CloseCode;

/// Above `u32::MAX`, quinn does not pace either.
const NO_LIMIT: u64 = 1 << 40;

/// quinn's default controller, without a limit once the connection closes. Nothing but the close
/// is sent then.
struct UntilClosed {
    inner: Box<dyn Controller>,
    closing: Arc<AtomicBool>,
}

#[derive(Default)]
pub(crate) struct UntilClosedConfig(Arc<CubicConfig>);

impl ControllerFactory for UntilClosedConfig {
    fn build(self: Arc<Self>, now: Instant, current_mtu: u16) -> Box<dyn Controller> {
        Box::new(UntilClosed {
            inner: self.0.clone().build(now, current_mtu),
            closing: Arc::default(),
        })
    }
}

impl Controller for UntilClosed {
    fn on_sent(&mut self, now: Instant, bytes: u64, last_packet_number: u64) {
        self.inner.on_sent(now, bytes, last_packet_number);
    }

    fn on_ack(
        &mut self,
        now: Instant,
        sent: Instant,
        bytes: u64,
        app_limited: bool,
        rtt: &RttEstimator,
    ) {
        self.inner.on_ack(now, sent, bytes, app_limited, rtt);
    }

    fn on_end_acks(
        &mut self,
        now: Instant,
        in_flight: u64,
        app_limited: bool,
        largest_packet_num_acked: Option<u64>,
    ) {
        self.inner
            .on_end_acks(now, in_flight, app_limited, largest_packet_num_acked);
    }

    fn on_congestion_event(
        &mut self,
        now: Instant,
        sent: Instant,
        is_persistent_congestion: bool,
        lost_bytes: u64,
    ) {
        self.inner
            .on_congestion_event(now, sent, is_persistent_congestion, lost_bytes);
    }

    fn on_mtu_update(&mut self, new_mtu: u16) {
        self.inner.on_mtu_update(new_mtu);
    }

    fn window(&self) -> u64 {
        if self.closing.load(Ordering::Relaxed) {
            NO_LIMIT
        } else {
            self.inner.window()
        }
    }

    fn metrics(&self) -> ControllerMetrics {
        self.inner.metrics()
    }

    /// The copy is for the same connection.
    fn clone_box(&self) -> Box<dyn Controller> {
        Box::new(Self {
            inner: self.inner.clone_box(),
            closing: self.closing.clone(),
        })
    }

    fn initial_window(&self) -> u64 {
        self.inner.initial_window()
    }

    fn into_any(self: Box<Self>) -> Box<dyn Any> {
        self
    }
}

/// Close `conn` and tell the peer, also in the middle of sending.
pub(crate) fn close(conn: &Connection, code: CloseCode) {
    if let Ok(c) = conn.congestion_state().into_any().downcast::<UntilClosed>() {
        c.closing.store(true, Ordering::Relaxed);
    }
    conn.close(code.varint(), code.reason());
}
