// SPDX-License-Identifier: GPL-3.0-or-later
//! The commands: thin layers over `nibble-core`. No protocol logic lives here.

use std::io::{BufRead, IsTerminal, Read, Write};
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use nibble_core::pairing::{InitiatorEvent, PairedInfo, ResponderEvent, WindowEnd};
use nibble_core::{
    BindAddr, ClipSource, Content, Core, CoreConfig, CoreError, CoreStatus,
    DEFAULT_MAX_IMAGE_BYTES, DeviceId, DiscoveryMode, FileAccess, FileEvent, FilePhase,
    FileSecretStore, FileSource, FileStorage, FileTransfer, FolderSharing, ImageFormat, Listing,
    ListingEntry, LocalClip, LocalFile, LocalFiles, NoHooks, PairingDevice, PairingHandle,
    PairingUpdate, PeerGrantsChange, PeerInfo, PeerState, PlatformHooks, RecvMode, SendMode,
    SubmitResult, TransferId, WaitingClip,
};
use nibble_transport::TransportConfig;
use nibble_transport::dial::DialTiming;
use zeroize::Zeroizing;

use crate::events::{Ev, Hub, files_ended, note, spawn_signals};
use crate::render::{age, clean, clean_file_name, kind_name, one_line, qr_lines, table};
use crate::{
    Cli, CliError, Cmd, EXIT_IN_USE, EXIT_INTERRUPTED, EXIT_PAIRING, Global, PairAction, RunArgs,
    ShareAction,
};

type Res<T> = Result<T, CliError>;

const START_TIMEOUT: Duration = Duration::from_secs(10);
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(3);

pub fn dispatch(cli: &Cli) -> Res<()> {
    let g = &cli.global;
    match &cli.cmd {
        Cmd::Identity => identity(g),
        Cmd::Pair(p) => match (&p.action, &p.link) {
            (
                Some(PairAction::Show {
                    code,
                    print_link,
                    no_qr,
                }),
                _,
            ) => pair_show(g, *code, *print_link, *no_qr),
            (Some(PairAction::List { wait }), _) => pair_list(g, *wait),
            (Some(PairAction::Enter { device, code }), _) => {
                pair_enter(g, device, code.as_deref().unwrap_or("-"))
            }
            (None, Some(link)) => pair_link(g, link),
            (None, None) => Err(CliError::new(
                2,
                "pair: give a link (or `-` for stdin) or use `pair show`, `pair list` or `pair enter`",
            )),
        },
        Cmd::Peers { json } => peers(g, *json),
        Cmd::Unpair { peer, wait } => unpair(g, peer, *wait),
        Cmd::SendFile { peer, paths, wait } => send_file(g, peer, paths, *wait),
        Cmd::Files { peer, access } => files(g, peer, access.as_deref()),
        Cmd::Clip {
            peer,
            send,
            receive,
        } => clip(g, peer, send.as_deref(), receive.as_deref()),
        Cmd::Share { action } => share(g, action),
        Cmd::Browse {
            peer,
            folder,
            names,
            wait,
        } => browse(g, peer, folder.as_deref(), names, *wait),
        Cmd::CopyFrom {
            peer,
            folder,
            files,
            below,
            save_files,
            wait,
        } => copy_from(g, peer, folder, below, files, save_files.as_deref(), *wait),
        Cmd::Run(r) => run(g, r),
        Cmd::Diag { wait } => diag(g, *wait),
    }
}

// ----- setup -----

fn core_error(e: CoreError) -> CliError {
    match e {
        CoreError::DataDirInUse => CliError::new(
            EXIT_IN_USE,
            "the data directory is in use by another nibble process (a running `nibble run`?)",
        ),
        e => CliError::fail(e.to_string()),
    }
}

fn config(g: &Global) -> CoreConfig {
    let dial = if g.dev_fast_dial {
        DialTiming {
            hi_grace_ms: 300,
            hi_jitter_ms: 100,
            stagger_ms: 50,
            backoff_initial_ms: 100,
            backoff_max_ms: 1_000,
            ..DialTiming::default()
        }
    } else {
        DialTiming::default()
    };
    CoreConfig {
        data_dir: g.data_dir.clone(),
        name: g.name.clone(),
        kind: g.kind.map(|k| k.kind()),
        bind: g.bind.map_or(BindAddr::Wildcard, BindAddr::Specific),
        port: g.port,
        discovery: if g.no_mdns {
            DiscoveryMode::None
        } else {
            DiscoveryMode::default()
        },
        loopback_dev: g.loopback_dev,
        transport: TransportConfig {
            dial,
            ..TransportConfig::default()
        },
        ..CoreConfig::default()
    }
}

/// Received files go to this folder instead of the default one.
struct SaveFiles(LocalFiles);

impl PlatformHooks for SaveFiles {
    fn file_storage(&self) -> Option<Arc<dyn FileStorage>> {
        Some(Arc::new(self.0.clone()))
    }
    fn folder_sharing(&self, own: &Path) -> Option<Arc<dyn FolderSharing>> {
        NoHooks.folder_sharing(own)
    }
}

fn save_hooks(dir: Option<&Path>) -> Res<Arc<dyn PlatformHooks>> {
    let Some(dir) = dir else {
        return Ok(Arc::new(NoHooks));
    };
    let dir = dir
        .canonicalize()
        .map_err(|e| CliError::fail(format!("--save-files {}: {e}", dir.display())))?;
    Ok(Arc::new(SaveFiles(LocalFiles::in_folder(dir))))
}

/// Open the core (not started) and its event hub.
fn open(g: &Global) -> Res<(Core, Hub)> {
    open_with(g, Arc::new(NoHooks))
}

