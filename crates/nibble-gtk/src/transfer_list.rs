// SPDX-License-Identifier: GPL-3.0-or-later
//! The "Transfers" group: shown only while there are any. Progress comes several times a second,
//! so a row is changed in place and keeps the keyboard focus. Nothing is announced to screen
//! readers on its own.

use std::cell::RefCell;
use std::rc::Rc;

use adw::prelude::*;
use gtk::pango;

use crate::style;
use crate::transfers::Line;

#[derive(Debug, Clone, Copy)]
pub(crate) enum Action {
    Accept,
    Decline,
    Cancel,
}

pub(crate) struct TransferList {
    pub(crate) group: adw::PreferencesGroup,
    list: gtk::ListBox,
    rows: RefCell<Vec<Row>>,
    act: Rc<dyn Fn(u64, Action)>,
}

impl std::fmt::Debug for TransferList {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TransferList")
    }
}

struct Row {
    id: u64,
    row: gtk::ListBoxRow,
    icon: gtk::Image,
    name: gtk::Label,
    more: gtk::Label,
    state: gtk::Label,
    bar: gtk::ProgressBar,
    size: gtk::Label,
    accept: gtk::Button,
    decline: gtk::Button,
    cancel: gtk::Button,
}

fn label(classes: &[&str]) -> gtk::Label {
    let label = gtk::Label::builder().xalign(0.0).build();
    for class in classes {
        label.add_css_class(class);
    }
    label
}

/// Only a change reaches the widget, and screen readers with it.
fn set(label: &gtk::Label, text: &str) {
    if label.label() != text {
        label.set_label(text);
    }
    label.set_visible(!text.is_empty());
}

impl Row {
    fn new(id: u64, act: &Rc<dyn Fn(u64, Action)>) -> Self {
        let content = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(6)
            .margin_top(12)
            .margin_bottom(12)
            .margin_start(12)
            .margin_end(12)
            .build();
        let icon = style::tile("folder-download-symbolic");
        icon.add_css_class("nibble-amber");
        icon.set_valign(gtk::Align::Start);
        let name = label(&["heading"]);
        // In the middle, so that the extension stays visible.
        name.set_ellipsize(pango::EllipsizeMode::Middle);
        name.set_single_line_mode(true);
        let more = label(&[]);
        let title = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        title.append(&name);
        title.append(&more);

        let state = label(&["dim-label"]);
        state.set_wrap(true);
        state.set_wrap_mode(pango::WrapMode::WordChar);
        // The tile beside the name and the state; the bar and the buttons use the full width.
        let words = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(6)
            .hexpand(true)
            .build();
        words.append(&title);
        words.append(&state);
        let top = gtk::Box::new(gtk::Orientation::Horizontal, 12);
        top.append(&icon);
        top.append(&words);
        content.append(&top);
        let bar = gtk::ProgressBar::new();
        content.append(&bar);

        let size = label(&["dim-label", "numeric"]);
        size.set_hexpand(true);
        size.set_wrap(true);
        let end = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        end.append(&size);
        let button = |text: &str, action| {
            let button = gtk::Button::builder()
                .label(text)
                .halign(gtk::Align::End)
                .valign(gtk::Align::Center)
                .build();
            let act = act.clone();
            button.connect_clicked(move |button| {
                // Once is enough; the next state brings the buttons back.
                if let Some(end) = button.parent() {
                    end.set_sensitive(false);
                }
                act(id, action);
            });
            end.append(&button);
            button
        };
        let decline = button("Decline", Action::Decline);
        let accept = button("Accept", Action::Accept);
        accept.add_css_class("suggested-action");
        let cancel = button("Cancel", Action::Cancel);
        // Without a size the buttons stay at the end.
        end.set_halign(gtk::Align::Fill);
        content.append(&end);

        let row = gtk::ListBoxRow::builder()
            .activatable(false)
            .child(&content)
            .build();
        Self {
            id,
            row,
            icon,
            name,
            more,
            state,
            bar,
            size,
            accept,
            decline,
            cancel,
        }
    }

    fn update(&self, line: &Line) {
        let icon = if line.incoming {
            "folder-download-symbolic"
        } else {
            "document-send-symbolic"
        };
        self.icon.set_icon_name(Some(icon));
        if self.name.label() != line.name {
            let of = |what: &str| format!("{what} {}", line.name);
            for (widget, what) in [
                (self.bar.upcast_ref::<gtk::Widget>(), "Progress of"),
                (self.accept.upcast_ref(), "Accept"),
                (self.decline.upcast_ref(), "Decline"),
                (self.cancel.upcast_ref(), "Cancel the transfer of"),
            ] {
                widget.update_property(&[gtk::accessible::Property::Label(&of(what))]);
            }
        }
        set(&self.name, &line.name);
        set(&self.more, &line.more);
        set(&self.state, &line.state);
        set(&self.size, &line.size);
        // Kept when empty: it holds the buttons at the end.
        self.size.set_visible(true);
        self.bar.set_visible(!line.asking);
        self.bar.set_fraction(line.fraction);
        if self.accept.is_visible() != line.asking || self.cancel.is_visible() == line.asking {
            let focused = self.accept.is_focus() || self.decline.is_focus();
            self.accept.set_visible(line.asking);
            self.decline.set_visible(line.asking);
            self.cancel.set_visible(!line.asking);
            self.release();
            if focused && !line.asking {
                self.cancel.grab_focus();
            }
        }
    }

    fn release(&self) {
        if let Some(end) = self.cancel.parent() {
            end.set_sensitive(true);
        }
    }
}

impl TransferList {
    pub(crate) fn new(act: impl Fn(u64, Action) + 'static) -> Self {
        // A list of our own: rows are inserted and removed as transfers come and go.
        let list = gtk::ListBox::builder()
            .selection_mode(gtk::SelectionMode::None)
            .css_classes(["boxed-list"])
            .build();
        let group = adw::PreferencesGroup::builder()
            .title("Transfers")
            .visible(false)
            .build();
        group.add(&list);
        Self {
            group,
            list,
            rows: RefCell::default(),
            act: Rc::new(act),
        }
    }

    /// `lines`: oldest first, and so by ID.
    pub(crate) fn show(&self, lines: &[Line]) {
        let mut rows = self.rows.borrow_mut();
        rows.retain(|r| {
            let keep = lines.iter().any(|l| l.id == r.id);
            if !keep {
                self.list.remove(&r.row);
            }
            keep
        });
        for (position, line) in (0..).zip(lines) {
            let index = position as usize;
            if rows.get(index).is_none_or(|r| r.id != line.id) {
                let row = Row::new(line.id, &self.act);
                self.list.insert(&row.row, position);
                rows.insert(index, row);
            }
            rows[index].update(line);
        }
        self.group.set_visible(!rows.is_empty());
    }

    /// A call failed: its buttons work again.
    pub(crate) fn release(&self, id: u64) {
        if let Some(row) = self.rows.borrow().iter().find(|r| r.id == id) {
            row.release();
        }
    }
}
