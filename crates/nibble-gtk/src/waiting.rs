// SPDX-License-Identifier: GPL-3.0-or-later
//! A card for each received copy that waits: what it is, and what to do with it. The content of a
//! copy is another device's and private; it lives only in the widgets of its card.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use adw::prelude::*;
use gtk::gdk::gdk_pixbuf::PixbufLoader;
use gtk::{gdk, glib};

use crate::client::Waiting;
use crate::{style, text};

/// What a card shows of a long text before "Show all".
const SHORT: (usize, usize) = (200, 4);
/// And after it: more than anyone reads here, and little enough to lay out quickly.
const LONG: (usize, usize) = (10_000, 500);
/// A picture with more pixels is not decoded: a small file can unpack to gigabytes.
const MAX_PIXELS: i64 = 50_000_000;
/// A picture is scaled down to fit this, which also fits a narrow window.
const PICTURE: (i32, i32) = (300, 240);

/// What the user asks for on a card.
pub(crate) enum Act {
    Copy(String),
    Discard(String),
    Open(String),
    /// Show the picture.
    Show(String),
}

pub(crate) struct WaitingList {
    pub(crate) group: adw::PreferencesGroup,
    list: gtk::Box,
    /// The oldest first.
    cards: RefCell<Vec<Card>>,
    act: Rc<dyn Fn(Act)>,
}

impl std::fmt::Debug for WaitingList {
    /// Without the cards, whose content is private.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("WaitingList")
    }
}

struct Card {
    id: String,
    widget: gtk::Box,
    title: gtk::Label,
    /// Where the text or picture goes.
    body: gtk::Box,
    buttons: gtk::Box,
    copy: gtk::Button,
}

fn label(text: &str) -> gtk::Label {
    // Data of another device ends up in these: never markup.
    gtk::Label::builder()
        .label(text)
        .use_markup(false)
        .wrap(true)
        .wrap_mode(gtk::pango::WrapMode::WordChar)
        .xalign(0.0)
        .max_width_chars(40)
        .build()
}

impl WaitingList {
    pub(crate) fn new(act: impl Fn(Act) + 'static) -> Self {
        let list = gtk::Box::new(gtk::Orientation::Vertical, 12);
        let group = adw::PreferencesGroup::builder()
            .title("Waiting for you")
            .visible(false)
            .build();
        group.add(&list);
        Self {
            group,
            list,
            cards: RefCell::default(),
            act: Rc::new(act),
        }
    }

    /// Show the cards of `list`, each with the name of its device. Returns the new ones, whose
    /// text is to be fetched.
    pub(crate) fn show(&self, list: &[(&Waiting, String)]) -> Vec<Waiting> {
        let mut cards = self.cards.borrow_mut();
        cards.retain(|c| {
            let keep = list.iter().any(|(w, _)| w.id == c.id);
            if !keep {
                self.list.remove(&c.widget);
            }
            keep
        });
        let mut new = Vec::new();
        for (waiting, name) in list {
            let what = match (waiting.sensitive, waiting.picture) {
                (true, _) => "Password",
                (false, true) => "Picture",
                (false, false) => "Text",
            };
            let title = format!("{what} from {name}");
            if let Some(card) = cards.iter().find(|c| c.id == waiting.id) {
                card.title.set_label(&title);
                continue;
            }
            let card = self.card(waiting, &title);
            self.list.append(&card.widget);
            cards.push(card);
            if !waiting.sensitive && !waiting.picture {
                new.push((*waiting).clone());
            }
        }
        self.group.set_visible(!cards.is_empty());
        new
    }

    fn card(&self, waiting: &Waiting, title: &str) -> Card {
        let icon = match (waiting.sensitive, waiting.picture) {
            (true, _) => "channel-secure-symbolic",
            (false, true) => "image-x-generic-symbolic",
            (false, false) => "text-x-generic-symbolic",
        };
        let tile = style::tile(icon);
        tile.add_css_class("nibble-amber");
        let title = label(title);
        title.add_css_class("heading");
        let mut about = text::clock(waiting.arrived);
        if let Some(size) = waiting.size {
            about = format!("{about} · {}", text::size(size));
        }
        let about = label(&about);
        about.add_css_class("caption");
        about.add_css_class("dim-label");
        let words = gtk::Box::new(gtk::Orientation::Vertical, 2);
        words.set_hexpand(true);
        words.append(&title);
        words.append(&about);
        let head = gtk::Box::new(gtk::Orientation::Horizontal, 12);
        head.append(&tile);
        head.append(&words);

        let body = gtk::Box::new(gtk::Orientation::Vertical, 6);
        if waiting.sensitive {
            body.append(&label("It is not shown."));
        } else if waiting.picture {
            // Not by itself: another device made the file, and showing it means decoding it here.
            let show = gtk::Button::builder()
                .label("Show picture")
                .halign(gtk::Align::Start)
                .css_classes(["flat"])
                .build();
            let (act, id) = (self.act.clone(), waiting.id.clone());
            show.connect_clicked(move |_| act(Act::Show(id.clone())));
            body.append(&show);
        }

        let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        buttons.set_halign(gtk::Align::End);
        let discard = gtk::Button::with_label("Discard");
        let copy = gtk::Button::with_label("Copy");
        copy.add_css_class("suggested-action");
        for (button, what) in [
            (&discard, Act::Discard as fn(String) -> Act),
            (&copy, Act::Copy),
        ] {
            let (act, id) = (self.act.clone(), waiting.id.clone());
            let row = buttons.downgrade();
            button.connect_clicked(move |_| {
                // One answer at a time.
                if let Some(row) = row.upgrade() {
                    row.set_sensitive(false);
                }
                act(what(id.clone()));
            });
            buttons.append(button);
        }

        let widget = gtk::Box::new(gtk::Orientation::Vertical, 12);
        widget.add_css_class("card");
        widget.add_css_class("nibble-waiting");
        widget.append(&head);
        widget.append(&body);
        widget.append(&buttons);
        Card {
            id: waiting.id.clone(),
            widget,
            title,
            body,
            buttons,
            copy,
        }
    }

