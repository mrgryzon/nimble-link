// SPDX-License-Identifier: GPL-3.0-or-later
//! Opening the window, from the tray and from a notification.

use std::collections::HashMap;

/// The window's application ID and bus name.
const APP_ID: &str = "io.github.mrgryzon.Nibble";
const GUI_PATH: &str = "/io/github/mrgryzon/Nibble";
/// The window's program.
pub const GUI_BINARY: &str = "nibble-gtk";

/// Open or raise the window over D-Bus, so that the session bus starts it and not this process:
/// a child would inherit the sandbox of the unit, and the graphics driver dies in it. `token` is
/// the panel's permission to raise an open window; without it Wayland desktops leave it behind.
pub(crate) async fn open_gui(bus: Option<&zbus::Connection>, token: Option<String>) {
    if let Some(bus) = bus {
        let platform_data: HashMap<&str, zbus::Variant<'_>> = token
            .iter()
            .map(|t| ("activation-token", t.as_str().into()))
            .collect();
        let activated = bus
            .call_method(
                Some(APP_ID),
                GUI_PATH,
                Some("org.freedesktop.Application"),
                "Activate",
                &(platform_data,),
            )
            .await;
        match activated {
            Ok(_) => return,
            Err(e) => match zbus::fdo::Error::from(e) {
                // No activation file: a build that is not installed.
                zbus::fdo::Error::ServiceUnknown(_) => {}
                e => {
                    tracing::warn!(error = %e, "cannot open the window");
                    return;
                }
            },
        }
    }
    spawn_gui();
}

/// Start `nibble-gtk` from `PATH` (it is a single-instance application, so a second start raises
/// the open window). A missing binary is only logged.
fn spawn_gui() {
    use std::process::Stdio;
    let spawned = tokio::process::Command::new(GUI_BINARY)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn();
    match spawned {
        Ok(mut child) => {
            // Reap it when it exits.
            tokio::spawn(async move {
                let _ = child.wait().await;
            });
        }
        Err(e) => tracing::warn!(error = %e, "cannot start {GUI_BINARY} (is it installed?)"),
    }
}
