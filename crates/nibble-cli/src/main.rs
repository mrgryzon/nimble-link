// SPDX-License-Identifier: GPL-3.0-or-later
//! `nibble`: a development peer over the nibble-core API. It runs a
//! standalone core with a fake clipboard (stdin/stdout); it does not control a running `nibbled`.
//!
//! Exit codes: 0 success (including a clean stop of `run` by Ctrl-C/SIGTERM), 1 error,
//! 2 usage error (clap), 3 the data directory is used by another instance, 4 pairing did not
//! complete (expired, cancelled, rejected, unreachable), 130 interrupted while pairing.
#![forbid(unsafe_code)]
// A command-line tool: stdout and stderr are its interface.
#![allow(clippy::print_stdout, clippy::print_stderr)]

mod cmds;
mod events;
mod render;

use std::net::IpAddr;
use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Args, Parser, Subcommand, ValueEnum};
use nibble_core::DeviceKind;
use nibble_crypto::IpPrefix;

/// Failure of a command: the message goes to stderr, `code` is the exit status.
#[derive(Debug)]
pub struct CliError {
    pub code: u8,
    pub msg: String,
}

pub const EXIT_FAILURE: u8 = 1;
pub const EXIT_IN_USE: u8 = 3;
pub const EXIT_PAIRING: u8 = 4;
pub const EXIT_INTERRUPTED: u8 = 130;

