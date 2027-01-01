// SPDX-License-Identifier: GPL-3.0-or-later
//! The page of one paired device, and the question before it is removed.

use std::cell::RefCell;

use adw::prelude::*;

use crate::client::{FileAccess, Grant, Grants, Peer, PeerState, RecvMode, SendMode};
use crate::devices;
use crate::style::{self, switch_tile};
use crate::switch::{Choice, Switch};
use crate::text;
use crate::transfer_list::TransferList;

/// The choices of "Files from this device", in the order of [`FileAccess::ALL`].
// Short: the row cuts a longer choice off in a narrow window.
const FILE_ACCESS: [&str; 3] = ["Always save", "Ask each time", "Don't accept"];
/// "Send what I copy", in the order of [`SendMode::ALL`].
const SEND: [&str; 3] = ["Automatically", "Only when I press send", "Never"];
/// "Copies from this device", in the order of [`RecvMode::ALL`].
const RECEIVE: [&str; 3] = ["Put on my clipboard", "Ask each time", "Don't accept"];

#[derive(Debug)]
pub(crate) struct PeerPage {
    pub(crate) id: String,
    pub(crate) page: adw::NavigationPage,
    /// The kind of device, large, and below it the state.
    image: gtk::Image,
    state: gtk::Label,
    name: adw::ActionRow,
    seen: adw::ActionRow,
    paired: adw::ActionRow,
    fingerprint: adw::ActionRow,
    pub(crate) send_mode: Choice,
    pub(crate) receive_mode: Choice,
    /// The password switches, in the order of [`Grant::ALL`].
    pub(crate) grants: [Switch; 2],
    /// The expander of the two password grants: its icon and "Off", "On" and so on.
    passwords: (gtk::Image, gtk::Label),
    pub(crate) remove: adw::ButtonRow,
    pub(crate) transfers: TransferList,
    /// Hidden if the daemon cannot send files.
    files: adw::PreferencesGroup,
    /// "Send files" and "Browse files".
    actions: adw::PreferencesGroup,
    pub(crate) send: gtk::Button,
    /// Why one of the two is not possible.
    why: gtk::Label,
    pub(crate) access: Choice,
    /// "May look through my shared folders".
    pub(crate) may_look: Switch,
    /// Shown while that is on and there is nothing to look at.
    nothing_shared: adw::ActionRow,
    pub(crate) browse: gtk::Button,
    /// How many folders are shared; `None`: not known.
    shared: std::cell::Cell<Option<usize>>,
    dialog: RefCell<Option<adw::AlertDialog>>,
}

/// A row that names a value. The value is data: no markup.
fn property(details: &adw::ExpanderRow, title: &str) -> adw::ActionRow {
    let row = adw::ActionRow::builder()
        .use_markup(false)
        .title(title)
        .build();
    // Added, not set: `css_classes` would drop the row's own classes.
    row.add_css_class("property");
    details.add_row(&row);
    row
}

/// One of the two buttons under the state.
fn action(icon: &str, label: &str) -> gtk::Button {
    let content = adw::ButtonContent::builder()
        .icon_name(icon)
        .label(label)
        .build();
    gtk::Button::builder()
        .child(&content)
        .css_classes(["nibble-action"])
        .visible(false)
        .build()
}

