// SPDX-License-Identifier: GPL-3.0-or-later
//! The window of Nibble Link (library, so that the UI test can drive the real widgets).
#![forbid(unsafe_code)]

mod autostart;
mod browse;
mod browse_page;
pub mod cause;
pub mod client;
mod devices;
mod diagnostics;
mod enter_code;
mod files;
mod pair_dialog;
pub mod pairing;
mod peer;
pub mod picture;
pub mod qr;
mod settings;
mod shared_folders;
pub mod state;
mod style;
mod switch;
pub mod text;
mod transfer_list;
mod transfers;
mod unavailable;
mod waiting;
mod where_to_sync;
pub mod window;

use std::cell::RefCell;

use adw::prelude::*;

/// The application ID.
pub const APP_ID: &str = "io.github.mrgryzon.Nibble";

/// The application: one window per session; a second start presents it.
pub fn app() -> adw::Application {
    let app = adw::Application::builder().application_id(APP_ID).build();
    let window = RefCell::new(None);
    app.connect_startup(|_| style::load());
    app.connect_activate(move |app| {
        window
            .borrow_mut()
            .get_or_insert_with(|| window::Window::new(app))
            .widget()
            .present();
    });
    app
}
