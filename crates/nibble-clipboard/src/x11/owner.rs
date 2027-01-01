// SPDX-License-Identifier: GPL-3.0-or-later
//! The event thread: XFixes notifications, serving our selection (TARGETS, text, INCR) and
//! `SelectionClear`. It never waits for another client: INCR sends are state machines advanced by
//! `PropertyNotify`, and everything that needs an answer from a foreign owner runs elsewhere.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};

use x11rb::connection::Connection;
use x11rb::protocol::Event;
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ChangeWindowAttributesAux, ConnectionExt as _, EventMask, PropMode, Property,
    SELECTION_NOTIFY_EVENT, SelectionNotifyEvent, SelectionRequestEvent, Window,
};
use x11rb::wrapper::ConnectionExt as _;
use x11rb::{CURRENT_TIME, NONE};

use super::{Inner, Job, Source};
use crate::backend::ClipboardEvent;
use crate::mime::SENSITIVE_HINT_VALUE;

/// An INCR transfer that has no activity for this long is dropped (dead requestor).
const TRANSFER_TIMEOUT: Duration = Duration::from_secs(5);
/// Most INCR transfers served at once; more requests are refused.
const MAX_TRANSFERS: usize = 16;

struct Transfer {
    requestor: Window,
    property: Atom,
    ty: Atom,
    data: Arc<[u8]>,
    offset: usize,
    last: Instant,
}

pub(super) struct EventThread {
    pub inner: Arc<Inner>,
    pub emit: Sender<ClipboardEvent>,
    pub jobs: Sender<Job>,
    /// XFixes events up to this request sequence predate the initial owner query.
    pub skip_until: u64,
}

impl EventThread {
    pub fn run(self) {
        let inner = self.inner.clone();
        let mut transfers: Vec<Transfer> = Vec::new();
        loop {
            let ev = inner.conn.wait_for_event_with_sequence();
            if inner.stop.load(Ordering::Acquire) {
                return;
            }
            match ev {
                Err(e) => {
                    let why = format!("X connection lost: {e}");
                    *inner.lost.lock().expect("lost mutex") = Some(why.clone());
                    let _ = self.emit.send(ClipboardEvent::Lost(why));
                    return;
                }
                Ok((ev, seq)) => self.handle(ev, seq, &mut transfers),
            }
            let before = transfers.len();
            transfers.retain(|t| t.last.elapsed() < TRANSFER_TIMEOUT);
            if transfers.len() != before {
                let _ = self.emit.send(ClipboardEvent::Failed(
                    "a requestor stopped reading an INCR transfer; dropped".into(),
                ));
            }
            inner.pending.store(transfers.len(), Ordering::Release);
        }
    }

    fn handle(&self, ev: Event, seq: u64, transfers: &mut Vec<Transfer>) {
        let inner = &self.inner;
        let a = &inner.atoms;
        match ev {
            Event::XfixesSelectionNotify(n) if n.selection == a.clipboard => {
                if seq <= self.skip_until {
                    return;
                }
                let job = if n.owner == NONE {
                    Job::Empty
                } else {
                    Job::Query
                };
                let _ = self.jobs.send(job);
            }
            Event::SelectionClear(c) if c.selection == a.clipboard && c.owner == inner.win => {
                let mut sh = inner.shared.lock().expect("shared mutex");
                // A clear older than our current ownership is the echo of an earlier takeover.
                if sh
                    .source
                    .as_ref()
                    .is_some_and(|s| c.time == CURRENT_TIME || c.time >= s.time)
                {
                    sh.source = None;
                    drop(sh);
                    let _ = self.emit.send(ClipboardEvent::Cancelled);
                }
            }
            Event::SelectionRequest(r) => self.request(r, transfers),
            Event::PropertyNotify(p) => {
                if p.window == inner.win && p.atom == a.ts_prop && p.state == Property::NEW_VALUE {
                    if let Some(w) = inner.shared.lock().expect("shared mutex").ts_waiter.take() {
                        let _ = w.send(p.time);
                    }
                } else if p.state == Property::DELETE {
                    self.advance(p.window, p.atom, transfers);
                }
            }
            Event::SelectionNotify(n) if n.selection == a.clipboard_manager => {
                if let Some(w) = inner
                    .shared
                    .lock()
                    .expect("shared mutex")
                    .save_waiter
                    .take()
                {
                    let _ = w.send(n.property != NONE);
                }
            }
            _ => {}
        }
    }