fn open_with(g: &Global, hooks: Arc<dyn PlatformHooks>) -> Res<(Core, Hub)> {
    let cfg = config(g);
    let dir = cfg
        .resolved_data_dir()
        .ok_or_else(|| CliError::fail("no home directory: pass --data-dir"))?;
    let secrets = Arc::new(FileSecretStore::in_data_dir(&dir).map_err(|e| core_error(e.into()))?);
    let hub = Hub::new();
    let core = Core::new(cfg, secrets, hub.listener(), hooks).map_err(core_error)?;
    if !g.extra_local_prefix.is_empty() {
        let mut s = core.settings();
        for p in &g.extra_local_prefix {
            if !s.extra_local_prefixes.contains(p) {
                s.extra_local_prefixes.push(*p);
            }
        }
        core.set_settings(s).map_err(core_error)?;
    }
    Ok((core, hub))
}

/// Start the core and wait until it listens.
fn start(core: &Core, hub: &Hub, verbose: bool) -> Res<std::net::SocketAddr> {
    core.start();
    let deadline = Instant::now() + START_TIMEOUT;
    loop {
        match hub.next_until(deadline) {
            Some(Ev::Status(CoreStatus::Started { local_addr, .. })) => {
                eprintln!("listening on {local_addr}");
                return Ok(local_addr);
            }
            Some(Ev::Status(CoreStatus::StartFailed { error })) => {
                return Err(CliError::fail(format!("could not start: {error}")));
            }
            Some(ev) => note(&ev, verbose),
            None => return Err(CliError::fail("timed out starting the core")),
        }
    }
}

fn finish(core: Core) {
    core.shutdown(SHUTDOWN_TIMEOUT);
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn state_name(s: PeerState) -> &'static str {
    match s {
        PeerState::Connected => "connected",
        PeerState::Unconfirmed => "unconfirmed",
        PeerState::Offline => "offline",
    }
}

/// Find a peer by exact device ID, device-ID prefix or name prefix (case-insensitive).
/// Ambiguous or unknown input is an error.
pub fn resolve_peer(peers: &[PeerInfo], q: &str) -> Res<DeviceId> {
    if let Ok(id) = q.parse::<DeviceId>()
        && peers.iter().any(|p| p.id == id)
    {
        return Ok(id);
    }
    let ql = q.to_lowercase();
    if ql.is_empty() {
        return Err(CliError::fail("empty peer"));
    }
    let hits: Vec<&PeerInfo> = peers
        .iter()
        .filter(|p| {
            p.id.to_string().to_lowercase().starts_with(&ql)
                || clean(&p.name).to_lowercase().starts_with(&ql)
        })
        .collect();
    match hits.as_slice() {
        [] => Err(CliError::fail("no such peer (see `nibble peers`)")),
        [p] => Ok(p.id),
        many => {
            let list: Vec<String> = many
                .iter()
                .map(|p| format!("{} ({})", clean(&p.name), p.id))
                .collect();
            Err(CliError::fail(format!(
                "ambiguous peer, matches: {}",
                list.join(", ")
            )))
        }
    }
}

// ----- identity, peers -----

fn identity(g: &Global) -> Res<()> {
    let (core, _hub) = open(g)?;
    let id = core.identity();
    let dir = config(g).resolved_data_dir();
    let port = dir
        .and_then(|d| std::fs::read(d.join("state.json")).ok())
        .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
        .and_then(|v| v.get("port").and_then(serde_json::Value::as_u64));
    println!("device id:    {}", id.device_id);
    println!("fingerprint:  {}", id.fingerprint);
    println!("short:        {}", id.fingerprint_short);
    println!("name:         {}", clean(&id.name));
    println!("kind:         {}", kind_name(id.kind));
    match port {
        Some(p) => println!("port:         {p}"),
        None => println!("port:         (not chosen yet)"),
    }
    Ok(())
}

fn peers(g: &Global, json: bool) -> Res<()> {
    let (core, _hub) = open(g)?;
    let list = core.peers();
    if json {
        let v: Vec<serde_json::Value> = list
            .iter()
            .map(|p| {
                serde_json::json!({
                    "id": p.id.to_string(),
                    "name": clean(&p.name),
                    "kind": kind_name(p.kind),
                    "fingerprint": p.fingerprint,
                    "fingerprint_short": p.fingerprint_short,
                    "state": state_name(p.state),
                    "files": p.files.as_str(),
                    "browse": p.browse,
                    "last_seen_unix": p.last_seen_unix,
                    "paired_at_unix": p.paired_at_unix,
                })
            })
            .collect();
        println!("{}", serde_json::Value::Array(v));
    } else if list.is_empty() {
        eprintln!("no paired devices");
    } else {
        let now = now_unix();
        let rows: Vec<Vec<String>> = list
            .iter()
            .map(|p| {
                vec![
                    clean(&p.name),
                    kind_name(p.kind).to_owned(),
                    p.fingerprint_short.clone(),
                    p.id.to_string(),
                    state_name(p.state).to_owned(),
                    p.last_seen_unix
                        .map_or_else(|| "never".to_owned(), |t| age(now, t)),
                ]
            })
            .collect();
        print!(
            "{}",
            table(
                &[
                    "NAME",
                    "KIND",
                    "FINGERPRINT",
                    "DEVICE ID",
                    "STATE",
                    "LAST SEEN"
                ],
                &rows
            )
        );
    }
    Ok(())
}

// ----- pairing -----

fn print_paired(info: &PairedInfo) {
    println!(
        "paired with {} ({})",
        clean(&info.peer.name),
        info.peer.pk.device_id()
    );
    println!("  this device's key:  {}", info.own_fingerprint.short());
    println!("  the other's key:    {}", info.peer_fingerprint.short());
}

