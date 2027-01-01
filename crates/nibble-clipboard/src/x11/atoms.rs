// SPDX-License-Identifier: GPL-3.0-or-later
//! Interned atoms and an atom-name cache shared by the backend's connections.

use std::collections::HashMap;
use std::sync::Mutex;

use x11rb::connection::Connection;
use x11rb::errors::ReplyError;
use x11rb::protocol::xproto::{Atom, ConnectionExt as _};

use crate::mime::{IMAGE_MIMES, MARKER_MIME, SENSITIVE_HINT_MIME, TEXT_MIMES_WRITE};

/// Atoms the backend needs. Atoms are server-global, so one set serves every connection.
pub(super) struct Atoms {
    pub clipboard: Atom,
    pub targets: Atom,
    pub timestamp: Atom,
    pub multiple: Atom,
    pub incr: Atom,
    pub utf8_string: Atom,
    pub text: Atom,
    pub save_targets: Atom,
    pub clipboard_manager: Atom,
    pub marker: Atom,
    pub hint: Atom,
    /// Property of the requestor windows (conversions land here).
    pub req_prop: Atom,
    /// Property used on the owner window to obtain a server timestamp.
    pub ts_prop: Atom,
    /// Property on the owner window that carries the SAVE_TARGETS list.
    pub save_prop: Atom,
    /// Atoms for [`TEXT_MIMES_WRITE`], in that order.
    pub text_write: Vec<Atom>,
    /// Atoms for [`IMAGE_MIMES`], in that order.
    pub images: Vec<Atom>,
}

impl Atoms {
    pub fn intern<C: Connection>(c: &C) -> Result<Self, ReplyError> {
        let mut names: Vec<&str> = vec![
            "CLIPBOARD",
            "TARGETS",
            "TIMESTAMP",
            "MULTIPLE",
            "INCR",
            "UTF8_STRING",
            "TEXT",
            "SAVE_TARGETS",
            "CLIPBOARD_MANAGER",
            MARKER_MIME,
            SENSITIVE_HINT_MIME,
            "NIBBLE_REQ_PROP",
            "NIBBLE_TS_PROP",
            "NIBBLE_SAVE_PROP",
        ];
        names.extend(TEXT_MIMES_WRITE);
        names.extend(IMAGE_MIMES);
        let cookies: Vec<_> = names
            .iter()
            .map(|n| c.intern_atom(false, n.as_bytes()))
            .collect::<Result<_, _>>()?;
        let mut ids = Vec::with_capacity(cookies.len());
        for k in cookies {
            ids.push(k.reply()?.atom);
        }
        Ok(Self {
            clipboard: ids[0],
            targets: ids[1],
            timestamp: ids[2],
            multiple: ids[3],
            incr: ids[4],
            utf8_string: ids[5],
            text: ids[6],
            save_targets: ids[7],
            clipboard_manager: ids[8],
            marker: ids[9],
            hint: ids[10],
            req_prop: ids[11],
            ts_prop: ids[12],
            save_prop: ids[13],
            text_write: ids[14..14 + TEXT_MIMES_WRITE.len()].to_vec(),
            images: ids[14 + TEXT_MIMES_WRITE.len()..].to_vec(),
        })
    }
}

/// Atom number to name, cached (the set of names a desktop uses is tiny).
#[derive(Default)]
pub(super) struct Names {
    cache: Mutex<HashMap<Atom, String>>,
}

impl Names {
    pub fn get<C: Connection>(&self, c: &C, atom: Atom) -> Option<String> {
        if let Some(n) = self.cache.lock().ok()?.get(&atom) {
            return Some(n.clone());
        }
        let name = c.get_atom_name(atom).ok()?.reply().ok()?;
        let name = String::from_utf8_lossy(&name.name).into_owned();
        self.cache.lock().ok()?.insert(atom, name.clone());
        Some(name)
    }
}
