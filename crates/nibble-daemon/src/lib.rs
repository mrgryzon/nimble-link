// SPDX-License-Identifier: GPL-3.0-or-later
//! nibbled internals.
#![forbid(unsafe_code)]

pub mod connect;
pub mod daemon;
pub mod dbus;
pub mod dto;
mod files;
pub mod glue;
pub mod guard;
mod gui;
pub mod hooks;
pub mod settings;
#[cfg(feature = "tray")]
pub mod tray;
pub mod wheretosync;
