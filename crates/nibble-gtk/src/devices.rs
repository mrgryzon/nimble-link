// SPDX-License-Identifier: GPL-3.0-or-later
//! The main page: the "Sync" switch with the status, and the paired devices.

use std::cell::{Cell, RefCell};

use adw::prelude::*;

use crate::client::{Kind, Peer, PeerState};
use crate::picture::Picture;
use crate::style;
use crate::switch::Switch;
use crate::text;
use crate::transfer_list::TransferList;
use crate::waiting::WaitingList;

#[derive(Debug)]
pub(crate) struct Devices {
    pub(crate) page: adw::PreferencesPage,
    pub(crate) sync: Switch,
    /// The four tiles in the "Sync" card.
    image: gtk::Image,
    shows: Cell<Option<Picture>>,
    /// Shown while the clipboard access is stopped or refused.
    access: adw::PreferencesGroup,
    access_row: adw::ActionRow,
    pub(crate) allow: gtk::Button,
    /// Shown while "Where to sync" keeps this computer silent.
    silent: adw::PreferencesGroup,
    silent_row: adw::ActionRow,
    pub(crate) list: gtk::ListBox,
    group: adw::PreferencesGroup,
    /// "Add device" under the list.
    add: adw::PreferencesGroup,
    add_row: adw::ButtonRow,
    empty: adw::PreferencesGroup,
    pub(crate) transfers: TransferList,
    /// "Send clipboard", under the "Sync" card.
    pub(crate) send: gtk::Button,
    pub(crate) waiting: WaitingList,
    /// In the order of the list.
    rows: RefCell<Vec<Row>>,
}

/// A device's row. It lives as long as the device, so that it keeps the keyboard focus.
#[derive(Debug)]
struct Row {
    /// Sort key: the shown name, then the device ID.
    key: (String, String),
    row: adw::ActionRow,
    image: gtk::Image,
}

pub(crate) fn icon(kind: Kind) -> &'static str {
    match kind {
        Kind::Phone => "phone-symbolic",
        Kind::Tablet => "tablet-symbolic",
        Kind::Desktop | Kind::Laptop | Kind::Unknown => "computer-symbolic",
    }
}

impl Row {
    fn new(key: (String, String)) -> Self {
        // The name is data from another device: no markup.
        let row = adw::ActionRow::builder()
            .use_markup(false)
            .title_lines(2)
            .activatable(true)
            .build();
        let image = style::tile("computer-symbolic");
        row.add_prefix(&image);
        row.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
        Self { key, row, image }
    }

    fn update(&self, name: &str, peer: &Peer) {
        self.row.set_title(name);
        self.row.set_subtitle(text::peer_state(peer.state));
        self.image.set_icon_name(Some(icon(peer.kind)));
        // The icon alone says what kind of device it is.
        self.image
            .update_property(&[gtk::accessible::Property::Label(text::kind_name(peer.kind))]);
        let connected = peer.state == PeerState::Connected;
        style::set_class(&self.image, "nibble-on", connected);
        style::set_class(&self.row, "nibble-connected", connected);
    }
}

impl Devices {
    pub(crate) fn new(transfers: TransferList, waiting: WaitingList) -> Self {
        let page = adw::PreferencesPage::new();
        let allow = gtk::Button::builder()
            .label("Allow again")
            .valign(gtk::Align::Center)
            .css_classes(["suggested-action"])
            .build();
        let access_row = adw::ActionRow::builder().subtitle_lines(0).build();
        access_row.add_suffix(&allow);
        let access = adw::PreferencesGroup::builder().visible(false).build();
        access.add(&access_row);
        page.add(&access);
        let change = gtk::Button::builder()
            .label("Where to sync")
            .action_name("win.settings")
            .valign(gtk::Align::Center)
            .build();
        let silent_row = adw::ActionRow::builder().subtitle_lines(0).build();
        silent_row.add_suffix(&change);
        let silent = adw::PreferencesGroup::builder().visible(false).build();
        silent.add(&silent_row);
        page.add(&silent);
        let sync = Switch::new("Sync", "");
        sync.row.add_css_class("nibble-sync");
        // Decoration: the status beside it says the same.
        let image = gtk::Image::builder()
            .pixel_size(56)
            .margin_top(8)
            .margin_bottom(8)
            .accessible_role(gtk::AccessibleRole::Presentation)
            .build();
        sync.row.add_prefix(&image);
        sync.row
            .connect_active_notify(|row| style::set_class(row, "nibble-off", !row.is_active()));
        let status = adw::PreferencesGroup::new();
        status.add(&sync.row);
        let content = adw::ButtonContent::builder()
            .icon_name("edit-paste-symbolic")
            .label("Send clipboard")
            .build();
        let send = gtk::Button::builder()
            .child(&content)
            .css_classes(["nibble-action"])
            .margin_top(12)
            .visible(false)
            .build();
        status.add(&send);
        page.add(&status);
        page.add(&waiting.group);
        page.add(&transfers.group);

        let group = adw::PreferencesGroup::builder().title("Devices").build();
        // A list of our own: a PreferencesGroup can only append rows.
        let list = gtk::ListBox::builder()
            .selection_mode(gtk::SelectionMode::None)
            .css_classes(["boxed-list"])
            .build();
        group.add(&list);
        page.add(&group);

        let add_row = adw::ButtonRow::builder()
            .title("Add device")
            .start_icon_name("list-add-symbolic")
            .action_name("win.add-device")
            .build();
        let add = adw::PreferencesGroup::new();
        add.add(&add_row);
        page.add(&add);

        let empty = adw::PreferencesGroup::new();
        let nothing = adw::StatusPage::builder()
            .title("No devices yet")
            .description("Pair a phone or another computer with “Add device”.")
            .child(
                &gtk::Button::builder()
                    .label("Add device")
                    .action_name("win.add-device")
                    .halign(gtk::Align::Center)
                    .css_classes(["pill", "suggested-action"])
                    .build(),
            )
            .css_classes(["compact"])
            .build();
        nothing.set_paintable(Picture::Empty.paintable().as_ref());
        empty.add(&nothing);
        page.add(&empty);

        Self {
            page,
            sync,
            image,
            shows: Cell::default(),
            access,
            access_row,
            allow,
            silent,
            silent_row,
            list,
            group,
            add,
            add_row,
            empty,
            transfers,
            send,
            waiting,
            rows: RefCell::default(),
        }
    }

