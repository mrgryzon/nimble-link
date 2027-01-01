// SPDX-License-Identifier: GPL-3.0-or-later
//! The page of one folder of another device: the list of its shared folders, or what is in one.
//! Opening a folder is another page, so that "back" goes up and a late answer only reaches the
//! page that asked.
//!
//! A folder can have thousands of entries: the list reuses its rows.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use adw::prelude::*;
use gtk::{gdk, gio, glib, pango};

use crate::browse::{self, Level, Problem, State};
use crate::client::{Client, Listing};
use crate::picture::Picture;
use crate::{style, text};

const LOADING: &str = "loading";
const STATUS: &str = "status";
const LIST: &str = "list";

/// A folder below a shared one, as the daemon wants it.
#[derive(Clone)]
pub(crate) struct Place {
    /// 0: the list of shared folders.
    pub(crate) folder: u32,
    pub(crate) path: Vec<String>,
}

/// Opens a folder: its place and its name.
type Open = Box<dyn Fn(Place, &str)>;

/// What the window does for a page.
pub(crate) struct Host {
    pub(crate) open: Open,
    pub(crate) toast: Box<dyn Fn(&str)>,
}

pub(crate) struct BrowsePage {
    pub(crate) page: adw::NavigationPage,
    client: Client,
    host: Host,
    /// Device ID.
    peer: String,
    peer_name: RefCell<String>,
    place: Place,
    level: RefCell<Level>,
    /// The request on its way.
    request: RefCell<Option<glib::JoinHandle<()>>>,
    /// The device is connected and lets us look.
    allowed: Cell<bool>,
    stack: gtk::Stack,
    status: adw::StatusPage,
    retry: gtk::Button,
    notes: gtk::Label,
    model: gio::ListStore,
    list: gtk::ListView,
    /// The rows that exist: about as many as are visible.
    items: RefCell<Vec<gtk::ListItem>>,
    bar: gtk::ActionBar,
    count: gtk::Label,
    copy: gtk::Button,
}

impl std::fmt::Debug for BrowsePage {
    /// Without names, which are private.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("BrowsePage")
    }
}

impl Drop for BrowsePage {
    fn drop(&mut self) {
        self.cancel();
    }
}

/// The widgets of a row, in the order in which they are appended.
fn row_widgets() -> gtk::Box {
    let row = gtk::Box::builder()
        .spacing(12)
        .margin_top(6)
        .margin_bottom(6)
        .margin_start(6)
        .margin_end(6)
        .build();
    row.append(&style::tile("text-x-generic-symbolic"));
    let words = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .valign(gtk::Align::Center)
        .hexpand(true)
        .build();
    let name = gtk::Label::builder()
        .xalign(0.0)
        // In the middle, so that the extension stays visible.
        .ellipsize(pango::EllipsizeMode::Middle)
        .single_line_mode(true)
        .build();
    let detail = gtk::Label::builder()
        .xalign(0.0)
        .ellipsize(pango::EllipsizeMode::End)
        .css_classes(["dim-label", "caption", "numeric"])
        .build();
    words.append(&name);
    words.append(&detail);
    row.append(&words);
    // The row as a whole is what is clicked and focused.
    let check = gtk::CheckButton::builder()
        // The row says whether it is selected.
        .accessible_role(gtk::AccessibleRole::Presentation)
        .can_target(false)
        .focusable(false)
        .build();
    row.append(&check);
    row.append(&gtk::Image::from_icon_name("go-next-symbolic"));
    row
}

