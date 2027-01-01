// SPDX-License-Identifier: GPL-3.0-or-later
//! Test helpers of the daemon: connectors that hand out fake backends, a read-counting
//! backend wrapper, a recording sink, loopback options, pairing two daemons, and a headless
//! sway (copied from `nibble-clipboard/tests/common`, which other crates cannot use).

#![allow(dead_code, clippy::print_stderr)]

pub mod desktop;

use std::collections::VecDeque;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use nibble_clipboard::{
    BackendKind, BoxFuture, ClipboardBackend, ClipboardError, ClipboardEvent, FakeBackend,
    ReadImage, ReadText, WriteOptions,
};
use nibble_core::{DeviceId, LocalClip, PeerState, SubmitResult};
use nibble_daemon::daemon::{Daemon, Options};
use nibble_daemon::glue::{ClipSink, ConnectError, Connected, Connector, RestartPolicy};
use tokio::sync::mpsc;

pub const WAIT: Duration = Duration::from_secs(15);

/// A [`FakeBackend`] that counts `read_text` calls (to prove sensitive copies are not read), and
/// can stop answering or report changes during reads.
#[derive(Clone)]
pub struct Counting {
    pub fake: FakeBackend,
    pub reads: Arc<AtomicUsize>,
    /// While set, calls never return.
    pub stuck: Arc<AtomicBool>,
    /// This many reads fail with `Changed`.
    pub changed: Arc<AtomicUsize>,
    /// While set, writes fail.
    pub no_write: Arc<AtomicBool>,
}

impl Counting {
    pub fn new(fake: FakeBackend) -> Self {
        Self {
            fake,
            reads: Arc::default(),
            stuck: Arc::default(),
            changed: Arc::default(),
            no_write: Arc::default(),
        }
    }
    /// `call`, unless the backend is stuck.
    fn answer<'a, T: 'a>(&self, call: BoxFuture<'a, T>) -> BoxFuture<'a, T> {
        if self.stuck.load(Ordering::SeqCst) {
            return Box::pin(std::future::pending());
        }
        call
    }
    pub fn reads(&self) -> usize {
        self.reads.load(Ordering::SeqCst)
    }
}

impl ClipboardBackend for Counting {
    fn kind(&self) -> BackendKind {
        self.fake.kind()
    }
    fn take_events(&self) -> Option<mpsc::Receiver<ClipboardEvent>> {
        self.fake.take_events()
    }
    fn read_text(&self, max_bytes: usize) -> BoxFuture<'_, Result<ReadText, ClipboardError>> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        if self
            .changed
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
            .is_ok()
        {
            return Box::pin(async { Err(ClipboardError::Changed) });
        }
        self.answer(self.fake.read_text(max_bytes))
    }
    fn write_text(
        &self,
        text: String,
        opts: WriteOptions,
    ) -> BoxFuture<'_, Result<(), ClipboardError>> {
        if self.no_write.load(Ordering::SeqCst) {
            return Box::pin(async { Err(ClipboardError::Backend("test".into())) });
        }
        self.answer(self.fake.write_text(text, opts))
    }
    fn read_image(&self, max_bytes: usize) -> BoxFuture<'_, Result<ReadImage, ClipboardError>> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        self.answer(self.fake.read_image(max_bytes))
    }
    fn write_image(
        &self,
        mime: &'static str,
        data: Arc<[u8]>,
        opts: WriteOptions,
    ) -> BoxFuture<'_, Result<(), ClipboardError>> {
        if self.no_write.load(Ordering::SeqCst) {
            return Box::pin(async { Err(ClipboardError::Backend("test".into())) });
        }
        self.answer(self.fake.write_image(mime, data, opts))
    }
    fn clear(&self) -> BoxFuture<'_, Result<bool, ClipboardError>> {
        self.answer(self.fake.clear())
    }
    fn shutdown(&self) -> BoxFuture<'_, ()> {
        self.answer(self.fake.shutdown())
    }
}

/// Hands out the given backends in order (each connect re-runs "detection"); when they are
/// used up, connects fail (retryable).
#[derive(Default)]
pub struct SeqConnector {
    pub queue: Mutex<VecDeque<Result<Counting, String>>>,
    pub connects: AtomicUsize,
}

impl SeqConnector {
    pub fn new(items: Vec<Result<Counting, String>>) -> Arc<Self> {
        Arc::new(Self {
            queue: Mutex::new(items.into()),
            connects: AtomicUsize::new(0),
        })
    }
    pub fn one(c: &Counting) -> Arc<Self> {
        Self::new(vec![Ok(c.clone())])
    }
    pub fn connects(&self) -> usize {
        self.connects.load(Ordering::SeqCst)
    }
}

