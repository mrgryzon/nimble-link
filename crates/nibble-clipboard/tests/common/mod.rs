// SPDX-License-Identifier: GPL-3.0-or-later
//! Test helper: starts a headless Wayland compositor in a private `XDG_RUNTIME_DIR` and offers
//! `wl-copy` / `wl-paste` as the "other application".
//!
//! Nothing here touches the process environment: the compositor's socket path is passed to
//! `WaylandBackend::connect_to_socket` and to the child processes explicitly, so tests can run
//! in parallel and never talk to the developer's real session.
//!
//! [`Compositor::start`] returns `None` (the test skips) when the binaries are missing or the
//! compositor does not come up, with the reason on stderr. In CI that must not pass silently:
//! `NIBBLE_REQUIRE_COMPOSITORS=sway,kwin,niri,xvfb` (comma list) turns the skip of a listed
//! kind into a panic. `NIBBLE_EXPECT_PROTO_<KIND>=ext|wlr|ext+wlr` (KIND = SWAY, NIRI, KWIN; see
//! [`Compositor::advertised`]) additionally pins the data-control globals a compositor must
//! advertise, so a changed package version is noticed instead of silently testing another protocol.

#![allow(dead_code, clippy::print_stderr)]

use std::io::{BufRead, BufReader, Write};
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// The compositors the helper can start.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// `sway` with the headless wlroots backend (data-control wlr only before sway 1.11).
    Sway,
    /// `niri` nested in an `Xvfb` display (advertises ext and wlr).
    Niri,
    /// `kwin_wayland --virtual` inside `dbus-run-session` (wlr on Plasma 6.3, ext on >= 6.5).
    Kwin,
}

impl Kind {
    fn binary(self) -> &'static str {
        match self {
            Kind::Sway => "sway",
            Kind::Niri => "niri",
            Kind::Kwin => "kwin_wayland",
        }
    }
}

impl Kind {
    /// The name used in `NIBBLE_REQUIRE_COMPOSITORS` and `NIBBLE_EXPECT_PROTO_<NAME>`.
    pub fn name(self) -> &'static str {
        match self {
            Kind::Sway => "sway",
            Kind::Niri => "niri",
            Kind::Kwin => "kwin",
        }
    }
}

/// `true` if `name` is listed in `NIBBLE_REQUIRE_COMPOSITORS` (CI: a skip is a failure).
pub fn required(name: &str) -> bool {
    std::env::var("NIBBLE_REQUIRE_COMPOSITORS")
        .is_ok_and(|v| v.split(',').any(|x| x.trim().eq_ignore_ascii_case(name)))
}

/// Reports a skip: panics if `name` is required, else prints and returns.
fn skip(name: &str, why: &str) {
    assert!(
        !required(name),
        "{name} is required (NIBBLE_REQUIRE_COMPOSITORS) but cannot run: {why}"
    );
    eprintln!("SKIP: {why}");
}

/// `true` if `bin` is an executable in `$PATH`.
pub fn have(bin: &str) -> bool {
    std::env::var_os("PATH").is_some_and(|p| {
        std::env::split_paths(&p).any(|d| {
            let f = d.join(bin);
            f.is_file()
        })
    })
}

/// A running compositor. Killed and cleaned up on drop.
#[derive(Debug)]
pub struct Compositor {
    pub kind: Kind,
    pub socket: PathBuf,
    pub runtime_dir: tempfile::TempDir,
    procs: Vec<Child>,
}

impl Compositor {
    /// Starts `kind`, or returns `None` (with a reason on stderr) if it is not available.
    pub fn start(kind: Kind) -> Option<Self> {
        let needed: &[&str] = match kind {
            Kind::Sway => &["sway", "wl-copy", "wl-paste"],
            Kind::Niri => &["niri", "Xvfb", "wl-copy", "wl-paste"],
            Kind::Kwin => &["kwin_wayland", "dbus-run-session", "wl-copy", "wl-paste"],
        };
        if let Some(missing) = needed.iter().find(|b| !have(b)) {
            skip(kind.name(), &format!("{missing} not installed"));
            return None;
        }
        match Self::try_start(kind) {
            Ok(c) => Some(c),
            Err(e) => {
                skip(
                    kind.name(),
                    &format!("{} did not start: {e}", kind.binary()),
                );
                None
            }
        }
    }

