// SPDX-License-Identifier: GPL-3.0-or-later
//! The four tiles of the icon as a picture of the state. Drawn here from the shapes of
//! `packaging/icons` (without the ground shadow), so that the window needs no SVG loader and no
//! installed file.

use gtk::prelude::*;
use gtk::{gdk, graphene, gsk};

/// What the picture shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Picture {
    /// At least one device is connected.
    Linked,
    /// Nothing is connected now.
    Waiting,
    /// "Sync" is off.
    Off,
    /// The clipboard access is missing, stopped or refused, as for the tray.
    Attention,
    /// No device is paired: for the page that says so.
    Empty,
}

/// `backend_state`: the daemon's `BackendState`. Trouble wins over "off", as in the tray.
pub fn picture(paused: bool, backend_state: &str, connected: usize) -> Picture {
    match backend_state {
        "unavailable" | "stopped" | "denied" => Picture::Attention,
        _ if paused => Picture::Off,
        _ if connected == 0 => Picture::Waiting,
        _ => Picture::Linked,
    }
}

/// The colours of the dark tiles, the light ones and their lower edges.
struct Colours {
    dark: &'static str,
    dark_edge: &'static str,
    light: &'static str,
    light_edge: &'static str,
}

const COLOUR: Colours = Colours {
    dark: "#5b55c9",
    dark_edge: "#3a3590",
    light: "#ffb545",
    light_edge: "#cf8212",
};

const GREY: Colours = Colours {
    dark: "#85858b",
    dark_edge: "#5f5f66",
    light: "#b9b9be",
    light_edge: "#8f8f96",
};

// The tile with the bite out of it, and its edge.
const BITTEN: &str = "M81 10H85.06A8 8 0 0 0 99.00 14.29A13 13 0 0 0 113.24 26.94\
     A8 8 0 0 0 114 41.42V43A14 14 0 0 1 100 57H81A14 14 0 0 1 67 43V24A14 14 0 0 1 81 10z";
const BITTEN_EDGE: &str = "M67 45H114V47A14 14 0 0 1 100 61H81A14 14 0 0 1 67 47z";
const LINK: &str = "M44 57L61 40L84 63L67 80z";
const LINK_EDGE: &str = "M44 61L61 44L84 67L67 84z";
const WARNING: &str = "M91 63Q95 57 99 63L126 111Q129 118 121 118H69Q61 118 64 111z";
const INK: &str = "#241f31";

/// A canvas in the coordinates of the SVG files.
struct Canvas(gtk::Snapshot);

impl Canvas {
    fn fill(&self, path: &gsk::Path, colour: &str) {
        if let Ok(colour) = gdk::RGBA::parse(colour) {
            self.0.append_fill(path, gsk::FillRule::Winding, &colour);
        }
    }

    fn stroke(&self, path: &gsk::Path, stroke: &gsk::Stroke, colour: &str) {
        if let Ok(colour) = gdk::RGBA::parse(colour) {
            self.0.append_stroke(path, stroke, &colour);
        }
    }

    fn shape(&self, data: &str, colour: &str) {
        if let Ok(path) = gsk::Path::parse(data) {
            self.fill(&path, colour);
        }
    }

    fn rect(&self, x: f32, y: f32, size: (f32, f32), radius: f32, colour: &str) {
        self.fill(&rounded(x, y, size, radius), colour);
    }

    fn circle(&self, x: f32, y: f32, radius: f32, colour: &str) {
        let path = gsk::PathBuilder::new();
        path.add_circle(&graphene::Point::new(x, y), radius);
        self.fill(&path.to_path(), colour);
    }
}

fn rounded(x: f32, y: f32, (width, height): (f32, f32), radius: f32) -> gsk::Path {
    let rect = graphene::Rect::new(x, y, width, height);
    let path = gsk::PathBuilder::new();
    path.add_rounded_rect(&gsk::RoundedRect::from_rect(rect, radius));
    path.to_path()
}

