// SPDX-License-Identifier: GPL-3.0-or-later
//! A switch row and a choice row that show the daemon's state and report only what the user does.

use std::cell::OnceCell;

use adw::prelude::*;
use gtk::glib;

#[derive(Debug)]
pub(crate) struct Switch {
    pub(crate) row: adw::SwitchRow,
    handler: OnceCell<glib::SignalHandlerId>,
}

impl Switch {
    pub(crate) fn new(title: &str, subtitle: &str) -> Self {
        Self {
            row: adw::SwitchRow::builder()
                .title(title)
                .subtitle(subtitle)
                .build(),
            handler: OnceCell::new(),
        }
    }

    /// Call `f` when the user flips the switch; [`Self::show`] does not.
    pub(crate) fn connect(&self, f: impl Fn(bool) + 'static) {
        let id = self
            .row
            .connect_active_notify(move |row| f(row.is_active()));
        // Connected once per switch.
        let _ = self.handler.set(id);
    }

    pub(crate) fn show(&self, on: bool) {
        let handler = self.handler.get();
        if let Some(id) = handler {
            self.row.block_signal(id);
        }
        self.row.set_active(on);
        if let Some(id) = handler {
            self.row.unblock_signal(id);
        }
    }
}

#[derive(Debug)]
pub(crate) struct Choice {
    pub(crate) row: adw::ComboRow,
    handler: OnceCell<glib::SignalHandlerId>,
}

impl Choice {
    pub(crate) fn new(title: &str, choices: &[&str]) -> Self {
        let row = adw::ComboRow::builder()
            .title(title)
            .title_lines(0)
            .model(&gtk::StringList::new(choices))
            .factory(&whole_words())
            .build();
        Self {
            row,
            handler: OnceCell::new(),
        }
    }

    /// For choices too long to stand beside the title: the chosen one goes below it.
    pub(crate) fn below(self) -> Self {
        self.row.set_expression(Some(gtk::PropertyExpression::new(
            gtk::StringObject::static_type(),
            None::<gtk::Expression>,
            "string",
        )));
        self.row.set_use_subtitle(true);
        // The row writes the subtitle only when the selection changes, and the first choice is
        // already selected.
        let first = self.row.selected_item().and_downcast::<gtk::StringObject>();
        self.row
            .set_subtitle(&first.map(|s| s.string()).unwrap_or_default());
        self
    }

    /// Call `f` with the number of the choice the user makes; [`Self::show`] does not.
    pub(crate) fn connect(&self, f: impl Fn(usize) + 'static) {
        let id = self
            .row
            .connect_selected_notify(move |row| f(row.selected() as usize));
        // Connected once per row.
        let _ = self.handler.set(id);
    }

    pub(crate) fn show(&self, index: usize) {
        let Ok(index) = u32::try_from(index) else {
            return;
        };
        if self.row.selected() == index {
            return;
        }
        let handler = self.handler.get();
        if let Some(id) = handler {
            self.row.block_signal(id);
        }
        self.row.set_selected(index);
        if let Some(id) = handler {
            self.row.unblock_signal(id);
        }
    }
}

/// The row's own label cuts a choice off when the title and the icon leave it little room;
/// this one does not, so the title wraps instead.
fn whole_words() -> gtk::SignalListItemFactory {
    let factory = gtk::SignalListItemFactory::new();
    factory.connect_setup(|_, item| {
        if let Some(item) = item.downcast_ref::<gtk::ListItem>() {
            item.set_child(Some(&gtk::Label::builder().xalign(0.0).build()));
        }
    });
    factory.connect_bind(|_, item| {
        let Some(item) = item.downcast_ref::<gtk::ListItem>() else {
            return;
        };
        let text = item.item().and_downcast::<gtk::StringObject>();
        let label = item.child().and_downcast::<gtk::Label>();
        if let (Some(text), Some(label)) = (text, label) {
            label.set_label(&text.string());
        }
    });
    factory
}
