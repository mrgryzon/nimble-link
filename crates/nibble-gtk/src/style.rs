// SPDX-License-Identifier: GPL-3.0-or-later
//! The little colour of our own: an indigo accent and a few tinted shapes. Everything else is
//! the system's.

use adw::prelude::*;
use gtk::gdk;

/// libadwaita derives `--accent-color` (links, icons) from it, lighter or darker to stay
/// readable. GTK 4.18 has no `prefers-color-scheme`, so the sheet is rewritten instead.
fn css(dark: bool) -> String {
    let accent = if dark { "#6c66dd" } else { "#5b55c9" };
    // Dark enough on the light tint, light enough on the dark one.
    let amber = if dark { "#ffc56b" } else { "#8a5a00" };
    format!(
        ":root {{ --accent-bg-color: {accent}; --accent-fg-color: white; \
         --nibble-amber: {amber}; }}\n{SHAPES}"
    )
}

const SHAPES: &str = "
.nibble-tile {
  min-width: 36px;
  min-height: 36px;
  border-radius: 10px;
  color: color-mix(in srgb, currentColor 65%, transparent);
  background-color: color-mix(in srgb, currentColor 12%, transparent);
}
.nibble-tile.nibble-on {
  color: var(--accent-color);
  background-color: color-mix(in srgb, var(--accent-bg-color) 14%, transparent);
}
.nibble-tile.nibble-amber {
  color: var(--nibble-amber);
  background-color: color-mix(in srgb, #ffb545 22%, transparent);
}
.nibble-tile.nibble-fine {
  color: var(--success-color);
  background-color: color-mix(in srgb, var(--success-color) 16%, transparent);
}
.nibble-tile.nibble-large {
  min-width: 72px;
  min-height: 72px;
  border-radius: 20px;
}
button.nibble-action { min-height: 34px; }
box.nibble-waiting { padding: 12px; }
/* The card around a list that brings a background of its own. */
.nibble-files listview { background: transparent; }
.nibble-files listview > row:last-child { border-bottom: none; }
/* A picture over the row's background, so that hovering still shows. */
row.nibble-sync {
  background-image: linear-gradient(
    color-mix(in srgb, var(--accent-bg-color) 14%, transparent),
    color-mix(in srgb, var(--accent-bg-color) 14%, transparent));
}
row.nibble-sync.nibble-off {
  background-image: linear-gradient(
    color-mix(in srgb, currentColor 6%, transparent),
    color-mix(in srgb, currentColor 6%, transparent));
}
row.nibble-sync label.title { font-size: 1.3em; font-weight: bold; }
/* A dot beside the word, never instead of it. */
row.nibble-connected label.subtitle, label.nibble-connected {
  color: var(--success-color);
  opacity: 1;
  padding-left: 14px;
  background-image: radial-gradient(circle closest-side, currentColor 90%, transparent);
  background-repeat: no-repeat;
  background-position: left center;
  background-size: 8px 8px;
}
";

/// Load the style sheet and follow the light and dark style. Once per process.
pub(crate) fn load() {
    let Some(display) = gdk::Display::default() else {
        return;
    };
    let provider = gtk::CssProvider::new();
    gtk::style_context_add_provider_for_display(
        &display,
        &provider,
        gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
    );
    let manager = adw::StyleManager::default();
    provider.load_from_string(&css(manager.is_dark()));
    manager.connect_dark_notify(move |manager| {
        provider.load_from_string(&css(manager.is_dark()));
    });
}

/// An icon in a small rounded square: grey, or tinted with a class of the sheet.
pub(crate) fn tile(icon: &str) -> gtk::Image {
    let image = gtk::Image::from_icon_name(icon);
    image.set_halign(gtk::Align::Center);
    image.set_valign(gtk::Align::Center);
    image.add_css_class("nibble-tile");
    image
}

/// A tile before the title of `row`, tinted while its switch is on.
pub(crate) fn switch_tile(row: &adw::SwitchRow, icon: &str) {
    let tile = tile(icon);
    row.add_prefix(&tile);
    let follow = move |row: &adw::SwitchRow| set_class(&tile, "nibble-on", row.is_active());
    follow(row);
    row.connect_active_notify(follow);
}

/// A flat button that opens the longer explanation of what `title` names.
pub(crate) fn help(title: &str, text: &str) -> gtk::MenuButton {
    let label = gtk::Label::builder()
        .label(text)
        .wrap(true)
        .max_width_chars(30)
        .xalign(0.0)
        .margin_top(6)
        .margin_bottom(6)
        .margin_start(6)
        .margin_end(6)
        .build();
    let button = gtk::MenuButton::builder()
        .icon_name("help-about-symbolic")
        .tooltip_text("More about this")
        .valign(gtk::Align::Center)
        .popover(&gtk::Popover::builder().child(&label).build())
        .css_classes(["flat"])
        .build();
    let name = format!("About “{title}”");
    let property = [gtk::accessible::Property::Label(&name)];
    button.update_property(&property);
    // The button inside is what has the focus.
    if let Some(inner) = button.first_child() {
        inner.update_property(&property);
    }
    button
}

/// Add the class `class` to `widget`, or take it away.
pub(crate) fn set_class(widget: &impl IsA<gtk::Widget>, class: &str, on: bool) {
    if on {
        widget.add_css_class(class);
    } else {
        widget.remove_css_class(class);
    }
}
