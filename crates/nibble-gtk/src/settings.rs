// SPDX-License-Identifier: GPL-3.0-or-later
//! The settings page. A control shows what the user last asked for until the daemon has
//! answered; one call at a time sends the wishes.

use std::cell::{Cell, RefCell};
use std::mem::discriminant;
use std::rc::Rc;

use adw::prelude::*;
use gtk::{gio, glib};

use crate::autostart;
use crate::client::{Change, Client, Error, Settings};
use crate::files;
use crate::shared_folders::SharedFolders;
use crate::switch::Switch;
use crate::where_to_sync::{Edit, WhereToSync};
use crate::{style, text};

/// The choices under "Advanced": the daemon's name and ours.
const BACKENDS: [(&str, &str); 6] = [
    ("auto", "Automatic"),
    ("ext", "Wayland (ext-data-control)"),
    ("wlr", "Wayland (wlr-data-control)"),
    ("x11", "X11"),
    ("portal", "GNOME (portal)"),
    ("none", "Off"),
];

pub(crate) struct SettingsPage {
    pub(crate) page: adw::NavigationPage,
    client: Client,
    toast: Box<dyn Fn(&str)>,
    content: adw::PreferencesPage,
    name: adw::EntryRow,
    where_to_sync: WhereToSync,
    cap: adw::EntryRow,
    sensitive: Switch,
    images: Switch,
    notifications: Switch,
    notification_text: Switch,
    tray: Switch,
    stay_stopped: Switch,
    backend: adw::ComboRow,
    backend_handler: std::cell::OnceCell<glib::SignalHandlerId>,
    /// Hidden if the daemon cannot receive files.
    files: adw::PreferencesGroup,
    shared: SharedFolders,
    folder: adw::ActionRow,
    change_folder: adw::ButtonRow,
    default_folder: adw::ButtonRow,
    startup: adw::PreferencesGroup,
    autostart: Switch,
    /// What the daemon has, as far as we know.
    actual: RefCell<Option<Settings>>,
    /// Not yet taken by the daemon: at most one of each kind, oldest first.
    pending: RefCell<Vec<Change>>,
    sending: Cell<bool>,
    /// The daemon's values that the entries were last filled with.
    filled: RefCell<(Option<String>, Option<String>)>,
    autostart_actual: Cell<Option<bool>>,
    autostart_wish: Cell<Option<bool>>,
    /// The question before passwords are synced, while it is open.
    question: RefCell<Option<adw::AlertDialog>>,
}

impl std::fmt::Debug for SettingsPage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SettingsPage")
    }
}

fn entry(title: &str) -> adw::EntryRow {
    adw::EntryRow::builder()
        .title(title)
        .use_markup(false)
        .show_apply_button(true)
        .build()
}

/// Set the text as the daemon's, not as typing that waits to be applied.
fn fill(row: &adw::EntryRow, text: &str) {
    row.set_show_apply_button(false);
    row.set_text(text);
    row.set_show_apply_button(true);
}

/// An info button on a switch row, before the switch so that the switches stay in one column.
fn help_before_switch(row: &adw::SwitchRow, text: &str) {
    let button = style::help(&row.title(), text);
    row.add_suffix(&button);
    // The switch was added as the first suffix; there is no call that puts ours before it.
    if let Some(suffixes) = button.parent().and_downcast::<gtk::Box>() {
        suffixes.reorder_child_after(&button, None::<&gtk::Widget>);
    }
}

fn group(title: &str, description: Option<&str>) -> adw::PreferencesGroup {
    let group = adw::PreferencesGroup::builder().title(title).build();
    group.set_description(description);
    group
}

