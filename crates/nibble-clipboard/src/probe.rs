// SPDX-License-Identifier: GPL-3.0-or-later
//! Real probes that fill a [`Probe`]. They only look; they never touch the clipboard.
//!
//! Every probe is bounded by a timeout and never blocks the caller's runtime: the blocking ones
//! (Wayland, X11) run on a detached thread that is abandoned if it does not answer in time.

use std::time::Duration;

use crate::detect::{Detection, Probe, WaylandProbe, detect};

/// Default per-probe timeout.
pub const DEFAULT_PROBE_TIMEOUT: Duration = Duration::from_secs(2);

/// Runs a blocking probe on a detached thread, giving up after `timeout`.
#[allow(dead_code)] // unused when no probe feature is enabled
async fn blocking_with_timeout<T: Send + 'static>(
    timeout: Duration,
    f: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("nibble-probe".into())
        .spawn(move || {
            let _ = tx.send(f());
        })
        .ok()?;
    tokio::time::timeout(timeout, rx).await.ok()?.ok()
}

/// Wayland: connect to `$WAYLAND_DISPLAY`, round-trip the registry, list global interface names.
pub async fn probe_wayland(timeout: Duration) -> WaylandProbe {
    #[cfg(feature = "wayland")]
    {
        if std::env::var_os("WAYLAND_DISPLAY").is_none_or(|v| v.is_empty()) {
            return WaylandProbe::NotConfigured;
        }
        match blocking_with_timeout(timeout, wayland_globals).await {
            Some(Some(g)) => WaylandProbe::Globals(g),
            _ => WaylandProbe::Unreachable,
        }
    }
    #[cfg(not(feature = "wayland"))]
    {
        let _ = timeout;
        WaylandProbe::NotConfigured
    }
}

#[cfg(feature = "wayland")]
fn wayland_globals() -> Option<Vec<String>> {
    use wayland_client::globals::{GlobalListContents, registry_queue_init};
    use wayland_client::protocol::wl_registry::WlRegistry;
    use wayland_client::{Connection, Dispatch, QueueHandle};

    struct S;
    impl Dispatch<WlRegistry, GlobalListContents> for S {
        fn event(
            _: &mut Self,
            _: &WlRegistry,
            _: <WlRegistry as wayland_client::Proxy>::Event,
            _: &GlobalListContents,
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
        }
    }

    let conn = Connection::connect_to_env().ok()?;
    let (globals, _queue) = registry_queue_init::<S>(&conn).ok()?;
    let names = globals
        .contents()
        .with_list(|l| l.iter().map(|g| g.interface.clone()).collect());
    Some(names)
    // `conn` drops here: the socket is closed.
}

/// X11: `DISPLAY` set, an X server answers, XFixes >= 1 is present.
pub async fn probe_x11(timeout: Duration) -> bool {
    #[cfg(feature = "x11")]
    {
        if std::env::var_os("DISPLAY").is_none_or(|v| v.is_empty()) {
            return false;
        }
        blocking_with_timeout(timeout, x11_xfixes)
            .await
            .unwrap_or(false)
    }
    #[cfg(not(feature = "x11"))]
    {
        let _ = timeout;
        false
    }
}

#[cfg(feature = "x11")]
fn x11_xfixes() -> bool {
    use x11rb::connection::Connection as _;
    use x11rb::protocol::xfixes::ConnectionExt as _;
    use x11rb::rust_connection::RustConnection;

    let Ok((conn, _screen)) = RustConnection::connect(None) else {
        return false;
    };
    let _ = conn.setup();
    conn.xfixes_query_version(5, 0)
        .ok()
        .and_then(|c| c.reply().ok())
        .is_some()
}

/// Portal: the session bus has `org.freedesktop.portal.Desktop` with `RemoteDesktop` version
/// >= 2 (clipboard integration) and the `Clipboard` interface (ADR 0004).
pub async fn probe_portal(timeout: Duration) -> bool {
    #[cfg(feature = "portal")]
    {
        tokio::time::timeout(timeout, portal_available())
            .await
            .unwrap_or(false)
    }
    #[cfg(not(feature = "portal"))]
    {
        let _ = timeout;
        false
    }
}

#[cfg(feature = "portal")]
async fn portal_available() -> bool {
    async fn version(conn: &zbus::Connection, iface: &'static str) -> Option<u32> {
        let p = zbus::Proxy::new(
            conn,
            "org.freedesktop.portal.Desktop",
            "/org/freedesktop/portal/desktop",
            iface,
        )
        .await
        .ok()?;
        p.get_property::<u32>("version").await.ok()
    }
    let Ok(conn) = zbus::Connection::session().await else {
        return false;
    };
    let rd = version(&conn, "org.freedesktop.portal.RemoteDesktop").await;
    let cb = version(&conn, "org.freedesktop.portal.Clipboard").await;
    rd.is_some_and(|v| v >= 2) && cb.is_some()
}

/// Runs all enabled probes concurrently and returns the facts.
pub async fn probe(timeout: Duration) -> Probe {
    let (wayland, portal, x11) = tokio::join!(
        probe_wayland(timeout),
        probe_portal(timeout),
        probe_x11(timeout)
    );
    Probe {
        wayland,
        portal,
        x11,
    }
}

/// [`probe`] with [`DEFAULT_PROBE_TIMEOUT`], then [`detect`].
pub async fn detect_backend() -> (Probe, Option<Detection>) {
    let p = probe(DEFAULT_PROBE_TIMEOUT).await;
    let d = detect(&p);
    (p, d)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn hung_probe_times_out() {
        let r = blocking_with_timeout(Duration::from_millis(50), || {
            std::thread::sleep(Duration::from_millis(500));
            1
        })
        .await;
        assert_eq!(r, None);
    }

    #[tokio::test]
    async fn quick_probe_returns() {
        assert_eq!(
            blocking_with_timeout(Duration::from_secs(1), || 7).await,
            Some(7)
        );
    }
}
