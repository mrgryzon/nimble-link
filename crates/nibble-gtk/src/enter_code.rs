// SPDX-License-Identifier: GPL-3.0-or-later
//! "Enter code": the devices that show a code now, and the field for the code of the picked
//! one. The code is a secret: the field keeps no undo history and is emptied after each use.

use std::cell::RefCell;

use adw::prelude::*;
use gtk::glib;

use crate::client::{FoundDevice, Secret};
use crate::pairing::{Choice, Devices};
use crate::text;

const EMPTY: &str = "On the other device, choose Add device (on a phone, then Show my code), then Show 8-digit code.";
const GONE: &str = "That device no longer shows a code.";

#[derive(Debug)]
struct Row {
    id: String,
    row: adw::ActionRow,
    check: gtk::Image,
}

#[derive(Debug)]
pub(crate) struct EnterCode {
    pub root: gtk::Box,
    searching: gtk::Box,
    list: gtk::ListBox,
    rows: RefCell<Vec<Row>>,
    manual: adw::ActionRow,
    manual_check: gtk::Image,
    form: gtk::ListBox,
    address: adw::EntryRow,
    code: adw::EntryRow,
    error: gtk::Label,
    busy: gtk::Box,
    busy_text: gtk::Label,
    pub pair: gtk::Button,
    /// "Show QR code".
    pub back: gtk::Button,
}

fn boxed_list() -> gtk::ListBox {
    gtk::ListBox::builder()
        .selection_mode(gtk::SelectionMode::None)
        .css_classes(["boxed-list"])
        .build()
}

fn check() -> gtk::Image {
    let check = gtk::Image::from_icon_name("object-select-symbolic");
    check.update_property(&[gtk::accessible::Property::Label("Chosen")]);
    check.set_visible(false);
    check
}

/// A spinner with a line of text next to it.
fn waiting(words: &str) -> (gtk::Box, gtk::Label) {
    let spinner = adw::Spinner::builder()
        .width_request(24)
        .height_request(24)
        .valign(gtk::Align::Center)
        .build();
    let label = gtk::Label::builder()
        .label(words)
        .wrap(true)
        .xalign(0.0)
        .hexpand(true)
        .build();
    let line = gtk::Box::builder().spacing(12).build();
    line.append(&spinner);
    line.append(&label);
    (line, label)
}

/// Keep the field to digits in groups of four.
fn group(entry: &adw::EntryRow) {
    let typed = entry.text();
    let grouped = text::code_grouped(&text::code_digits(&typed));
    if typed == grouped.as_str() {
        return;
    }
    let cursor = usize::try_from(entry.position()).unwrap_or(0);
    let before = text::code_digits(&typed.chars().take(cursor).collect::<String>()).len();
    entry.set_text(&grouped);
    let after = before + usize::from(before > 4);
    entry.set_position(i32::try_from(after).unwrap_or(-1));
}

impl EnterCode {
    pub(crate) fn new() -> Self {
        let (searching, _) = waiting(EMPTY);
        let list = boxed_list();
        let manual = adw::ActionRow::builder()
            .title("Not in the list? Enter its address")
            .title_lines(0)
            .activatable(true)
            .build();
        let manual_check = check();
        manual.add_suffix(&manual_check);
        list.append(&manual);

        let form = boxed_list();
        let address = adw::EntryRow::builder()
            .title("Its address (ip:port)")
            .build();
        address.set_input_hints(gtk::InputHints::NO_SPELLCHECK);
        let code = adw::EntryRow::builder().title("8-digit code").build();
        // The code must not stay in an undo history or be offered again.
        code.set_enable_undo(false);
        code.set_input_purpose(gtk::InputPurpose::Digits);
        code.set_input_hints(gtk::InputHints::NO_SPELLCHECK | gtk::InputHints::PRIVATE);
        form.append(&address);
        form.append(&code);

        let error = gtk::Label::builder()
            .wrap(true)
            .justify(gtk::Justification::Center)
            .css_classes(["error"])
            .build();
        let (busy, busy_text) = waiting("");
        busy.set_halign(gtk::Align::Center);
        busy_text.set_hexpand(false);
        let pair = gtk::Button::builder()
            .label("Pair")
            .halign(gtk::Align::Center)
            .css_classes(["pill", "suggested-action"])
            .build();
        let back = gtk::Button::builder()
            .label("Show QR code")
            .halign(gtk::Align::Center)
            .css_classes(["pill", "flat"])
            .build();
        let root = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(12)
            .build();
        let heading = gtk::Label::builder()
            .label("Choose the device that shows the code.")
            .wrap(true)
            .justify(gtk::Justification::Center)
            .build();
        for child in [
            heading.upcast_ref::<gtk::Widget>(),
            searching.upcast_ref(),
            list.upcast_ref(),
            error.upcast_ref(),
            form.upcast_ref(),
            busy.upcast_ref(),
            pair.upcast_ref(),
            back.upcast_ref(),
        ] {
            root.append(child);
        }
        Self {
            root,
            searching,
            list,
            rows: RefCell::default(),
            manual,
            manual_check,
            form,
            address,
            code,
            error,
            busy,
            busy_text,
            pair,
            back,
        }
    }