impl SettingsPage {
    pub(crate) fn new(client: Client, toast: impl Fn(&str) + 'static) -> Rc<Self> {
        let content = adw::PreferencesPage::new();

        let name = entry("Device name");
        let computer = group("This computer", None);
        computer.add(&name);
        content.add(&computer);

        let where_to_sync = WhereToSync::new();
        content.add(&where_to_sync.choices);
        content.add(&where_to_sync.list);

        let sensitive = Switch::new(
            "Sync passwords",
            "They then lie in the clipboard of the other devices.",
        );
        style::switch_tile(&sensitive.row, "channel-secure-symbolic");
        help_before_switch(
            &sensitive.row,
            "Copies that a password manager marks as sensitive. Off, they are not even read. On, \
             they are sent encrypted to the devices that have “Send passwords” turned on, on \
             their page.",
        );
        let passwords = group("Passwords", None);
        passwords.add(&sensitive.row);
        content.add(&passwords);

        let cap = entry("Largest text to send (KiB)");
        cap.set_input_purpose(gtk::InputPurpose::Digits);
        let size = group("Size limit", Some("From 1 to 1024 KiB."));
        size.add(&cap);
        content.add(&size);

        let images = Switch::new("Sync images", "Copied pictures of up to 20 MB");
        let pictures = group("Images", None);
        pictures.add(&images.row);
        content.add(&pictures);

        let folder = adw::ActionRow::builder()
            .use_markup(false)
            .title("Folder for received files")
            .subtitle_lines(0)
            .build();
        folder.add_css_class("property");
        let tile = style::tile("folder-download-symbolic");
        tile.add_css_class("nibble-amber");
        folder.add_prefix(&tile);
        let change_folder = adw::ButtonRow::builder().title("Change").build();
        let default_folder = adw::ButtonRow::builder().title("Use default").build();
        let files = group("Files", None);
        files.add(&folder);
        files.add(&change_folder);
        files.add(&default_folder);
        files.set_visible(false);
        content.add(&files);

        let shared = SharedFolders::new();
        content.add(&shared.group);

        let notifications = Switch::new("Notifications", "About copies, files and pairing");
        let notification_text = Switch::new(
            "Show the text in notifications",
            "The start of a text that waits for you. Passwords are never shown.",
        );
        notification_text.row.set_subtitle_lines(0);
        let tray = Switch::new("Tray icon", "Needs a desktop with a system tray");
        let desktop = group("Desktop", None);
        desktop.add(&notifications.row);
        desktop.add(&notification_text.row);
        desktop.add(&tray.row);
        let stay_stopped = Switch::new(
            "Stay off after “Stop sharing”",
            "On GNOME. Off, sync starts again at your next login.",
        );
        help_before_switch(
            &stay_stopped.row,
            "This is about the “Stop sharing” button in GNOME’s top bar. Off, sync starts again \
             when you next log in. On, it stays off until you press “Allow again” in this app.",
        );
        desktop.add(&stay_stopped.row);
        content.add(&desktop);

        let autostart = Switch::new("Start with your session", "Sync starts when you log in");
        let startup = group("Startup", None);
        startup.add(&autostart.row);
        startup.set_visible(false);
        content.add(&startup);

        let backend = adw::ComboRow::builder()
            .title("Clipboard method")
            .use_markup(false)
            .build();
        let labels: Vec<&str> = BACKENDS.iter().map(|b| b.1).collect();
        backend.set_model(Some(&gtk::StringList::new(&labels)));
        let advanced = adw::ExpanderRow::builder().title("Advanced").build();
        advanced.add_row(&backend);
        let last = group("", None);
        last.add(&advanced);
        content.add(&last);
        content.set_sensitive(false);

        let view = adw::ToolbarView::new();
        view.add_top_bar(&adw::HeaderBar::new());
        view.set_content(Some(&content));
        let this = Rc::new(Self {
            page: adw::NavigationPage::new(&view, "Settings"),
            client,
            toast: Box::new(toast),
            content,
            name,
            where_to_sync,
            cap,
            sensitive,
            images,
            notifications,
            notification_text,
            tray,
            stay_stopped,
            backend,
            backend_handler: std::cell::OnceCell::new(),
            files,
            shared,
            folder,
            change_folder,
            default_folder,
            startup,
            autostart,
            actual: RefCell::default(),
            pending: RefCell::default(),
            sending: Cell::default(),
            filled: RefCell::default(),
            autostart_actual: Cell::default(),
            autostart_wish: Cell::default(),
            question: RefCell::default(),
        });
        this.connect();
        this.load();
        this
    }