/// The link and QR code go to stdout only on a terminal or with `--print-link`; the link is a
/// secret (02 §2.1). Hints go to stderr. Never logged.
fn show_link(uri: &str, print_link: bool, no_qr: bool) {
    let tty = std::io::stdout().is_terminal();
    if tty && !no_qr {
        match qr_lines(uri) {
            Some(lines) => {
                let mut out = std::io::stdout().lock();
                for l in lines {
                    let _ = writeln!(out, "{l}");
                }
            }
            None => eprintln!("(the link is too long for a QR code)"),
        }
    }
    if tty || print_link {
        println!("{uri}");
    } else {
        eprintln!("the pairing link is not printed: stdout is not a terminal (use --print-link)");
    }
}

/// The code, where [`show_link`] would print a link; the addresses are no secret.
fn show_code(code: &str, addrs: &[SocketAddr], print: bool) {
    if std::io::stdout().is_terminal() || print {
        println!("{code}");
    } else {
        eprintln!("the code is not printed: stdout is not a terminal (use --print-link)");
    }
    for a in addrs {
        eprintln!("  this device's address: {a}");
    }
}

fn pair_show(g: &Global, code: bool, print_link: bool, no_qr: bool) -> Res<()> {
    let (core, hub) = open(g)?;
    spawn_signals(hub.sender());
    start(&core, &hub, g.verbose > 0)?;
    let me = core.identity();
    if code {
        core.open_pairing_code()
    } else {
        core.open_pairing_window()
    }
    .map_err(|e| CliError::fail(e.to_string()))?;
    let mut deadline = Instant::now() + START_TIMEOUT;
    let result = loop {
        let Some(ev) = hub.next_until(deadline) else {
            core.cancel_pairing();
            break Err(CliError::new(
                EXIT_PAIRING,
                "no answer from the pairing window",
            ));
        };
        match ev {
            Ev::Pairing(PairingUpdate::WindowOpened { uri, expires_in }) => {
                eprintln!(
                    "this device: {} ({}), key {}",
                    clean(&me.name),
                    me.device_id,
                    me.fingerprint_short
                );
                eprintln!(
                    "pairing window open for {} s: use the link on the other device \
                     (`nibble pair -`), or scan the QR code",
                    expires_in.as_secs()
                );
                show_link(uri.expose(), print_link, no_qr);
                deadline = Instant::now() + expires_in + Duration::from_secs(15);
            }
            Ev::Pairing(PairingUpdate::Code {
                code,
                addrs,
                expires_in,
                renewed,
            }) => {
                if renewed {
                    eprintln!("someone entered a wrong code; the code is now:");
                } else {
                    eprintln!(
                        "this device: {} ({}), key {}",
                        clean(&me.name),
                        me.device_id,
                        me.fingerprint_short
                    );
                    eprintln!(
                        "enter this code on the other device (`nibble pair enter`) within {} s:",
                        expires_in.as_secs()
                    );
                }
                show_code(&code.to_display(), &addrs, print_link);
                deadline = Instant::now() + expires_in + Duration::from_secs(15);
            }
            Ev::Pairing(PairingUpdate::WindowFailed { error, .. }) => {
                break Err(CliError::new(
                    EXIT_PAIRING,
                    format!("could not open a pairing window: {error}"),
                ));
            }
            Ev::Pairing(PairingUpdate::Responder(ResponderEvent::Paired { info, .. })) => {
                print_paired(&info);
                break Ok(());
            }
            Ev::Pairing(PairingUpdate::Responder(ResponderEvent::WindowClosed {
                reason, ..
            })) => match reason {
                WindowEnd::Paired => {}
                WindowEnd::Expired => {
                    break Err(CliError::new(EXIT_PAIRING, "the pairing window expired"));
                }
                WindowEnd::Cancelled | WindowEnd::Replaced => {
                    break Err(CliError::new(EXIT_PAIRING, "the pairing window was closed"));
                }
                WindowEnd::Incomplete => {
                    break Err(CliError::new(
                        EXIT_PAIRING,
                        "pairing started but did not complete; the link or code was used up, open a new window",
                    ));
                }
                WindowEnd::Failures => {
                    break Err(CliError::new(
                        EXIT_PAIRING,
                        "too many wrong codes; wait before you show a new one, or use a link",
                    ));
                }
            },
            Ev::Pairing(PairingUpdate::Responder(other)) => {
                // Debug of these events carries no secrets (names only in `Paired`).
                if g.verbose > 0 {
                    eprintln!("pairing: {other:?}");
                }
            }
            Ev::Pairing(
                PairingUpdate::Initiator { .. }
                | PairingUpdate::DeviceFound(_)
                | PairingUpdate::DeviceLost { .. },
            ) => {}
            Ev::Signal => {
                core.cancel_pairing();
                eprintln!("cancelled");
                finish(core);
                return Err(CliError::new(EXIT_INTERRUPTED, ""));
            }
            other => note(&other, g.verbose > 0),
        }
    };
    if result.is_ok() {
        // Let the initiator see our `PAIRED` close before the core says goodbye.
        std::thread::sleep(Duration::from_millis(300));
    }
    finish(core);
    result
}

fn read_link(arg: &str) -> Res<String> {
    let raw = if arg == "-" {
        let mut s = String::new();
        std::io::stdin()
            .take(4096)
            .read_to_string(&mut s)
            .map_err(|e| CliError::fail(format!("reading stdin: {e}")))?;
        s
    } else {
        arg.to_owned()
    };
    Ok(raw.trim().to_owned())
}

