// SPDX-License-Identifier: GPL-3.0-or-later
//! The selection requestor: reads TARGETS and text from the current owner (INCR included).
//!
//! Every [`Requestor`] has its own X connection and window, so a slow or hostile owner can only
//! stall the thread that waits for it, never the event thread that serves our own selection.

use std::sync::Arc;
use std::time::{Duration, Instant};

use x11rb::connection::Connection;
use x11rb::errors::ConnectionError;
use x11rb::protocol::Event;
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ConnectionExt as _, CreateWindowAux, EventMask, Property, Window, WindowClass,
};
use x11rb::rust_connection::RustConnection;
use x11rb::{COPY_FROM_PARENT, CURRENT_TIME, NONE};

use super::atoms::{Atoms, Names};
use crate::ClipboardError;

/// How long one step (SelectionNotify, one INCR chunk) may take.
pub(super) const STEP_TIMEOUT: Duration = Duration::from_secs(2);
/// Upper bound of a whole read, however many chunks arrive.
const TOTAL_TIMEOUT: Duration = Duration::from_secs(20);
/// Most atoms accepted from a TARGETS list.
const MAX_TARGETS: u32 = 1024;

pub(super) enum FetchError {
    /// The owner refused the conversion (or vanished).
    Refused,
    Timeout,
    TooLarge,
    Conn(String),
}

impl From<ConnectionError> for FetchError {
    fn from(e: ConnectionError) -> Self {
        Self::Conn(e.to_string())
    }
}

impl From<x11rb::errors::ReplyError> for FetchError {
    fn from(e: x11rb::errors::ReplyError) -> Self {
        Self::Conn(e.to_string())
    }
}

impl FetchError {
    pub fn into_clipboard(self, max_bytes: usize) -> ClipboardError {
        match self {
            Self::Refused => ClipboardError::NoText,
            Self::Timeout => {
                ClipboardError::Backend("selection owner did not answer in time".into())
            }
            Self::TooLarge => ClipboardError::TooLarge { max_bytes },
            Self::Conn(e) => ClipboardError::Lost(e),
        }
    }
}

pub(super) struct Requestor {
    conn: RustConnection,
    win: Window,
    atoms: Arc<Atoms>,
    pub names: Arc<Names>,
}

fn long_len(bytes: usize) -> u32 {
    u32::try_from(bytes.div_ceil(4)).unwrap_or(u32::MAX >> 2)
}

