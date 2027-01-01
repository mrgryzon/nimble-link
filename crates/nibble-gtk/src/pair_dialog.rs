// SPDX-License-Identifier: GPL-3.0-or-later
//! "Add device": show our QR code or 8-digit code, or use the other device's link or code.
//! Links and codes are secrets: they are held here only, and dropped as soon as they are of no
//! use.

use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};
use std::time::{Duration, Instant};

use adw::prelude::*;
use gtk::{gdk, glib};

use crate::client::{Client, Error, FoundDevice, Secret, Update};
use crate::enter_code::EnterCode;
use crate::pairing::{Again, Choice, Devices, Flow, Paired, Search, Step, Turn};
use crate::picture::Picture;
use crate::{qr, style, text};

const HINT_MIME: &str = "x-kde-passwordManagerHint";

/// Our link or 8-digit code, while it is valid.
#[derive(Debug)]
struct Code {
    secret: Secret,
    until: Instant,
}

/// The page with our 8-digit code.
#[derive(Debug)]
struct Numeric {
    note: gtk::Label,
    digits: gtk::Label,
    countdown: gtk::Label,
    name: gtk::Label,
    address: gtk::Label,
    back: gtk::Button,
}

/// The page after three wrong codes.
#[derive(Debug)]
struct Locked {
    words: gtk::Label,
    qr: gtk::Button,
    again: gtk::Button,
}

#[derive(Debug)]
pub struct PairDialog {
    pub(crate) dialog: adw::Dialog,
    client: Client,
    flow: Rc<RefCell<Flow>>,
    code: RefCell<Option<Code>>,
    /// What "Copy link" put on the clipboard.
    copied: RefCell<Option<gdk::ContentProvider>>,
    /// The dialog was closed; late replies must not revive it.
    closed: Cell<bool>,
    stack: gtk::Stack,
    spinner_text: gtk::Label,
    /// An image of a fixed pixel size: a `Picture` would stretch the code.
    picture: gtk::Image,
    countdown: gtk::Label,
    copy: gtk::Button,
    numeric: Numeric,
    locked: Locked,
    enter: EnterCode,
    devices: RefCell<Devices>,
    search: RefCell<Search>,
    entry: adw::EntryRow,
    entry_error: gtk::Label,
    icon: gtk::Image,
    title: gtk::Label,
    message: gtk::Label,
    keys: gtk::Label,
    done: gtk::Button,
}

fn label(classes: &[&str]) -> gtk::Label {
    gtk::Label::builder()
        .wrap(true)
        .wrap_mode(gtk::pango::WrapMode::WordChar)
        .justify(gtk::Justification::Center)
        .css_classes(classes)
        .build()
}

fn said(text: &str) -> gtk::Label {
    let l = label(&[]);
    l.set_label(text);
    l
}

fn button(text: &str, classes: &[&str]) -> gtk::Button {
    let b = gtk::Button::builder()
        .label(text)
        .halign(gtk::Align::Center)
        .build();
    b.add_css_class("pill");
    for class in classes {
        b.add_css_class(class);
    }
    b
}

/// One of the other ways to pair: a row of the list below the QR code.
fn way(list: &gtk::ListBox, icon: &str, title: &str) -> adw::ActionRow {
    let row = adw::ActionRow::builder()
        .title(title)
        .title_lines(0)
        .activatable(true)
        .build();
    let tile = style::tile(icon);
    tile.add_css_class("nibble-on");
    row.add_prefix(&tile);
    row.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
    list.append(&row);
    row
}

/// Whole seconds, rounded up.
fn seconds_up(time: Duration) -> u64 {
    time.as_secs() + u64::from(time.subsec_nanos() > 0)
}

fn column(children: &[&gtk::Widget]) -> gtk::Box {
    let column = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(12)
        .valign(gtk::Align::Center)
        .build();
    for child in children {
        column.append(*child);
    }
    column
}

const WAIT: &str = "wait";
const CODE: &str = "code";
const NUMERIC: &str = "numeric";
const LOCKED: &str = "locked";
const FIND: &str = "find";
const ENTRY: &str = "entry";
const RESULT: &str = "result";