impl Connector for SeqConnector {
    fn connect(&self) -> BoxFuture<'_, Result<Connected, ConnectError>> {
        self.connects.fetch_add(1, Ordering::SeqCst);
        let next = self.queue.lock().unwrap().pop_front();
        Box::pin(async move {
            match next {
                Some(Ok(c)) => Ok(Connected {
                    backend: Arc::new(c),
                    name: "fake".into(),
                    degraded: false,
                }),
                Some(Err(e)) => Err(ConnectError {
                    backend: "fake".into(),
                    reason: e,
                    retry: true,
                    denied: false,
                }),
                None => Err(ConnectError {
                    backend: "fake".into(),
                    reason: "no backend left".into(),
                    retry: true,
                    denied: false,
                }),
            }
        })
    }
}

/// Records submitted clips, and each `forget_own` call with the number of clips before it.
#[derive(Default)]
pub struct Recorder(pub Mutex<Vec<LocalClip>>, pub Mutex<Vec<(usize, bool)>>);

impl Recorder {
    pub fn texts(&self) -> Vec<String> {
        self.0
            .lock()
            .unwrap()
            .iter()
            .filter_map(|c| c.content.text().map(str::to_owned))
            .collect()
    }
}

impl ClipSink for Recorder {
    fn submit_local_clip(&self, clip: LocalClip) -> SubmitResult {
        self.0.lock().unwrap().push(clip);
        SubmitResult::Queued
    }

    fn forget_own(&self, only_sensitive: bool) {
        let submitted = self.0.lock().unwrap().len();
        self.1.lock().unwrap().push((submitted, only_sensitive));
    }
}

/// Fast restarts for tests.
pub fn fast_restart() -> RestartPolicy {
    RestartPolicy {
        initial: Duration::from_millis(50),
        max: Duration::from_millis(400),
        stable: Duration::from_secs(10),
    }
}