impl PeerPage {
    pub(crate) fn new(id: &str, transfers: TransferList) -> Self {
        let content = adw::PreferencesPage::new();

        // First, so that a question is seen without scrolling.
        content.add(&transfers.group);
        // The page's title has the name.
        let image = style::tile("computer-symbolic");
        image.add_css_class("nibble-large");
        image.set_pixel_size(32);
        let state = gtk::Label::builder()
            .halign(gtk::Align::Center)
            .justify(gtk::Justification::Center)
            .wrap(true)
            .css_classes(["heading"])
            .build();
        let header = gtk::Box::new(gtk::Orientation::Vertical, 12);
        header.append(&image);
        header.append(&state);
        let top = adw::PreferencesGroup::new();
        top.add(&header);
        content.add(&top);

        let send = action("document-send-symbolic", "Send files");
        send.add_css_class("suggested-action");
        let browse = action("folder-symbolic", "Browse files");
        // Side by side, equally wide; one above the other where they do not fit.
        let buttons = adw::WrapBox::builder()
            .child_spacing(12)
            .line_spacing(12)
            .justify(adw::JustifyMode::Fill)
            .justify_last_line(true)
            .build();
        let same = gtk::SizeGroup::new(gtk::SizeGroupMode::Horizontal);
        for button in [&send, &browse] {
            same.add_widget(button);
            buttons.append(button);
        }
        let why = gtk::Label::builder()
            .wrap(true)
            .wrap_mode(gtk::pango::WrapMode::WordChar)
            .justify(gtk::Justification::Center)
            .margin_top(8)
            .css_classes(["caption"])
            .visible(false)
            .build();
        let actions = adw::PreferencesGroup::builder().visible(false).build();
        actions.add(&buttons);
        actions.add(&why);
        content.add(&actions);

        let send_mode = Choice::new("Send what I copy", &SEND).below();
        let receive_mode = Choice::new("Copies from this device", &RECEIVE).below();
        // Grey where nothing goes that way.
        for (choice, icon) in [
            (&send_mode, "document-send-symbolic"),
            (&receive_mode, "folder-download-symbolic"),
        ] {
            let tile = style::tile(icon);
            choice.row.add_prefix(&tile);
            let follow = move |row: &adw::ComboRow| {
                // "Never" is the last choice of both.
                style::set_class(&tile, "nibble-on", row.selected() < 2);
            };
            follow(&choice.row);
            choice.row.connect_selected_notify(follow);
        }
        let grants = [
            Switch::new("Send passwords", "Sensitive copies made here"),
            Switch::new("Receive passwords", "Sensitive copies made there"),
        ];
        let passwords = adw::ExpanderRow::builder()
            .title("Passwords")
            .subtitle(
                "Sensitive copies. Both devices must allow it. To send them, also turn it on in \
                 Settings.",
            )
            .subtitle_lines(0)
            .build();
        let lock = style::tile("channel-secure-symbolic");
        passwords.add_prefix(&lock);
        let allowed = gtk::Label::new(None);
        passwords.add_suffix(&allowed);
        passwords.add_row(&grants[Grant::SendSensitive as usize].row);
        passwords.add_row(&grants[Grant::ReceiveSensitive as usize].row);
        let clipboard = adw::PreferencesGroup::builder().title("Clipboard").build();
        clipboard.add(&send_mode.row);
        clipboard.add(&receive_mode.row);
        clipboard.add(&passwords);
        content.add(&clipboard);

        let access = Choice::new("Files from this device", &FILE_ACCESS);
        let received = style::tile("folder-download-symbolic");
        access.row.add_prefix(&received);
        // Grey where nothing is accepted.
        let follow = move |row: &adw::ComboRow| {
            let accepts = FileAccess::ALL.get(row.selected() as usize) != Some(&FileAccess::Off);
            style::set_class(&received, "nibble-amber", accepts);
        };
        follow(&access.row);
        access.row.connect_selected_notify(follow);
        let may_look = Switch::new("May look through my shared folders", "");
        may_look.row.set_title_lines(0);
        switch_tile(&may_look.row, "folder-symbolic");
        let nothing_shared = adw::ActionRow::builder()
            .title("No folders are shared.")
            .visible(false)
            .build();
        let choose = gtk::Button::builder()
            .label("Share a folder")
            .action_name("win.shared-folders")
            .valign(gtk::Align::Center)
            .build();
        nothing_shared.add_suffix(&choose);
        let files = adw::PreferencesGroup::builder()
            .title("Files")
            .visible(false)
            .build();
        files.add(&access.row);
        files.add(&may_look.row);
        files.add(&nothing_shared);
        content.add(&files);

        let details = adw::ExpanderRow::builder().title("Details").build();
        details.add_prefix(&style::tile("help-about-symbolic"));
        let name = property(&details, "Name");
        let seen = property(&details, "Last seen");
        let paired = property(&details, "Paired");
        let fingerprint = property(&details, "Key fingerprint");
        let about = adw::PreferencesGroup::new();
        about.add(&details);
        content.add(&about);

        let remove = adw::ButtonRow::builder().title("Remove device").build();
        remove.add_css_class("destructive-action");
        let end = adw::PreferencesGroup::new();
        end.add(&remove);
        content.add(&end);

        let view = adw::ToolbarView::new();
        view.add_top_bar(&adw::HeaderBar::new());
        view.set_content(Some(&content));
        Self {
            id: id.to_owned(),
            page: adw::NavigationPage::new(&view, "Device"),
            image,
            state,
            name,
            seen,
            paired,
            fingerprint,
            send_mode,
            receive_mode,
            grants,
            passwords: (lock, allowed),
            remove,
            transfers,
            files,
            actions,
            send,
            why,
            access,
            may_look,
            nothing_shared,
            browse,
            shared: std::cell::Cell::default(),
            dialog: RefCell::default(),
        }
    }