fn pair_link(g: &Global, arg: &str) -> Res<()> {
    let link = read_link(arg)?;
    let (core, hub) = open(g)?;
    spawn_signals(hub.sender());
    start(&core, &hub, g.verbose > 0)?;
    // The error text of the core never contains the link.
    let handle = core
        .pair_from_uri(&link)
        .map_err(|e| CliError::fail(e.to_string()))?;
    drop(link);
    pair_run(g, core, &hub, handle)
}

/// Collect the devices that show a code for `wait`.
fn find_devices(core: &Core, hub: &Hub, wait: Duration, verbose: bool) -> Res<Vec<PairingDevice>> {
    core.set_pairing_browsing(true).map_err(core_error)?;
    let mut found: Vec<PairingDevice> = Vec::new();
    let deadline = Instant::now() + wait;
    while let Some(ev) = hub.next_until(deadline) {
        match ev {
            Ev::Pairing(PairingUpdate::DeviceFound(d)) => {
                found.retain(|f| f.instance != d.instance);
                found.push(d);
            }
            Ev::Pairing(PairingUpdate::DeviceLost { instance }) => {
                found.retain(|f| f.instance != instance);
            }
            Ev::Signal => return Err(CliError::new(EXIT_INTERRUPTED, "")),
            other => note(&other, verbose),
        }
    }
    core.set_pairing_browsing(false).map_err(core_error)?;
    Ok(found)
}

fn device_table(found: &[PairingDevice]) -> String {
    let rows: Vec<Vec<String>> = found
        .iter()
        .map(|d| {
            let addrs: Vec<String> = d.addrs.iter().map(ToString::to_string).collect();
            vec![clean(&d.name), clean(&d.kind), addrs.join(" ")]
        })
        .collect();
    table(&["NAME", "KIND", "ADDRESSES"], &rows)
}

fn pair_list(g: &Global, wait: u64) -> Res<()> {
    let (core, hub) = open(g)?;
    spawn_signals(hub.sender());
    start(&core, &hub, g.verbose > 0)?;
    let found = find_devices(&core, &hub, Duration::from_secs(wait), g.verbose > 0);
    finish(core);
    let found = found?;
    if found.is_empty() {
        eprintln!("no device shows a code");
    } else {
        print!("{}", device_table(&found));
    }
    Ok(())
}

fn pair_enter(g: &Global, device: &str, code: &str) -> Res<()> {
    let (core, hub) = open(g)?;
    spawn_signals(hub.sender());
    start(&core, &hub, g.verbose > 0)?;
    let addrs = match device.parse::<SocketAddr>() {
        Ok(a) => vec![a],
        Err(_) => {
            let mut found = find_devices(&core, &hub, Duration::from_secs(5), g.verbose > 0)?;
            found.retain(|d| clean(&d.name) == device);
            match &found[..] {
                [d] => d.addrs.clone(),
                [] => {
                    return Err(CliError::new(
                        EXIT_PAIRING,
                        "no device with that name shows a code (see `nibble pair list`, or give \
                         its address as ip:port)",
                    ));
                }
                many => {
                    return Err(CliError::new(
                        EXIT_PAIRING,
                        format!(
                            "several devices use that name; give the address:\n{}",
                            device_table(many)
                        ),
                    ));
                }
            }
        }
    };
    if code == "-" && std::io::stdin().is_terminal() {
        eprint!("code shown on the other device: ");
    }
    let code = read_code(code)?;
    let handle = core.pair_from_code(&code, addrs).map_err(core_error)?;
    drop(code);
    pair_run(g, core, &hub, handle)
}

/// The code from the command line, or one line from stdin.
fn read_code(arg: &str) -> Res<Zeroizing<String>> {
    let mut s = Zeroizing::new(String::with_capacity(64));
    if arg == "-" {
        std::io::stdin()
            .lock()
            .take(64)
            .read_line(&mut s)
            .map_err(|e| CliError::fail(format!("reading stdin: {e}")))?;
    } else {
        s.push_str(arg);
    }
    Ok(s)
}

/// Follow an attempt to its end.
fn pair_run(g: &Global, core: Core, hub: &Hub, handle: PairingHandle) -> Res<()> {
    let me = core.identity();
    let deadline = Instant::now() + Duration::from_secs(90);
    let result = loop {
        let Some(ev) = hub.next_until(deadline) else {
            core.cancel_pairing();
            break Err(CliError::new(EXIT_PAIRING, "timed out"));
        };
        match ev {
            Ev::Pairing(PairingUpdate::Initiator { handle: h, event }) if h == handle => {
                match event {
                    InitiatorEvent::Connected { peer } => eprintln!("connected to {peer}"),
                    InitiatorEvent::Authenticated { peer } => {
                        eprintln!("{peer} proved it knows the link or code");
                    }
                    InitiatorEvent::Finished(Ok(info)) => {
                        eprintln!("this device: key {}", me.fingerprint_short);
                        print_paired(&info);
                        if !info.peer_confirmed {
                            println!(
                                "paired on this side - check that the other device says paired"
                            );
                        }
                        break Ok(());
                    }
                    InitiatorEvent::Finished(Err(e)) => {
                        break Err(CliError::new(EXIT_PAIRING, e.to_string()));
                    }
                }
            }
            Ev::Signal => {
                core.cancel_pairing();
                eprintln!("cancelled");
                finish(core);
                return Err(CliError::new(EXIT_INTERRUPTED, ""));
            }
            other => note(&other, g.verbose > 0),
        }
    };
    finish(core);
    result
}

// ----- unpair -----

