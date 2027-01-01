// SPDX-License-Identifier: GPL-3.0-or-later
//! nibbled: the headless Nibble Link daemon with its D-Bus API
//! (`io.github.mrgryzon.Nibble.Daemon1`, docs/desktop/dbus-api.md).
//!
//! Exit codes: 0 clean stop (SIGTERM/SIGINT), 1 error, 2 usage, 3 the data directory is in
//! use, 4 another nibbled owns the bus name, 78 the identity-loss guard refused to start.
#![forbid(unsafe_code)]

use std::net::IpAddr;
use std::path::PathBuf;
use std::process::ExitCode;

use clap::Parser;
use nibble_daemon::daemon::{self, Options};
use nibble_daemon::settings::BackendChoice;

/// The Nibble Link daemon.
#[derive(Debug, Parser)]
#[command(name = "nibbled", version, about = "Nibble Link clipboard sync daemon")]
struct Args {
    /// State root (default: the XDG data directory, usually ~/.local/share/nibble).
    #[arg(long, value_name = "PATH")]
    data_dir: Option<PathBuf>,
    /// Clipboard backend for this run (default: the stored setting, `auto`).
    #[arg(long, value_enum)]
    backend: Option<BackendChoice>,
    /// Session bus address (default: DBUS_SESSION_BUS_ADDRESS).
    #[arg(long, value_name = "ADDRESS")]
    session_bus_address: Option<String>,
    /// Run without D-Bus: no API and no single-instance name (tests, measurements).
    #[arg(long)]
    no_dbus: bool,
    /// No tray icon for this run (the `Tray` setting is ignored).
    #[arg(long)]
    no_tray: bool,
    /// No desktop notifications.
    #[arg(long)]
    no_notify: bool,
    /// The stored identity is gone: create a new one (every peer must pair again).
    #[arg(long)]
    reset_identity: bool,
    /// Device name (persisted; default: the host name).
    #[arg(long)]
    name: Option<String>,
    /// Bind this local address instead of the wildcard (loopback tests).
    #[arg(long, value_name = "IP", hide = true)]
    bind: Option<IpAddr>,
    /// UDP and TCP port for this run (0: ephemeral).
    #[arg(long, hide = true)]
    port: Option<u16>,
    /// No mDNS discovery.
    #[arg(long, hide = true)]
    no_mdns: bool,
    /// Remember loopback addresses (several daemons on one host; development only).
    #[arg(long, hide = true)]
    loopback_dev: bool,
    /// Short dial timings (tests).
    #[arg(long, hide = true)]
    dev_fast_dial: bool,
    /// No interface filter and no network monitor (loopback tests).
    #[arg(long, hide = true)]
    no_iface_filter: bool,
}

fn init_logging() {
    use tracing_subscriber::layer::SubscriberExt;
    use tracing_subscriber::util::SubscriberInitExt;
    use tracing_subscriber::{EnvFilter, fmt};
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let journal = std::env::var_os("JOURNAL_STREAM")
        .is_some()
        .then(|| tracing_journald::layer().ok())
        .flatten();
    match journal {
        Some(j) => {
            let _ = tracing_subscriber::registry()
                .with(filter)
                .with(j)
                .try_init();
        }
        None => {
            use std::io::IsTerminal;
            let _ = tracing_subscriber::registry()
                .with(filter)
                .with(
                    fmt::layer()
                        .with_writer(std::io::stderr)
                        .with_ansi(std::io::stderr().is_terminal()),
                )
                .try_init();
        }
    }
}

fn main() -> ExitCode {
    let a = Args::parse();
    init_logging();
    let o = Options {
        data_dir: a.data_dir,
        backend: a.backend,
        no_dbus: a.no_dbus,
        session_bus_address: a.session_bus_address,
        no_notify: a.no_notify,
        enable_tray: !a.no_tray,
        reset_identity: a.reset_identity,
        name: a.name,
        bind: a.bind,
        port: a.port,
        no_mdns: a.no_mdns,
        loopback_dev: a.loopback_dev,
        dev_fast_dial: a.dev_fast_dial,
        no_iface_filter: a.no_iface_filter,
        ..Options::default()
    };
    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .thread_name("nibbled")
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            tracing::error!(error = %e, "cannot start the runtime");
            return ExitCode::from(daemon::EXIT_FAILURE);
        }
    };
    match rt.block_on(daemon::run(o)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(f) => {
            tracing::error!("{}", f.msg);
            ExitCode::from(f.code)
        }
    }
}