    /// The text of the card `id`, if it is still there.
    pub(crate) fn set_text(&self, id: &str, content: &str) {
        let cards = self.cards.borrow();
        let Some(card) = cards.iter().find(|c| c.id == id) else {
            return;
        };
        let (short, cut) = text::clip_text(content, SHORT.0, SHORT.1);
        let short = if cut { format!("{short}…") } else { short };
        let shown = label(&short);
        shown.set_selectable(true);
        card.body.append(&shown);
        if cut {
            let (mut long, more) = text::clip_text(content, LONG.0, LONG.1);
            if more {
                long.push_str("…\n\nOnly the start is shown. “Copy” takes all of it.");
            }
            let all = gtk::Button::builder()
                .label("Show all")
                .halign(gtk::Align::Start)
                .css_classes(["flat"])
                .build();
            let open = Cell::new(false);
            all.connect_clicked(move |button| {
                open.set(!open.get());
                shown.set_label(if open.get() { &long } else { &short });
                button.set_label(if open.get() { "Show less" } else { "Show all" });
            });
            card.body.append(&all);
        }
        if let Some(link) = text::link(content) {
            let open = gtk::Button::with_label("Open link");
            let (act, link) = (self.act.clone(), link.to_owned());
            open.connect_clicked(move |_| act(Act::Open(link.clone())));
            open.insert_before(&card.buttons, Some(&card.copy));
        }
    }

    /// The picture of the card `id`. One that cannot be shown here can still be copied.
    pub(crate) fn set_picture(&self, id: &str, data: &glib::Bytes) {
        let cards = self.cards.borrow();
        let Some(card) = cards.iter().find(|c| c.id == id) else {
            return;
        };
        // In place of the button.
        while let Some(child) = card.body.first_child() {
            card.body.remove(&child);
        }
        match thumbnail(data) {
            Some(texture) => {
                let picture = gtk::Picture::for_paintable(&texture);
                // The page gives a picture that may shrink no height at all once it scrolls.
                picture.set_can_shrink(false);
                picture.set_halign(gtk::Align::Start);
                picture.set_alternative_text(Some("The picture that waits"));
                card.body.append(&picture);
            }
            None => card.body.append(&label("No preview of this picture.")),
        }
    }

    /// The buttons of card `id` can be pressed again.
    pub(crate) fn release(&self, id: &str) {
        if let Some(card) = self.cards.borrow().iter().find(|c| c.id == id) {
            card.buttons.set_sensitive(true);
        }
    }
}

/// A small version of a picture from another device; `None` if it is too large or unreadable.
fn thumbnail(data: &glib::Bytes) -> Option<gdk::Texture> {
    let loader = PixbufLoader::new();
    loader.connect_size_prepared(|loader, width, height| {
        if i64::from(width) * i64::from(height) > MAX_PIXELS {
            // Ends the load before the pixels are unpacked.
            loader.set_size(0, 0);
            return;
        }
        let scale =
            (f64::from(PICTURE.0) / f64::from(width)).min(f64::from(PICTURE.1) / f64::from(height));
        if scale < 1.0 {
            let fit = |n: i32| (f64::from(n) * scale).round().max(1.0) as i32;
            loader.set_size(fit(width), fit(height));
        }
    });
    let written = loader.write_bytes(data);
    // Closed also after a failed write, or GDK complains.
    let closed = loader.close();
    written.ok()?;
    closed.ok()?;
    let pixbuf = loader.pixbuf()?;
    let pixbuf = pixbuf.apply_embedded_orientation().unwrap_or(pixbuf);
    Some(gdk::Texture::for_pixbuf(&pixbuf))
}