impl Picture {
    /// The square of the SVG files that is drawn: the tiles, and room for the warning sign.
    fn area(self) -> (f32, f32, f32) {
        match self {
            Self::Attention => (10.0, 5.0, 121.0),
            Self::Empty => (10.0, 6.0, 108.0),
            _ => (11.0, 7.0, 108.0),
        }
    }

    pub(crate) fn paintable(self) -> Option<gdk::Paintable> {
        let (x, y, size) = self.area();
        let canvas = Canvas(gtk::Snapshot::new());
        canvas.0.translate(&graphene::Point::new(-x, -y));
        match self {
            Self::Empty => dashed(&canvas),
            Self::Linked => tiles(&canvas, &COLOUR, true),
            Self::Waiting => tiles(&canvas, &COLOUR, false),
            Self::Off => tiles(&canvas, &GREY, false),
            Self::Attention => {
                tiles(&canvas, &COLOUR, true);
                warning(&canvas);
            }
        }
        canvas
            .0
            .to_paintable(Some(&graphene::Size::new(size, size)))
    }
}

fn tiles(canvas: &Canvas, c: &Colours, linked: bool) {
    let tile = (47.0, 47.0);
    canvas.rect(14.0, 67.0, tile, 14.0, c.light_edge);
    canvas.rect(14.0, 63.0, tile, 14.0, c.light);
    canvas.shape(BITTEN_EDGE, c.light_edge);
    canvas.shape(BITTEN, c.light);
    canvas.rect(14.0, 14.0, tile, 14.0, c.dark_edge);
    canvas.rect(67.0, 67.0, tile, 14.0, c.dark_edge);
    if linked {
        canvas.shape(LINK_EDGE, c.dark_edge);
    }
    canvas.rect(14.0, 10.0, tile, 14.0, c.dark);
    canvas.rect(67.0, 63.0, tile, 14.0, c.dark);
    if linked {
        canvas.shape(LINK, c.dark);
    }
    canvas.circle(37.5, 33.5, 8.0, "#ffffff");
    canvas.circle(90.5, 86.5, 8.0, "#ffffff");
    canvas.circle(112.0, 13.0, 4.5, c.light);
}

fn warning(canvas: &Canvas) {
    canvas.shape(WARNING, "#f5c211");
    if let Ok(path) = gsk::Path::parse(WARNING) {
        let stroke = gsk::Stroke::new(5.0);
        stroke.set_line_join(gsk::LineJoin::Round);
        canvas.stroke(&path, &stroke, INK);
    }
    canvas.rect(91.0, 76.0, (8.0, 22.0), 4.0, INK);
    canvas.circle(95.0, 107.0, 5.0, INK);
}

/// Where the tiles would be.
fn dashed(canvas: &Canvas) {
    let stroke = gsk::Stroke::new(4.0);
    stroke.set_dash(&[7.5, 6.5]);
    stroke.set_line_cap(gsk::LineCap::Round);
    for (x, y) in [(16.0, 12.0), (69.0, 12.0), (16.0, 65.0), (69.0, 65.0)] {
        canvas.stroke(&rounded(x, y, (43.0, 43.0), 12.0), &stroke, "#8f8f96");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn states() {
        use Picture::*;
        assert_eq!(picture(false, "running", 1), Linked);
        assert_eq!(picture(false, "running", 0), Waiting);
        assert_eq!(picture(true, "running", 0), Off);
        // No clipboard by choice, or not yet: no trouble.
        assert_eq!(picture(false, "disabled", 1), Linked);
        assert_eq!(picture(false, "connecting", 0), Waiting);
        for trouble in ["unavailable", "stopped", "denied"] {
            assert_eq!(picture(false, trouble, 1), Attention, "{trouble}");
            assert_eq!(picture(true, trouble, 0), Attention, "{trouble}");
        }
    }
}