impl BrowsePage {
    pub(crate) fn new(
        client: Client,
        host: Host,
        peer: &str,
        peer_name: &str,
        place: Place,
        title: &str,
    ) -> Rc<Self> {
        let stack = gtk::Stack::new();
        let spinner = adw::Spinner::builder()
            .width_request(32)
            .height_request(32)
            .build();
        let loading = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(12)
            .valign(gtk::Align::Center)
            .build();
        loading.append(&spinner);
        loading.append(&gtk::Label::new(Some("Loading…")));
        stack.add_named(&loading, Some(LOADING));

        let retry = gtk::Button::builder()
            .label("Try again")
            .halign(gtk::Align::Center)
            .css_classes(["pill"])
            .build();
        let status = adw::StatusPage::builder().child(&retry).build();
        status.add_css_class("compact");
        stack.add_named(&status, Some(STATUS));

        let notes = gtk::Label::builder().wrap(true).xalign(0.0).build();
        let model = gio::ListStore::new::<glib::BoxedAnyObject>();
        let factory = gtk::SignalListItemFactory::new();
        let list = gtk::ListView::builder()
            .model(&gtk::NoSelection::new(Some(model.clone())))
            .factory(&factory)
            .single_click_activate(true)
            .show_separators(true)
            .build();
        list.add_css_class("rich-list");
        list.update_property(&[gtk::accessible::Property::Label(title)]);
        // A card that is as high as its rows, up to the room there is; then it scrolls.
        let scrolled = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .propagate_natural_height(true)
            .valign(gtk::Align::Start)
            .vexpand(true)
            .overflow(gtk::Overflow::Hidden)
            .css_classes(["card", "nibble-files"])
            .child(&list)
            .build();
        let content = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(12)
            .margin_top(12)
            .margin_bottom(12)
            .margin_start(12)
            .margin_end(12)
            .build();
        content.append(&notes);
        content.append(&scrolled);
        // As wide as the other pages.
        let clamp = adw::Clamp::builder().child(&content).build();
        stack.add_named(&clamp, Some(LIST));

        let bar = gtk::ActionBar::new();
        let count = gtk::Label::new(None);
        count.add_css_class("numeric");
        bar.pack_start(&count);
        let copy = gtk::Button::builder()
            .label("Copy to this device")
            .css_classes(["suggested-action"])
            .build();
        bar.pack_end(&copy);

        let view = adw::ToolbarView::new();
        view.add_top_bar(&adw::HeaderBar::new());
        view.set_content(Some(&stack));
        view.add_bottom_bar(&bar);
        let this = Rc::new(Self {
            page: adw::NavigationPage::new(&view, title),
            client,
            host,
            peer: peer.to_owned(),
            peer_name: RefCell::new(peer_name.to_owned()),
            place,
            level: RefCell::default(),
            request: RefCell::default(),
            allowed: Cell::new(true),
            stack,
            status,
            retry,
            notes,
            model,
            list,
            items: RefCell::default(),
            bar,
            count,
            copy,
        });
        this.connect(&factory);
        this.load();
        this
    }

    fn connect(self: &Rc<Self>, factory: &gtk::SignalListItemFactory) {
        let weak = Rc::downgrade(self);
        factory.connect_setup(move |_, item| {
            let (Some(this), Some(item)) = (weak.upgrade(), item.downcast_ref::<gtk::ListItem>())
            else {
                return;
            };
            item.set_child(Some(&row_widgets()));
            this.items.borrow_mut().push(item.clone());
        });
        let weak = Rc::downgrade(self);
        factory.connect_bind(move |_, item| {
            if let (Some(this), Some(item)) = (weak.upgrade(), item.downcast_ref()) {
                this.bind(item);
            }
        });
        let weak = Rc::downgrade(self);
        factory.connect_teardown(move |_, item| {
            if let Some(this) = weak.upgrade() {
                this.items
                    .borrow_mut()
                    .retain(|i| i.upcast_ref::<glib::Object>() != item);
            }
        });
        let weak = Rc::downgrade(self);
        self.list.connect_activate(move |_, position| {
            if let Some(this) = weak.upgrade() {
                this.activate(position);
            }
        });
        // Space chooses, as Enter does: a list view of its own would only move the focus.
        // Tab leaves the list, where GTK would keep the focus on the row; the arrows move between
        // the rows.
        let keys = gtk::EventControllerKey::new();
        // Before the row, which takes Space for a selection that this list does not have.
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak = Rc::downgrade(self);
        keys.connect_key_pressed(move |_, key, _, state| {
            let Some(this) = weak.upgrade() else {
                return glib::Propagation::Proceed;
            };
            let direction = match key {
                gdk::Key::Tab if !state.contains(gdk::ModifierType::SHIFT_MASK) => {
                    Some(gtk::DirectionType::TabForward)
                }
                gdk::Key::Tab | gdk::Key::ISO_Left_Tab => Some(gtk::DirectionType::TabBackward),
                _ => None,
            };
            if let Some(direction) = direction
                && let Some(scrolled) = this.list.ancestor(gtk::ScrolledWindow::static_type())
            {
                // What Ctrl+Tab does in a scrolled window.
                scrolled.emit_by_name::<()>("move-focus-out", &[&direction]);
                return glib::Propagation::Stop;
            }
            match this.focused().filter(|_| key == gdk::Key::space) {
                Some(position) => {
                    this.activate(position);
                    glib::Propagation::Stop
                }
                None => glib::Propagation::Proceed,
            }
        });
        self.list.add_controller(keys);
        // Back from the button into the list: GTK would keep the focus on the button.
        let keys = gtk::EventControllerKey::new();
        let weak = Rc::downgrade(self);
        keys.connect_key_pressed(move |_, key, _, state| {
            let back = key == gdk::Key::ISO_Left_Tab
                || (key == gdk::Key::Tab && state.contains(gdk::ModifierType::SHIFT_MASK));
            match weak.upgrade() {
                Some(this) if back && !state.contains(gdk::ModifierType::CONTROL_MASK) => {
                    this.list.grab_focus();
                    glib::Propagation::Stop
                }
                _ => glib::Propagation::Proceed,
            }
        });
        self.copy.add_controller(keys);
        let weak = Rc::downgrade(self);
        self.retry.connect_clicked(move |_| {
            if let Some(this) = weak.upgrade() {
                this.load();
            }
        });
        let weak = Rc::downgrade(self);
        self.copy.connect_clicked(move |_| {
            if let Some(this) = weak.upgrade() {
                this.copy_chosen();
            }
        });
        // A page below another one reads again when it is back after a lost connection.
        let weak = Rc::downgrade(self);
        self.page.connect_showing(move |_| {
            if let Some(this) = weak.upgrade()
                && this.allowed.get()
                && matches!(
                    this.level.borrow().state,
                    State::Problem(Problem::Lost | Problem::NotShared)
                )
            {
                this.load();
            }
        });
    }