impl PairDialog {
    pub(crate) fn new(client: Client) -> Rc<Self> {
        let spinner = adw::Spinner::builder()
            .width_request(32)
            .height_request(32)
            .build();
        let spinner_text = label(&["title-4"]);
        let waiting = column(&[spinner.upcast_ref(), spinner_text.upcast_ref()]);

        let picture = gtk::Image::builder().halign(gtk::Align::Center).build();
        picture.update_property(&[gtk::accessible::Property::Label("Pairing code")]);
        let countdown = label(&["dim-label", "numeric"]);
        let copy = gtk::Button::builder()
            .label("Copy link")
            .css_classes(["flat"])
            .build();
        // Side by side; the button goes below where large text leaves no room.
        let valid = adw::WrapBox::builder().child_spacing(6).align(0.5).build();
        valid.append(&countdown);
        valid.append(&copy);
        countdown.set_valign(gtk::Align::Center);
        let ways = gtk::ListBox::builder()
            .selection_mode(gtk::SelectionMode::None)
            .css_classes(["boxed-list"])
            .build();
        let show_number = way(&ways, "view-reveal-symbolic", "Show 8-digit code");
        let enter_code = way(
            &ways,
            "input-keyboard-symbolic",
            "Enter code from another device",
        );
        let use_link = way(&ways, "edit-paste-symbolic", "Use a link");
        let code = column(&[
            said("Scan this with the other device, or send it the link.").upcast_ref(),
            picture.upcast_ref(),
            valid.upcast_ref(),
            ways.upcast_ref(),
        ]);

        let numeric = Numeric {
            note: said("Someone entered a wrong code. This is a new one."),
            digits: label(&["title-1", "numeric"]),
            countdown: label(&["dim-label", "numeric"]),
            name: label(&[]),
            address: label(&["dim-label", "caption"]),
            back: button("Show QR code", &[]),
        };
        // Large, and on one line at large text too.
        numeric.digits.set_wrap(false);
        let scale = gtk::pango::AttrList::new();
        scale.insert(gtk::pango::AttrFloat::new_scale(1.3));
        numeric.digits.set_attributes(Some(&scale));
        let numbered = column(&[
            numeric.note.upcast_ref(),
            numeric.digits.upcast_ref(),
            numeric.countdown.upcast_ref(),
            said("On the other device, choose “Add device”, then “Enter 8-digit code” (on a PC: “Enter code from another device”).")
                .upcast_ref(),
            numeric.name.upcast_ref(),
            numeric.address.upcast_ref(),
            numeric.back.upcast_ref(),
        ]);

        let locked = Locked {
            words: label(&["title-4"]),
            qr: button("Show QR code", &["suggested-action"]),
            again: button("Show 8-digit code", &[]),
        };
        let lockout = column(&[
            locked.words.upcast_ref(),
            locked.qr.upcast_ref(),
            locked.again.upcast_ref(),
        ]);
        let enter = EnterCode::new();

        let entry = adw::EntryRow::builder().title("Pairing link").build();
        // The link must not stay in an undo history.
        entry.set_enable_undo(false);
        let list = gtk::ListBox::builder()
            .selection_mode(gtk::SelectionMode::None)
            .css_classes(["boxed-list"])
            .build();
        list.append(&entry);
        let entry_error = label(&["error"]);
        let pair = button("Pair", &["suggested-action"]);
        let show_code = button("Show a code instead", &["flat"]);
        let entering = column(&[
            said("Enter the pairing link of the other device.").upcast_ref(),
            list.upcast_ref(),
            entry_error.upcast_ref(),
            pair.upcast_ref(),
            show_code.upcast_ref(),
        ]);

        let icon = gtk::Image::new();
        let title = label(&["title-2"]);
        let message = label(&[]);
        let keys = label(&["monospace"]);
        let done = button("Done", &["suggested-action"]);
        let result = column(&[
            icon.upcast_ref(),
            title.upcast_ref(),
            keys.upcast_ref(),
            message.upcast_ref(),
            done.upcast_ref(),
        ]);

        let stack = gtk::Stack::builder()
            .vhomogeneous(false)
            .margin_start(12)
            .margin_end(12)
            .margin_top(6)
            .margin_bottom(18)
            .build();
        stack.add_named(&waiting, Some(WAIT));
        stack.add_named(&code, Some(CODE));
        stack.add_named(&numbered, Some(NUMERIC));
        stack.add_named(&lockout, Some(LOCKED));
        stack.add_named(&enter.root, Some(FIND));
        stack.add_named(&entering, Some(ENTRY));
        stack.add_named(&result, Some(RESULT));
        let scroll = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .child(&stack)
            .build();
        let view = adw::ToolbarView::new();
        view.add_top_bar(&adw::HeaderBar::new());
        view.set_content(Some(&scroll));
        let dialog = adw::Dialog::builder()
            .title("Add device")
            .content_width(360)
            // Fixed: a dialog does not grow reliably when the code arrives.
            .content_height(600)
            .child(&view)
            .build();

        let this = Rc::new(Self {
            dialog,
            client,
            flow: Rc::default(),
            code: RefCell::default(),
            copied: RefCell::default(),
            closed: Cell::default(),
            stack,
            spinner_text,
            picture,
            countdown,
            copy,
            numeric,
            locked,
            enter,
            devices: RefCell::default(),
            search: RefCell::default(),
            entry,
            entry_error,
            icon,
            title,
            message,
            keys,
            done,
        });
        this.connect(&use_link, &show_code, &pair);
        this.connect_codes(&show_number, &enter_code);
        this
    }

