// SPDX-License-Identifier: GPL-3.0-or-later
//! The sending side of the event channel for threads and tasks that must never wait for the
//! consumer: the daemon may be waiting for an answer from that same thread.

use tokio::sync::mpsc;
use tokio::sync::mpsc::error::TrySendError;

use crate::backend::ClipboardEvent;

/// Sends events without waiting. While the channel is full only the newest `Selection` is kept,
/// and the informational events are dropped.
pub(crate) struct Outbox {
    tx: mpsc::Sender<ClipboardEvent>,
    pending: Option<ClipboardEvent>,
}

impl Outbox {
    pub(crate) fn new(tx: mpsc::Sender<ClipboardEvent>) -> Self {
        Self { tx, pending: None }
    }

    /// The channel, for a caller that can wait for room.
    pub(crate) fn sender(&self) -> mpsc::Sender<ClipboardEvent> {
        self.tx.clone()
    }

    /// Queues `ev` after the pending event.
    pub(crate) fn push(&mut self, ev: ClipboardEvent) {
        self.flush();
        let rest = if self.pending.is_some() {
            Some(ev)
        } else {
            self.try_send(ev)
        };
        if let Some(ev @ ClipboardEvent::Selection(_)) = rest {
            self.pending = Some(ev);
        }
    }

    /// Sends the pending event if there is room. The owner calls it again while
    /// [`has_pending`](Self::has_pending).
    pub(crate) fn flush(&mut self) {
        if let Some(ev) = self.pending.take() {
            self.pending = self.try_send(ev);
        }
    }

    pub(crate) fn has_pending(&self) -> bool {
        self.pending.is_some()
    }

    pub(crate) fn take_pending(&mut self) -> Option<ClipboardEvent> {
        self.pending.take()
    }

    /// Gives the event back if the channel is full.
    fn try_send(&self, ev: ClipboardEvent) -> Option<ClipboardEvent> {
        match self.tx.try_send(ev) {
            Ok(()) | Err(TrySendError::Closed(_)) => None,
            Err(TrySendError::Full(ev)) => Some(ev),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SelectionEvent;

    fn sel(n: usize) -> ClipboardEvent {
        ClipboardEvent::Selection(SelectionEvent::new(vec![n.to_string()], false))
    }

    #[test]
    fn full_channel_keeps_only_the_newest_selection() {
        let (tx, mut rx) = mpsc::channel(2);
        let mut o = Outbox::new(tx);
        for n in 0..10 {
            o.push(sel(n));
            o.push(ClipboardEvent::Cancelled);
        }
        assert!(o.has_pending());
        assert_eq!(rx.try_recv().unwrap(), sel(0));
        assert_eq!(rx.try_recv().unwrap(), ClipboardEvent::Cancelled);
        assert!(rx.try_recv().is_err());
        o.flush();
        assert!(!o.has_pending());
        assert_eq!(rx.try_recv().unwrap(), sel(9));
    }

    #[test]
    fn pending_goes_out_before_a_newer_event() {
        let (tx, mut rx) = mpsc::channel(2);
        let mut o = Outbox::new(tx);
        for n in 0..3 {
            o.push(sel(n));
        }
        for n in 0..2 {
            assert_eq!(rx.try_recv().unwrap(), sel(n));
        }
        o.push(sel(3));
        assert_eq!(rx.try_recv().unwrap(), sel(2));
        assert_eq!(rx.try_recv().unwrap(), sel(3));
    }
}