    /// The position of the row that has the keyboard focus.
    fn focused(&self) -> Option<u32> {
        let focus = self.list.root()?.focus()?;
        let items = self.items.borrow();
        let item = items
            .iter()
            .find(|i| i.child().and_then(|c| c.parent()).as_ref() == Some(&focus))?;
        Some(item.position())
    }

    /// Show the entry of a row that is (again) on screen.
    fn bind(&self, item: &gtk::ListItem) {
        let level = self.level.borrow();
        let index = item.position() as usize;
        let (Some(entry), Some(row)) = (level.entry(index), item.child()) else {
            return;
        };
        let Some(image) = row.first_child().and_downcast::<gtk::Image>() else {
            return;
        };
        let words = image.next_sibling();
        let name = words.as_ref().and_then(|w| w.first_child());
        let detail = name.as_ref().and_then(|n| n.next_sibling());
        let check = words.as_ref().and_then(|w| w.next_sibling());
        let next = check.as_ref().and_then(|c| c.next_sibling());
        let (Some(name), Some(detail), Some(check), Some(next)) = (
            name.and_downcast::<gtk::Label>(),
            detail.and_downcast::<gtk::Label>(),
            check.and_downcast::<gtk::CheckButton>(),
            next,
        ) else {
            return;
        };
        style::set_class(&image, "nibble-on", entry.folder);
        image.set_icon_name(Some(if entry.folder {
            "folder-symbolic"
        } else {
            "text-x-generic-symbolic"
        }));
        name.set_label(&browse::shown_name(&entry.name));
        let more = browse::detail(entry);
        detail.set_visible(!more.is_empty());
        detail.set_label(&more);
        let chosen = level.is_chosen(index);
        check.set_visible(!entry.folder);
        check.set_active(chosen);
        next.set_visible(entry.folder);
        item.set_accessible_label(&browse::spoken(entry, chosen));
    }

    /// A folder opens; a file is chosen or left.
    pub(crate) fn activate(&self, position: u32) {
        let index = position as usize;
        let entry = self.level.borrow().entry(index).cloned();
        let Some(entry) = entry else { return };
        if entry.folder {
            let mut place = self.place.clone();
            if place.folder == 0 {
                place.folder = entry.id;
            } else {
                place.path.push(entry.name.clone());
            }
            (self.host.open)(place, &browse::shown_name(&entry.name));
            return;
        }
        let toggled = self.level.borrow_mut().toggle(index);
        match toggled {
            Ok(chosen) => {
                self.list.announce(
                    if chosen { "Selected" } else { "Not selected" },
                    gtk::AccessibleAnnouncementPriority::Medium,
                );
                let item = self
                    .items
                    .borrow()
                    .iter()
                    .find(|i| i.position() == position)
                    .cloned();
                if let Some(item) = item {
                    self.bind(&item);
                }
                self.show_count();
            }
            Err(why) => (self.host.toast)(&why),
        }
    }

    fn show_count(&self) {
        let level = self.level.borrow();
        self.bar.set_revealed(level.has_files());
        let n = level.chosen_count();
        self.count.set_label(&format!("{n} selected"));
        self.copy.set_sensitive(n > 0);
    }

    fn cancel(&self) {
        if let Some(request) = self.request.take() {
            request.abort();
        }
    }

    /// Ask the other device.
    fn load(self: &Rc<Self>) {
        self.cancel();
        let asked = self.level.borrow_mut().ask();
        self.render();
        let (client, peer, place) = (self.client.clone(), self.peer.clone(), self.place.clone());
        let weak = Rc::downgrade(self);
        let request = glib::spawn_future_local(async move {
            let answer = client.browse(&peer, place.folder, &place.path).await;
            let Some(this) = weak.upgrade() else { return };
            let answer = answer.map_err(|r| Problem::from_refusal(&r));
            let counts = this.level.borrow_mut().answer(asked, answer);
            if counts {
                this.render();
            }
        });
        self.request.replace(Some(request));
    }

