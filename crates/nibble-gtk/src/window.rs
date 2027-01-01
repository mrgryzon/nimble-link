// SPDX-License-Identifier: GPL-3.0-or-later
//! The window: it follows the daemon and shows the page that fits.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::{Rc, Weak};
use std::time::Duration;

use adw::prelude::*;
use gtk::{gdk, gio, glib};

use crate::autostart;
use crate::browse::Problem;
use crate::browse_page::{BrowsePage, Host, Place};
use crate::cause::Cause;
use crate::client::{
    Client, Error, Event, FileAccess, FoundDevice, Grant, Grants, Listing, Peer, PeerState,
    RecvMode, Refusal, SendMode, Transfer, Update, Waiting,
};
use crate::devices::Devices;
use crate::diagnostics::DiagnosticsPage;
use crate::files;
use crate::pair_dialog::PairDialog;
use crate::pairing::Step;
use crate::peer::PeerPage;
use crate::picture::{Picture, picture};
use crate::settings::SettingsPage;
use crate::state::{self, Bus, Snapshot, View};
use crate::text;
use crate::transfer_list::{Action, TransferList};
use crate::transfers::{self, Transfers};
use crate::unavailable::Unavailable;
use crate::waiting::{Act, WaitingList};

/// The licences of the libraries inside the programs, where `packaging/install.sh` puts them.
const NOTICES: &str = "/usr/share/doc/nibble-link/THIRD-PARTY.txt";

#[derive(Debug)]
pub struct Window {
    window: adw::ApplicationWindow,
    toasts: adw::ToastOverlay,
    navigation: adw::NavigationView,
    /// Says that another device removed this one.
    banner: adw::Banner,
    stack: gtk::Stack,
    devices: Devices,
    unavailable: Unavailable,
    client: RefCell<Option<Client>>,
    snapshot: RefCell<Snapshot>,
    peers: RefCell<HashMap<String, Peer>>,
    /// Counts peer signals and daemon changes, to notice an outdated `Peers` reply.
    changes: Cell<u64>,
    /// The device page on the navigation stack.
    open: RefCell<Option<Rc<PeerPage>>>,
    /// The folders of that device that are open, outermost first.
    browsing: RefCell<Vec<Rc<BrowsePage>>>,
    settings: RefCell<Option<Rc<SettingsPage>>>,
    diagnostics: RefCell<Option<Rc<DiagnosticsPage>>>,
    open_settings: gio::SimpleAction,
    /// The "Add device" dialog, while it is open.
    pairing: RefCell<Option<Rc<PairDialog>>>,
    /// What the user last asked for and the daemon has not yet taken. While there is a wish,
    /// the switch shows it, and one call at a time sends it.
    paused_wish: Cell<Option<bool>>,
    grant_wishes: RefCell<HashMap<String, Wish>>,
    transfers: RefCell<Transfers>,
    /// The copies that wait, without their content.
    waiting: RefCell<Vec<Waiting>>,
    /// Counts the requests for that list: only the latest answer counts.
    waiting_asked: Cell<u64>,
    /// The message about failed transfers, while it is on the screen.
    failures: Rc<RefCell<Option<Failures>>>,
}

/// Failures in one message: a device that goes on failing must not fill the screen.
const MAX_FAILURES: usize = 10;

/// One message for all transfers that failed, so that they do not stack up.
struct Failures {
    dialog: adw::AlertDialog,
    /// Title and details of each, the newest first.
    entries: Vec<(String, String)>,
    /// Where "Open folder" goes: the newest folder that got files.
    folder: Rc<RefCell<Option<String>>>,
}

impl std::fmt::Debug for Failures {
    /// Without names, which are private.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Failures")
    }
}

/// The grants of one device that the user asked for.
#[derive(Debug, Clone, Copy)]
struct Wish {
    grants: Grants,
    /// Only if the user chose it.
    files: Option<FileAccess>,
    /// Likewise.
    browse: Option<bool>,
    /// Counts the user's changes.
    change: u32,
    sending: bool,
}

/// The daemon answers a grant call before it has applied it, and says so only with
/// `PeerChanged`. For this long after the last answer the switches keep showing the wish.
const SETTLE: Duration = Duration::from_millis(500);

/// Where to donate. The phone app has the same links.
const DONATE: [(&str, &str); 2] = [
    ("GitHub Sponsors", "https://github.com/sponsors/mrgryzon"),
    ("Ko-fi", "https://ko-fi.com/mrgryzon"),
];

/// The tag of the first page.
const MAIN: &str = "main";
const DEVICES: &str = "devices";
const UNAVAILABLE: &str = "unavailable";

impl Window {
    /// Build the window and connect to the daemon.
    pub fn new(app: &adw::Application) -> Rc<Self> {
        let this = Rc::new_cyclic(|weak| Self::build(app, weak));
        this.start(app);
        this
    }

    fn build(app: &adw::Application, weak: &Weak<Self>) -> Self {
        let devices = Devices::new(Self::transfer_list(weak), Self::waiting_list(weak));
        let unavailable = Unavailable::new();
        let stack = gtk::Stack::new();
        stack.add_named(&unavailable.page, Some(UNAVAILABLE));
        stack.add_named(&devices.page, Some(DEVICES));

        let menu = gio::Menu::new();
        menu.append(Some("Settings"), Some("win.settings"));
        menu.append(Some("Diagnostics"), Some("win.diagnostics"));
        let donate = gio::Menu::new();
        for (title, url) in DONATE {
            let item = gio::MenuItem::new(Some(title), None);
            item.set_action_and_target_value(Some("win.donate"), Some(&url.to_variant()));
            donate.append_item(&item);
        }
        menu.append_submenu(Some("Donate"), &donate);
        menu.append(Some("About Nibble Link"), Some("win.about"));
        let menu_button = gtk::MenuButton::builder()
            .icon_name("open-menu-symbolic")
            .menu_model(&menu)
            .primary(true)
            .tooltip_text("Menu")
            .build();
        let header = adw::HeaderBar::new();
        header.pack_end(&menu_button);
        let banner = adw::Banner::builder()
            .use_markup(false)
            .button_label("OK")
            .build();
        let view = adw::ToolbarView::new();
        view.add_top_bar(&header);
        view.add_top_bar(&banner);
        view.set_content(Some(&stack));

        let navigation = adw::NavigationView::new();
        navigation.add(&adw::NavigationPage::with_tag(&view, "Nibble Link", MAIN));
        let toasts = adw::ToastOverlay::new();
        toasts.set_child(Some(&navigation));

        let window = adw::ApplicationWindow::builder()
            .application(app)
            .title("Nibble Link")
            .default_width(480)
            .default_height(640)
            .width_request(360)
            .height_request(360)
            .content(&toasts)
            .build();

        Self {
            window,
            toasts,
            navigation,
            banner,
            stack,
            devices,
            unavailable,
            client: RefCell::default(),
            snapshot: RefCell::default(),
            peers: RefCell::default(),
            changes: Cell::default(),
            open: RefCell::default(),
            browsing: RefCell::default(),
            settings: RefCell::default(),
            diagnostics: RefCell::default(),
            open_settings: gio::SimpleAction::new("settings", None),
            pairing: RefCell::default(),
            paused_wish: Cell::default(),
            grant_wishes: RefCell::default(),
            transfers: RefCell::default(),
            waiting: RefCell::default(),
            waiting_asked: Cell::default(),
            failures: Rc::default(),
        }
    }

