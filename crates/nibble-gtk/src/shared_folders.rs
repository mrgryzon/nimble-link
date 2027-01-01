// SPDX-License-Identifier: GPL-3.0-or-later
//! The "Shared folders" group of the settings: the list, "Add folder" and remove. Hidden if the
//! daemon cannot share folders.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use adw::prelude::*;
use gtk::{gio, glib};

use crate::browse;
use crate::client::{Client, Refusal, SharedFolder};
use crate::files;
use crate::{style, text};

pub(crate) struct SharedFolders {
    pub(crate) group: adw::PreferencesGroup,
    inner: Rc<Inner>,
}

struct Inner {
    list: gtk::ListBox,
    add: adw::ButtonRow,
    group: glib::WeakRef<adw::PreferencesGroup>,
    client: RefCell<Option<Client>>,
    busy: Cell<u32>,
    /// Scroll here once the list is shown.
    focus: Cell<bool>,
    dialog: RefCell<Option<adw::AlertDialog>>,
}

impl SharedFolders {
    pub(crate) fn new() -> Self {
        let group = adw::PreferencesGroup::builder()
            .title("Shared folders")
            .description(
                "Devices you allow can look through these folders and copy files, but change \
                 nothing.",
            )
            .visible(false)
            .build();
        // A list of our own: the rows come and go.
        let list = gtk::ListBox::builder()
            .selection_mode(gtk::SelectionMode::None)
            .css_classes(["boxed-list"])
            .build();
        let add = adw::ButtonRow::builder()
            .title("Add folder")
            .start_icon_name("list-add-symbolic")
            .build();
        let end = gtk::ListBox::builder()
            .selection_mode(gtk::SelectionMode::None)
            .css_classes(["boxed-list"])
            .margin_top(12)
            .build();
        end.append(&add);
        group.add(&list);
        group.add(&end);
        let inner = Rc::new(Inner {
            list,
            add,
            group: group.downgrade(),
            client: RefCell::default(),
            busy: Cell::default(),
            focus: Cell::default(),
            dialog: RefCell::default(),
        });
        let weak = Rc::downgrade(&inner);
        inner.add.connect_activated(move |_| {
            if let Some(inner) = weak.upgrade() {
                inner.choose();
            }
        });
        Self { group, inner }
    }

    pub(crate) fn load(&self, client: Client) {
        self.inner.client.replace(Some(client));
        self.inner.load();
    }

    /// The folder for received files was not taken: the daemon's reason, in a dialog like ours.
    pub(crate) fn folder_refused(&self, why: &str) {
        self.inner.say("Folder for received files", &sentence(why));
    }

    pub(crate) fn share(&self, folder: &gio::File) {
        self.inner.share(folder);
    }

    pub(crate) fn focus(&self) {
        self.inner.focus.set(true);
        self.inner.focus_if_shown();
    }

    pub(crate) fn busy(&self) -> bool {
        self.inner.busy.get() > 0
    }

    pub(crate) fn close_dialog(&self) {
        if let Some(dialog) = self.inner.dialog.take() {
            dialog.force_close();
        }
    }
}

impl Inner {
    fn focus_if_shown(self: &Rc<Self>) {
        if !self.focus.get() || self.group.upgrade().is_none_or(|g| !g.is_visible()) {
            return;
        }
        self.focus.set(false);
        // At the second frame: the rows are laid out then, and the page scrolls to the right
        // place.
        let frames = Cell::new(0);
        self.add.add_tick_callback(move |add, _| {
            frames.set(frames.get() + 1);
            if frames.get() < 2 {
                return glib::ControlFlow::Continue;
            }
            add.grab_focus();
            glib::ControlFlow::Break
        });
    }

