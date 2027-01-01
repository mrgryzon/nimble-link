// SPDX-License-Identifier: GPL-3.0-or-later
//! The diagnostics page: why it is not syncing, then the facts. Everything from the daemon is
//! data: cleaned, no markup.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use adw::prelude::*;
use gtk::glib;

use crate::cause::{Cause, cause};
use crate::client::{Client, Diagnostics, Peer, Settings};
use crate::state::View;
use crate::{style, text};

const MAX_ADDRESSES: usize = 8;
const MAX_ERRORS: usize = 10;
const WRONG: &str = "Why is it not syncing?";

/// GNOME's question words the permission as remote control (ADR 0011 #6): say so before.
const GNOME: &str = "“Try again” makes GNOME ask for “Remote Desktop” access. Turn on “Allow Remote Interaction” \
     and press “Share”: GNOME grants the clipboard only together with it. The permission would also let \
     a program type; Nibble Link only reads and writes the clipboard.";

/// A group whose rows are replaced when they change.
struct List {
    group: adw::PreferencesGroup,
    rows: RefCell<Vec<adw::ActionRow>>,
}

impl List {
    fn new(title: &str) -> Self {
        Self {
            group: adw::PreferencesGroup::builder().title(title).build(),
            rows: RefCell::default(),
        }
    }

    /// `(title, value, can be copied)`; the group is hidden when there is nothing.
    fn show(&self, rows: Vec<(String, String, bool)>) {
        for row in self.rows.take() {
            self.group.remove(&row);
        }
        self.group.set_visible(!rows.is_empty());
        for (title, value, copy) in rows {
            let row = row(&title);
            row.set_subtitle(&value);
            if copy {
                row.add_suffix(&copy_button(value));
            }
            self.group.add(&row);
            self.rows.borrow_mut().push(row);
        }
    }
}

fn row(title: &str) -> adw::ActionRow {
    let row = adw::ActionRow::builder()
        .use_markup(false)
        .subtitle_lines(0)
        .build();
    // A name may be the title: set once markup is off, the builder has no fixed order.
    row.set_title(title);
    row.add_css_class("property");
    row
}

fn copy_button(value: String) -> gtk::Button {
    let button = gtk::Button::builder()
        .icon_name("edit-copy-symbolic")
        .tooltip_text("Copy")
        .valign(gtk::Align::Center)
        .css_classes(["flat"])
        .build();
    button.connect_clicked(move |b| b.clipboard().set_text(&value));
    button
}

pub(crate) struct DiagnosticsPage {
    pub(crate) page: adw::NavigationPage,
    client: Client,
    /// The first group: titled only when something is wrong.
    first: adw::PreferencesGroup,
    why: adw::ActionRow,
    /// Shown when all is well.
    check: gtk::Image,
    gnome: gtk::Label,
    retry: gtk::Button,
    network: List,
    sessions: List,
    clipboard: List,
    about: List,
    errors: List,
    state: RefCell<State>,
}

#[derive(Default)]
struct State {
    view: Option<View>,
    diagnostics: Option<Diagnostics>,
    settings: Option<Settings>,
    peers: HashMap<String, Peer>,
    cause: Option<Cause>,
}

impl std::fmt::Debug for DiagnosticsPage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("DiagnosticsPage")
    }
}

impl DiagnosticsPage {
    pub(crate) fn new(client: Client, toast: impl Fn(&str) + 'static) -> Rc<Self> {
        let why = adw::ActionRow::builder()
            .use_markup(false)
            .subtitle_lines(0)
            .build();
        let check = style::tile("object-select-symbolic");
        check.add_css_class("nibble-fine");
        let gnome = gtk::Label::builder()
            .label(GNOME)
            .wrap(true)
            .xalign(0.0)
            .margin_top(12)
            .visible(false)
            .build();
        let retry = gtk::Button::builder()
            .label("Try again")
            .halign(gtk::Align::Center)
            .margin_top(12)
            .css_classes(["pill", "suggested-action"])
            .visible(false)
            .build();
        let first = adw::PreferencesGroup::new();
        first.add(&why);
        first.add(&gnome);
        first.add(&retry);

        let network = List::new("Network");
        network.group.set_description(Some(
            "For a firewall: allow this port for UDP and TCP, and UDP port 5353 to be found.",
        ));
        let sessions = List::new("Connected now");
        let clipboard = List::new("Clipboard");
        let about = List::new("This computer");
        let errors = List::new("Recent errors");
        let content = adw::PreferencesPage::new();
        content.add(&first);
        for list in [&network, &sessions, &clipboard, &about, &errors] {
            list.group.set_visible(false);
            content.add(&list.group);
        }
        let view = adw::ToolbarView::new();
        view.add_top_bar(&adw::HeaderBar::new());
        view.set_content(Some(&content));

        let this = Rc::new(Self {
            page: adw::NavigationPage::new(&view, "Diagnostics"),
            client,
            first,
            why,
            check,
            gnome,
            retry,
            network,
            sessions,
            clipboard,
            about,
            errors,
            state: RefCell::default(),
        });
        let client = this.client.clone();
        let toast = Rc::new(toast);
        this.retry.connect_clicked(move |_| {
            let (client, toast) = (client.clone(), toast.clone());
            glib::spawn_future_local(async move {
                if let Err(e) = client.retry_backend().await {
                    toast(text::error(e));
                }
            });
        });
        this
    }