    /// `chosen`: a row was picked. `submit`: Enter in a field.
    pub(crate) fn connect(
        &self,
        chosen: impl Fn(Choice) + 'static,
        submit: impl Fn() + Clone + 'static,
    ) {
        let pair = self.pair.clone();
        self.code.connect_changed(move |code| {
            pair.set_sensitive(text::code_digits(&code.text()).len() == 8);
            // Later: the cursor moves only after this signal.
            let code = code.downgrade();
            glib::idle_add_local_once(move || {
                if let Some(code) = code.upgrade() {
                    group(&code);
                }
            });
        });
        let again = submit.clone();
        self.code.connect_entry_activated(move |_| again());
        self.address.connect_entry_activated(move |_| submit());
        let manual = self.manual.clone();
        self.list.connect_row_activated(move |_, row| {
            if row == manual.upcast_ref::<gtk::ListBoxRow>() {
                chosen(Choice::Address);
            } else {
                // The entry's name in the daemon, set in `render`.
                chosen(Choice::Device(row.widget_name().into()));
            }
        });
    }

    /// The typed digits.
    pub(crate) fn digits(&self) -> Secret {
        Secret::new(text::code_digits(&self.code.text()))
    }

    pub(crate) fn address(&self) -> String {
        self.address.text().into()
    }

    pub(crate) fn clear_code(&self) {
        self.code.set_text("");
    }

    pub(crate) fn reset(&self) {
        self.clear_code();
        self.address.set_text("");
    }

    /// The field to type in next.
    pub(crate) fn focus(&self, devices: &Devices) {
        match devices.chosen() {
            Some(Choice::Address) if self.address.text().is_empty() => {
                self.address.grab_focus();
            }
            Some(_) => {
                self.code.grab_focus();
            }
            None => {}
        }
    }

    pub(crate) fn render(&self, devices: &Devices, busy: Option<bool>, error: Option<&str>) {
        self.render_rows(devices);
        let chosen = devices.chosen();
        self.manual_check
            .set_visible(chosen == Some(&Choice::Address));
        self.searching.set_visible(devices.all().is_empty());
        if chosen.is_none() {
            self.clear_code();
        }
        self.form.set_visible(chosen.is_some());
        self.address.set_visible(chosen == Some(&Choice::Address));
        self.list.set_sensitive(busy.is_none());
        self.form.set_sensitive(busy.is_none());
        self.busy.set_visible(busy.is_some());
        self.busy_text.set_label(if busy == Some(true) {
            "Checking…"
        } else {
            "Connecting…"
        });
        self.pair.set_visible(chosen.is_some() && busy.is_none());
        self.pair.set_sensitive(self.digits().expose().len() == 8);
        let gone = devices.lost().then_some(GONE);
        let lines: Vec<&str> = error.into_iter().chain(gone).collect();
        self.error.set_visible(!lines.is_empty());
        self.error.set_label(&lines.join("\n"));
    }

    /// Change the rows in place, so that the focus stays where it is.
    fn render_rows(&self, devices: &Devices) {
        let mut rows = self.rows.borrow_mut();
        rows.retain(|r| {
            let there = devices.all().iter().any(|d| d.id == r.id);
            if !there {
                self.list.remove(&r.row);
            }
            there
        });
        let name = |d: &FoundDevice| text::device_name(&d.name, d.kind);
        for device in devices.all() {
            let index = rows.iter().position(|r| r.id == device.id);
            let index = index.unwrap_or_else(|| {
                // The name is a stranger's: no markup, one line.
                let row = adw::ActionRow::builder()
                    .use_markup(false)
                    .title_lines(1)
                    .subtitle_lines(0)
                    .activatable(true)
                    .name(&device.id)
                    .build();
                let check = check();
                row.add_suffix(&check);
                let at = i32::try_from(rows.len()).unwrap_or(-1);
                self.list.insert(&row, at);
                rows.push(Row {
                    id: device.id.clone(),
                    row,
                    check,
                });
                rows.len() - 1
            });
            let Row { row, check, .. } = &rows[index];
            let title = name(device);
            let twice = devices.all().iter().filter(|d| name(d) == title).count() > 1;
            let kind = text::kind_name(device.kind);
            row.set_title(&title);
            row.set_subtitle(&match device.addresses.first() {
                Some(address) if twice => format!("{kind} · {}", text::detail(address)),
                _ => kind.into(),
            });
            check.set_visible(devices.chosen() == Some(&Choice::Device(device.id.clone())));
        }
    }
}
