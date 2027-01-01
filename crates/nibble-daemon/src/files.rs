// SPDX-License-Identifier: GPL-3.0-or-later
//! What the desktop shows about received files.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use futures_util::StreamExt;
use nibble_core::{FileFailure, FilePhase, FileTransfer, Notification};
use zbus::Connection;
use zbus::Variant;

/// The notification for a transfer that is over: one if files arrived, or if none did for a
/// reason the user can do something about here.
pub(crate) fn ended(t: &FileTransfer, peer_name: String) -> Option<Notification> {
    let FilePhase::Ended { saved, failed } = &t.phase else {
        return None;
    };
    if !saved.is_empty() {
        return Some(Notification::FilesReceived {
            id: t.id,
            peer_name,
            names: saved.clone(),
            failed: failed.len(),
        });
    }
    let reason = failed.iter().map(|(_, why)| *why).find(|why| {
        matches!(
            why,
            FileFailure::NoSpace
                | FileFailure::FolderMissing
                | FileFailure::FolderHidden
                | FileFailure::NoSafeName
                | FileFailure::Storage
        )
    })?;
    Some(Notification::FilesNotSaved {
        id: t.id,
        peer_name,
        reason,
    })
}

/// Time the portal has to say how it went.
const PORTAL_WAIT: Duration = Duration::from_secs(60);

/// Show `folder` in the file manager. Asked for over D-Bus: a program started from here would run in
/// the daemon's sandbox. Only the folder is opened, never a file. `false`: nothing showed it.
pub(crate) async fn open_folder(bus: Connection, folder: String) -> bool {
    let uris = [file_uri(&folder)];
    let shown = bus
        .call_method(
            Some("org.freedesktop.FileManager1"),
            "/org/freedesktop/FileManager1",
            Some("org.freedesktop.FileManager1"),
            "ShowFolders",
            &(&uris[..], ""),
        )
        .await;
    if shown.is_ok() {
        return true;
    }
    // No such file manager: the portal knows the application for folders.
    let Ok(Ok(dir)) = tokio::task::spawn_blocking(move || std::fs::File::open(folder)).await else {
        return false;
    };
    match tokio::time::timeout(PORTAL_WAIT, by_portal(&bus, &dir)).await {
        // 0: done; 1: the user closed the portal's question. Else, as with no app for folders, not.
        Ok(Ok(response)) => response < 2,
        Ok(Err(e)) => {
            tracing::info!(error = %e, "no file manager to show the folder");
            false
        }
        Err(_) => false,
    }
}

/// The portal's answer to `OpenDirectory`. It comes as a signal of a request object, whose path is
/// known beforehand: subscribed to before the call, so that it cannot be missed.
async fn by_portal(bus: &Connection, dir: &std::fs::File) -> zbus::Result<u32> {
    static CALLS: AtomicU32 = AtomicU32::new(0);
    let token = format!("nibble{}", CALLS.fetch_add(1, Ordering::Relaxed));
    let sender = bus.unique_name().map_or("", |n| n.as_str());
    let sender = sender.trim_start_matches(':').replace('.', "_");
    let request = zbus::Proxy::new(
        bus,
        "org.freedesktop.portal.Desktop",
        format!("/org/freedesktop/portal/desktop/request/{sender}/{token}"),
        "org.freedesktop.portal.Request",
    )
    .await?;
    let mut answers = request.receive_signal("Response").await?;
    let options = HashMap::from([("handle_token", Variant::from(token.as_str()))]);
    bus.call_method(
        Some("org.freedesktop.portal.Desktop"),
        "/org/freedesktop/portal/desktop",
        Some("org.freedesktop.portal.OpenURI"),
        "OpenDirectory",
        &("", zbus::Fd::from(dir), options),
    )
    .await?;
    let answer = answers
        .next()
        .await
        .ok_or_else(|| zbus::Error::Failure("no answer".into()))?;
    let (response, _): (u32, HashMap<String, zbus::OwnedVariant>) = answer.body().deserialize()?;
    Ok(response)
}

fn file_uri(path: &str) -> String {
    let mut uri = String::from("file://");
    for b in path.bytes() {
        if b.is_ascii_alphanumeric() || b"/-._~".contains(&b) {
            uri.push(char::from(b));
        } else {
            uri.push_str(&format!("%{b:02X}"));
        }
    }
    uri
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uris() {
        assert_eq!(
            file_uri("/home/a/Nibble Link/\u{e9}#?"),
            "file:///home/a/Nibble%20Link/%C3%A9%23%3F"
        );
    }
}