    /// Call `f` when the user chooses another [`FileAccess`].
    pub(crate) fn connect_access(&self, f: impl Fn(FileAccess) + 'static) {
        self.access.connect(move |index| {
            if let Some(&access) = FileAccess::ALL.get(index) {
                f(access);
            }
        });
    }

    /// Whether files can be sent from this page.
    pub(crate) fn can_send_files(&self) -> bool {
        self.send.get_visible()
    }

    /// The caption under the two buttons, if shown.
    pub(crate) fn why(&self) -> Option<String> {
        let shown = self.actions.get_visible() && self.why.get_visible();
        shown.then(|| self.why.label().into())
    }

    /// How many folders this computer shares.
    pub(crate) fn set_shared(&self, count: Option<usize>) {
        self.shared.set(count);
        self.show_nothing_shared();
    }

    fn show_nothing_shared(&self) {
        let on = self.may_look.row.is_visible() && self.may_look.row.is_active();
        self.nothing_shared
            .set_visible(on && self.shared.get() == Some(0));
    }

    /// Show `peer`, with `grants`, `files` and `browse` as the controls' state. `paused`: "Sync"
    /// is off, so nothing goes to or comes from it.
    pub(crate) fn show(
        &self,
        peer: &Peer,
        grants: Grants,
        files: Option<FileAccess>,
        browse: Option<bool>,
        paused: bool,
        now: u64,
    ) {
        let name = text::device_name(&peer.name, peer.kind);
        self.page.set_title(&name);
        self.name.set_subtitle(&name);
        self.image.set_icon_name(Some(devices::icon(peer.kind)));
        self.image
            .update_property(&[gtk::accessible::Property::Label(text::kind_name(peer.kind))]);
        let connected = peer.state == PeerState::Connected;
        style::set_class(&self.image, "nibble-on", connected);
        style::set_class(&self.state, "nibble-connected", connected);
        let state = text::device_state(peer.state, now, peer.last_seen);
        if self.state.label() != state {
            self.state.set_label(&state);
        }
        let seen = if peer.state == PeerState::Connected {
            "Now".to_owned()
        } else {
            text::last_seen(now, peer.last_seen)
        };
        self.seen.set_subtitle(&seen);
        self.paired.set_subtitle(&text::date(peer.paired_at));
        self.fingerprint
            .set_subtitle(&text::detail(&peer.fingerprint));
        if let Some(index) = SendMode::ALL.iter().position(|&m| m == grants.send) {
            self.send_mode.show(index);
        }
        if let Some(index) = RecvMode::ALL.iter().position(|&m| m == grants.receive) {
            self.receive_mode.show(index);
        }
        for (grant, switch) in Grant::ALL.into_iter().zip(&self.grants) {
            switch.show(grants.get(grant));
        }
        // A connected device that says nothing about browsing is an older one.
        let older = peer.state == PeerState::Connected && peer.may_browse.is_none();
        let browse = browse.filter(|_| !older);
        self.files.set_visible(files.is_some() || browse.is_some());
        self.send.set_visible(files.is_some());
        self.send.set_sensitive(!paused);
        self.access.row.set_visible(files.is_some());
        self.may_look.row.set_visible(browse.is_some());
        self.may_look.show(browse == Some(true));
        self.show_nothing_shared();
        let mut why = self.show_browse(peer, &name, paused);
        if why.is_empty() && paused && files.is_some() {
            why = "Sync is off".to_owned();
        }
        self.why.set_label(&why);
        self.why.set_visible(!why.is_empty());
        self.actions
            .set_visible(self.send.get_visible() || self.browse.get_visible());
        self.show_passwords(grants);
        if let Some(index) = FileAccess::ALL.iter().position(|&a| Some(a) == files) {
            self.access.show(index);
        }
        // Passwords only go where other text goes.
        self.grants[Grant::SendSensitive as usize]
            .row
            .set_sensitive(grants.send != SendMode::Never);
        self.grants[Grant::ReceiveSensitive as usize]
            .row
            .set_sensitive(grants.receive != RecvMode::Never);
    }