fn unpair(g: &Global, q: &str, wait: u64) -> Res<()> {
    let (core, hub) = open(g)?;
    let id = resolve_peer(&core.peers(), q)?;
    let verbose = g.verbose > 0;
    if start(&core, &hub, verbose).is_ok() && wait > 0 {
        // A live session lets the peer be told right away (02 §2.5).
        let deadline = Instant::now() + Duration::from_secs(wait);
        while !core
            .peer(&id)
            .is_some_and(|p| p.state == PeerState::Connected)
        {
            match hub.next_until(deadline.min(Instant::now() + Duration::from_millis(200))) {
                Some(ev) => note(&ev, verbose),
                None if Instant::now() >= deadline => {
                    eprintln!(
                        "not connected: the peer is not told, it fails at its next handshake"
                    );
                    break;
                }
                None => {}
            }
        }
    }
    core.unpair(&id).map_err(core_error)?;
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut removed = false;
    while let Some(ev) = hub.next_until(deadline) {
        if matches!(&ev, Ev::Removed(p, _) if *p == id) {
            removed = true;
            break;
        }
        note(&ev, verbose);
    }
    if removed {
        println!("unpaired {id}");
        std::thread::sleep(Duration::from_millis(300));
    }
    finish(core);
    if removed {
        Ok(())
    } else {
        Err(CliError::fail("the peer was not removed in time"))
    }
}

// ----- files -----

fn files(g: &Global, q: &str, access: Option<&str>) -> Res<()> {
    let (core, hub) = open(g)?;
    let id = resolve_peer(&core.peers(), q)?;
    if let Some(access) = access.and_then(FileAccess::parse) {
        let change = PeerGrantsChange {
            files: Some(access),
            ..PeerGrantsChange::default()
        };
        core.change_peer_grants(&id, change).map_err(core_error)?;
        let deadline = Instant::now() + Duration::from_secs(5);
        while core.peer(&id).is_some_and(|p| p.files != access) {
            if hub.next_until(deadline).is_none() {
                return Err(CliError::fail("the setting was not changed in time"));
            }
        }
    }
    let now = core.peer(&id).map_or("", |p| p.files.as_str());
    finish(core);
    println!("{now}");
    Ok(())
}

fn clip(g: &Global, q: &str, send: Option<&str>, recv: Option<&str>) -> Res<()> {
    let (core, hub) = open(g)?;
    let id = resolve_peer(&core.peers(), q)?;
    let change = PeerGrantsChange {
        send: send.and_then(SendMode::parse),
        recv: recv.and_then(RecvMode::parse),
        ..PeerGrantsChange::default()
    };
    if change != PeerGrantsChange::default() {
        core.change_peer_grants(&id, change).map_err(core_error)?;
        let deadline = Instant::now() + Duration::from_secs(5);
        while core.peer(&id).is_some_and(|p| {
            change.send.is_some_and(|m| m != p.grants.send)
                || change.recv.is_some_and(|m| m != p.grants.recv)
        }) {
            if hub.next_until(deadline).is_none() {
                return Err(CliError::fail("the setting was not changed in time"));
            }
        }
    }
    let now = core.peer(&id).map(|p| p.grants).unwrap_or_default();
    finish(core);
    println!("send: {}", now.send.as_str());
    println!("receive: {}", now.recv.as_str());
    Ok(())
}

fn send_file(g: &Global, q: &str, paths: &[std::path::PathBuf], wait: u64) -> Res<()> {
    let (core, hub) = open(g)?;
    let verbose = g.verbose > 0;
    let id = resolve_peer(&core.peers(), q)?;
    if let Err(e) = connect(&core, &hub, id, wait, verbose) {
        finish(core);
        return Err(e);
    }
    let files = paths
        .iter()
        .map(|p| Arc::new(LocalFile::new(p)) as Arc<dyn FileSource>)
        .collect();
    let transfer = core.send_files(&id, files).map_err(core_error)?;
    let result = follow(&core, &hub, transfer, verbose);
    // Let the last message out before the core says goodbye.
    std::thread::sleep(Duration::from_millis(300));
    finish(core);
    result
}

/// Start, and wait for the connection to a peer.
fn connect(core: &Core, hub: &Hub, id: DeviceId, wait: u64, verbose: bool) -> Res<()> {
    spawn_signals(hub.sender());
    start(core, hub, verbose)?;
    let deadline = Instant::now() + Duration::from_secs(wait);
    while !core
        .peer(&id)
        .is_some_and(|p| p.state == PeerState::Connected)
    {
        match hub.next_until(deadline) {
            Some(Ev::Signal) => return Err(CliError::new(EXIT_INTERRUPTED, "")),
            Some(ev) => note(&ev, verbose),
            None => return Err(CliError::fail("the peer is not reachable")),
        }
    }
    Ok(())
}

/// Follow a transfer to its end.
fn follow(core: &Core, hub: &Hub, id: TransferId, verbose: bool) -> Res<()> {
    let tty = std::io::stderr().is_terminal();
    let mut interrupted = false;
    while let Some(ev) = hub.next_blocking() {
        match ev {
            Ev::Files(FileEvent::Progress(t)) if t.id == id => {
                if tty {
                    eprint!("\r\x1b[K{}", progress(&t));
                }
            }
            Ev::Files(FileEvent::Ended(t)) if t.id == id => {
                if tty {
                    eprint!("\r\x1b[K");
                }
                files_ended(&t);
                return match &t.phase {
                    _ if interrupted => Err(CliError::new(EXIT_INTERRUPTED, "")),
                    FilePhase::Ended { failed, .. } if !failed.is_empty() => {
                        let what = if t.incoming { "copied" } else { "sent" };
                        Err(CliError::fail(format!(
                            "{} file(s) not {what}",
                            failed.len()
                        )))
                    }
                    _ => Ok(()),
                };
            }
            Ev::Signal => {
                interrupted = true;
                core.cancel_files(id);
            }
            ev => note(&ev, verbose),
        }
    }
    Err(CliError::fail("the core stopped"))
}