    fn connect(
        self: &Rc<Self>,
        use_link: &adw::ActionRow,
        show_code: &gtk::Button,
        pair: &gtk::Button,
    ) {
        let on = |button: &gtk::Button, f: fn(&Rc<Self>)| self.on(button, f);
        self.on_row(use_link, Self::use_link);
        on(show_code, Self::show_code);
        on(pair, Self::pair);
        on(&self.copy, Self::copy_link);
        on(&self.done, |this| match this.step() {
            Step::Failed {
                again: Again::Code, ..
            } => this.show_code(),
            Step::Failed {
                again: Again::Numeric,
                ..
            } => this.show_number(),
            Step::Failed {
                again: Again::Link, ..
            } => this.use_link(),
            _ => {
                this.dialog.close();
            }
        });
        let weak = Rc::downgrade(self);
        self.entry.connect_entry_activated(move |_| {
            if let Some(this) = weak.upgrade() {
                this.pair();
            }
        });
        let weak = Rc::downgrade(self);
        glib::timeout_add_local(Duration::from_millis(250), move || match weak.upgrade() {
            Some(this) if !this.closed.get() => {
                this.tick();
                this.search();
                glib::ControlFlow::Continue
            }
            _ => glib::ControlFlow::Break,
        });
    }

    fn on(self: &Rc<Self>, button: &gtk::Button, f: fn(&Rc<Self>)) {
        let weak = Rc::downgrade(self);
        button.connect_clicked(move |_| {
            if let Some(this) = weak.upgrade() {
                f(&this);
            }
        });
    }

    fn on_row(self: &Rc<Self>, row: &adw::ActionRow, f: fn(&Rc<Self>)) {
        let weak = Rc::downgrade(self);
        row.connect_activated(move |_| {
            if let Some(this) = weak.upgrade() {
                f(&this);
            }
        });
    }

    /// The rows, buttons and fields of the 8-digit code.
    fn connect_codes(self: &Rc<Self>, show_number: &adw::ActionRow, enter_code: &adw::ActionRow) {
        self.on_row(show_number, Self::show_number);
        self.on_row(enter_code, Self::show_find);
        self.on(&self.numeric.back, Self::show_code);
        self.on(&self.locked.qr, Self::show_code);
        self.on(&self.locked.again, Self::show_number);
        self.on(&self.enter.back, Self::show_code);
        self.on(&self.enter.pair, Self::pair_code);
        let chosen = Rc::downgrade(self);
        let submit = Rc::downgrade(self);
        self.enter.connect(
            move |choice| {
                if let Some(this) = chosen.upgrade() {
                    this.choose(choice);
                }
            },
            move || {
                if let Some(this) = submit.upgrade() {
                    this.pair_code();
                }
            },
        );
    }