    /// Run a call and read the list again.
    fn call<F>(self: &Rc<Self>, call: impl FnOnce(Client) -> F + 'static)
    where
        F: Future<Output = Result<(), Refusal>>,
    {
        let Some(client) = self.client.borrow().clone() else {
            return;
        };
        self.busy.set(self.busy.get() + 1);
        let this = self.clone();
        glib::spawn_future_local(async move {
            if let Err(refusal) = call(client).await {
                this.refused(&refusal);
            }
            this.load();
            this.busy.set(this.busy.get() - 1);
        });
    }

    fn load(self: &Rc<Self>) {
        let Some(client) = self.client.borrow().clone() else {
            return;
        };
        self.busy.set(self.busy.get() + 1);
        let this = self.clone();
        glib::spawn_future_local(async move {
            let folders = client.shared_folders().await;
            if let Some(group) = this.group.upgrade() {
                // It fails with an older daemon.
                group.set_visible(folders.is_ok());
            }
            if let Ok(folders) = folders {
                this.show(&folders);
                this.focus_if_shown();
            }
            this.busy.set(this.busy.get() - 1);
        });
    }

    fn show(self: &Rc<Self>, folders: &[SharedFolder]) {
        self.list.remove_all();
        if folders.is_empty() {
            let row = adw::ActionRow::builder()
                .title("No folders are shared.")
                .build();
            self.list.append(&row);
        }
        for folder in folders {
            let name = browse::shown_name(&folder.name);
            let row = adw::ActionRow::builder()
                .use_markup(false)
                .title_lines(2)
                .subtitle_lines(0)
                .build();
            // Set after `use_markup`: given to the builder, they are read as markup first.
            row.set_title(&name);
            let place = text::file_name(&folder.folder, 200);
            if folder.unavailable {
                row.set_subtitle(&format!("Not available: {place}"));
            } else {
                row.set_subtitle(&place);
            }
            let remove = gtk::Button::builder()
                .icon_name("user-trash-symbolic")
                .tooltip_text("Stop sharing")
                .valign(gtk::Align::Center)
                .css_classes(["flat"])
                .build();
            remove.update_property(&[gtk::accessible::Property::Label(&format!(
                "Stop sharing {name}"
            ))]);
            let weak = Rc::downgrade(self);
            let id = folder.id;
            remove.connect_clicked(move |button| {
                button.set_sensitive(false);
                if let Some(this) = weak.upgrade() {
                    this.call(move |client| async move {
                        let removed = client.unshare_folder(id).await;
                        removed.map_err(|error| Refusal { error, why: None })
                    });
                }
            });
            let tile = style::tile("folder-symbolic");
            tile.add_css_class("nibble-on");
            row.add_prefix(&tile);
            row.add_suffix(&remove);
            self.list.append(&row);
        }
    }

    fn choose(self: &Rc<Self>) {
        let dialog = gtk::FileDialog::builder()
            .title("Share a folder")
            .accept_label("Share")
            .build();
        let window = self.add.root().and_downcast::<gtk::Window>();
        let weak = Rc::downgrade(self);
        dialog.select_folder(window.as_ref(), gio::Cancellable::NONE, move |result| {
            // Closing the dialog is an error too; nothing to say then.
            if let (Some(this), Ok(folder)) = (weak.upgrade(), result) {
                this.share(&folder);
            }
        });
    }

    fn share(self: &Rc<Self>, folder: &gio::File) {
        let Some(path) = files::local_path(folder) else {
            self.say("Folder sharing", "Choose a folder on this computer.");
            return;
        };
        self.call(move |client| async move { client.share_folder(&path).await });
    }

    fn refused(&self, refusal: &Refusal) {
        match &refusal.why {
            Some(why) => self.say("Folder sharing", &sentence(why)),
            None => self.say("Folder sharing", text::error(refusal.error)),
        }
    }

    /// A dialog: the reason is a sentence that a toast would cut off.
    fn say(&self, heading: &str, why: &str) {
        let dialog = adw::AlertDialog::builder()
            .heading(heading)
            .body_use_markup(false)
            .body(why)
            .default_response("close")
            .close_response("close")
            .build();
        dialog.add_response("close", "Close");
        dialog.present(Some(&self.add));
        self.dialog.replace(Some(dialog));
    }
}

/// The daemon's reason as a sentence.
fn sentence(why: &str) -> String {
    let why = text::detail(why);
    let mut chars = why.chars();
    match chars.next() {
        Some(first) => format!("{}{}.", first.to_uppercase(), chars.as_str()),
        None => text::error(crate::client::Error::Failed).into(),
    }
}
