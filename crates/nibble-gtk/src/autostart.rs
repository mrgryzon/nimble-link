// SPDX-License-Identifier: GPL-3.0-or-later
//! What the user's systemd says about `nibbled.service`, asked over D-Bus (never starting it):
//! whether it is enabled ("Start with your session"), and why it is not running.

use gtk::prelude::*;
use gtk::{gio, glib};

use crate::client::Error;
use crate::state::Unit;

const UNIT: &str = "nibbled.service";
/// The daemon's exit status when its identity is not available (`EXIT_IDENTITY`).
const EXIT_IDENTITY: i32 = 78;
/// The XDG autostart entry of packaging/autostart. Where it is installed it starts the daemon
/// at login whatever the unit says.
const DESKTOP_ENTRY: &str = "autostart/nibbled.desktop";

async fn call(
    bus: &gio::DBusConnection,
    method: &str,
    args: Option<&glib::Variant>,
) -> Result<glib::Variant, Error> {
    Ok(bus
        .call_future(
            Some("org.freedesktop.systemd1"),
            "/org/freedesktop/systemd1",
            "org.freedesktop.systemd1.Manager",
            method,
            args,
            None,
            gio::DBusCallFlags::NO_AUTO_START,
            -1,
        )
        .await?)
}

async fn property(
    bus: &gio::DBusConnection,
    path: &str,
    interface: &str,
    name: &str,
) -> Option<glib::Variant> {
    let reply = bus
        .call_future(
            Some("org.freedesktop.systemd1"),
            path,
            "org.freedesktop.DBus.Properties",
            "Get",
            Some(&(interface, name).to_variant()),
            None,
            gio::DBusCallFlags::NO_AUTO_START,
            -1,
        )
        .await
        .ok()?;
    reply.try_child_value(0)?.as_variant()
}

/// What the unit is doing while the daemon is not on the bus; `None` without systemd, or when
/// there is nothing to say.
pub(crate) async fn unit(bus: &gio::DBusConnection) -> Option<Unit> {
    let reply = call(bus, "LoadUnit", Some(&(UNIT,).to_variant()))
        .await
        .ok()?;
    let path = reply.try_child_value(0)?;
    let path = path.str()?;
    let state = property(bus, path, "org.freedesktop.systemd1.Unit", "ActiveState").await?;
    match state.str()? {
        "activating" => Some(Unit::Activating),
        "failed" => {
            let interface = "org.freedesktop.systemd1.Service";
            let status = property(bus, path, interface, "ExecMainStatus").await?;
            (status.get::<i32>()? == EXIT_IDENTITY).then_some(Unit::NoIdentity)
        }
        _ => None,
    }
}

fn entry_installed() -> bool {
    std::iter::once(glib::user_config_dir())
        .chain(glib::system_config_dirs())
        .any(|dir| dir.join(DESKTOP_ENTRY).exists())
}

/// Whether the unit starts at login; `None` when a switch could not change that: no systemd,
/// no such unit, a masked or static one, or the autostart entry.
pub(crate) async fn enabled(bus: &gio::DBusConnection) -> Option<bool> {
    if entry_installed() {
        return None;
    }
    let reply = call(bus, "GetUnitFileState", Some(&(UNIT,).to_variant()))
        .await
        .ok()?;
    match reply.get::<(String,)>()?.0.as_str() {
        "enabled" => Some(true),
        "disabled" => Some(false),
        _ => None,
    }
}

pub(crate) async fn set(bus: &gio::DBusConnection, on: bool) -> Result<(), Error> {
    let units = vec![UNIT];
    if on {
        // Not only until the next boot, and replacing nothing.
        let args = (units, false, false).to_variant();
        call(bus, "EnableUnitFiles", Some(&args)).await?;
    } else {
        let args = (units, false).to_variant();
        call(bus, "DisableUnitFiles", Some(&args)).await?;
    }
    call(bus, "Reload", None).await.map(drop)
}