    pub(crate) fn set_picture(&self, picture: Picture) {
        if self.shows.replace(Some(picture)) != Some(picture) {
            self.image.set_paintable(picture.paintable().as_ref());
        }
    }

    pub(crate) fn picture(&self) -> Option<Picture> {
        self.shows.get()
    }

    /// The "Add device" row under the list, if it is shown.
    pub(crate) fn add_row(&self) -> Option<&adw::ButtonRow> {
        self.add.is_visible().then_some(&self.add_row)
    }

    /// `words`: the title and explanation of [`text::no_access`].
    pub(crate) fn set_access(&self, words: Option<(&str, &str)>) {
        self.access.set_visible(words.is_some());
        if let Some((title, what)) = words {
            self.access_row.set_title(title);
            self.access_row.set_subtitle(what);
        }
    }

    /// The title of the notice about the clipboard access, if it is shown.
    pub(crate) fn access(&self) -> Option<String> {
        let shown = self.access.is_visible();
        shown.then(|| self.access_row.title().into())
    }

    /// `words`: the title and explanation of [`text::silent`].
    pub(crate) fn set_silent(&self, words: Option<(&str, &str)>) {
        self.silent.set_visible(words.is_some());
        if let Some((title, what)) = words {
            self.silent_row.set_title(title);
            self.silent_row.set_subtitle(what);
        }
    }

    /// The title of the notice about being silent, if it is shown.
    pub(crate) fn silent(&self) -> Option<String> {
        let shown = self.silent.is_visible();
        shown.then(|| self.silent_row.title().into())
    }

    pub(crate) fn set_peers<'a>(&self, peers: impl Iterator<Item = &'a Peer>) {
        let mut peers: Vec<((String, String), String, &Peer)> = peers
            .map(|p| {
                let name = text::device_name(&p.name, p.kind);
                ((name.to_lowercase(), p.id.clone()), name, p)
            })
            .collect();
        peers.sort_by(|a, b| a.0.cmp(&b.0));

        let mut rows = self.rows.borrow_mut();
        // Gone, or renamed and so to be placed anew.
        rows.retain(|r| {
            let keep = peers.binary_search_by(|(key, ..)| key.cmp(&r.key)).is_ok();
            if !keep {
                self.list.remove(&r.row);
            }
            keep
        });
        for (position, (key, name, peer)) in (0..).zip(peers) {
            let index = position as usize;
            if rows.get(index).is_none_or(|r| r.key != key) {
                let row = Row::new(key);
                self.list.insert(&row.row, position);
                rows.insert(index, row);
            }
            rows[index].update(&name, peer);
        }
        self.group.set_visible(!rows.is_empty());
        self.add.set_visible(!rows.is_empty());
        self.send.set_visible(!rows.is_empty());
        self.empty.set_visible(rows.is_empty());
    }

    /// The device ID of a row of the list.
    pub(crate) fn id_of(&self, row: &gtk::ListBoxRow) -> Option<String> {
        let rows = self.rows.borrow();
        let found = rows
            .iter()
            .find(|r| r.row.upcast_ref::<gtk::ListBoxRow>() == row);
        found.map(|r| r.key.1.clone())
    }

    pub(crate) fn rows(&self) -> Vec<adw::ActionRow> {
        self.rows.borrow().iter().map(|r| r.row.clone()).collect()
    }

    pub(crate) fn empty_visible(&self) -> bool {
        self.empty.is_visible()
    }
}