    /// Connect everything, once the window is in its `Rc`.
    fn start(self: &Rc<Self>, app: &adw::Application) {
        self.connect_widgets();
        app.set_accels_for_action("win.settings", &["<Control>comma"]);
        app.set_accels_for_action("win.diagnostics", &["<Control>i"]);
        self.render();
        self.connect_daemon();
        // "Last seen" grows old without a signal.
        let weak = Rc::downgrade(self);
        glib::timeout_add_seconds_local(30, move || match weak.upgrade() {
            Some(this) => {
                this.render_peer();
                glib::ControlFlow::Continue
            }
            None => glib::ControlFlow::Break,
        });
        // Not everything on the diagnostics page has a signal.
        let weak = Rc::downgrade(self);
        glib::timeout_add_seconds_local(2, move || match weak.upgrade() {
            Some(this) => {
                // A unit that fails or waits says nothing on the bus of its own.
                this.ask_unit();
                this.render_diagnostics();
                // The network may change without the daemon saying anything.
                if let Some(page) = this.settings() {
                    page.load_networks();
                }
                glib::ControlFlow::Continue
            }
            None => glib::ControlFlow::Break,
        });
    }

    fn connect_widgets(self: &Rc<Self>) {
        let about = gio::SimpleAction::new("about", None);
        let parent = self.window.downgrade();
        about.connect_activate(move |_, _| {
            let dialog = adw::AboutDialog::builder()
                .application_name("Nibble Link")
                .application_icon(crate::APP_ID)
                .version(env!("CARGO_PKG_VERSION"))
                .comments("Clipboard sync between your devices on the local network.")
                .website(env!("CARGO_PKG_REPOSITORY"))
                .license_type(gtk::License::Gpl30)
                .build();
            // The packages install it; a build from source has none.
            if std::path::Path::new(NOTICES).exists() {
                dialog.add_link("Licences of other software", &format!("file://{NOTICES}"));
            }
            dialog.present(parent.upgrade().as_ref());
        });
        self.window.add_action(&about);

        // Opens the browser: the window itself connects to nothing.
        let donate = gio::SimpleAction::new("donate", Some(glib::VariantTy::STRING));
        let weak = Rc::downgrade(self);
        donate.connect_activate(move |_, url| {
            let (Some(this), Some(url)) = (weak.upgrade(), url.and_then(|u| u.str())) else {
                return;
            };
            this.launch(url);
        });
        self.window.add_action(&donate);

        let weak = Rc::downgrade(self);
        self.open_settings.connect_activate(move |_, _| {
            if let Some(this) = weak.upgrade() {
                this.show_settings();
            }
        });
        self.window.add_action(&self.open_settings);
        let shared = gio::SimpleAction::new("shared-folders", None);
        let weak = Rc::downgrade(self);
        shared.connect_activate(move |_, _| {
            if let Some(this) = weak.upgrade() {
                this.show_settings();
                if let Some(page) = this.settings() {
                    page.focus_shared_folders();
                }
            }
        });
        self.window.add_action(&shared);
        let diagnostics = gio::SimpleAction::new("diagnostics", None);
        let weak = Rc::downgrade(self);
        diagnostics.connect_activate(move |_, _| {
            if let Some(this) = weak.upgrade() {
                this.show_diagnostics();
            }
        });
        self.window.add_action(&diagnostics);

        let add_device = gio::SimpleAction::new("add-device", None);
        let weak = Rc::downgrade(self);
        add_device.connect_activate(move |_, _| {
            if let Some(this) = weak.upgrade() {
                this.add_device();
            }
        });
        self.window.add_action(&add_device);
        let weak = Rc::downgrade(self);
        self.window.connect_close_request(move |_| {
            if let Some(this) = weak.upgrade()
                && let Some(dialog) = this.pairing.take()
            {
                dialog.close(false);
            }
            glib::Propagation::Proceed
        });

        let weak = Rc::downgrade(self);
        self.devices.sync.connect(move |on| {
            if let Some(this) = weak.upgrade() {
                this.sync_toggled(on);
            }
        });
        let weak = Rc::downgrade(self);
        self.devices.send.connect_clicked(move |_| {
            if let Some(this) = weak.upgrade() {
                this.send_clipboard();
            }
        });
        let weak = Rc::downgrade(self);
        self.devices.allow.connect_clicked(move |_| {
            if let Some(this) = weak.upgrade() {
                this.allow_clipboard();
            }
        });
        let weak = Rc::downgrade(self);
        self.devices.list.connect_row_activated(move |_, row| {
            if let Some(this) = weak.upgrade()
                && let Some(id) = this.devices.id_of(row)
            {
                this.open_peer(&id);
            }
        });
        let weak = Rc::downgrade(self);
        self.navigation.connect_popped(move |_, popped| {
            let Some(this) = weak.upgrade() else { return };
            // Dropped, and with it its request, once nothing borrows the list.
            let left: Vec<Rc<BrowsePage>> = {
                let mut browsing = this.browsing.borrow_mut();
                let at = browsing.iter().position(|b| b.page == *popped);
                at.map_or_else(Vec::new, |at| vec![browsing.remove(at)])
            };
            drop(left);
            if this.page().is_some_and(|p| p.page == *popped)
                && let Some(page) = this.open.take()
            {
                page.close_dialog();
            }
            if this.settings().is_some_and(|p| p.page == *popped)
                && let Some(page) = this.settings.take()
            {
                page.close_dialog();
            }
            if this.diagnostics().is_some_and(|p| p.page == *popped) {
                this.diagnostics.take();
            }
        });
        self.banner
            .connect_button_clicked(|banner| banner.set_revealed(false));
        let weak = Rc::downgrade(self);
        self.unavailable.start.connect_clicked(move |_| {
            if let Some(this) = weak.upgrade() {
                this.start_daemon();
            }
        });
    }

