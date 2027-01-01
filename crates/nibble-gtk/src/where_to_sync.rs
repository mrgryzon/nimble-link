// SPDX-License-Identifier: GPL-3.0-or-later
//! The settings group "Where to sync": the three choices, and the list of chosen networks.

use std::cell::{OnceCell, RefCell};

use adw::prelude::*;
use gtk::glib;

use crate::client::Network;
use crate::{style, text};

/// A choice: the daemon's name (`SyncOn`), ours, its icon, what it means, and the rest behind
/// an info button.
struct Offer {
    value: &'static str,
    title: &'static str,
    icon: &'static str,
    what: &'static str,
    more: Option<&'static str>,
}

const CHOICES: [Offer; 3] = [
    Offer {
        value: "every",
        title: "Every network",
        icon: "network-wireless-symbolic",
        what: "This computer can be found and reached on every network it joins.",
        more: None,
    },
    Offer {
        value: "found",
        title: "Where a paired device is found",
        icon: "edit-find-symbolic",
        what: "Silent until a paired device announces itself. If both devices choose this, they \
               never find each other.",
        more: Some(
            "While silent, it still asks the network for announcements, which shows that Nibble \
             Link is here, not who you are. To find each other, one of the two devices must use \
             another choice.",
        ),
    },
    Offer {
        value: "chosen",
        title: "Chosen networks",
        icon: "view-list-symbolic",
        what: "Only on the networks in your list, silent on all others.",
        more: None,
    },
];

const EMPTY: &str = "No network is in the list, so this computer is silent everywhere. Pairing \
                     works anyway.";
const LIST: &str = "A network that cannot be identified counts as not chosen.";

/// What a button of the list asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Edit {
    Add(String),
    Remove(String),
}

#[derive(Debug)]
struct Choice {
    button: gtk::CheckButton,
    handler: OnceCell<glib::SignalHandlerId>,
}

#[derive(Debug)]
pub(crate) struct WhereToSync {
    pub(crate) choices: adw::PreferencesGroup,
    pub(crate) list: adw::PreferencesGroup,
    buttons: [Choice; 3],
    rows: RefCell<Vec<adw::ActionRow>>,
    /// What the rows show.
    shown: RefCell<Option<Vec<Network>>>,
}

impl WhereToSync {
    pub(crate) fn new() -> Self {
        let choices = adw::PreferencesGroup::builder()
            .title("Where to sync")
            .description(
                "Where it is silent, this computer announces nothing, cannot be reached and \
                 sends nothing.",
            )
            .build();
        let mut first: Option<gtk::CheckButton> = None;
        let buttons = CHOICES.map(|offer| {
            let button = gtk::CheckButton::builder()
                .valign(gtk::Align::Center)
                .build();
            button.set_group(first.as_ref());
            first.get_or_insert_with(|| button.clone());
            let row = adw::ActionRow::builder()
                .title(offer.title)
                .subtitle(offer.what)
                .subtitle_lines(0)
                .activatable_widget(&button)
                .build();
            // Tinted while it is the choice.
            let tile = style::tile(offer.icon);
            row.add_prefix(&tile);
            button.connect_toggled(move |b| style::set_class(&tile, "nibble-on", b.is_active()));
            if let Some(more) = offer.more {
                row.add_suffix(&style::help(offer.title, more));
            }
            row.add_suffix(&button);
            choices.add(&row);
            Choice {
                button,
                handler: OnceCell::new(),
            }
        });
        let list = adw::PreferencesGroup::builder()
            .title("Networks")
            .visible(false)
            .build();
        Self {
            choices,
            list,
            buttons,
            rows: RefCell::default(),
            shown: RefCell::default(),
        }
    }

    /// Call `f` with the daemon's name of the choice the user makes.
    pub(crate) fn connect(&self, f: impl Fn(&'static str) + Clone + 'static) {
        for (offer, choice) in CHOICES.iter().zip(&self.buttons) {
            let value = offer.value;
            let f = f.clone();
            let id = choice.button.connect_toggled(move |b| {
                if b.is_active() {
                    f(value);
                }
            });
            // Connected once per button.
            let _ = choice.handler.set(id);
        }
    }

    /// Show the choice without reporting it.
    pub(crate) fn show_choice(&self, value: &str) {
        for choice in &self.buttons {
            if let Some(id) = choice.handler.get() {
                choice.button.block_signal(id);
            }
        }
        for (offer, choice) in CHOICES.iter().zip(&self.buttons) {
            choice.button.set_active(offer.value == value);
        }
        for choice in &self.buttons {
            if let Some(id) = choice.handler.get() {
                choice.button.unblock_signal(id);
            }
        }
        self.list.set_visible(value == "chosen");
    }

    /// Show the networks; `press` is called by their buttons. Rebuilt only on a change: a
    /// rebuild loses the focus.
    pub(crate) fn show_networks(
        &self,
        networks: &[Network],
        press: impl Fn(Edit) + Clone + 'static,
    ) {
        if self.shown.borrow().as_deref() == Some(networks) {
            return;
        }
        self.shown.replace(Some(networks.to_vec()));
        for row in self.rows.take() {
            self.list.remove(&row);
        }
        let empty = !networks.iter().any(|n| n.chosen);
        self.list
            .set_description(Some(if empty { EMPTY } else { LIST }));
        let mut rows = Vec::new();
        for n in networks {
            // The name is data: it comes from whoever set up the network.
            let row = adw::ActionRow::builder()
                .use_markup(false)
                .title_lines(2)
                .subtitle_lines(0)
                .build();
            row.set_title(&text::detail(&n.name));
            row.set_subtitle(match (n.current, n.chosen) {
                (true, true) => "Connected, in your list",
                (true, false) => "Connected, not in your list",
                _ => "In your list, not connected",
            });
            let button = if n.chosen {
                gtk::Button::builder()
                    .icon_name("user-trash-symbolic")
                    .tooltip_text("Remove")
                    .css_classes(["flat"])
                    .build()
            } else {
                gtk::Button::builder().label("Add this network").build()
            };
            button.set_valign(gtk::Align::Center);
            let edit = if n.chosen {
                Edit::Remove(n.id.clone())
            } else {
                Edit::Add(n.id.clone())
            };
            let press = press.clone();
            button.connect_clicked(move |_| press(edit.clone()));
            row.add_suffix(&button);
            rows.push(row);
        }
        if !networks.iter().any(|n| n.current) {
            rows.push(
                adw::ActionRow::builder()
                    .title("This network cannot be identified")
                    .subtitle("Or there is none. It counts as not chosen.")
                    .build(),
            );
        }
        for row in &rows {
            self.list.add(row);
        }
        self.rows.replace(rows);
    }
}