    /// A handler that does nothing once the page is gone.
    fn with<A>(self: &Rc<Self>, f: impl Fn(&Rc<Self>, A) + 'static) -> impl Fn(A) + 'static {
        let weak = Rc::downgrade(self);
        move |a| {
            if let Some(this) = weak.upgrade() {
                f(&this, a);
            }
        }
    }

    /// Share the chosen folder (also what the test does instead of the chooser).
    pub(crate) fn share(&self, folder: &gio::File) {
        self.shared.share(folder);
    }

    /// Scroll to the shared folders, once they are there.
    pub(crate) fn focus_shared_folders(&self) {
        self.shared.focus();
    }

    fn connect(self: &Rc<Self>) {
        let name = self.with(|this, ()| this.apply_name());
        self.name.connect_apply(move |_| name(()));
        let cap = self.with(|this, ()| this.apply_cap());
        self.cap.connect_apply(move |_| cap(()));
        let change = self.with(|this, ()| this.choose_folder());
        self.change_folder.connect_activated(move |_| change(()));
        let default = self.with(|this, ()| this.want(Change::FileFolder(String::new())));
        self.default_folder.connect_activated(move |_| default(()));
        self.sensitive
            .connect(self.with(|this, on| this.sensitive_toggled(on)));
        self.images
            .connect(self.with(|this, on| this.want(Change::SyncImages(on))));
        self.notifications
            .connect(self.with(|this, on| this.want(Change::Notifications(on))));
        self.notification_text
            .connect(self.with(|this, on| this.want(Change::NotificationText(on))));
        self.tray
            .connect(self.with(|this, on| this.want(Change::Tray(on))));
        self.stay_stopped
            .connect(self.with(|this, on| this.want(Change::StayStopped(on))));
        let choose = Rc::new(self.with(|this, on: &'static str| {
            this.want(Change::SyncOn(on.to_owned()));
        }));
        self.where_to_sync.connect(move |on| choose(on));
        let chosen = self.with(|this, index: u32| {
            if let Some((value, _)) = BACKENDS.get(index as usize) {
                this.want(Change::Backend((*value).to_owned()));
            }
        });
        let handler = self
            .backend
            .connect_selected_notify(move |row| chosen(row.selected()));
        let _ = self.backend_handler.set(handler);
        self.autostart
            .connect(self.with(|this, on| this.autostart_toggled(on)));
    }

    /// Read the networks again: the window calls this on every change and every few seconds.
    pub(crate) fn load_networks(self: &Rc<Self>) {
        let this = self.clone();
        glib::spawn_future_local(async move {
            // A failure means the daemon is going away; its name change follows.
            let Ok(networks) = this.client.networks().await else {
                return;
            };
            let weak = Rc::downgrade(&this);
            this.where_to_sync.show_networks(&networks, move |edit| {
                if let Some(this) = weak.upgrade() {
                    this.edit_networks(edit);
                }
            });
        });
    }

    fn edit_networks(self: &Rc<Self>, edit: Edit) {
        let this = self.clone();
        glib::spawn_future_local(async move {
            let result = match &edit {
                Edit::Add(id) => this.client.add_network(id).await,
                Edit::Remove(id) => this.client.remove_network(id).await,
            };
            if let Err(e) = result {
                this.failed(e);
            }
            this.load_networks();
        });
    }

    /// Read what the daemon and systemd have.
    fn load(self: &Rc<Self>) {
        let this = self.clone();
        glib::spawn_future_local(async move {
            match this.client.settings().await {
                Ok(settings) => {
                    this.actual.replace(Some(settings));
                    this.content.set_sensitive(true);
                    this.render();
                }
                Err(e) => this.failed(e),
            }
            this.load_networks();
            this.shared.load(this.client.clone());
            let enabled = autostart::enabled(&this.client.connection()).await;
            this.autostart_actual.set(enabled);
            this.render();
        });
    }