    /// Open a web address in the browser.
    fn launch(&self, url: &str) {
        let toasts = self.toasts.clone();
        gtk::UriLauncher::new(url).launch(
            Some(&self.window),
            None::<&gio::Cancellable>,
            move |result| {
                if result.is_err() {
                    toasts.add_toast(adw::Toast::new("The link could not be opened"));
                }
            },
        );
    }

    fn connect_daemon(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let client = Client::connect().await;
            let Some(this) = weak.upgrade() else { return };
            match client {
                Ok(client) => {
                    let weak = Rc::downgrade(&this);
                    client.connect_events(move |event| on_event(&weak, event));
                    this.client.replace(Some(client));
                    this.snapshot.borrow_mut().bus = Bus::Ready;
                    this.refresh();
                    this.load_peers();
                    this.load_transfers();
                    this.load_waiting();
                    this.ask_unit();
                }
                Err(_) => {
                    this.snapshot.borrow_mut().bus = Bus::Unavailable;
                    this.render();
                }
            }
        });
    }

    fn client(&self) -> Option<Client> {
        self.client.borrow().clone()
    }

    /// While the daemon is not there, ask systemd why.
    fn ask_unit(self: &Rc<Self>) {
        let Some(client) = self.client().filter(|c| !c.running()) else {
            return;
        };
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let unit = autostart::unit(&client.connection()).await;
            let Some(this) = weak.upgrade() else { return };
            if !client.running() && this.snapshot.borrow().unit != unit {
                this.snapshot.borrow_mut().unit = unit;
                this.render();
            }
        });
    }

    /// Read the daemon's properties again and show them.
    fn refresh(self: &Rc<Self>) {
        if let Some(client) = self.client() {
            let mut s = self.snapshot.borrow_mut();
            s.running = client.running();
            s.properties = client.properties();
        }
        self.render();
    }

    fn render(&self) {
        let snapshot = self.snapshot.borrow().clone();
        let view = state::view(&snapshot);
        self.open_settings.set_enabled(view == View::Running);
        if view != View::Running
            && let Some(page) = self.settings.take()
        {
            page.close_dialog();
            self.navigation.pop();
        }
        if view != View::Running
            && let Some(dialog) = self.pairing.take()
        {
            dialog.close(true);
            dialog.dialog.force_close();
        }
        if view == View::Running {
            let peers = self.peers.borrow();
            let connected = peers
                .values()
                .filter(|p| p.state == PeerState::Connected)
                .count();
            let p = &snapshot.properties;
            self.devices.sync.row.set_subtitle(&text::sync_status(
                p.paused,
                &p.backend_state,
                &p.silent,
                connected,
            ));
            self.devices.set_silent(text::silent(&p.silent));
            self.devices.set_access(text::no_access(&p.backend_state));
            let paused = self.paused_wish.get().unwrap_or(p.paused);
            self.devices.sync.show(!paused);
            self.devices
                .set_picture(picture(paused, &p.backend_state, connected));
            self.devices.set_peers(peers.values());
            // Enabled when a device can get it now.
            let someone = peers
                .values()
                .any(|p| p.state == PeerState::Connected && p.grants.send != SendMode::Never);
            self.devices
                .send
                .set_sensitive(someone && !paused && p.backend_state == "running");
            self.stack.set_visible_child_name(DEVICES);
        } else {
            self.unavailable.show(&view);
            self.stack.set_visible_child_name(UNAVAILABLE);
        }
        self.render_peer();
        self.render_transfers();
        self.render_diagnostics();
        // Names and the daemon may have changed. New cards come with a new list only.
        if view != View::Running {
            self.waiting.take();
        }
        self.show_waiting();
    }

    fn settings(&self) -> Option<Rc<SettingsPage>> {
        self.settings.borrow().clone()
    }

    fn diagnostics(&self) -> Option<Rc<DiagnosticsPage>> {
        self.diagnostics.borrow().clone()
    }

    fn render_diagnostics(&self) {
        if let Some(page) = self.diagnostics() {
            page.update(self.view(), self.peers.borrow().clone());
        }
    }

    /// Toasts for a sub-page.
    fn toaster(&self) -> impl Fn(&str) + 'static {
        let toasts = self.toasts.clone();
        move |message| toasts.add_toast(adw::Toast::new(message))
    }

    fn show_settings(&self) {
        let Some(client) = self.client() else { return };
        if self.settings().is_some() || self.view() != View::Running {
            return;
        }
        // Back to the main page first: one sub-page at a time.
        self.navigation.pop_to_tag(MAIN);
        let page = SettingsPage::new(client, self.toaster());
        self.settings.replace(Some(page.clone()));
        self.navigation.push(&page.page);
    }

    fn show_diagnostics(&self) {
        let Some(client) = self.client() else { return };
        if self.diagnostics().is_some() {
            return;
        }
        self.navigation.pop_to_tag(MAIN);
        let page = DiagnosticsPage::new(client, self.toaster());
        self.diagnostics.replace(Some(page.clone()));
        self.navigation.push(&page.page);
        self.render_diagnostics();
    }

    fn pairing(&self) -> Option<Rc<PairDialog>> {
        self.pairing.borrow().clone()
    }

    fn add_device(self: &Rc<Self>) {
        let Some(client) = self.client() else { return };
        if self.pairing.borrow().is_some() || self.view() != View::Running {
            return;
        }
        let dialog = PairDialog::new(client);
        let weak = Rc::downgrade(self);
        dialog.dialog.connect_closed(move |_| {
            if let Some(this) = weak.upgrade()
                && let Some(dialog) = this.pairing.take()
            {
                dialog.close(false);
            }
        });
        self.pairing.replace(Some(dialog.clone()));
        dialog.dialog.present(Some(&self.window));
        dialog.show_code();
    }

    fn page(&self) -> Option<Rc<PeerPage>> {
        self.open.borrow().clone()
    }

    /// Update the device page; close it when its device (or the daemon) is gone.
    fn render_peer(&self) {
        let Some(page) = self.page() else { return };
        let peer = self.peers.borrow().get(&page.id).cloned();
        match peer {
            Some(peer) if self.view() == View::Running => {
                let wish = self.grant_wishes.borrow().get(&page.id).copied();
                let now = u64::try_from(glib::real_time() / 1_000_000).unwrap_or(0);
                let grants = wish.map_or(peer.grants, |w| w.grants);
                let files = wish.and_then(|w| w.files).or(peer.files);
                let browse = wish.and_then(|w| w.browse).or(peer.browse);
                let paused = self.snapshot.borrow().properties.paused;
                page.show(&peer, grants, files, browse, paused, now);
                self.render_browsing(&peer);
            }
            _ => {
                page.close_dialog();
                self.navigation.pop_to_tag(MAIN);
                self.open.take();
            }
        }
    }

    /// Tell the folder pages whether their device still lets us look.
    fn render_browsing(&self, peer: &Peer) {
        let name = text::device_name(&peer.name, peer.kind);
        let paused = self.snapshot.borrow().properties.paused;
        let blocked = match (peer.state, peer.may_browse) {
            _ if paused => Some(Problem::Paused),
            (PeerState::Connected, Some(true)) => None,
            (PeerState::Connected, _) => Some(Problem::NotShared),
            _ => Some(Problem::Lost),
        };
        let pages = self.browsing.borrow().clone();
        for page in pages {
            page.peer_changed(&name, blocked);
        }
    }

    /// Open a folder of the device whose page is open.
    fn open_folder_page(self: &Rc<Self>, id: &str, place: Place, title: &str) {
        let Some(client) = self.client() else { return };
        let name = peer_of(&self.peers.borrow(), id).0;
        let weak = Rc::downgrade(self);
        let device = id.to_owned();
        let toasts = self.toasts.clone();
        let host = Host {
            open: Box::new(move |place, title| {
                if let Some(this) = weak.upgrade() {
                    this.open_folder_page(&device, place, title);
                }
            }),
            toast: Box::new(move |message| {
                let toast = adw::Toast::builder().use_markup(false).title(message);
                toasts.add_toast(toast.build());
            }),
        };
        let page = BrowsePage::new(client, host, id, &name, place, title);
        self.browsing.borrow_mut().push(page.clone());
        self.navigation.push(&page.page);
    }

    /// Ask how many folders are shared, for the device page.
    fn load_shared(self: &Rc<Self>) {
        let Some(client) = self.client() else { return };
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let shared = client.shared_folders().await;
            if let Some(page) = weak.upgrade().and_then(|w| w.page()) {
                page.set_shared(shared.ok().map(|s| s.len()));
            }
        });
    }

    fn open_peer(self: &Rc<Self>, id: &str) {
        if self.open.borrow().is_some() {
            return;
        }
        let page = Rc::new(PeerPage::new(id, Self::transfer_list(&Rc::downgrade(self))));
        self.connect_files(&page);
        let weak = Rc::downgrade(self);
        let device = id.to_owned();
        page.may_look.connect(move |on| {
            if let Some(this) = weak.upgrade() {
                this.wish(&device, |w| w.browse = Some(on));
                this.load_shared();
            }
        });
        let weak = Rc::downgrade(self);
        let device = id.to_owned();
        page.browse.connect_clicked(move |_| {
            // One list at a time: a second click must not open another.
            if let Some(this) = weak.upgrade()
                && this.browsing.borrow().is_empty()
                && this.page().is_some_and(|p| p.browse.is_sensitive())
            {
                let top = Place {
                    folder: 0,
                    path: Vec::new(),
                };
                this.open_folder_page(&device, top, "Shared folders");
            }
        });
        let weak = Rc::downgrade(self);
        let device = id.to_owned();
        page.send_mode.connect(move |index| {
            if let (Some(this), Some(&mode)) = (weak.upgrade(), SendMode::ALL.get(index)) {
                this.wish(&device, |w| w.grants.send = mode);
            }
        });
        let weak = Rc::downgrade(self);
        let device = id.to_owned();
        page.receive_mode.connect(move |index| {
            if let (Some(this), Some(&mode)) = (weak.upgrade(), RecvMode::ALL.get(index)) {
                this.wish(&device, |w| w.grants.receive = mode);
            }
        });
        for (grant, switch) in Grant::ALL.into_iter().zip(&page.grants) {
            let weak = Rc::downgrade(self);
            let id = id.to_owned();
            switch.connect(move |on| {
                if let Some(this) = weak.upgrade() {
                    this.grant_toggled(&id, grant, on);
                }
            });
        }
        let weak = Rc::downgrade(self);
        page.remove.connect_activated(move |_| {
            let Some(this) = weak.upgrade() else { return };
            let Some(page) = this.page() else { return };
            let weak = weak.clone();
            let id = page.id.clone();
            page.confirm_removal(&this.window, move || {
                if let Some(this) = weak.upgrade() {
                    this.unpair(id.clone());
                }
            });
        });
        self.open.replace(Some(page.clone()));
        self.render_peer();
        self.render_transfers();
        self.load_shared();
        self.navigation.push(&page.page);
    }

    fn toast(&self, error: Error) {
        self.toasts.add_toast(adw::Toast::new(text::error(error)));
    }

    fn allow_clipboard(self: &Rc<Self>) {
        let Some(client) = self.client() else { return };
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            if let Err(e) = client.retry_backend().await
                && let Some(this) = weak.upgrade()
            {
                this.toast(e);
            }
        });
    }

    fn grant_toggled(self: &Rc<Self>, id: &str, grant: Grant, on: bool) {
        self.wish(id, |w| w.grants = w.grants.with(grant, on));
    }

    /// Change what the user wants for a device and send it.
    fn wish(self: &Rc<Self>, id: &str, change: impl FnOnce(&mut Wish)) {
        if self.client().is_none() {
            return;
        }
        let Some(actual) = self.peers.borrow().get(id).map(|p| p.grants) else {
            return;
        };
        let send = {
            let mut wishes = self.grant_wishes.borrow_mut();
            let wish = wishes.entry(id.to_owned()).or_insert(Wish {
                grants: actual,
                files: None,
                browse: None,
                change: 0,
                sending: false,
            });
            change(wish);
            wish.change += 1;
            // A running task sends it next.
            !std::mem::replace(&mut wish.sending, true)
        };
        self.render_peer();
        if send {
            self.send_grants(id.to_owned());
        }
    }

    /// Send the wish until the daemon has the latest one.
    fn send_grants(self: &Rc<Self>, id: String) {
        let Some(client) = self.client() else { return };
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let wish = |this: &Self| this.grant_wishes.borrow().get(&id).copied();
            let Some(mut sent) = weak.upgrade().and_then(|w| wish(&w)) else {
                return;
            };
            loop {
                let result = client
                    .set_peer_grants(&id, sent.grants, sent.files, sent.browse)
                    .await;
                let Some(this) = weak.upgrade() else { return };
                if let Err(e) = result {
                    this.toast(e);
                    break;
                }
                match wish(&this) {
                    Some(next)
                        if (next.grants, next.files, next.browse)
                            != (sent.grants, sent.files, sent.browse) =>
                    {
                        sent = next;
                    }
                    Some(last) => {
                        if let Some(w) = this.grant_wishes.borrow_mut().get_mut(&id) {
                            w.sending = false;
                        }
                        drop(this);
                        glib::timeout_future(SETTLE).await;
                        let Some(this) = weak.upgrade() else { return };
                        // A newer change has its own task or wait.
                        if wish(&this).is_some_and(|w| w.change != last.change) {
                            return;
                        }
                        break;
                    }
                    None => return,
                }
            }
            if let Some(this) = weak.upgrade() {
                this.grant_wishes.borrow_mut().remove(&id);
                this.render_peer();
            }
        });
    }

    /// A list of transfers whose buttons act through this window.
    fn transfer_list(weak: &Weak<Self>) -> TransferList {
        let weak = weak.clone();
        TransferList::new(move |id, action| {
            if let Some(this) = weak.upgrade() {
                this.act(id, action);
            }
        })
    }

    /// "Send files", the choice for received ones, and dropping files on the page.
    fn connect_files(self: &Rc<Self>, page: &PeerPage) {
        let weak = Rc::downgrade(self);
        let id = page.id.clone();
        page.connect_access(move |access| {
            if let Some(this) = weak.upgrade() {
                this.wish(&id, |w| w.files = Some(access));
            }
        });
        let weak = Rc::downgrade(self);
        page.send.connect_clicked(move |_| {
            if let Some(this) = weak.upgrade() {
                this.choose_files();
            }
        });
        let target = gtk::DropTarget::new(gdk::FileList::static_type(), gdk::DragAction::COPY);
        let weak = Rc::downgrade(self);
        target.connect_drop(move |_, value, _, _| {
            let (Some(this), Ok(list)) = (weak.upgrade(), value.get::<gdk::FileList>()) else {
                return false;
            };
            this.send_files(&list.files());
            true
        });
        page.page.add_controller(target);
    }

    fn choose_files(self: &Rc<Self>) {
        let dialog = gtk::FileDialog::builder()
            .title("Send files")
            .accept_label("Send")
            .build();
        // The device that was open when the user asked, even if the page changes meanwhile.
        let Some(id) = self.page().map(|p| p.id.clone()) else {
            return;
        };
        let weak = Rc::downgrade(self);
        dialog.open_multiple(Some(&self.window), gio::Cancellable::NONE, move |result| {
            // Closing the dialog is an error too; nothing to say then.
            let (Some(this), Ok(list)) = (weak.upgrade(), result) else {
                return;
            };
            let files: Vec<gio::File> = list.iter::<gio::File>().flatten().collect();
            this.send_to(id, &files);
        });
    }

    /// Send files to the device whose page is open (chosen or dropped).
    #[doc(hidden)]
    pub fn send_files(self: &Rc<Self>, files: &[gio::File]) {
        if let Some(page) = self.page().filter(|p| p.can_send_files()) {
            self.send_to(page.id.clone(), files);
        }
    }

    fn send_to(self: &Rc<Self>, id: String, files: &[gio::File]) {
        let Some(client) = self.client() else { return };
        let paths = match files::paths(files) {
            Ok(paths) => paths,
            Err(why) => {
                self.say(&why, false);
                return;
            }
        };
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            // What becomes of them arrives as `FilesChanged`.
            if let Err(e) = client.send_files(&id, &paths).await
                && let Some(this) = weak.upgrade()
            {
                this.toast(e);
            }
        });
    }

    fn act(self: &Rc<Self>, id: u64, action: Action) {
        let Some(client) = self.client() else { return };
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let result = match action {
                Action::Accept => client.answer_files(id, true).await,
                Action::Decline => client.answer_files(id, false).await,
                Action::Cancel => client.cancel_files(id).await,
            };
            if let Err(e) = result
                && let Some(this) = weak.upgrade()
            {
                this.toast(e);
                this.devices.transfers.release(id);
                if let Some(page) = this.page() {
                    page.transfers.release(id);
                }
            }
        });
    }

    /// The cards of the waiting copies; returns those whose content is still to be fetched.
    fn show_waiting(&self) -> Vec<Waiting> {
        let peers = self.peers.borrow();
        let waiting = self.waiting.borrow();
        let list: Vec<(&Waiting, String)> = waiting
            .iter()
            .map(|w| (w, peer_of(&peers, &w.peer).0))
            .collect();
        self.devices.waiting.show(&list)
    }

    /// Ask for the list of waiting copies, and for the text of the new ones.
    fn load_waiting(self: &Rc<Self>) {
        let Some(client) = self.client().filter(Client::running) else {
            return;
        };
        let asked = self.waiting_asked.get() + 1;
        self.waiting_asked.set(asked);
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            // It fails with an older daemon, which keeps nothing waiting.
            let list = client.waiting_clips().await.unwrap_or_default();
            let Some(this) = weak.upgrade().filter(|w| w.waiting_asked.get() == asked) else {
                return;
            };
            this.waiting.replace(list);
            let new = this.show_waiting();
            drop(this);
            for w in new {
                // A failure means it is gone; the next list says so.
                let content = client.waiting_text(&w.id).await;
                if let (Ok(content), Some(this)) = (content, weak.upgrade()) {
                    this.devices.waiting.set_text(&w.id, &content);
                }
            }
        });
    }

    /// The cards' buttons act through this window.
    fn waiting_list(weak: &Weak<Self>) -> WaitingList {
        let weak = weak.clone();
        WaitingList::new(move |act| {
            if let Some(this) = weak.upgrade() {
                this.answer_waiting(act);
            }
        })
    }

    fn answer_waiting(self: &Rc<Self>, act: Act) {
        let (id, take) = match act {
            Act::Copy(id) => (id, true),
            Act::Discard(id) => (id, false),
            Act::Open(url) => return self.launch(&url),
            Act::Show(id) => return self.show_picture(id),
        };
        let Some(client) = self.client() else { return };
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let result = if take {
                client.take_clip(&id).await
            } else {
                client.discard_clip(&id).await
            };
            let Some(this) = weak.upgrade() else { return };
            match result {
                // The card goes with the next list.
                Ok(()) if take => this.toasts.add_toast(adw::Toast::new("Copied")),
                Ok(()) => {}
                Err(e) => {
                    this.toast(e);
                    this.devices.waiting.release(&id);
                    this.load_waiting();
                }
            }
        });
    }

    fn show_picture(self: &Rc<Self>, id: String) {
        let Some(client) = self.client() else { return };
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let data = client.waiting_image(&id).await;
            let Some(this) = weak.upgrade() else { return };
            match data {
                Ok(data) => this.devices.waiting.set_picture(&id, &data),
                Err(e) => {
                    this.toast(e);
                    this.load_waiting();
                }
            }
        });
    }

    fn send_clipboard(self: &Rc<Self>) {
        let Some(client) = self.client() else { return };
        self.devices.send.set_sensitive(false);
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let result = client.send_clipboard_now().await;
            let Some(this) = weak.upgrade() else { return };
            match result {
                Ok(()) => {
                    this.say("Clipboard sent", false);
                }
                // The daemon's reason, which has no content in it.
                Err(Refusal { why: Some(why), .. }) => {
                    let why = why.strip_prefix("not sent: ").unwrap_or(&why);
                    this.say(&format!("Not sent: {}", text::detail(why)), false);
                }
                Err(refusal) => this.toast(refusal.error),
            }
            this.render();
        });
    }

    fn load_transfers(self: &Rc<Self>) {
        let Some(client) = self.client().filter(Client::running) else {
            return;
        };
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            // It fails with an older daemon, which has no transfers.
            if let Ok(list) = client.file_transfers().await
                && let Some(this) = weak.upgrade()
            {
                this.transfers.borrow_mut().load(list);
                this.render_transfers();
            }
        });
    }

    fn render_transfers(&self) {
        let peers = self.peers.borrow();
        let transfers = self.transfers.borrow();
        let lines: Vec<transfers::Line> = transfers
            .open()
            .map(|t| {
                let (name, connected) = peer_of(&peers, &t.peer);
                transfers::line(t, &name, connected)
            })
            .collect();
        self.devices.transfers.show(&lines);
        if let Some(page) = self.page() {
            let lines: Vec<transfers::Line> =
                lines.into_iter().filter(|l| l.peer == page.id).collect();
            page.transfers.show(&lines);
        }
    }

    fn file_event(&self, transfer: Transfer) {
        let over = self.transfers.borrow_mut().update(transfer);
        self.render_transfers();
        if let Some(t) = over {
            let name = peer_of(&self.peers.borrow(), &t.peer).0;
            self.over(transfers::outcome(&t, &name));
        }
    }

    /// A short message about a transfer that is over, with more room if something failed.
    fn over(&self, outcome: transfers::Outcome) {
        let folder = outcome.folder;
        let Some(body) = outcome.details else {
            let toast = self.say(&outcome.title, folder.is_some());
            if let Some(folder) = folder {
                toast.set_button_label(Some("Open folder"));
                let window = self.window.downgrade();
                let toasts = self.toasts.clone();
                toast.connect_button_clicked(move |_| {
                    open_folder(&folder, window.upgrade(), toasts.clone());
                });
            }
            return;
        };
        self.failed_transfer(outcome.title, body, folder);
    }

    /// Show a failure, or add it to the message that is open.
    fn failed_transfer(&self, title: String, details: String, folder: Option<String>) {
        if let Some(open) = self.failures.borrow_mut().as_mut() {
            open.entries.insert(0, (title, details));
            open.entries.truncate(MAX_FAILURES);
            let all = open.entries.iter().map(|(t, d)| format!("{t}\n{d}"));
            open.dialog.set_heading(Some("Some transfers failed"));
            open.dialog.set_body(&all.collect::<Vec<_>>().join("\n\n"));
            if let Some(folder) = folder {
                if !open.dialog.has_response("open") {
                    open.dialog.add_response("open", "Open folder");
                }
                open.folder.replace(Some(folder));
            }
            return;
        }
        let dialog = adw::AlertDialog::builder()
            .heading_use_markup(false)
            .heading(&title)
            .body_use_markup(false)
            .body(&details)
            .default_response("close")
            .close_response("close")
            .build();
        dialog.add_response("close", "Close");
        if folder.is_some() {
            dialog.add_response("open", "Open folder");
        }
        let folder = Rc::new(RefCell::new(folder));
        let (window, toasts) = (self.window.downgrade(), self.toasts.clone());
        let chosen = folder.clone();
        dialog.connect_response(Some("open"), move |_, _| {
            if let Some(folder) = chosen.borrow().as_deref() {
                open_folder(folder, window.upgrade(), toasts.clone());
            }
        });
        let failures = Rc::downgrade(&self.failures);
        dialog.connect_closed(move |_| {
            if let Some(failures) = failures.upgrade() {
                failures.take();
            }
        });
        dialog.present(Some(&self.window));
        self.failures.replace(Some(Failures {
            dialog,
            entries: vec![(title, details)],
            folder,
        }));
    }

    /// A toast that wraps: a narrow window would cut the sentence off. It may name a device,
    /// whose name is data: no markup.
    fn say(&self, message: &str, button: bool) -> adw::Toast {
        let toast = adw::Toast::builder()
            .use_markup(false)
            .title(message)
            .build();
        // The title stays for screen readers.
        let label = gtk::Label::builder()
            .label(message)
            .wrap(true)
            .wrap_mode(gtk::pango::WrapMode::WordChar)
            .xalign(0.0)
            // Else it asks for one long line and squeezes the toast's button.
            .max_width_chars(if button { 14 } else { 40 })
            .build();
        label.add_css_class("heading");
        toast.set_custom_title(Some(&label));
        self.toasts.add_toast(toast.clone());
        toast
    }

    fn unpair(self: &Rc<Self>, id: String) {
        let Some(client) = self.client() else { return };
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            // `PeerRemoved` closes the page.
            if let Err(e) = client.unpair(&id).await
                && let Some(this) = weak.upgrade()
            {
                this.toast(e);
            }
        });
    }

    fn load_peers(self: &Rc<Self>) {
        let Some(client) = self.client().filter(Client::running) else {
            return;
        };
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            loop {
                let Some(before) = weak.upgrade().map(|w| w.changes.get()) else {
                    return;
                };
                let peers = client.peers().await;
                let Some(this) = weak.upgrade() else { return };
                if this.changes.get() != before {
                    continue;
                }
                // A failure means the daemon is going away; its name change follows.
                if let Ok(peers) = peers {
                    this.peers
                        .replace(peers.into_iter().map(|p| (p.id.clone(), p)).collect());
                    this.render();
                }
                return;
            }
        });
    }

    fn sync_toggled(self: &Rc<Self>, on: bool) {
        let Some(client) = self.client() else { return };
        if self.paused_wish.replace(Some(!on)).is_some() {
            self.render();
            return; // The running call's task sends it next.
        }
        // The picture follows the switch at once.
        self.render();
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let mut sent = !on;
            loop {
                let result = client.set_paused(sent).await;
                let Some(this) = weak.upgrade() else { return };
                match result {
                    Ok(()) => {
                        // The daemon emits the property before it answers.
                        this.snapshot.borrow_mut().properties.paused = sent;
                        if let Some(next) = this.paused_wish.get().filter(|&n| n != sent) {
                            sent = next;
                            continue;
                        }
                    }
                    Err(e) => this.toast(e),
                }
                this.paused_wish.set(None);
                this.render();
                return;
            }
        });
    }

    fn start_daemon(self: &Rc<Self>) {
        let Some(client) = self.client() else { return };
        // Clears an earlier failure.
        self.render();
        self.unavailable.start.set_sensitive(false);
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let started = client.start_service().await;
            // The bus gives up on a start that waits for the keyring; systemd knows better.
            let unit = match started {
                Ok(()) => None,
                Err(_) => autostart::unit(&client.connection()).await,
            };
            let Some(this) = weak.upgrade() else { return };
            this.unavailable.start.set_sensitive(true);
            if started.is_err() && !client.running() {
                this.snapshot.borrow_mut().unit = unit;
                this.render();
                if unit.is_none() {
                    this.unavailable.start_failed();
                }
            }
        });
    }

    // ----- for the UI test -----

    /// The window itself.
    pub fn widget(&self) -> &adw::ApplicationWindow {
        &self.window
    }

    /// What is shown now.
    pub fn view(&self) -> View {
        state::view(&self.snapshot.borrow())
    }

    /// The title of the notice about the clipboard access, if it is shown.
    pub fn access(&self) -> Option<String> {
        self.devices.access()
    }

    /// The title of the notice about being silent, if it is shown.
    pub fn silent(&self) -> Option<String> {
        self.devices.silent()
    }

    pub fn sync_row(&self) -> &adw::SwitchRow {
        &self.devices.sync.row
    }

    pub fn peer_rows(&self) -> Vec<adw::ActionRow> {
        self.devices.rows()
    }

    /// The state that the picture in the "Sync" card shows.
    pub fn picture(&self) -> Option<Picture> {
        self.devices.picture()
    }

    /// "Add device" under the list of devices, if shown.
    pub fn add_row(&self) -> Option<adw::ButtonRow> {
        self.devices.add_row().cloned()
    }

    pub fn empty_state_visible(&self) -> bool {
        self.devices.empty_visible()
    }

    pub fn start_button(&self) -> &gtk::Button {
        &self.unavailable.start
    }

    /// The picture of the page shown while there are no devices to list.
    pub fn unavailable_picture(&self) -> Option<Picture> {
        self.unavailable.picture()
    }

    /// The device ID of the device page, if one is open.
    pub fn open_device(&self) -> Option<String> {
        self.page().map(|p| p.id.clone())
    }

    /// The switch of `grant` on the open device page.
    pub fn grant_row(&self, grant: Grant) -> Option<adw::SwitchRow> {
        self.page().map(|p| p.grants[grant as usize].row.clone())
    }

    /// "Send what I copy" and "Copies from this device" on the open device page.
    pub fn mode_rows(&self) -> Option<(adw::ComboRow, adw::ComboRow)> {
        self.page()
            .map(|p| (p.send_mode.row.clone(), p.receive_mode.row.clone()))
    }

    /// "Send clipboard" on the main page.
    pub fn send_button(&self) -> &gtk::Button {
        &self.devices.send
    }

    /// "Remove device" on the open device page.
    pub fn remove_row(&self) -> Option<adw::ButtonRow> {
        self.page().map(|p| p.remove.clone())
    }

    /// Where the "Add device" dialog stands, if it is open.
    pub fn pairing_step(&self) -> Option<Step> {
        self.pairing().map(|d| d.step())
    }

    /// Give the dialog an update as if the daemon had sent it, for states that a test cannot
    /// bring about.
    #[doc(hidden)]
    pub fn inject_update(&self, update: &Update) {
        if let Some(dialog) = self.pairing() {
            dialog.update(update);
        }
    }

    /// Likewise for the list of devices that show a code: a test must not use mDNS.
    #[doc(hidden)]
    pub fn inject_device(&self, device: FoundDevice) {
        if let Some(dialog) = self.pairing() {
            dialog.device_found(device);
        }
    }

    #[doc(hidden)]
    pub fn inject_device_lost(&self, id: &str) {
        if let Some(dialog) = self.pairing() {
            dialog.device_lost(id);
        }
    }

    /// "Send files" and "Files from this device" on the open device page, if shown.
    pub fn file_rows(&self) -> Option<(gtk::Button, adw::ComboRow)> {
        let page = self.page().filter(|p| p.can_send_files())?;
        Some((page.send.clone(), page.access.row.clone()))
    }

    /// "Browse files" and "May look through my shared folders" on the open device page.
    pub fn browse_rows(&self) -> Option<(gtk::Button, adw::SwitchRow)> {
        let page = self.page()?;
        Some((page.browse.clone(), page.may_look.row.clone()))
    }

    /// The reason under "Send files" and "Browse files", if one is shown.
    pub fn browse_reason(&self) -> Option<String> {
        self.page()?.why()
    }

    /// The list of the folder page on top, and the names of its entries.
    #[doc(hidden)]
    pub fn folder_list(&self) -> Option<(gtk::ListView, Vec<String>)> {
        let page = self.browsing.borrow().last().cloned()?;
        Some((page.list(), page.names()))
    }

    /// An answer for the folder page on top, for states that a test cannot bring about;
    /// `None`: still loading.
    #[doc(hidden)]
    pub fn inject_listing(&self, answer: Option<Result<Listing, Refusal>>) {
        if let Some(page) = self.browsing.borrow().last().cloned() {
            page.inject(answer.map(|a| a.map_err(|r| Problem::from_refusal(&r))));
        }
    }

    /// How many folder pages are open.
    #[doc(hidden)]
    pub fn folder_depth(&self) -> usize {
        self.browsing.borrow().len()
    }

    /// What the folder chooser for a new shared folder does with a choice.
    #[doc(hidden)]
    pub fn share_folder(&self, folder: &gio::File) {
        if let Some(page) = self.settings() {
            page.share(folder);
        }
    }

    /// Give the window a transfer as if the daemon had sent it, for states that pass too fast.
    #[doc(hidden)]
    pub fn inject_transfer(&self, transfer: Transfer) {
        self.file_event(transfer);
    }

    /// A device as if the daemon had sent it, for what only an older daemon sends.
    #[doc(hidden)]
    pub fn inject_peer(self: &Rc<Self>, peer: Peer) {
        on_event(&Rc::downgrade(self), Event::PeerChanged(peer));
    }

    /// What the folder chooser of the settings page does with a choice.
    #[doc(hidden)]
    pub fn choose_folder(&self, folder: &gio::File) {
        if let Some(page) = self.settings() {
            page.folder_chosen(folder);
        }
    }

    pub fn banner(&self) -> &adw::Banner {
        &self.banner
    }

    /// A change of a switch is still on its way to the daemon.
    pub fn busy(&self) -> bool {
        self.paused_wish.get().is_some()
            || !self.grant_wishes.borrow().is_empty()
            || self.settings().is_some_and(|p| p.busy())
    }

    /// The settings page is open and shows the daemon's settings.
    pub fn settings_loaded(&self) -> bool {
        self.settings().is_some_and(|p| p.loaded())
    }

    /// The cause on the open diagnostics page.
    pub fn cause(&self) -> Option<Cause> {
        self.diagnostics().and_then(|p| p.cause())
    }

    /// The text under "Start", if shown.
    pub fn note(&self) -> Option<String> {
        let note = &self.unavailable.note;
        note.is_visible().then(|| note.label().into())
    }

    /// Show made-up data, for pictures of states that a test cannot bring about. Only for a
    /// window whose daemon is gone: the next change of a daemon overwrites it.
    #[doc(hidden)]
    pub fn show_sample(&self, snapshot: Snapshot, peers: Vec<Peer>) {
        self.snapshot.replace(snapshot);
        self.peers
            .replace(peers.into_iter().map(|p| (p.id.clone(), p)).collect());
        self.render();
    }
}