impl Requestor {
    pub fn connect(
        display: Option<&str>,
        atoms: Arc<Atoms>,
        names: Arc<Names>,
    ) -> Result<Self, ClipboardError> {
        let (conn, screen) = RustConnection::connect(display)
            .map_err(|e| ClipboardError::Backend(format!("cannot connect to X: {e}")))?;
        let root = conn.setup().roots[screen].root;
        let win = conn.generate_id().map_err(be)?;
        conn.create_window(
            COPY_FROM_PARENT as u8,
            win,
            root,
            0,
            0,
            1,
            1,
            0,
            WindowClass::INPUT_OUTPUT,
            0,
            &CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE),
        )
        .map_err(be)?;
        conn.flush().map_err(be)?;
        Ok(Self {
            conn,
            win,
            atoms,
            names,
        })
    }

    /// Polls until `f` returns `Some` or `deadline` passes.
    fn wait<T>(
        &self,
        deadline: Instant,
        mut f: impl FnMut(Event) -> Option<T>,
    ) -> Result<Option<T>, ConnectionError> {
        loop {
            while let Some(ev) = self.conn.poll_for_event()? {
                if let Some(t) = f(ev) {
                    return Ok(Some(t));
                }
            }
            if Instant::now() >= deadline {
                return Ok(None);
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// Asks the owner to convert the CLIPBOARD to `target`; the result is in our property.
    fn convert(&self, target: Atom) -> Result<(), FetchError> {
        let a = &self.atoms;
        self.conn.delete_property(self.win, a.req_prop)?;
        // Discard leftovers of an earlier, timed-out request.
        while self.conn.poll_for_event()?.is_some() {}
        self.conn
            .convert_selection(self.win, a.clipboard, target, a.req_prop, CURRENT_TIME)?;
        self.conn.flush()?;
        let (win, sel) = (self.win, a.clipboard);
        let got = self.wait(Instant::now() + STEP_TIMEOUT, |ev| match ev {
            Event::SelectionNotify(n)
                if n.requestor == win && n.selection == sel && n.target == target =>
            {
                Some(n.property)
            }
            _ => None,
        })?;
        match got {
            None => {
                let _ = self.conn.delete_property(self.win, a.req_prop);
                let _ = self.conn.flush();
                Err(FetchError::Timeout)
            }
            Some(p) if p == NONE => Err(FetchError::Refused),
            Some(_) => Ok(()),
        }
    }

    /// The owner window of the CLIPBOARD (`NONE`: nobody).
    pub fn owner(&self) -> Result<Window, FetchError> {
        let c = self.conn.get_selection_owner(self.atoms.clipboard)?;
        Ok(c.reply()?.owner)
    }

    /// The owner's TARGETS as atoms. `Ok(None)`: no owner, or it does not answer TARGETS.
    pub fn query_targets(&self) -> Result<Option<Vec<Atom>>, FetchError> {
        let a = &self.atoms;
        if self.owner()? == NONE {
            return Ok(None);
        }
        match self.convert(a.targets) {
            Ok(()) => {}
            Err(FetchError::Refused) => return Ok(None),
            Err(e) => return Err(e),
        }
        let r = self
            .conn
            .get_property(true, self.win, a.req_prop, AtomEnum::ANY, 0, MAX_TARGETS)?
            .reply()?;
        if r.format != 32 {
            return Ok(None);
        }
        Ok(Some(r.value32().map(Iterator::collect).unwrap_or_default()))
    }

    /// TARGETS as names with the pure protocol targets removed (they are not MIME types).
    pub fn query_target_names(&self) -> Result<Option<Vec<(Atom, String)>>, FetchError> {
        let Some(atoms) = self.query_targets()? else {
            return Ok(None);
        };
        let a = &self.atoms;
        Ok(Some(
            atoms
                .into_iter()
                .filter(|t| ![a.targets, a.timestamp, a.multiple, a.save_targets].contains(t))
                .filter_map(|t| self.names.get(&self.conn, t).map(|n| (t, n)))
                .collect(),
        ))
    }

    /// Reads the CLIPBOARD converted to `target`, at most `max` bytes, INCR included.
    pub fn fetch(&self, target: Atom, max: usize) -> Result<Vec<u8>, FetchError> {
        let a = &self.atoms;
        let started = Instant::now();
        self.convert(target)?;
        let r = self
            .conn
            .get_property(
                false,
                self.win,
                a.req_prop,
                AtomEnum::ANY,
                0,
                long_len(max.saturating_add(1)),
            )?
            .reply()?;
        if r.type_ != a.incr {
            let too_big = r.bytes_after > 0 || r.value.len() > max;
            self.conn.delete_property(self.win, a.req_prop)?;
            self.conn.flush()?;
            if too_big {
                return Err(FetchError::TooLarge);
            }
            return Ok(r.value);
        }
        // INCR: deleting the property starts the transfer; each chunk is a new value that we
        // read and delete. A zero-length chunk ends it.
        let mut out: Vec<u8> = Vec::new();
        self.conn.delete_property(self.win, a.req_prop)?;
        self.conn.flush()?;
        let (win, prop) = (self.win, a.req_prop);
        let mut last = Instant::now();
        loop {
            let deadline = (last + STEP_TIMEOUT).min(started + TOTAL_TIMEOUT);
            let woke = self.wait(deadline, |ev| match ev {
                Event::PropertyNotify(p)
                    if p.window == win && p.atom == prop && p.state == Property::NEW_VALUE =>
                {
                    Some(())
                }
                _ => None,
            })?;
            if woke.is_none() {
                let _ = self.conn.delete_property(self.win, prop);
                let _ = self.conn.flush();
                return Err(FetchError::Timeout);
            }
            let remaining = max - out.len();
            let r = self
                .conn
                .get_property(
                    true,
                    self.win,
                    prop,
                    AtomEnum::ANY,
                    0,
                    long_len(remaining.saturating_add(1)),
                )?
                .reply()?;
            if r.type_ == NONE {
                continue; // a stale notification
            }
            last = Instant::now();
            if r.value.is_empty() && r.bytes_after == 0 {
                return Ok(out);
            }
            if r.bytes_after > 0 || r.value.len() > remaining {
                // Abort: the property is already deleted and we stop asking for more.
                let _ = self.conn.delete_property(self.win, prop);
                let _ = self.conn.flush();
                return Err(FetchError::TooLarge);
            }
            out.extend_from_slice(&r.value);
        }
    }
}

fn be<E: std::fmt::Display>(e: E) -> ClipboardError {
    ClipboardError::Backend(e.to_string())
}