    fn try_start(kind: Kind) -> Result<Self, String> {
        let dir = tempfile::Builder::new()
            .prefix("nibble-wl-")
            .tempdir()
            .map_err(|e| e.to_string())?;
        // The socket path must stay short (sun_path); the temp dir is under /tmp.
        std::fs::set_permissions(
            dir.path(),
            std::os::unix::fs::PermissionsExt::from_mode(0o700),
        )
        .map_err(|e| e.to_string())?;
        let rt = dir.path().to_owned();
        let log = |n: &str| {
            std::fs::File::create(rt.join(n))
                .map(Stdio::from)
                .map_err(|e| e.to_string())
        };
        let mut procs = Vec::new();
        let socket_name = "nibble-test-0";
        match kind {
            Kind::Sway => {
                let child = Command::new("sway")
                    .args(["-c", "/dev/null"])
                    .env("XDG_RUNTIME_DIR", &rt)
                    .env("WAYLAND_DISPLAY", socket_name)
                    .env("WLR_BACKENDS", "headless")
                    .env("WLR_LIBINPUT_NO_DEVICES", "1")
                    .env("WLR_RENDERER", "pixman")
                    .env_remove("DISPLAY")
                    .stdout(log("sway.log")?)
                    .stderr(log("sway.err")?)
                    .spawn()
                    .map_err(|e| e.to_string())?;
                procs.push(child);
            }
            Kind::Niri => {
                let mut xvfb = Command::new("Xvfb")
                    .args([
                        "-displayfd",
                        "1",
                        "-screen",
                        "0",
                        "1280x720x24",
                        "-nolisten",
                        "tcp",
                    ])
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null())
                    .spawn()
                    .map_err(|e| e.to_string())?;
                let out = xvfb.stdout.take().ok_or("no Xvfb stdout")?;
                let mut line = String::new();
                BufReader::new(out)
                    .read_line(&mut line)
                    .map_err(|e| e.to_string())?;
                let display = format!(":{}", line.trim());
                procs.push(xvfb);
                let child = Command::new("niri")
                    .env("XDG_RUNTIME_DIR", &rt)
                    .env("DISPLAY", display)
                    .env("LIBGL_ALWAYS_SOFTWARE", "1")
                    .env_remove("WAYLAND_DISPLAY")
                    .stdout(log("niri.log")?)
                    .stderr(log("niri.err")?)
                    .spawn()
                    .map_err(|e| e.to_string())?;
                procs.push(child);
            }
            Kind::Kwin => {
                let child = Command::new("dbus-run-session")
                    .args([
                        "--",
                        "kwin_wayland",
                        "--virtual",
                        "--no-lockscreen",
                        "--no-global-shortcuts",
                        "--socket",
                        socket_name,
                    ])
                    .env("XDG_RUNTIME_DIR", &rt)
                    .env_remove("DISPLAY")
                    .env_remove("WAYLAND_DISPLAY")
                    // Own process group: killing `dbus-run-session` alone leaves kwin running.
                    .process_group(0)
                    .stdout(log("kwin.log")?)
                    .stderr(log("kwin.err")?)
                    .spawn()
                    .map_err(|e| e.to_string())?;
                procs.push(child);
            }
        }
        let mut c = Self {
            kind,
            socket: PathBuf::new(),
            runtime_dir: dir,
            procs,
        };
        // Wait for the socket (niri picks its own name).
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if let Some(s) = find_socket(c.runtime_dir.path()) {
                c.socket = s;
                break;
            }
            for p in &mut c.procs {
                if let Ok(Some(st)) = p.try_wait() {
                    return Err(format!("a process exited early: {st}"));
                }
            }
            if Instant::now() > deadline {
                return Err("no Wayland socket after 20 s".into());
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        // The socket can exist a moment before the compositor accepts.
        let deadline = Instant::now() + Duration::from_secs(10);
        while std::os::unix::net::UnixStream::connect(&c.socket).is_err() {
            if Instant::now() > deadline {
                return Err("socket does not accept connections".into());
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        Ok(c)
    }

    /// The data-control globals the compositor advertises, sorted: a subset of
    /// `["ext", "wlr"]`. If `NIBBLE_EXPECT_PROTO_<KIND>` is set (`ext`, `wlr` or `ext+wlr`), the
    /// result must equal it, else this panics.
    pub fn advertised(&self) -> Vec<&'static str> {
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
        let stream = std::os::unix::net::UnixStream::connect(&self.socket).expect("connect");
        let conn = Connection::from_socket(stream).expect("wayland connection");
        let (globals, _q) = registry_queue_init::<S>(&conn).expect("registry");
        let names: Vec<String> = globals
            .contents()
            .with_list(|l| l.iter().map(|g| g.interface.clone()).collect());
        let mut out = Vec::new();
        if names.iter().any(|n| n == "ext_data_control_manager_v1") {
            out.push("ext");
        }
        if names.iter().any(|n| n == "zwlr_data_control_manager_v1") {
            out.push("wlr");
        }
        let var = format!("NIBBLE_EXPECT_PROTO_{}", self.kind.name().to_uppercase());
        if let Ok(want) = std::env::var(&var) {
            assert_eq!(
                out.join("+"),
                want,
                "{var}: advertised data-control globals"
            );
        }
        out
    }

    /// The socket name (file name inside the runtime dir), for `WAYLAND_DISPLAY`.
    fn display_name(&self) -> String {
        self.socket
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
    }

    /// A command of the "other application" bound to this compositor.
    pub fn cmd(&self, program: &str) -> Command {
        let mut c = Command::new(program);
        c.env("XDG_RUNTIME_DIR", self.runtime_dir.path())
            .env("WAYLAND_DISPLAY", self.display_name())
            .env_remove("DISPLAY")
            .stderr(Stdio::null());
        c
    }

    /// `wl-copy` with `text` on stdin and extra args (e.g. `["--primary"]`). Returns once the
    /// parent exited; the forked server keeps the selection until it is replaced.
    pub fn wl_copy(&self, text: &[u8], args: &[&str]) {
        let mut child = self
            .cmd("wl-copy")
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .expect("spawn wl-copy");
        child
            .stdin
            .take()
            .expect("stdin")
            .write_all(text)
            .expect("write stdin");
        assert!(
            child.wait().expect("wait wl-copy").success(),
            "wl-copy failed"
        );
    }

    /// `wl-copy --clear`.
    pub fn wl_clear(&self) {
        let st = self
            .cmd("wl-copy")
            .arg("--clear")
            .status()
            .expect("wl-copy --clear");
        assert!(st.success());
    }

    /// `wl-paste --no-newline [args]`; `None` if it fails (empty clipboard, type missing).
    pub fn wl_paste(&self, args: &[&str]) -> Option<Vec<u8>> {
        let out = self
            .cmd("wl-paste")
            .arg("--no-newline")
            .args(args)
            .output()
            .expect("run wl-paste");
        out.status.success().then_some(out.stdout)
    }

    /// The MIME types `wl-paste -l` lists (empty if nothing is selected).
    pub fn wl_types(&self) -> Vec<String> {
        self.wl_paste(&["--list-types"])
            .map(|b| {
                String::from_utf8_lossy(&b)
                    .lines()
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Kills the compositor (and its helper processes) and waits for it.
    pub fn kill(&mut self) {
        for p in self.procs.iter_mut().rev() {
            if self.kind == Kind::Kwin {
                let _ = Command::new("kill")
                    .args(["-KILL", "--", &format!("-{}", p.id())])
                    .stderr(Stdio::null())
                    .status();
            }
            let _ = p.kill();
            let _ = p.wait();
        }
        self.procs.clear();
    }
}

impl Drop for Compositor {
    fn drop(&mut self) {
        self.kill();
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