fn progress(t: &FileTransfer) -> String {
    let percent = |n: u64, of: u64| (u128::from(n) * 100).checked_div(u128::from(of));
    format!(
        "{} of {} file(s), {} of {} KiB ({} %){}",
        t.done_files,
        t.names.len(),
        t.done_bytes / 1024,
        t.total_bytes / 1024,
        percent(t.done_bytes, t.total_bytes).unwrap_or(100),
        match t.phase {
            FilePhase::Running | FilePhase::Ended { .. } => "",
            FilePhase::Asking | FilePhase::Waiting => ", waiting for the other device",
        }
    )
}

// ----- shared folders -----

fn share(g: &Global, action: &ShareAction) -> Res<()> {
    let (core, hub) = open(g)?;
    let shared = core.shared_folders();
    match action {
        ShareAction::Add { path } => {
            let path = std::path::absolute(path)
                .ok()
                .and_then(|p| p.into_os_string().into_string().ok())
                .ok_or_else(|| CliError::fail("the path is not valid"))?;
            let f = core
                .share_folder(&path)
                .map_err(|e| CliError::fail(e.to_string()))?;
            println!("shared as {}: {}", f.name, f.location);
            if !core.peers().iter().any(|p| p.browse) {
                eprintln!("no device may look yet: turn it on with `nibble share with <peer> on`");
            }
        }
        ShareAction::Remove { folder } => {
            let hit = shared.iter().find(|f| {
                f.name == *folder || f.id.to_string() == *folder || f.location == *folder
            });
            let hit =
                hit.ok_or_else(|| CliError::fail("no such folder (see `nibble share list`)"))?;
            core.unshare_folder(hit.id);
        }
        ShareAction::List => {
            let row = |f: &nibble_core::SharedFolder| {
                let mut place = f.location.clone();
                if !core.folder_available(f.id) {
                    place.push_str(" (not available)");
                }
                vec![f.id.to_string(), f.name.clone(), place]
            };
            let rows: Vec<Vec<String>> = shared.iter().map(row).collect();
            if rows.is_empty() {
                eprintln!("no shared folders");
            } else {
                print!("{}", table(&["NUMBER", "NAME", "FOLDER"], &rows));
            }
        }
        ShareAction::With { peer, access } => {
            let id = resolve_peer(&core.peers(), peer)?;
            if let Some(on) = access.as_deref().map(|a| a == "on") {
                let change = PeerGrantsChange {
                    browse: Some(on),
                    ..PeerGrantsChange::default()
                };
                core.change_peer_grants(&id, change).map_err(core_error)?;
                let deadline = Instant::now() + Duration::from_secs(5);
                while core.peer(&id).is_some_and(|p| p.browse != on) {
                    if hub.next_until(deadline).is_none() {
                        return Err(CliError::fail("the setting was not changed in time"));
                    }
                }
            }
            let on = core.peer(&id).is_some_and(|p| p.browse);
            println!("{}", if on { "on" } else { "off" });
        }
    }
    // The change is written down before the core ends.
    if !core.flush(Duration::from_secs(5)) {
        return Err(CliError::fail("the change was not stored in time"));
    }
    finish(core);
    Ok(())
}

/// One look into the folders of a connected peer.
fn look(core: &Core, hub: &Hub, id: DeviceId, folder: u32, path: &[String]) -> Res<Listing> {
    let asked = core
        .browse(&id, folder, path.to_vec())
        .map_err(core_error)?;
    while let Some(ev) = hub.next_blocking() {
        match ev {
            Ev::Browsed(got, r) if got == asked => {
                return r.map_err(|e| CliError::fail(e.to_string()));
            }
            Ev::Signal => return Err(CliError::new(EXIT_INTERRUPTED, "")),
            ev => note(&ev, false),
        }
    }
    Err(CliError::fail("the core stopped"))
}

/// The shared folder that the user means, by name or number.
fn find_folder(list: &Listing, q: &str) -> Res<u32> {
    let named = list.entries.iter().find(|e| e.name == q);
    named
        .or_else(|| list.entries.iter().find(|e| e.id.to_string() == q))
        .map(|e| e.id)
        .ok_or_else(|| CliError::fail("the peer does not share such a folder"))
}

fn browse(g: &Global, q: &str, folder: Option<&str>, names: &[String], wait: u64) -> Res<()> {
    let (core, hub) = open(g)?;
    let id = resolve_peer(&core.peers(), q)?;
    let list = connect(&core, &hub, id, wait, g.verbose > 0).and_then(|()| {
        let top = look(&core, &hub, id, 0, &[])?;
        match folder {
            None => Ok(top),
            Some(f) => look(&core, &hub, id, find_folder(&top, f)?, names),
        }
    });
    finish(core);
    let list = list?;
    let now = now_unix();
    let row = |e: &ListingEntry| {
        let changed = u64::try_from(e.modified_ms / 1000).unwrap_or(0);
        vec![
            match (e.folder, folder) {
                (true, None) => e.id.to_string(),
                (true, Some(_)) => "folder".to_owned(),
                (false, _) => e.size.to_string(),
            },
            if changed == 0 {
                "-".to_owned()
            } else {
                age(now, changed)
            },
            clean_file_name(&e.name),
        ]
    };
    let rows: Vec<Vec<String>> = list.entries.iter().map(row).collect();
    let first = if folder.is_none() { "NUMBER" } else { "BYTES" };
    print!("{}", table(&[first, "CHANGED", "NAME"], &rows));
    if list.more {
        eprintln!("there is more than this");
    }
    if list.left_out > 0 {
        eprintln!("{} not shown because of their names", list.left_out);
    }
    Ok(())
}