    fn failed(&self, e: Error) {
        (self.toast)(text::error(e));
    }

    /// The daemon's settings with the wishes on top.
    fn wished(&self) -> Option<Settings> {
        let mut s = self.actual.borrow().clone()?;
        for change in self.pending.borrow().iter() {
            change.apply(&mut s);
        }
        Some(s)
    }

    fn render(&self) {
        let enabled = self.autostart_wish.get().or(self.autostart_actual.get());
        self.startup.set_visible(enabled.is_some());
        self.autostart.show(enabled == Some(true));
        let Some(s) = self.wished() else { return };
        // An entry is only touched when the daemon's value changes: the user may be typing.
        let name = text::detail(&s.name);
        let cap = s.text_cap_bytes.div_ceil(1024).to_string();
        let mut filled = self.filled.borrow_mut();
        if filled.0.as_ref() != Some(&name) {
            fill(&self.name, &name);
            filled.0 = Some(name);
        }
        if filled.1.as_ref() != Some(&cap) {
            fill(&self.cap, &cap);
            filled.1 = Some(cap);
        }
        drop(filled);
        self.where_to_sync.show_choice(&s.sync_on);
        self.sensitive
            .show(s.sync_sensitive || self.question.borrow().is_some());
        self.files.set_visible(s.file_folder.is_some());
        let folder = text::file_name(s.file_folder.as_deref().unwrap_or_default(), 200);
        self.folder.set_subtitle(&folder);
        self.images.show(s.sync_images);
        self.notifications.show(s.notifications);
        self.notification_text.show(s.notification_text);
        self.notification_text.row.set_sensitive(s.notifications);
        self.tray.show(s.tray);
        self.stay_stopped.show(s.stay_stopped);
        let index = BACKENDS
            .iter()
            .position(|b| b.0 == s.backend)
            .and_then(|i| u32::try_from(i).ok())
            .unwrap_or(gtk::INVALID_LIST_POSITION);
        if let Some(handler) = self.backend_handler.get() {
            self.backend.block_signal(handler);
            self.backend.set_selected(index);
            self.backend.unblock_signal(handler);
        }
    }

    /// Fill the entries again, after a refused value.
    fn refill(&self) {
        self.filled.take();
        self.render();
    }

    fn apply_name(self: &Rc<Self>) {
        let typed = self.name.text();
        match text::new_name(&typed) {
            Ok(name) => self.want(Change::Name(name)),
            Err(why) => {
                (self.toast)(why);
                self.refill();
            }
        }
    }

    fn apply_cap(self: &Rc<Self>) {
        match text::text_cap(&self.cap.text()) {
            Ok(bytes) => {
                self.want(Change::TextCap(bytes));
                // " 064 " is shown as "64".
                self.refill();
            }
            Err(why) => {
                (self.toast)(why);
                self.refill();
            }
        }
    }

    fn sensitive_toggled(self: &Rc<Self>, on: bool) {
        if !on {
            self.want(Change::SyncSensitive(false));
            return;
        }
        let dialog = adw::AlertDialog::builder()
            .heading("Sync passwords?")
            .body(
                "Passwords and other sensitive copies made here will be sent, encrypted, to the \
                 devices that you allow to get them, and will lie in their clipboard. Each \
                 device also needs “Send passwords” on its page.",
            )
            .default_response("cancel")
            .close_response("cancel")
            .build();
        dialog.add_response("cancel", "Cancel");
        dialog.add_response("on", "Turn On");
        dialog.set_response_appearance("on", adw::ResponseAppearance::Suggested);
        let answer = self.with(|this, on: bool| {
            this.question.take();
            if on {
                this.want(Change::SyncSensitive(true));
            } else {
                this.render();
            }
        });
        dialog.connect_response(None, move |_, response| answer(response == "on"));
        self.question.replace(Some(dialog.clone()));
        dialog.present(Some(&self.content));
    }