    fn render(&self) {
        let level = self.level.borrow();
        // The rows read the level: nothing is borrowed mutably while the model changes.
        self.model.remove_all();
        let shown = match &level.state {
            State::Loading => LOADING,
            State::Listed(listing) if listing.entries.is_empty() => {
                self.show_empty(listing);
                STATUS
            }
            State::Listed(listing) => {
                let notes = browse::notes(listing);
                self.notes.set_visible(!notes.is_empty());
                self.notes.set_label(&notes.join("\n"));
                let rows: Vec<glib::BoxedAnyObject> = (0..listing.entries.len())
                    .map(glib::BoxedAnyObject::new)
                    .collect();
                self.model.splice(0, 0, &rows);
                LIST
            }
            State::Problem(problem) => {
                let (title, what) = problem.words(&self.peer_name.borrow());
                // Anew: the picture of an empty folder took the icon's place.
                self.status.set_paintable(gdk::Paintable::NONE);
                self.status.set_icon_name(None);
                self.status.set_icon_name(Some("dialog-warning-symbolic"));
                self.status.set_title(&title);
                // The description reads markup, and the name of a device is data.
                self.status
                    .set_description(Some(&glib::markup_escape_text(&what)));
                self.retry.set_visible(self.allowed.get());
                STATUS
            }
        };
        drop(level);
        self.stack.set_visible_child_name(shown);
        self.show_count();
        if shown == LIST {
            self.list.grab_focus();
        }
    }

    fn show_empty(&self, listing: &Listing) {
        let title = if self.place.folder == 0 {
            "No folders are shared."
        } else {
            "This folder is empty"
        };
        self.status.set_icon_name(None);
        self.status
            .set_paintable(Picture::Empty.paintable().as_ref());
        self.status.set_title(title);
        let notes = browse::notes(listing).join("\n");
        self.status.set_description(Some(&notes));
        self.retry.set_visible(false);
    }

    /// The device changed. `allowed`: connected and it lets us look; `blocked`: why not.
    pub(crate) fn peer_changed(self: &Rc<Self>, name: &str, blocked: Option<Problem>) {
        self.peer_name.replace(name.to_owned());
        let was = self.allowed.replace(blocked.is_none());
        match blocked {
            Some(problem) => {
                let shows = matches!(self.level.borrow().state, State::Problem(p) if p == problem);
                if !shows {
                    self.cancel();
                    self.level.borrow_mut().block(problem);
                    self.render();
                }
            }
            // Only when it changes: else a failing folder would be asked for again and again.
            None if !was && self.page.is_mapped() => self.load(),
            None => {}
        }
    }

    fn copy_chosen(self: &Rc<Self>) {
        let files = self.level.borrow().chosen_files();
        if files.is_empty() {
            return;
        }
        // The button goes off and would take the focus with it: nothing would hear Alt+Left.
        self.list.grab_focus();
        self.copy.set_sensitive(false);
        let (client, peer, place) = (self.client.clone(), self.peer.clone(), self.place.clone());
        let weak = Rc::downgrade(self);
        // Not cancelled with the page: the user asked for the copy.
        glib::spawn_future_local(async move {
            let result = client
                .copy_files(&peer, place.folder, &place.path, &files)
                .await;
            let Some(this) = weak.upgrade() else { return };
            match result {
                Ok(()) => {
                    this.level.borrow_mut().clear_chosen();
                    let items = this.items.borrow().clone();
                    for item in items
                        .iter()
                        .filter(|i| i.position() != gtk::INVALID_LIST_POSITION)
                    {
                        this.bind(item);
                    }
                    let n = files.len();
                    let s = if n == 1 { "" } else { "s" };
                    (this.host.toast)(&format!("Copying {n} file{s}. See Transfers."));
                }
                Err(e) => (this.host.toast)(text::error(e)),
            }
            this.show_count();
        });
    }

    // ----- for the UI test -----

    /// The list, once it has entries.
    pub(crate) fn list(&self) -> gtk::ListView {
        self.list.clone()
    }

    /// Show an answer that a test cannot bring about; `None`: still loading.
    pub(crate) fn inject(&self, answer: Option<Result<Listing, Problem>>) {
        self.cancel();
        let asked = self.level.borrow_mut().ask();
        if let Some(answer) = answer {
            self.level.borrow_mut().answer(asked, answer);
        }
        self.render();
    }

    /// The names of the entries, as listed.
    pub(crate) fn names(&self) -> Vec<String> {
        match &self.level.borrow().state {
            State::Listed(l) => l.entries.iter().map(|e| e.name.clone()).collect(),
            _ => Vec::new(),
        }
    }
}