fn copy_from(
    g: &Global,
    q: &str,
    folder: &str,
    below: &[String],
    files: &[String],
    save: Option<&Path>,
    wait: u64,
) -> Res<()> {
    let (core, hub) = open_with(g, save_hooks(save)?)?;
    let verbose = g.verbose > 0;
    let id = resolve_peer(&core.peers(), q)?;
    let copied = connect(&core, &hub, id, wait, verbose).and_then(|()| {
        let top = look(&core, &hub, id, 0, &[])?;
        let folder = find_folder(&top, folder)?;
        let list = look(&core, &hub, id, folder, below)?;
        let size = |name: &String| {
            let hit = list.entries.iter().find(|e| !e.folder && e.name == *name);
            hit.map(|e| (name.clone(), e.size))
                .ok_or_else(|| CliError::fail(format!("no such file there: {}", clean(name))))
        };
        let files = files.iter().map(size).collect::<Res<Vec<_>>>()?;
        let transfer = core
            .copy_files(&id, folder, below.to_vec(), files)
            .map_err(core_error)?;
        follow(&core, &hub, transfer, verbose)
    });
    finish(core);
    copied
}

// ----- run -----

fn spawn_stdin_reader(tx: std::sync::mpsc::Sender<Ev>, sep: u8) {
    let _ = std::thread::Builder::new()
        .name("nibble-stdin".into())
        .spawn(move || {
            let mut input = std::io::stdin().lock();
            let mut buf = Vec::new();
            loop {
                buf.clear();
                match input.read_until(sep, &mut buf) {
                    Ok(0) | Err(_) => {
                        let _ = tx.send(Ev::InputEof);
                        return;
                    }
                    Ok(_) => {
                        if buf.last() == Some(&sep) {
                            buf.pop();
                        }
                        if sep == b'\n' && buf.last() == Some(&b'\r') {
                            buf.pop();
                        }
                        if tx.send(Ev::Input(std::mem::take(&mut buf))).is_err() {
                            return;
                        }
                    }
                }
            }
        });
}

/// One line about an item that waits: never its content.
fn waiting_line(core: &Core, w: &WaitingClip) -> String {
    format!(
        "waiting: {} from {}, {} bytes [{}]{}",
        w.image_format().map_or("text", |f| f.mime()),
        core.peer(&w.from)
            .map_or_else(|| w.from.to_string(), |p| clean(&p.name)),
        w.size(),
        w.id,
        if w.sensitive { " (password)" } else { "" }
    )
}

fn run(g: &Global, r: &RunArgs) -> Res<()> {
    let (core, hub) = open_with(g, save_hooks(r.save_files.as_deref())?)?;
    let verbose = g.verbose > 0;
    spawn_signals(hub.sender());
    let fake = r.stdin || r.stdin_nul;
    let sep = if r.stdin_nul { 0u8 } else { b'\n' };
    let manual_peer = match &r.peer {
        Some(q) => Some(resolve_peer(&core.peers(), q)?),
        None => None,
    };
    let image = r.send_image.as_deref().map(read_image).transpose()?;
    if image.is_some() || r.save_images.is_some() {
        core.set_max_image_bytes(DEFAULT_MAX_IMAGE_BYTES);
    }
    start(&core, &hub, verbose)?;
    let source = if r.by_hand {
        ClipSource::Manual
    } else {
        ClipSource::Auto
    };
    if let Some(clip) = image {
        match core.submit_local_clip(LocalClip { source, ..clip }) {
            SubmitResult::Queued => {}
            SubmitResult::Skipped(why) => eprintln!("skipped: {why:?}"),
        }
    }
    for m in &r.manual {
        core.add_manual_address(manual_peer, m)
            .map_err(|e| CliError::fail(format!("--manual {m}: {e}")))?;
    }
    if fake {
        spawn_stdin_reader(hub.sender(), sep);
    }
    let mut out = std::io::stdout().lock();
    let mut code = Ok(());
    // Questions about files, the oldest first; stdin is read only once there is one.
    let mut questions: Vec<TransferId> = Vec::new();
    let mut reading = fake;
    let mut waiting = Vec::new();
    while let Some(ev) = hub.next_blocking() {
        match ev {
            Ev::Signal => break,
            Ev::Files(FileEvent::Asked(t)) => {
                let names: Vec<String> = t.names.iter().map(|n| clean(n)).collect();
                eprintln!(
                    "{} wants to send {} KiB: {}",
                    core.peer(&t.peer)
                        .map_or_else(String::new, |p| clean(&p.name)),
                    t.total_bytes.div_ceil(1024),
                    names.join(", ")
                );
                if fake {
                    eprintln!("cannot ask here: --stdin is used; declined");
                    core.answer_files(t.id, false);
                    continue;
                }
                eprintln!("save? (y or n)");
                questions.push(t.id);
                if !std::mem::replace(&mut reading, true) {
                    spawn_stdin_reader(hub.sender(), b'\n');
                }
            }
            Ev::Input(bytes) if !fake => {
                let answer = String::from_utf8_lossy(&bytes).trim().to_lowercase();
                let accept = matches!(answer.as_str(), "y" | "yes");
                if !questions.is_empty() && (accept || matches!(answer.as_str(), "n" | "no")) {
                    core.answer_files(questions.remove(0), accept);
                }
            }
            Ev::Files(FileEvent::Ended(t)) => {
                questions.retain(|q| *q != t.id);
                files_ended(&t);
            }
            Ev::InputEof if !fake => {}
            Ev::Input(bytes) => {
                let text = String::from_utf8_lossy(&bytes).into_owned();
                let clip = LocalClip {
                    source,
                    ..LocalClip::text(text)
                };
                match core.submit_local_clip(clip) {
                    SubmitResult::Queued => {}
                    SubmitResult::Skipped(why) => eprintln!("skipped: {why:?}"),
                }
            }
            Ev::InputEof => eprintln!("stdin closed; still syncing"),
            Ev::Waiting(list) => {
                for w in list.iter().filter(|w| !waiting.contains(&w.id)) {
                    eprintln!("{}", waiting_line(&core, w));
                    if r.take && core.take_clip(w.id).is_err() {
                        eprintln!("gone: [{}]", w.id);
                    }
                }
                waiting = list.iter().map(|w| w.id).collect();
            }
            Ev::Clip(c) => {
                let text = match &c.content {
                    Content::Text(text) => text,
                    Content::Image { format, data } => {
                        if let Some(dir) = &r.save_images {
                            let ext = format.mime().trim_start_matches("image/");
                            let file = dir.join(format!("{}.{ext}", c.id));
                            match std::fs::write(&file, data) {
                                Ok(()) => eprintln!("saved {}", file.display()),
                                Err(e) => eprintln!("cannot save {}: {e}", file.display()),
                            }
                        }
                        continue;
                    }
                };
                let res = if r.stdin_nul {
                    out.write_all(text.as_bytes())
                        .and_then(|()| out.write_all(&[0]))
                } else {
                    out.write_all(one_line(text).as_bytes())
                        .and_then(|()| out.write_all(b"\n"))
                }
                .and_then(|()| out.flush());
                if res.is_err() {
                    code = Err(CliError::fail("cannot write to stdout"));
                    break;
                }
            }
            other => note(&other, verbose),
        }
    }
    drop(out);
    finish(core);
    code
}