/// Poll `f` until it is true or `wait` passes.
pub async fn until(wait: Duration, mut f: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + wait;
    while Instant::now() < deadline {
        if f() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    f()
}

/// Options for a loopback daemon without D-Bus in `dir`.
pub fn loopback(dir: &Path, name: &str) -> Options {
    Options {
        data_dir: Some(dir.to_path_buf()),
        no_dbus: true,
        no_notify: true,
        name: Some(name.into()),
        bind: Some("127.0.0.1".parse().unwrap()),
        port: Some(0),
        no_mdns: true,
        loopback_dev: true,
        dev_fast_dial: true,
        restart: fast_restart(),
        ..Options::default()
    }
}

/// `r` opens a window, `i` pairs from its link; waits until both are connected.
pub async fn pair(r: &Daemon, i: &Daemon) {
    let (link, secs) = r.open_pairing_window(None, false).await.expect("window");
    assert!(secs > 0);
    i.pair_from_link(&link).expect("pair");
    let (rid, iid) = (r.core().identity().device_id, i.core().identity().device_id);
    assert!(
        until(WAIT, || connected(r, &iid) && connected(i, &rid)).await,
        "both connect"
    );
}

pub fn connected(d: &Daemon, peer: &DeviceId) -> bool {
    d.core()
        .peer(peer)
        .is_some_and(|p| p.state == PeerState::Connected)
}

// ----- headless sway -----

/// `true` if `bin` is an executable in `$PATH`.
pub fn have(bin: &str) -> bool {
    std::env::var_os("PATH")
        .is_some_and(|p| std::env::split_paths(&p).any(|d| d.join(bin).is_file()))
}

/// A headless sway in a private runtime directory. Killed on drop.
pub struct Sway {
    pub socket: PathBuf,
    pub runtime_dir: tempfile::TempDir,
    proc: Option<Child>,
}

impl Sway {
    /// `None` (skip) if sway or wl-clipboard is missing or sway does not come up.
    pub fn start() -> Option<Self> {
        for b in ["sway", "wl-copy", "wl-paste"] {
            if !have(b) {
                eprintln!("SKIP: {b} not installed");
                return None;
            }
        }
        let dir = tempfile::Builder::new()
            .prefix("nibble-wl-")
            .tempdir()
            .ok()?;
        std::fs::set_permissions(
            dir.path(),
            std::os::unix::fs::PermissionsExt::from_mode(0o700),
        )
        .ok()?;
        let rt = dir.path().to_owned();
        let socket_name = "nibble-test-0";
        let child = Command::new("sway")
            .args(["-c", "/dev/null"])
            .env("XDG_RUNTIME_DIR", &rt)
            .env("WAYLAND_DISPLAY", socket_name)
            .env("WLR_BACKENDS", "headless")
            .env("WLR_LIBINPUT_NO_DEVICES", "1")
            .env("WLR_RENDERER", "pixman")
            .env_remove("DISPLAY")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let mut s = Self {
            socket: PathBuf::new(),
            runtime_dir: dir,
            proc: Some(child),
        };
        // sway picks its own socket name (`wayland-N`).
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if let Some(p) = find_socket(&rt) {
                s.socket = p;
                if std::os::unix::net::UnixStream::connect(&s.socket).is_ok() {
                    break;
                }
            }
            if Instant::now() > deadline
                || s.proc.as_mut().unwrap().try_wait().ok().flatten().is_some()
            {
                eprintln!("SKIP: sway did not start");
                return None;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        Some(s)
    }

    fn cmd(&self, program: &str) -> Command {
        let mut c = Command::new(program);
        c.env("XDG_RUNTIME_DIR", self.runtime_dir.path())
            .env("WAYLAND_DISPLAY", &self.socket)
            .env_remove("DISPLAY")
            .stderr(Stdio::null());
        c
    }

    /// `wl-copy` of `text` (the forked server keeps the selection).
    pub fn wl_copy(&self, text: &str) {
        let mut child = self
            .cmd("wl-copy")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .expect("spawn wl-copy");
        child
            .stdin
            .take()
            .unwrap()
            .write_all(text.as_bytes())
            .unwrap();
        assert!(child.wait().unwrap().success());
    }

    /// `wl-copy --type mime` of `data`.
    pub fn wl_copy_type(&self, data: &[u8], mime: &str) {
        let mut child = self
            .cmd("wl-copy")
            .args(["--type", mime])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .expect("spawn wl-copy");
        child.stdin.take().unwrap().write_all(data).unwrap();
        assert!(child.wait().unwrap().success());
    }

    /// The bytes of `mime` on the clipboard.
    pub fn wl_paste_type(&self, mime: &str) -> Option<Vec<u8>> {
        let out = self.cmd("wl-paste").args(["--type", mime]).output().ok()?;
        out.status.success().then_some(out.stdout)
    }

    /// `wl-paste --no-newline [args]`.
    pub fn wl_paste(&self, args: &[&str]) -> Option<String> {
        let out = self
            .cmd("wl-paste")
            .arg("--no-newline")
            .args(args)
            .output()
            .ok()?;
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
    }
}

fn find_socket(dir: &Path) -> Option<PathBuf> {
    std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .find(|p| {
            p.file_name().is_some_and(|n| {
                let n = n.to_string_lossy();
                (n.starts_with("wayland-") || n.starts_with("nibble-test-"))
                    && !n.ends_with(".lock")
            })
        })
}

impl Drop for Sway {
    fn drop(&mut self) {
        if let Some(mut p) = self.proc.take() {
            let _ = p.kill();
            let _ = p.wait();
        }
    }
}

/// A connector to a Wayland socket (wlr or ext, whichever the compositor has).
pub struct WaylandAt(pub PathBuf);

impl Connector for WaylandAt {
    fn connect(&self) -> BoxFuture<'_, Result<Connected, ConnectError>> {
        Box::pin(async move {
            let b = nibble_clipboard::WaylandBackend::connect_to_socket(
                &self.0,
                nibble_clipboard::ProtocolPreference::Auto,
            )
            .await
            .map_err(|e| ConnectError {
                backend: "wayland".into(),
                reason: e.to_string(),
                retry: true,
                denied: false,
            })?;
            let name = b.kind().to_string();
            Ok(Connected {
                backend: b,
                name,
                degraded: false,
            })
        })
    }
}

// ----- private session bus -----

/// A private `dbus-daemon --session`. Killed on drop.
pub struct Bus {
    pub address: String,
    proc: Child,
}

impl Bus {
    /// `None` (skip) without `dbus-daemon`.
    pub fn start() -> Option<Self> {
        Self::run(&["--session"])
    }

    /// A bus that activates nothing: an installed gnome-keyring or window must not take a name
    /// that a test means to own, or to find missing.
    pub fn isolated() -> Option<Self> {
        let dir = tempfile::tempdir().ok()?;
        let config = dir.path().join("bus.conf");
        std::fs::write(
            &config,
            format!(
                r#"<busconfig><type>session</type><listen>unix:tmpdir={}</listen>
<policy context="default"><allow send_destination="*" eavesdrop="true"/>
<allow eavesdrop="true"/><allow own="*"/></policy></busconfig>"#,
                std::env::temp_dir().display()
            ),
        )
        .ok()?;
        // The file is read once at the start: its directory may go afterwards.
        Self::run(&[&format!("--config-file={}", config.display())])
    }

    fn run(config: &[&str]) -> Option<Self> {
        if !have("dbus-daemon") {
            eprintln!("SKIP: dbus-daemon not installed");
            return None;
        }
        let mut proc = Command::new("dbus-daemon")
            .args(config)
            .args(["--nofork", "--print-address=1"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let out = proc.stdout.take()?;
        let mut line = String::new();
        std::io::BufRead::read_line(&mut std::io::BufReader::new(out), &mut line).ok()?;
        let address = line.trim().to_owned();
        (!address.is_empty()).then_some(Self { address, proc })
    }
}

impl Drop for Bus {
    fn drop(&mut self) {
        let _ = self.proc.kill();
        let _ = self.proc.wait();
    }
}