    fn request(&self, r: SelectionRequestEvent, transfers: &mut Vec<Transfer>) {
        let src = self
            .inner
            .shared
            .lock()
            .expect("shared mutex")
            .source
            .clone();
        let property = if r.property == NONE {
            r.target
        } else {
            r.property
        };
        let served = src.is_some_and(|s| {
            r.selection == self.inner.atoms.clipboard
                && (r.time == CURRENT_TIME || r.time >= s.time)
                && self.serve(&s, &r, property, transfers)
        });
        let reply = SelectionNotifyEvent {
            response_type: SELECTION_NOTIFY_EVENT,
            sequence: 0,
            time: r.time,
            requestor: r.requestor,
            selection: r.selection,
            target: r.target,
            property: if served { property } else { NONE },
        };
        let c = &self.inner.conn;
        let _ = c.send_event(false, r.requestor, EventMask::NO_EVENT, reply);
        let _ = c.flush();
    }

    /// Writes the value for `r.target` into the requestor's property. `true` if served.
    fn serve(
        &self,
        s: &Source,
        r: &SelectionRequestEvent,
        property: Atom,
        transfers: &mut Vec<Transfer>,
    ) -> bool {
        let a = &self.inner.atoms;
        let c = &self.inner.conn;
        let t = r.target;
        let set8 = |ty: Atom, data: &[u8]| {
            c.change_property8(PropMode::REPLACE, r.requestor, property, ty, data)
                .is_ok()
        };
        if t == a.targets {
            c.change_property32(
                PropMode::REPLACE,
                r.requestor,
                property,
                AtomEnum::ATOM,
                &s.targets(a),
            )
            .is_ok()
        } else if t == a.timestamp {
            c.change_property32(
                PropMode::REPLACE,
                r.requestor,
                property,
                AtomEnum::INTEGER,
                &[s.time],
            )
            .is_ok()
        } else if t == a.marker && s.marker.is_some() {
            set8(
                AtomEnum::STRING.into(),
                s.marker.as_deref().unwrap_or_default(),
            )
        } else if t == a.hint && s.sensitive {
            set8(AtomEnum::STRING.into(), SENSITIVE_HINT_VALUE.as_bytes())
        } else if s.body_targets(a).contains(&t) {
            let ty = if t == a.text { a.utf8_string } else { t };
            if s.data.len() <= self.inner.incr_threshold {
                set8(ty, &s.data)
            } else {
                self.start_incr(s, r, property, ty, transfers)
            }
        } else {
            false
        }
    }

    fn start_incr(
        &self,
        s: &Source,
        r: &SelectionRequestEvent,
        property: Atom,
        ty: Atom,
        transfers: &mut Vec<Transfer>,
    ) -> bool {
        let a = &self.inner.atoms;
        let c = &self.inner.conn;
        transfers.retain(|t| !(t.requestor == r.requestor && t.property == property));
        if transfers.len() >= MAX_TRANSFERS {
            return false;
        }
        // Listen for the requestor deleting the property before the first value is visible.
        let aux = ChangeWindowAttributesAux::new().event_mask(EventMask::PROPERTY_CHANGE);
        let size = u32::try_from(s.data.len()).unwrap_or(u32::MAX);
        let ok = c.change_window_attributes(r.requestor, &aux).is_ok()
            && c.change_property32(PropMode::REPLACE, r.requestor, property, a.incr, &[size])
                .is_ok();
        if ok {
            transfers.push(Transfer {
                requestor: r.requestor,
                property,
                ty,
                data: s.data.clone(),
                offset: 0,
                last: Instant::now(),
            });
        }
        ok
    }

    /// The requestor deleted `property`: send the next chunk (a zero-length one ends the transfer).
    fn advance(&self, win: Window, property: Atom, transfers: &mut Vec<Transfer>) {
        let Some(i) = transfers
            .iter()
            .position(|t| t.requestor == win && t.property == property)
        else {
            return;
        };
        let c = &self.inner.conn;
        let t = &mut transfers[i];
        let end = (t.offset + self.inner.incr_threshold).min(t.data.len());
        let chunk = &t.data[t.offset..end];
        let sent = c
            .change_property8(PropMode::REPLACE, win, property, t.ty, chunk)
            .is_ok();
        let _ = c.flush();
        t.offset = end;
        t.last = Instant::now();
        if chunk.is_empty() || !sent {
            transfers.remove(i);
            if !transfers.iter().any(|t| t.requestor == win) {
                let aux = ChangeWindowAttributesAux::new().event_mask(EventMask::NO_EVENT);
                let _ = c.change_window_attributes(win, &aux);
                let _ = c.flush();
            }
        }
    }
}