/// The image in `file`, told apart by its first bytes.
fn read_image(file: &std::path::Path) -> Res<LocalClip> {
    let fail = |why: String| CliError::fail(format!("--send-image {}: {why}", file.display()));
    let size = std::fs::metadata(file)
        .map_err(|e| fail(e.to_string()))?
        .len();
    if size > DEFAULT_MAX_IMAGE_BYTES {
        return Err(fail("larger than 20 MiB".into()));
    }
    let data = std::fs::read(file).map_err(|e| fail(e.to_string()))?;
    let format = ImageFormat::ALL
        .into_iter()
        .find(|f| f.matches(&data))
        .ok_or_else(|| fail("not a PNG, JPEG, WebP or GIF file".into()))?;
    Ok(LocalClip::image(format, data))
}

// ----- diag -----

fn diag(g: &Global, wait: u64) -> Res<()> {
    let (core, hub) = open(g)?;
    let verbose = g.verbose > 0;
    start(&core, &hub, verbose)?;
    let deadline = Instant::now() + Duration::from_secs(wait);
    while let Some(ev) = hub.next_until(deadline) {
        note(&ev, verbose);
    }
    let d = core.diagnostics();
    println!("running: {}", d.running);
    if let Some(a) = d.local_addr {
        println!(
            "local address: {a} (per-install port: {}, TCP: {})",
            d.per_install_port, d.tcp_listening
        );
    }
    println!("sessions: {}", d.sessions.len());
    for s in &d.sessions {
        println!(
            "  {} at {} over {} ({}), up since {}",
            s.peer,
            s.remote,
            s.via,
            if s.we_dialed { "we dialed" } else { "inbound" },
            s.since_unix
        );
    }
    println!("transport: {:?}", d.transport);
    println!(
        "local items: {}, pin failures: {}",
        d.local_items, d.pin_failures
    );
    for (peer, c) in &d.peers {
        println!("  {peer}: {c:?}");
    }
    for e in &d.last_errors {
        println!("  last error: {}", clean(e));
    }
    finish(core);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use nibble_core::{DeviceKind, PeerGrants};

    fn peer(seed: u8, name: &str) -> PeerInfo {
        let id = DeviceId::from_bytes(&[seed; 16]).expect("id");
        PeerInfo {
            id,
            name: name.into(),
            kind: DeviceKind::Desktop,
            fingerprint: String::new(),
            fingerprint_short: String::new(),
            state: PeerState::Offline,
            last_seen_unix: None,
            paired_at_unix: 0,
            grants: PeerGrants::default(),
            files: FileAccess::default(),
            browse: false,
            may_browse: None,
        }
    }

    #[test]
    fn resolves_by_id_prefix_and_name_and_refuses_ambiguity() {
        let peers = [
            peer(1, "Pixel 9"),
            peer(2, "Pixel Tablet"),
            peer(3, "laptop"),
        ];
        assert_eq!(resolve_peer(&peers, "LAP").ok(), Some(peers[2].id));
        assert_eq!(resolve_peer(&peers, "pixel t").ok(), Some(peers[1].id));
        assert_eq!(
            resolve_peer(&peers, &peers[0].id.to_string().to_uppercase()).ok(),
            Some(peers[0].id)
        );
        let amb = resolve_peer(&peers, "pix").expect_err("ambiguous");
        assert!(amb.msg.contains("ambiguous"), "{}", amb.msg);
        assert!(resolve_peer(&peers, "zz").is_err());
        assert!(resolve_peer(&peers, "").is_err());
    }
}