impl CliError {
    pub fn new(code: u8, msg: impl Into<String>) -> Self {
        Self {
            code,
            msg: msg.into(),
        }
    }
    pub fn fail(msg: impl Into<String>) -> Self {
        Self::new(EXIT_FAILURE, msg)
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum KindArg {
    /// A desktop or laptop computer.
    Pc,
    /// Announce `DeviceKind::PHONE` (tests standing in for a phone).
    Phone,
}

impl KindArg {
    pub fn kind(self) -> DeviceKind {
        match self {
            KindArg::Pc => DeviceKind::Desktop,
            KindArg::Phone => DeviceKind::Phone,
        }
    }
}

/// Options for every command (they may also follow the subcommand).
#[derive(Debug, Args)]
pub struct Global {
    /// State root (default: the XDG data directory, usually ~/.local/share/nibble).
    #[arg(long, global = true, value_name = "PATH")]
    pub data_dir: Option<PathBuf>,
    /// Device name (persisted; default: the host name).
    #[arg(long, global = true)]
    pub name: Option<String>,
    /// Device kind announced to peers (persisted).
    #[arg(long, global = true, value_enum)]
    pub kind: Option<KindArg>,
    /// UDP and TCP port for this run (default: the persisted per-install port; 0: ephemeral).
    #[arg(long, global = true)]
    pub port: Option<u16>,
    /// Bind this local address instead of the wildcard (e.g. 127.0.0.1 for loopback tests).
    #[arg(long, global = true, value_name = "IP")]
    pub bind: Option<IpAddr>,
    /// No mDNS: only pairing, cached and --manual addresses.
    #[arg(long, global = true)]
    pub no_mdns: bool,
    /// Treat a CIDR prefix as local network (VPN/overlay, ADR 0010 #8). Repeatable, persisted.
    #[arg(long, global = true, value_name = "CIDR", value_parser = clap::value_parser!(IpPrefix))]
    pub extra_local_prefix: Vec<IpPrefix>,
    /// Remember loopback addresses (peers on 127.0.0.1 find each other after a restart).
    /// For several peers on one host; never use it in production.
    #[arg(long, global = true)]
    pub loopback_dev: bool,
    /// Short dial grace and backoff, so loopback test peers connect quickly.
    #[arg(long, global = true, hide = true)]
    pub dev_fast_dial: bool,
    /// Log to stderr: -v info, -vv debug, -vvv trace (RUST_LOG overrides). Never content.
    #[arg(short, long, global = true, action = clap::ArgAction::Count)]
    pub verbose: u8,
}

#[derive(Debug, Parser)]
#[command(name = "nibble", version, about = "Nibble Link development peer")]
pub struct Cli {
    #[command(flatten)]
    pub global: Global,
    #[command(subcommand)]
    pub cmd: Cmd,
}

#[derive(Debug, Subcommand)]
pub enum Cmd {
    /// Show this device's ID, fingerprint, name, kind and port.
    Identity,
    /// Pair: `pair show` (show a link or code), `pair <link>` (use a link), `pair list` and
    /// `pair enter` (use an 8-digit code).
    Pair(PairArgs),
    /// List paired devices.
    Peers {
        /// JSON output.
        #[arg(long)]
        json: bool,
    },
    /// Remove a paired device (device ID, ID prefix or name prefix).
    Unpair {
        /// Which peer.
        peer: String,
        /// Seconds to wait for a live connection, so the peer is told (0: don't wait).
        #[arg(long, default_value_t = 3)]
        wait: u64,
    },
    /// Send files to a paired device and wait until they are there.
    SendFile {
        /// Which peer (device ID, ID prefix or name prefix).
        peer: String,
        /// The files (no folders), at most 128.
        #[arg(required = true, value_name = "PATH")]
        paths: Vec<PathBuf>,
        /// Seconds to wait for the connection.
        #[arg(long, default_value_t = 30)]
        wait: u64,
    },
    /// Show or change what happens with files that a paired device sends.
    Files {
        /// Which peer (device ID, ID prefix or name prefix).
        peer: String,
        /// Save them, ask each time, or do not accept any.
        #[arg(value_parser = ["save", "ask", "off"])]
        access: Option<String>,
    },
    /// Show or change how the clipboard goes to and comes from a paired device.
    Clip {
        /// Which peer (device ID, ID prefix or name prefix).
        peer: String,
        /// Send every copy, only what `run --by-hand` sends, or nothing.
        #[arg(long, value_parser = ["auto", "manual", "never"])]
        send: Option<String>,
        /// Take what arrives at once, only with `run --take`, or refuse it.
        #[arg(long, value_parser = ["auto", "ask", "never"])]
        receive: Option<String>,
    },
    /// Folders that paired devices may look through: only these, and only the devices that
    /// `share with` was turned on for.
    Share {
        #[command(subcommand)]
        action: ShareAction,
    },
    /// List the shared folders of a paired device, or what is in one of them.
    Browse {
        /// Which peer (device ID, ID prefix or name prefix).
        peer: String,
        /// The shared folder (name or number); without it they are listed.
        folder: Option<String>,
        /// The folders below it, one name each.
        names: Vec<String>,
        /// Seconds to wait for the connection.
        #[arg(long, default_value_t = 30)]
        wait: u64,
    },
    /// Copy files from a shared folder of a paired device.
    CopyFrom {
        /// Which peer (device ID, ID prefix or name prefix).
        peer: String,
        /// The shared folder (name or number).
        folder: String,
        /// The names of the files, at most 128.
        #[arg(required = true, value_name = "FILE")]
        files: Vec<String>,
        /// The folder below the shared one that has the files. Repeat it for each step down.
        #[arg(long = "in", value_name = "NAME")]
        below: Vec<String>,
        /// Save into this folder, which must exist (default: `Nibble Link` in the downloads folder).
        #[arg(long, value_name = "DIR")]
        save_files: Option<PathBuf>,
        /// Seconds to wait for the connection.
        #[arg(long, default_value_t = 30)]
        wait: u64,
    },
    /// Run the core until Ctrl-C/SIGTERM, optionally with a fake clipboard on stdin/stdout.
    Run(RunArgs),
    /// Start the core and print its diagnostics (no content).
    Diag {
        /// Seconds to wait for sessions to come up first.
        #[arg(long, default_value_t = 3)]
        wait: u64,
    },
}

#[derive(Debug, Subcommand)]
pub enum ShareAction {
    /// Share a folder.
    Add {
        /// The folder.
        path: PathBuf,
    },
    /// Stop sharing a folder. Nothing in it is changed.
    Remove {
        /// Its name, number or path in `share list`.
        folder: String,
    },
    /// List the folders this device shares.
    List,
    /// Show or change whether a paired device may look through the shared folders.
    With {
        /// Which peer (device ID, ID prefix or name prefix).
        peer: String,
        /// Turn it on or off.
        #[arg(value_parser = ["on", "off"])]
        access: Option<String>,
    },
}

#[derive(Debug, Args)]
#[command(args_conflicts_with_subcommands = true)]
pub struct PairArgs {
    #[command(subcommand)]
    pub action: Option<PairAction>,
    /// The nibble://pair link, or `-` to read it from stdin (keeps it out of shell history).
    pub link: Option<String>,
}

#[derive(Debug, Subcommand)]
pub enum PairAction {
    /// Open a pairing window: show a QR code and link, wait until paired or expired.
    Show {
        /// Show an 8-digit code instead, and announce this device's name on the local network
        /// while it is shown.
        #[arg(long)]
        code: bool,
        /// Print the link or code to stdout even if stdout is not a terminal (scripts, tests). Without
        /// it the link and QR code are printed only to a terminal: the link is a secret.
        #[arg(long)]
        print_link: bool,
        /// No QR code (terminal only).
        #[arg(long)]
        no_qr: bool,
    },
    /// List the devices on the local network that show an 8-digit code.
    List {
        /// Seconds to look for them.
        #[arg(long, default_value_t = 5)]
        wait: u64,
    },
    /// Pair with a device that shows an 8-digit code.
    Enter {
        /// Its name in `pair list`, or its address (ip:port).
        device: String,
        /// The code. Without it, or with `-`, it is read from stdin (keeps it out of shell
        /// history).
        code: Option<String>,
    },
}

#[derive(Debug, Args)]
pub struct RunArgs {
    /// Fake clipboard: each line on stdin is a local copy; each received item is printed to
    /// stdout as one line (line breaks in it appear as `\n`).
    #[arg(long)]
    pub stdin: bool,
    /// Like --stdin, but records are separated by NUL (stdin and stdout): multi-line text works.
    #[arg(long, conflicts_with = "stdin")]
    pub stdin_nul: bool,
    /// What this run sends counts as sent by the user, so it also goes to peers that
    /// `nibble clip` set to `manual`.
    #[arg(long)]
    pub by_hand: bool,
    /// Take the items of peers set to `ask` as they arrive. Without it they are only reported.
    #[arg(long)]
    pub take: bool,
    /// Send this image file (PNG, JPEG, WebP or GIF) as a local copy, once running.
    #[arg(long, value_name = "FILE")]
    pub send_image: Option<PathBuf>,
    /// Save received images into this folder, as `<item id>.<type>`. Without it none are taken.
    #[arg(long, value_name = "DIR")]
    pub save_images: Option<PathBuf>,
    /// Save received files into this folder, which must exist (default: `Nibble Link` in the downloads
    /// folder). If a peer is set to `ask` (`nibble files`), type `y` or `n` when a question comes;
    /// this does not work together with --stdin.
    #[arg(long, value_name = "DIR")]
    pub save_files: Option<PathBuf>,
    /// A manual address (ip:port or host:port). Repeatable.
    #[arg(long, value_name = "ADDR")]
    pub manual: Vec<String>,
    /// Bind the --manual addresses to this peer (device ID, ID prefix or name prefix).
    #[arg(long, value_name = "PEER", requires = "manual")]
    pub peer: Option<String>,
}

fn init_logging(verbose: u8) {
    use std::io::IsTerminal;
    let level = match verbose {
        0 => "warn",
        1 => "info",
        2 => "debug",
        _ => "trace",
    };
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(level));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .with_ansi(std::io::stderr().is_terminal())
        .try_init();
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    init_logging(cli.global.verbose);
    match cmds::dispatch(&cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            if !e.msg.is_empty() {
                eprintln!("nibble: {}", e.msg);
            }
            ExitCode::from(e.code)
        }
    }
}