    pub(crate) fn step(&self) -> Step {
        self.flow.borrow().step().clone()
    }

    /// Before a window of our own replaces what is there. The daemon replaces an old window
    /// by itself, but goes on with an attempt.
    fn leave(&self) {
        if matches!(self.step(), Step::Find { busy: Some(_), .. }) {
            self.client.cancel_pairing();
        }
        self.forget_link();
    }

    /// Ask for a window of our own and show its QR code.
    pub(crate) fn show_code(self: &Rc<Self>) {
        self.leave();
        self.flow.borrow_mut().open();
        self.render();
        let client = self.client.clone();
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let opened = client.open_pairing_window().await;
            let Some(this) = Weak::upgrade(&weak) else {
                return;
            };
            if this.closed.get() {
                // Closed while the call was on its way: the window may be open after all.
                client.cancel_pairing();
                return;
            }
            match opened {
                Ok((link, expires_in)) => this.set_code(link, expires_in),
                Err(e) => {
                    if this.step() == Step::Opening {
                        this.flow
                            .borrow_mut()
                            .fail(text::pairing_error(e), Again::Code);
                        this.render();
                    }
                }
            }
        });
    }

    /// Ask for a window of our own and show its 8-digit code.
    fn show_number(self: &Rc<Self>) {
        self.leave();
        self.flow.borrow_mut().open_numeric();
        self.render();
        let client = self.client.clone();
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let opened = client.open_pairing_code().await;
            let Some(this) = Weak::upgrade(&weak) else {
                return;
            };
            if this.closed.get() {
                client.cancel_pairing();
                return;
            }
            match opened {
                Ok((code, expires_in)) => {
                    if this.flow.borrow_mut().opened() {
                        this.set_number(code, expires_in);
                    }
                }
                // How long, the daemon says in a `window-failed` update.
                Err(Error::PairingLocked) => {
                    this.flow.borrow_mut().locked();
                    this.render();
                }
                Err(e) => {
                    if this.step() == Step::Opening {
                        this.flow
                            .borrow_mut()
                            .fail(text::pairing_error(e), Again::Numeric);
                        this.render();
                    }
                }
            }
        });
    }

    fn set_number(&self, code: Secret, expires_in: u32) {
        self.numeric.digits.set_label(code.expose());
        let until = Instant::now() + Duration::from_secs(expires_in.into());
        self.code.replace(Some(Code {
            secret: code,
            until,
        }));
        self.tick();
        self.render();
    }

    /// The daemon's new code, after somebody typed a wrong one.
    pub(crate) fn new_code(&self, code: Secret, expires_in: u32) {
        let shown = self.flow.borrow_mut().new_code();
        if shown {
            self.set_number(code, expires_in);
        }
    }

    /// The window closed after three wrong codes. Asking once more, which the daemon refuses,
    /// makes it say how long the wait is.
    fn ask_wait(&self) {
        let client = self.client.clone();
        let flow = Rc::downgrade(&self.flow);
        glib::spawn_future_local(async move {
            let opened = client.open_pairing_code().await;
            let locked = flow
                .upgrade()
                .is_some_and(|f| matches!(f.borrow().step(), Step::Locked { .. }));
            // No wait after all: nobody is shown this code.
            if opened.is_ok() && locked {
                client.cancel_pairing();
            }
        });
    }

    /// The list of devices that show a code.
    fn show_find(self: &Rc<Self>) {
        self.cancel();
        self.devices.take();
        self.enter.reset();
        self.flow.borrow_mut().find(None);
        self.render();
    }

    fn choose(&self, choice: Choice) {
        if !matches!(self.step(), Step::Find { busy: None, .. }) {
            return;
        }
        // A code typed for one device is not for the next.
        self.enter.clear_code();
        self.devices.borrow_mut().choose(choice);
        self.flow.borrow_mut().find(None);
        self.render();
        self.enter.focus(&self.devices.borrow());
    }

    pub(crate) fn device_found(&self, device: FoundDevice) {
        if matches!(self.step(), Step::Find { .. }) {
            self.devices.borrow_mut().add(device);
            self.render();
        }
    }

    pub(crate) fn device_lost(&self, id: &str) {
        if matches!(self.step(), Step::Find { .. }) {
            self.devices.borrow_mut().remove(id);
            self.render();
        }
    }

    /// Try the typed code, once.
    fn pair_code(self: &Rc<Self>) {
        if !matches!(self.step(), Step::Find { busy: None, .. }) {
            return;
        }
        let code = self.enter.digits();
        if code.expose().len() != 8 {
            return;
        }
        let target = self.devices.borrow().target(&self.enter.address());
        let Some(addresses) = target else {
            if self.devices.borrow().chosen() == Some(&Choice::Address) {
                self.flow.borrow_mut().find(Some(text::BAD_ADDRESS));
                self.render();
            }
            return;
        };
        self.enter.clear_code();
        self.flow.borrow_mut().try_code();
        self.render();
        let client = self.client.clone();
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let started = client.pair_from_code(&addresses, &code).await;
            drop(code);
            let Some(this) = Weak::upgrade(&weak) else {
                return;
            };
            if this.closed.get() {
                if started.is_ok() {
                    client.cancel_pairing();
                }
                return;
            }
            let before = this.step();
            match started {
                Ok(handle) => {
                    this.flow.borrow_mut().started(handle);
                }
                Err(e) => {
                    if matches!(before, Step::Find { busy: Some(_), .. }) {
                        this.flow.borrow_mut().find(Some(text::pairing_error(e)));
                    }
                }
            }
            this.moved_from(&before);
        });
    }

    /// Show the new step; after a failed code the field has the focus again.
    fn moved_from(&self, before: &Step) {
        self.render();
        if matches!(before, Step::Find { busy: Some(_), .. })
            && matches!(self.step(), Step::Find { busy: None, .. })
        {
            self.enter.focus(&self.devices.borrow());
        }
    }

    /// Look for devices while the list is on the screen.
    fn search(self: &Rc<Self>) {
        let hidden = self
            .dialog
            .root()
            .and_downcast::<gtk::Window>()
            .is_some_and(|w| w.is_suspended());
        let wanted = !self.closed.get() && !hidden && matches!(self.step(), Step::Find { .. });
        let turn = self.search.borrow_mut().poll(wanted, Instant::now());
        match turn {
            Some(Turn::Start) => {
                let client = self.client.clone();
                let weak = Rc::downgrade(self);
                glib::spawn_future_local(async move {
                    let seconds = client.start_finding_devices().await;
                    if let (Some(this), Ok(seconds)) = (weak.upgrade(), seconds) {
                        this.search.borrow_mut().lasts(seconds, Instant::now());
                    }
                });
            }
            Some(Turn::Stop) => {
                self.client.stop_finding_devices();
                self.devices.borrow_mut().forget_found();
            }
            None => {}
        }
    }

    fn set_code(&self, link: Secret, expires_in: u32) {
        if !self.flow.borrow_mut().opened() {
            return;
        }
        let texture = qr::texture(link.expose());
        if let Some(t) = &texture {
            self.picture.set_pixel_size(t.width());
        }
        self.picture.set_paintable(texture.as_ref());
        let until = Instant::now() + Duration::from_secs(expires_in.into());
        self.code.replace(Some(Code {
            secret: link,
            until,
        }));
        self.copy.set_label("Copy link");
        self.tick();
        self.render();
    }

    pub(crate) fn update(&self, update: &Update) {
        let before = self.step();
        let moved = self.flow.borrow_mut().apply(update);
        if !moved {
            return;
        }
        if self.step() == (Step::Locked { until: None }) {
            self.ask_wait();
        }
        self.moved_from(&before);
    }

    /// A session with `id` is up: an unconfirmed pairing is confirmed by that.
    pub(crate) fn connected(&self, id: &str) {
        let moved = self.flow.borrow_mut().confirm(id);
        if moved {
            self.render();
        }
    }

    fn tick(&self) {
        match self.step() {
            Step::Numeric { .. } => self.render_own(),
            Step::Locked { .. } => self.render_locked(),
            _ => {}
        }
        let Some(left) = self
            .code
            .borrow()
            .as_ref()
            .map(|c| c.until.saturating_duration_since(Instant::now()))
        else {
            return;
        };
        let again = match self.step() {
            Step::Code => Some(Again::Code),
            Step::Numeric { .. } => Some(Again::Numeric),
            _ => None,
        };
        match again {
            Some(again) if left.is_zero() => {
                self.client.cancel_pairing();
                self.flow.borrow_mut().fail("The code expired.", again);
                self.render();
            }
            _ => {
                let words = text::valid_for(seconds_up(left));
                self.countdown.set_label(&words);
                self.numeric.countdown.set_label(&words);
            }
        }
    }

    /// Who we are, under our 8-digit code. The address may come after the code.
    fn render_own(&self) {
        let name = self.client.own_name();
        self.numeric.name.set_visible(!name.is_empty());
        if !name.is_empty() {
            let name = text::device_name(&name, crate::client::Kind::Unknown);
            self.numeric
                .name
                .set_label(&format!("This device is shown as {name}"));
        }
        let address = self.client.own_address();
        self.numeric.address.set_visible(address.is_some());
        if let Some(address) = address {
            self.numeric
                .address
                .set_label(&format!("Its address: {}", text::detail(&address)));
        }
    }

    fn render_locked(&self) {
        let Step::Locked { until } = self.step() else {
            return;
        };
        let left = until.map(|t| seconds_up(t.saturating_duration_since(Instant::now())));
        let words = left.map_or_else(|| "Too many wrong codes.".into(), text::code_locked);
        if self.locked.words.label() != words.as_str() {
            self.locked.words.set_label(&words);
        }
        self.locked.again.set_visible(left == Some(0));
    }

    fn use_link(self: &Rc<Self>) {
        self.cancel();
        self.flow.borrow_mut().enter_link(None);
        self.render();
        self.entry.grab_focus();
    }

    fn pair(self: &Rc<Self>) {
        if !matches!(self.step(), Step::Entry { .. }) {
            return;
        }
        let link = Secret::new(self.entry.text().trim().to_owned());
        if link.expose().is_empty() {
            return;
        }
        self.entry.set_text("");
        self.flow.borrow_mut().connect();
        self.render();
        let client = self.client.clone();
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let started = client.pair_from_link(&link).await;
            let Some(this) = Weak::upgrade(&weak) else {
                return;
            };
            if this.closed.get() {
                if started.is_ok() {
                    client.cancel_pairing();
                }
                return;
            }
            match started {
                Ok(handle) => {
                    this.flow.borrow_mut().started(handle);
                }
                Err(e) => this
                    .flow
                    .borrow_mut()
                    .enter_link(Some(text::pairing_error(e))),
            }
            this.render();
        });
    }

    /// Put the link on the clipboard, marked as a secret.
    fn copy_link(self: &Rc<Self>) {
        let Some(link) = self.code.borrow().as_ref().map(|c| c.secret.clone()) else {
            return;
        };
        // GTK 4.18 offers the hint's type but cannot serve its value: `gdk_intern_mime_type`
        // rejects names without a slash, so a reader gets nothing instead of "secret".
        // Whoever goes by the type (nibbled does) still skips the link.
        let provider = gdk::ContentProvider::new_union(&[
            gdk::ContentProvider::for_value(&link.expose().to_value()),
            gdk::ContentProvider::for_bytes(HINT_MIME, &glib::Bytes::from_static(b"secret")),
        ]);
        if self.dialog.clipboard().set_content(Some(&provider)).is_ok() {
            self.copied.replace(Some(provider));
            self.copy.set_label("Link copied");
        }
    }

    /// Drop our link or code: the picture, the digits, our copy and, if it is still ours, the
    /// clipboard.
    fn forget_link(&self) {
        self.code.take();
        self.numeric.digits.set_label("");
        self.picture.set_paintable(gdk::Paintable::NONE);
        if let Some(provider) = self.copied.take() {
            let clipboard = self.dialog.clipboard();
            if clipboard.content().as_ref() == Some(&provider) {
                // Nothing to do if the compositor refuses; the link is of no use any more.
                let _ = clipboard.set_content(gdk::ContentProvider::NONE);
            }
        }
    }

    /// Cancel what the daemon has open for us.
    fn cancel(&self) {
        if self.flow.borrow().active() {
            self.client.cancel_pairing();
        }
        self.forget_link();
    }

    /// The dialog or the window goes. `daemon_gone`: there is nothing left to cancel.
    pub(crate) fn close(&self, daemon_gone: bool) {
        if self.closed.replace(true) {
            return;
        }
        if daemon_gone {
            self.forget_link();
        } else {
            self.cancel();
        }
        self.entry.set_text("");
        self.enter.reset();
        if self.search.borrow_mut().poll(false, Instant::now()) == Some(Turn::Stop) && !daemon_gone
        {
            self.client.stop_finding_devices();
        }
    }

    fn render(&self) {
        let step = self.step();
        // Link and code are for their pages (and until their owner has answered).
        if !matches!(
            step,
            Step::Opening | Step::Code | Step::Numeric { .. } | Step::Checking
        ) {
            self.forget_link();
        }
        if !matches!(step, Step::Find { .. }) {
            self.enter.reset();
        }
        let page = match &step {
            Step::Opening => {
                self.spinner_text.set_label("Getting a code…");
                WAIT
            }
            Step::Connecting { checking } => {
                let text = if *checking {
                    "Checking…"
                } else {
                    "Connecting…"
                };
                self.spinner_text.set_label(text);
                WAIT
            }
            Step::Checking => {
                self.spinner_text.set_label("Checking…");
                WAIT
            }
            Step::Code => CODE,
            Step::Numeric { renewed } => {
                self.numeric.note.set_visible(*renewed);
                self.render_own();
                NUMERIC
            }
            Step::Locked { .. } => {
                self.render_locked();
                LOCKED
            }
            Step::Find { busy, error } => {
                self.enter.render(&self.devices.borrow(), *busy, *error);
                FIND
            }
            Step::Entry { error } => {
                self.entry_error.set_visible(error.is_some());
                self.entry_error.set_label(error.unwrap_or_default());
                ENTRY
            }
            Step::Paired(paired) => {
                self.show_paired(paired);
                RESULT
            }
            Step::Failed { message, again } => {
                self.show_result("dialog-warning-symbolic", "", "Not paired", message);
                self.keys.set_visible(false);
                self.done.set_label(match again {
                    Again::Code | Again::Numeric => "New code",
                    Again::Link => "Try again",
                });
                RESULT
            }
        };
        self.stack.set_visible_child_name(page);
    }

    fn show_result(&self, icon: &str, class: &str, title: &str, message: &str) {
        self.icon.set_pixel_size(64);
        self.icon.set_icon_name(Some(icon));
        self.icon.set_css_classes(&[class]);
        self.title.set_label(title);
        self.message.set_label(message);
    }

    fn show_paired(&self, p: &Paired) {
        const CHECK: &str = "Check that both screens show the same two keys.";
        // The name is data: the labels take no markup.
        if p.confirmed {
            let title = format!("Paired with {}", p.name);
            self.show_result("object-select-symbolic", "success", &title, CHECK);
            // The tiles, linked, in place of the check mark.
            self.icon.set_pixel_size(96);
            self.icon
                .set_paintable(Picture::Linked.paintable().as_ref());
            self.done.set_label("Done");
        } else {
            let title = format!("Waiting for {}", p.name);
            let message =
                format!("The other device has not confirmed yet. Check its screen.\n\n{CHECK}");
            self.show_result("content-loading-symbolic", "dim-label", &title, &message);
            self.done.set_label("Close");
        }
        self.keys.set_visible(true);
        self.keys.set_label(&format!(
            "Its key: {}\nThis computer's key: {}",
            p.its_key, p.own_key
        ));
    }
}