/// The name of the device `id`, and whether it is connected.
fn peer_of(peers: &HashMap<String, Peer>, id: &str) -> (String, bool) {
    peers.get(id).map_or_else(
        || (text::kind_name(Default::default()).to_owned(), false),
        |p| {
            let name = text::device_name(&p.name, p.kind);
            (name, p.state == PeerState::Connected)
        },
    )
}

/// Show the folder for received files in the file manager. Only a folder: never a file.
fn open_folder(folder: &str, window: Option<adw::ApplicationWindow>, toasts: adw::ToastOverlay) {
    let failed = move || toasts.add_toast(adw::Toast::new("The folder could not be opened"));
    let folder = gio::File::for_path(folder);
    if folder.query_file_type(gio::FileQueryInfoFlags::NONE, gio::Cancellable::NONE)
        != gio::FileType::Directory
    {
        failed();
        return;
    }
    gtk::FileLauncher::new(Some(&folder)).launch(
        window.as_ref(),
        gio::Cancellable::NONE,
        move |result| {
            if result.is_err() {
                failed();
            }
        },
    );
}

fn on_event(window: &Weak<Window>, event: Event) {
    let Some(this) = window.upgrade() else { return };
    match event {
        Event::Owner => {
            this.changes.set(this.changes.get() + 1);
            this.peers.borrow_mut().clear();
            this.snapshot.borrow_mut().detail.clear();
            this.snapshot.borrow_mut().unit = None;
            this.transfers.take();
            this.waiting.take();
            this.refresh();
            this.load_peers();
            this.load_transfers();
            this.load_waiting();
            this.ask_unit();
        }
        Event::Properties => {
            let before = this.view();
            this.refresh();
            if before != View::Running && this.view() == View::Running {
                this.load_peers();
                this.load_transfers();
                this.load_waiting();
            }
        }
        Event::Waiting => this.load_waiting(),
        Event::Files(transfer) => this.file_event(transfer),
        Event::PairingCode { code, expires_in } => {
            if let Some(dialog) = this.pairing() {
                dialog.new_code(code, expires_in);
            }
        }
        Event::DeviceFound(device) => {
            if let Some(dialog) = this.pairing() {
                dialog.device_found(device);
            }
        }
        Event::DeviceLost { id } => {
            if let Some(dialog) = this.pairing() {
                dialog.device_lost(&id);
            }
        }
        Event::Pairing(update) => {
            if let Some(dialog) = this.pairing() {
                dialog.update(&update);
                // The other side may have connected before we heard of the pairing.
                if let Some(id) = &update.peer_id {
                    let connected = this.peers.borrow().get(id).map(|p| p.state);
                    if connected == Some(PeerState::Connected) {
                        dialog.connected(id);
                    }
                }
            }
        }
        Event::PeerChanged(peer) => {
            if peer.state == PeerState::Connected
                && let Some(dialog) = this.pairing()
            {
                dialog.connected(&peer.id);
            }
            this.changes.set(this.changes.get() + 1);
            this.peers.borrow_mut().insert(peer.id.clone(), peer);
            this.render();
        }
        Event::PeerRemoved { id, by_peer } => {
            this.changes.set(this.changes.get() + 1);
            let removed = this.peers.borrow_mut().remove(&id);
            if let Some(peer) = removed.filter(|_| by_peer) {
                let name = text::device_name(&peer.name, peer.kind);
                this.banner
                    .set_title(&format!("{name} removed this computer"));
                this.banner.set_revealed(true);
            }
            this.render();
        }
        Event::Status { detail } => {
            this.snapshot.borrow_mut().detail = detail;
            this.render();
        }
    }
}