    /// Ask the daemon again and show what there is. The window calls this on every change and
    /// every few seconds: not everything here has a signal.
    pub(crate) fn update(self: &Rc<Self>, view: View, peers: HashMap<String, Peer>) {
        let ask = view == View::Running;
        {
            let mut s = self.state.borrow_mut();
            if !ask {
                s.diagnostics = None;
                s.settings = None;
            }
            s.view = Some(view);
            s.peers = peers;
        }
        self.render();
        if !ask {
            return;
        }
        let weak = Rc::downgrade(self);
        let client = self.client.clone();
        glib::spawn_future_local(async move {
            // A failure means the daemon is going away; its name change follows.
            let diagnostics = client.diagnostics().await.ok();
            let settings = client.settings().await.ok();
            let Some(this) = weak.upgrade() else { return };
            {
                let mut s = this.state.borrow_mut();
                if s.view != Some(View::Running) {
                    return;
                }
                s.diagnostics = diagnostics;
                s.settings = settings;
            }
            this.render();
        });
    }

    fn render(&self) {
        let mut state = self.state.borrow_mut();
        let s = &mut *state;
        let Some(view) = &s.view else { return };
        s.cause = cause(
            view,
            s.diagnostics.as_ref(),
            s.settings.as_ref(),
            s.peers.values(),
        );
        let (title, what) = s
            .cause
            .as_ref()
            .map_or(("Checking…", String::new()), Cause::words);
        if self.why.title() != title || self.why.subtitle().unwrap_or_default() != what {
            self.why.set_title(title);
            self.why.set_subtitle(&what);
        }
        let fine = matches!(s.cause, Some(Cause::Fine { .. }));
        // No question before there is an answer, and none when all is well.
        let asks = s.cause.is_some() && !fine;
        self.first.set_title(if asks { WRONG } else { "" });
        // Added only then: a hidden prefix would still indent the row.
        if fine != self.check.parent().is_some() {
            if fine {
                self.why.add_prefix(&self.check);
            } else {
                self.why.remove(&self.check);
            }
        }
        let unavailable = matches!(
            s.cause,
            Some(Cause::ClipboardUnavailable { .. } | Cause::ClipboardNoAccess { .. })
        );
        self.retry.set_visible(unavailable);
        self.gnome.set_visible(matches!(
            s.cause,
            Some(Cause::ClipboardUnavailable { portal: true, .. })
        ));
        let d = s.diagnostics.clone().unwrap_or_default();
        let lists = facts(&d, &s.peers);
        for (list, rows) in [
            &self.network,
            &self.sessions,
            &self.clipboard,
            &self.about,
            &self.errors,
        ]
        .into_iter()
        .zip(lists)
        {
            let shown: Vec<(String, String)> = list
                .rows
                .borrow()
                .iter()
                .map(|r| (r.title().into(), r.subtitle().unwrap_or_default().into()))
                .collect();
            // Rebuilt only on a change: a rebuild loses the focus.
            if !shown
                .iter()
                .map(|(t, v)| (t, v))
                .eq(rows.iter().map(|r| (&r.0, &r.1)))
            {
                list.show(rows);
            }
        }
    }

    /// The cause on screen.
    pub(crate) fn cause(&self) -> Option<Cause> {
        self.state.borrow().cause.clone()
    }
}

type Rows = Vec<(String, String, bool)>;

/// Network, sessions, clipboard, this computer, errors. Nothing before the daemon answered.
fn facts(d: &Diagnostics, peers: &HashMap<String, Peer>) -> [Rows; 5] {
    let fact = |title: &str, value: &str| (title.to_owned(), text::detail(value), false);
    let mut network = Rows::new();
    if d.listening_port != 0 {
        network.push(("Port".into(), d.listening_port.to_string(), true));
        for address in d.listening_addresses.iter().take(MAX_ADDRESSES) {
            network.push(("Address".into(), text::detail(address), true));
        }
    }
    let sessions = d
        .sessions
        .iter()
        .map(|(id, remote, via)| {
            let name = peers.get(id).map_or_else(
                || "Device".to_owned(),
                |p| text::device_name(&p.name, p.kind),
            );
            (name, text::detail(format!("{remote} {via}").trim()), false)
        })
        .collect();
    let mut clipboard = Rows::new();
    let mut about = Rows::new();
    if !d.version.is_empty() {
        let method = if d.backend.is_empty() {
            "None"
        } else {
            &d.backend
        };
        clipboard.push(fact("Method", method));
        clipboard.push(fact("State", &d.backend_state));
        if !d.backend_error.is_empty() && d.backend_state != "running" {
            clipboard.push(fact("Last error", &d.backend_error));
        }
        if d.backend_degraded {
            clipboard.push(fact(
                "Limited",
                "X11 inside a Wayland session: copies from Wayland apps may be missed.",
            ));
        }
        about.push(fact("Background service", &d.version));
        about.push(fact("Window", env!("CARGO_PKG_VERSION")));
        let mut store = if d.secret_store == "secret-service" {
            "The desktop’s keyring".to_owned()
        } else {
            "A file only you can read".to_owned()
        };
        if !d.secret_store_reason.is_empty() {
            store.push('\n');
            store.push_str(&text::detail(&d.secret_store_reason));
        }
        about.push(("Key storage".into(), store, false));
    }
    let errors = d
        .last_errors
        .iter()
        .rev()
        .take(MAX_ERRORS)
        .map(|e| fact("Error", e))
        .collect();
    [network, sessions, clipboard, about, errors]
}