    fn want(self: &Rc<Self>, change: Change) {
        {
            let mut pending = self.pending.borrow_mut();
            let same = |c: &Change| discriminant(c) == discriminant(&change);
            match pending.iter_mut().find(|c| same(c)) {
                Some(older) => *older = change,
                None => pending.push(change),
            }
        }
        self.render();
        if !self.sending.replace(true) {
            self.send();
        }
    }

    fn send(self: &Rc<Self>) {
        let this = self.clone();
        glib::spawn_future_local(async move {
            loop {
                let Some(change) = this.pending.borrow().first().cloned() else {
                    break;
                };
                match this.client.set_setting(&change).await {
                    Ok(()) => {
                        if let Some(actual) = this.actual.borrow_mut().as_mut() {
                            change.apply(actual);
                        }
                        // A newer wish of the same kind stays.
                        this.pending.borrow_mut().retain(|c| *c != change);
                        // The daemon says which folder that is.
                        if matches!(change, Change::FileFolder(_))
                            && let Ok(settings) = this.client.settings().await
                        {
                            this.actual.replace(Some(settings));
                        }
                    }
                    Err(refusal) => {
                        match &refusal.why {
                            Some(why) => this.shared.folder_refused(why),
                            None => this.failed(refusal.error),
                        }
                        this.pending
                            .borrow_mut()
                            .retain(|c| discriminant(c) != discriminant(&change));
                        if let Ok(settings) = this.client.settings().await {
                            this.actual.replace(Some(settings));
                        }
                        this.refill();
                    }
                }
                this.render();
            }
            this.sending.set(false);
        });
    }

    fn choose_folder(self: &Rc<Self>) {
        let dialog = gtk::FileDialog::builder()
            .title("Received files")
            .accept_label("Choose")
            .build();
        let wished = self.wished().and_then(|s| s.file_folder);
        if let Some(folder) = wished.and_then(|f| files::nearest_folder(&f)) {
            dialog.set_initial_folder(Some(&gio::File::for_path(folder)));
        }
        let window = self.content.root().and_downcast::<gtk::Window>();
        let chosen = self.with(|this, folder: gio::File| this.folder_chosen(&folder));
        dialog.select_folder(window.as_ref(), gio::Cancellable::NONE, move |result| {
            // Closing the dialog is an error too; nothing to say then.
            if let Ok(folder) = result {
                chosen(folder);
            }
        });
    }

    pub(crate) fn folder_chosen(self: &Rc<Self>, folder: &gio::File) {
        match files::local_path(folder) {
            Some(path) => self.want(Change::FileFolder(path)),
            None => (self.toast)("Choose a folder on this computer."),
        }
    }

    fn autostart_toggled(self: &Rc<Self>, on: bool) {
        if self.autostart_wish.replace(Some(on)).is_some() {
            return; // The running call's task sends it next.
        }
        let this = self.clone();
        glib::spawn_future_local(async move {
            let bus = this.client.connection();
            let mut sent = on;
            loop {
                let result = autostart::set(&bus, sent).await;
                if result.is_ok()
                    && let Some(next) = this.autostart_wish.get().filter(|&n| n != sent)
                {
                    sent = next;
                    continue;
                }
                if let Err(e) = result {
                    this.failed(e);
                }
                this.autostart_actual.set(autostart::enabled(&bus).await);
                // Flipped again while we asked?
                match this.autostart_wish.get().filter(|&n| n != sent) {
                    Some(next) if result.is_ok() => sent = next,
                    _ => break,
                }
            }
            this.autostart_wish.set(None);
            this.render();
        });
    }

    /// The page is going away: so is its question.
    pub(crate) fn close_dialog(&self) {
        self.shared.close_dialog();
        if let Some(dialog) = self.question.take() {
            dialog.force_close();
        }
    }

    /// Something is still on its way to the daemon or to systemd.
    pub(crate) fn busy(&self) -> bool {
        self.sending.get() || self.autostart_wish.get().is_some() || self.shared.busy()
    }

    pub(crate) fn loaded(&self) -> bool {
        self.content.is_sensitive()
    }
}
