// SPDX-License-Identifier: GPL-3.0-or-later
//! nibble-gtk: the window of Nibble Link. It talks to nibbled over D-Bus and does not link
//! nibble-core.

use adw::prelude::*;
use gtk::glib;

fn main() -> glib::ExitCode {
    nibble_gtk::app().run()
}