    /// What the closed "Passwords" row says about the two switches inside.
    fn show_passwords(&self, grants: Grants) {
        // Passwords only go where other text goes.
        let send = grants.send != SendMode::Never && grants.send_sensitive;
        let receive = grants.receive != RecvMode::Never && grants.receive_sensitive;
        let (tile, label) = &self.passwords;
        style::set_class(tile, "nibble-on", send || receive);
        label.set_label(match (send, receive) {
            (true, true) => "On",
            (true, false) => "Sending",
            (false, true) => "Receiving",
            (false, false) => "Off",
        });
    }

    /// "Browse files": whether the other device lets us, or why not.
    fn show_browse(&self, peer: &Peer, name: &str, paused: bool) -> String {
        let (shown, why) = match (peer.state, peer.may_browse) {
            // An older daemon, or an older device.
            _ if peer.browse.is_none() => (false, String::new()),
            _ if paused => (true, "Sync is off".to_owned()),
            (PeerState::Connected, Some(true)) => (true, String::new()),
            (PeerState::Connected, Some(false)) => (
                true,
                format!(
                    "{name} does not let this computer look through its folders. It can be \
                     turned on there."
                ),
            ),
            (PeerState::Connected, None) => (false, String::new()),
            // Said below both buttons: "Send files" works then.
            _ => (
                true,
                "Browsing works only while it is connected.".to_owned(),
            ),
        };
        self.browse.set_visible(shown);
        self.browse.set_sensitive(why.is_empty());
        self.browse
            .update_property(&[gtk::accessible::Property::Description(&why)]);
        why
    }

    /// Ask, then call `remove`. Cancel is the default.
    pub(crate) fn confirm_removal(
        &self,
        parent: &adw::ApplicationWindow,
        remove: impl Fn() + 'static,
    ) {
        // The name is data: heading and body without markup.
        let dialog = adw::AlertDialog::builder()
            .heading_use_markup(false)
            .heading(format!("Remove {}?", self.page.title()))
            .body_use_markup(false)
            .body("Sync with it stops. To use it again, pair again.")
            .default_response("cancel")
            .close_response("cancel")
            .build();
        dialog.add_response("cancel", "Cancel");
        dialog.add_response("remove", "Remove");
        dialog.set_response_appearance("remove", adw::ResponseAppearance::Destructive);
        dialog.connect_response(Some("remove"), move |_, _| remove());
        dialog.present(Some(parent));
        self.dialog.replace(Some(dialog));
    }

    /// The page is going away: so is its question.
    pub(crate) fn close_dialog(&self) {
        if let Some(dialog) = self.dialog.take() {
            dialog.force_close();
        }
    }
}
