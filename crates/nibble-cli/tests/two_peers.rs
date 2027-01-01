// SPDX-License-Identifier: GPL-3.0-or-later
//! Two `nibble` processes on loopback with their own data directories: pairing through the
//! link, the fake clipboard both ways, latency, `--kind phone`, `peers`, `unpair`, and the
//! rules about the secret link.
#![allow(clippy::print_stdout)]

use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_nibble");
const WAIT: Duration = Duration::from_secs(20);

/// A `nibble` command with the loopback test flags.
fn nibble(dir: &Path, name: &str, kind: &str) -> Command {
    let mut c = Command::new(BIN);
    c.args(["--data-dir"])
        .arg(dir)
        .args(["--name", name, "--kind", kind])
        .args([
            "--no-mdns",
            "--bind",
            "127.0.0.1",
            "--loopback-dev",
            "--dev-fast-dial",
        ]);
    c
}

/// A running child with its stdout lines and stderr log collected on threads.
struct Proc {
    child: Child,
    stdin: Option<ChildStdin>,
    out: Receiver<(Instant, Vec<u8>)>,
    err: Arc<Mutex<Vec<String>>>,
}

impl Proc {
    fn spawn(mut cmd: Command, sep: u8) -> Proc {
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn nibble");
        let stdin = child.stdin.take();
        let (tx, out) = mpsc::channel();
        let so = child.stdout.take().unwrap();
        std::thread::spawn(move || {
            let mut r = BufReader::new(so);
            let mut buf = Vec::new();
            while r.read_until(sep, &mut buf).unwrap_or(0) > 0 {
                let at = Instant::now();
                if buf.last() == Some(&sep) {
                    buf.pop();
                }
                if tx.send((at, std::mem::take(&mut buf))).is_err() {
                    return;
                }
            }
        });
        let err = Arc::new(Mutex::new(Vec::new()));
        let se = child.stderr.take().unwrap();
        let log = err.clone();
        std::thread::spawn(move || {
            for l in BufReader::new(se).lines().map_while(Result::ok) {
                log.lock().unwrap().push(l);
            }
        });
        Proc {
            child,
            stdin,
            out,
            err,
        }
    }

    fn line(&mut self, text: &str) {
        let s = self.stdin.as_mut().expect("stdin");
        s.write_all(text.as_bytes()).unwrap();
        s.write_all(b"\n").unwrap();
        s.flush().unwrap();
    }

    fn recv(&self, timeout: Duration) -> Option<(Instant, Vec<u8>)> {
        self.out.recv_timeout(timeout).ok()
    }

    fn wait_err(&self, needle: &str) {
        let end = Instant::now() + WAIT;
        while Instant::now() < end {
            if self.err.lock().unwrap().iter().any(|l| l.contains(needle)) {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!(
            "no stderr line with {needle:?}; got:\n{}",
            self.err.lock().unwrap().join("\n")
        );
    }

    fn err_text(&self) -> String {
        self.err.lock().unwrap().join("\n")
    }

    /// SIGTERM, then wait for the exit status.
    fn terminate(mut self) -> std::process::ExitStatus {
        let _ = Command::new("kill")
            .args(["-TERM", &self.child.id().to_string()])
            .status();
        let end = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(st) = self.child.try_wait().unwrap() {
                return st;
            }
            assert!(Instant::now() < end, "nibble did not exit on SIGTERM");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn wait(mut self) -> std::process::ExitStatus {
        let end = Instant::now() + WAIT;
        loop {
            if let Some(st) = self.child.try_wait().unwrap() {
                return st;
            }
            assert!(Instant::now() < end, "nibble did not exit");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

struct Paired {
    show_out: Vec<String>,
    pair_out: String,
}

/// `pair show --print-link` on `a`, `pair -` on `b` (link through stdin).
fn pair(a: &Path, a_name: &str, b: &Path, b_name: &str, b_kind: &str, extra: &[&str]) -> Paired {
    let mut show_cmd = nibble(a, a_name, "pc");
    show_cmd
        .args(extra)
        .args(["pair", "show", "--print-link", "--no-qr"]);
    let show = Proc::spawn(show_cmd, b'\n');
    let (_, l) = show.recv(WAIT).expect("link on stdout");
    let link = String::from_utf8(l).unwrap();
    assert!(link.starts_with("nibble://pair?"), "got {link:?}");

    let mut cmd = nibble(b, b_name, b_kind);
    cmd.args(extra).args(["pair", "-"]);
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    writeln!(child.stdin.take().unwrap(), "{link}").unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "pair failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let mut show_out = Vec::new();
    while let Some((_, l)) = show.recv(Duration::from_millis(500)) {
        show_out.push(String::from_utf8(l).unwrap());
    }
    let st = show.wait();
    assert!(st.success(), "pair show exit {st:?}");
    Paired {
        show_out,
        pair_out: String::from_utf8(out.stdout).unwrap(),
    }
}

fn run_peer(dir: &Path, name: &str, kind: &str, args: &[&str]) -> Proc {
    let mut c = nibble(dir, name, kind);
    c.args(args);
    Proc::spawn(c, b'\n')
}

fn json_peers(dir: &Path) -> Vec<serde_json::Value> {
    let out = Command::new(BIN)
        .args(["--data-dir"])
        .arg(dir)
        .args(["peers", "--json"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice::<Vec<serde_json::Value>>(&out.stdout).unwrap()
}

fn pct(sorted: &[Duration], p: f64) -> Duration {
    sorted[(((sorted.len() - 1) as f64) * p).round() as usize]
}

#[test]
fn sync_both_ways_and_latency() {
    let t = tempfile::tempdir().unwrap();
    let (da, db) = (t.path().join("a"), t.path().join("b"));
    pair(&da, "Alpha", &db, "Beta", "pc", &[]);

    let mut a = run_peer(&da, "Alpha", "pc", &["run", "--stdin"]);
    let mut b = run_peer(&db, "Beta", "pc", &["run", "--stdin"]);
    a.wait_err("connected");
    b.wait_err("connected");

    // 50 copies, alternating direction, one at a time: the one-way latency from the write on
    // the sender's stdin to the line on the receiver's stdout. The offer rate limit is 2/s
    // (burst 10) per direction (04 §4.2), so each direction gets one copy per 400 ms.
    let mut lat = Vec::new();
    let started = Instant::now();
    for i in 0..50u64 {
        let (from, to, tag) = if i % 2 == 0 {
            (&mut a, &b, "a")
        } else {
            (&mut b, &a, "b")
        };
        let text = format!("from-{tag} {i} \u{00e9}\u{4e2d}");
        let t0 = Instant::now();
        from.line(&text);
        let (t1, got) = to.recv(WAIT).unwrap_or_else(|| panic!("copy {i} lost"));
        assert_eq!(String::from_utf8(got).unwrap(), text);
        lat.push(t1 - t0);
        std::thread::sleep(Duration::from_millis(200 * (i + 1)).saturating_sub(started.elapsed()));
    }
    lat.sort();
    let (p50, p95) = (pct(&lat, 0.5), pct(&lat, 0.95));
    println!(
        "LATENCY loopback, 50 copies: p50 {p50:?} p95 {p95:?} max {:?}",
        lat.last().unwrap()
    );
    assert!(p95 < Duration::from_millis(200), "p95 {p95:?}");
    assert!(a.terminate().success());
    assert!(b.terminate().success());
}

#[test]
fn nul_records_carry_multiline_text() {
    let t = tempfile::tempdir().unwrap();
    let (da, db) = (t.path().join("a"), t.path().join("b"));
    pair(&da, "Alpha", &db, "Beta", "pc", &[]);
    let mut cmd_a = nibble(&da, "Alpha", "pc");
    cmd_a.args(["run", "--stdin-nul"]);
    let mut a = Proc::spawn(cmd_a, 0);
    let mut cmd_b = nibble(&db, "Beta", "pc");
    cmd_b.args(["run", "--stdin"]);
    let b = Proc::spawn(cmd_b, b'\n');
    a.wait_err("connected");
    b.wait_err("connected");
    // B copies text with a line break through a NUL-separated A? No: A sends NUL records.
    let s = a.stdin.as_mut().unwrap();
    s.write_all(b"line one\nline two\0").unwrap();
    s.flush().unwrap();
    let (_, got) = b.recv(WAIT).expect("item");
    // Line mode on the receiving side escapes the line break.
    assert_eq!(String::from_utf8(got).unwrap(), "line one\\nline two");
    a.terminate();
    b.terminate();
}

#[test]
fn phone_kind_peers_and_name_sanitising() {
    let t = tempfile::tempdir().unwrap();
    let (da, db) = (t.path().join("a"), t.path().join("b"));
    // The phone's name carries an escape sequence, a newline and a bidi override.
    let evil = "Ph\u{1b}[31mo\nne\u{202e}x";
    let p = pair(&da, "Alpha", &db, evil, "phone", &[]);
    assert!(p.pair_out.contains("paired with Alpha"), "{}", p.pair_out);
    assert!(p.show_out.iter().any(|l| l.starts_with("paired with ")));

    let peers = json_peers(&da);
    assert_eq!(peers.len(), 1);
    assert_eq!(peers[0]["kind"], "phone");
    assert_eq!(peers[0]["state"], "offline");
    assert_eq!(peers[0]["name"], "Ph[31monex");
    assert_eq!(json_peers(&db)[0]["kind"], "desktop");
    // "offline" if both had time for a first session before they exited: that confirms.
    let state = json_peers(&db)[0]["state"].clone();
    assert!(state == "unconfirmed" || state == "offline", "{state}");

    let table = Command::new(BIN)
        .args(["--data-dir"])
        .arg(&da)
        .arg("peers")
        .output()
        .unwrap();
    let text = String::from_utf8(table.stdout).unwrap();
    assert!(text.starts_with("NAME"), "{text}");
    assert!(
        text.contains("Ph[31monex") && text.contains("phone"),
        "{text}"
    );
    assert!(
        !text.contains('\u{1b}') && !text.contains('\u{202e}'),
        "{text:?}"
    );
    assert_eq!(text.lines().count(), 2, "{text:?}");

    // A running A sees the phone as connected, with the PHONE kind.
    let mut cmd = nibble(&da, "Alpha", "pc");
    cmd.arg("run");
    let a = Proc::spawn(cmd, b'\n');
    let b = run_peer(&db, evil, "phone", &["run"]);
    a.wait_err("[phone]");
    a.wait_err("connected");
    // Nothing the peer sent reached the terminal raw.
    assert!(!a.err_text().contains('\u{1b}'));
    a.terminate();
    b.terminate();
}

#[test]
fn unpair_tells_the_peer_and_prefixes_must_be_unique() {
    let t = tempfile::tempdir().unwrap();
    let (da, db) = (t.path().join("a"), t.path().join("b"));
    pair(&da, "Alpha", &db, "Beta", "pc", &[]);
    let a = run_peer(&da, "Alpha", "pc", &["run"]);
    a.wait_err("listening");

    let unknown = nibble(&db, "Beta", "pc")
        .args(["unpair", "zzz"])
        .output()
        .unwrap();
    assert_eq!(unknown.status.code(), Some(1));
    // A name prefix, case-insensitive.
    let out = nibble(&db, "Beta", "pc")
        .args(["unpair", "alp"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("unpaired"));
    a.wait_err("peer removed");
    assert!(json_peers(&db).is_empty());
    assert!(a.terminate().success());
    assert!(json_peers(&da).is_empty(), "A must have dropped B");
}

#[test]
fn data_dir_in_use_exits_3() {
    let t = tempfile::tempdir().unwrap();
    let d = t.path().join("a");
    let a = run_peer(&d, "Alpha", "pc", &["run"]);
    a.wait_err("listening");
    let out = nibble(&d, "Alpha", "pc").arg("identity").output().unwrap();
    assert_eq!(out.status.code(), Some(3));
    assert!(String::from_utf8_lossy(&out.stderr).contains("in use"));
    a.terminate();
}

/// `pair enter` with `code` on stdin.
fn enter(dir: &Path, addr: &str, code: &str) -> std::process::Output {
    let mut cmd = nibble(dir, "Beta", "pc");
    cmd.args(["-vvv", "pair", "enter", addr]);
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    writeln!(child.stdin.take().unwrap(), "{code}").unwrap();
    child.wait_with_output().unwrap()
}

/// A wrong code (a new one is shown), then the right one; no log has a code.
#[test]
fn pair_with_a_code() {
    let t = tempfile::tempdir().unwrap();
    let (da, db) = (t.path().join("a"), t.path().join("b"));
    let mut cmd = nibble(&da, "Alpha", "pc");
    cmd.args(["-vvv", "pair", "show", "--code", "--print-link"]);
    let show = Proc::spawn(cmd, b'\n');
    let code = |show: &Proc| {
        let (_, l) = show.recv(WAIT).expect("a code on stdout");
        String::from_utf8(l).unwrap()
    };
    let first = code(&show);
    assert_eq!(first.len(), 9, "1234 5678");
    show.wait_err("this device's address: ");
    let addr = show
        .err_text()
        .lines()
        .find_map(|l| {
            l.trim()
                .strip_prefix("this device's address: ")
                .map(str::to_owned)
        })
        .unwrap();

    let wrong = if first == "0000 0000" {
        "00000001"
    } else {
        "00000000"
    };
    let out = enter(&db, &addr, wrong);
    let err = String::from_utf8_lossy(&out.stderr).into_owned();
    assert_eq!(out.status.code(), Some(4), "{err}");
    assert!(err.contains("wrong code"), "{err}");
    let second = code(&show);
    assert_ne!(first, second);

    let out = enter(&db, &addr, &second.replace(' ', "-"));
    let b_err = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(out.status.success(), "{b_err}");
    assert!(String::from_utf8_lossy(&out.stdout).contains("paired with Alpha"));
    let (_, l) = show.recv(WAIT).unwrap();
    assert!(
        String::from_utf8(l)
            .unwrap()
            .starts_with("paired with Beta")
    );
    let a_err = show.err_text();
    assert!(show.wait().success());
    for text in [&a_err, &b_err] {
        for c in [&first, &second] {
            assert!(!text.contains(c.as_str()), "a code was logged:\n{text}");
            assert!(
                !text.contains(&c.replace(' ', "")),
                "a code was logged:\n{text}"
            );
        }
    }

    // Not a code: refused before anything is dialed.
    let out = enter(&db, &addr, "1234 567");
    assert_eq!(out.status.code(), Some(1));
}

#[test]
fn the_link_is_never_logged_and_not_printed_to_a_pipe() {
    let t = tempfile::tempdir().unwrap();
    let (da, db) = (t.path().join("a"), t.path().join("b"));

    // stdout is a pipe and no --print-link: nothing on stdout, nothing secret on stderr.
    let mut cmd = nibble(&da, "Alpha", "pc");
    cmd.args(["-vvv", "pair", "show"]);
    let show = Proc::spawn(cmd, b'\n');
    show.wait_err("is not printed");
    assert!(show.recv(Duration::from_millis(300)).is_none());
    let st = show.terminate();
    assert_eq!(st.code(), Some(130));

    // A full pairing at the highest log level on both sides: neither stderr has the link
    // or its secret.
    let mut show_cmd = nibble(&da, "Alpha", "pc");
    show_cmd.args(["-vvv", "pair", "show", "--print-link", "--no-qr"]);
    let show = Proc::spawn(show_cmd, b'\n');
    let (_, l) = show.recv(WAIT).unwrap();
    let link = String::from_utf8(l).unwrap();
    let secret = link
        .split(['&', '?'])
        .find_map(|kv| kv.strip_prefix("s="))
        .expect("s=")
        .to_owned();
    assert!(secret.len() >= 20);
    let mut cmd = nibble(&db, "Beta", "pc");
    cmd.args(["-vvv", "pair", "-"]);
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    writeln!(child.stdin.take().unwrap(), "{link}").unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    let b_err = String::from_utf8_lossy(&out.stderr).into_owned();
    std::thread::sleep(Duration::from_millis(500));
    let a_err = show.err_text();
    show.wait();
    for (who, text) in [("A", &a_err), ("B", &b_err)] {
        assert!(!text.contains(&secret), "{who} logged the secret:\n{text}");
        assert!(!text.contains("nibble://"), "{who} logged a link:\n{text}");
    }
    assert!(!String::from_utf8_lossy(&out.stdout).contains(&secret));

    // A bad link is reported without echoing it.
    let mut cmd = nibble(&db, "Beta", "pc");
    cmd.args(["pair", "-"]);
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    writeln!(
        child.stdin.take().unwrap(),
        "nibble://pair?v=1&pk=SECRETSECRETSECRET"
    )
    .unwrap();
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(!String::from_utf8_lossy(&out.stderr).contains("SECRETSECRET"));
}

#[test]
fn identity_prints_the_ids() {
    let t = tempfile::tempdir().unwrap();
    let d = t.path().join("a");
    let mut out = String::new();
    nibble(&d, "Alpha", "phone")
        .arg("identity")
        .stdout(Stdio::piped())
        .spawn()
        .unwrap()
        .stdout
        .unwrap()
        .read_to_string(&mut out)
        .unwrap();
    assert!(
        out.contains("device id:") && out.contains("kind:         phone"),
        "{out}"
    );
    let fp = out.lines().find(|l| l.starts_with("fingerprint:")).unwrap();
    assert_eq!(fp.split_whitespace().nth(1).unwrap().split('-').count(), 8);
    assert!(!out.contains("(not chosen yet)"), "{out}");
}

#[test]
fn files_are_sent_asked_for_and_refused() {
    let t = tempfile::tempdir().unwrap();
    let (da, db) = (t.path().join("a"), t.path().join("b"));
    let inbox = t.path().join("inbox");
    std::fs::create_dir(&inbox).unwrap();
    let (one, two) = (t.path().join("one.txt"), t.path().join("two.bin"));
    std::fs::write(&one, "first").unwrap();
    std::fs::write(&two, vec![5; 3_000_000]).unwrap();
    pair(&da, "Alpha", &db, "Beta", "pc", &[]);
    let run = ["run", "--save-files", inbox.to_str().unwrap()];
    let send = |paths: &[&Path]| {
        let mut c = nibble(&da, "Alpha", "pc");
        c.args(["send-file", "beta"]).args(paths);
        Proc::spawn(c, b'\n')
    };
    let set = |access: &str| {
        let mut c = nibble(&db, "Beta", "pc");
        let out = c.args(["files", "alpha", access]).output().unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), access);
        assert_eq!(json_peers(&db)[0]["files"], access);
    };

    let b = run_peer(&db, "Beta", "pc", &run);
    let s = send(&[&one, &two]);
    s.wait_err("sent two.bin");
    assert!(s.wait().success());
    b.wait_err("received two.bin");
    assert_eq!(
        std::fs::read(inbox.join("two.bin")).unwrap().len(),
        3_000_000
    );
    // A folder is not a file.
    let s = send(&[&one, t.path()]);
    s.wait_err("not sent: file 2: the file cannot be read");
    assert_eq!(s.wait().code(), Some(1));
    assert!(b.terminate().success());

    set("ask");
    let mut b = run_peer(&db, "Beta", "pc", &run);
    for (answer, code) in [("n", 1), ("y", 0)] {
        let s = send(&[&one]);
        b.wait_err("Alpha wants to send 1 KiB: one.txt");
        b.err.lock().unwrap().clear();
        b.line(answer);
        assert_eq!(s.wait().code(), Some(code));
    }
    assert_eq!(std::fs::read(inbox.join("one (1).txt")).unwrap(), b"first");
    assert!(b.terminate().success());

    set("off");
    let b = run_peer(&db, "Beta", "pc", &run);
    let s = send(&[&one]);
    s.wait_err("does not accept files from this device");
    assert_eq!(s.wait().code(), Some(1));
    assert!(b.terminate().success());
    assert_eq!(std::fs::read_dir(&inbox).unwrap().count(), 3);
}

#[test]
fn shared_folders_are_browsed_and_copied_from() {
    // Without the usual leading dot: nothing in a hidden folder can be shared.
    let t = tempfile::Builder::new()
        .prefix("nibble-cli-")
        .tempdir()
        .unwrap();
    let (da, db) = (t.path().join("a"), t.path().join("b"));
    let (inbox, share) = (t.path().join("inbox"), t.path().join("Docs"));
    std::fs::create_dir(&inbox).unwrap();
    std::fs::create_dir_all(share.join("sub")).unwrap();
    std::fs::write(share.join("one.txt"), "first").unwrap();
    std::fs::write(share.join("sub/two.bin"), vec![5; 300_000]).unwrap();
    std::fs::write(share.join(".hidden"), "x").unwrap();
    pair(&da, "Alpha", &db, "Beta", "pc", &[]);
    let out = |dir: &Path, name: &str, args: &[&str]| {
        let out = nibble(dir, name, "pc").args(args).output().unwrap();
        let text = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
        (out.status.code(), text(&out.stdout), text(&out.stderr))
    };
    let a = |args: &[&str]| out(&da, "Alpha", args);
    let b = |args: &[&str]| out(&db, "Beta", args);
    let path = share.to_str().unwrap();
    assert_eq!(a(&["share", "add", path]).0, Some(0));
    let data = da.to_str().unwrap();
    let refused = a(&["share", "add", data]);
    assert!(refused.0 == Some(1) && refused.2.contains("belongs to"));
    assert!(a(&["share", "list"]).1.contains("Docs"));
    assert_eq!(a(&["share", "with", "beta"]).1.trim(), "off");

    let run = run_peer(&da, "Alpha", "pc", &["run"]);
    let no = b(&["browse", "alpha"]);
    assert!(no.0 == Some(1) && no.2.contains("does not share folders"));
    assert!(run.terminate().success());
    assert_eq!(a(&["share", "with", "beta", "on"]).1.trim(), "on");
    assert_eq!(json_peers(&da)[0]["browse"], true);

    let run = run_peer(&da, "Alpha", "pc", &["run"]);
    assert!(b(&["browse", "alpha"]).1.contains("Docs"));
    let list = b(&["browse", "alpha", "Docs"]).1;
    assert!(list.contains("one.txt") && list.contains("sub") && !list.contains("hidden"));
    assert!(b(&["browse", "alpha", "Docs", "sub"]).1.contains("300000"));
    assert_eq!(b(&["browse", "alpha", "Docs", ".."]).0, Some(1));
    let to = ["--save-files", inbox.to_str().unwrap()];
    let copy = |args: &[&str]| b(&[&["copy-from", "alpha", "Docs"], args, &to].concat());
    assert_eq!(copy(&["one.txt"]).0, Some(0));
    assert_eq!(copy(&["two.bin", "--in", "sub"]).0, Some(0));
    assert_eq!(copy(&["missing"]).0, Some(1));
    assert_eq!(std::fs::read(inbox.join("one.txt")).unwrap(), b"first");
    assert_eq!(std::fs::read(inbox.join("two.bin")).unwrap().len(), 300_000);
    assert!(run.terminate().success());
    let away = t.path().join("away");
    std::fs::rename(&share, &away).unwrap();
    assert!(a(&["share", "list"]).1.contains("(not available)"));
    std::fs::rename(&away, &share).unwrap();
    assert!(!a(&["share", "list"]).1.contains("(not available)"));
    assert_eq!(a(&["share", "remove", "Docs"]).0, Some(0));
    assert!(a(&["share", "list"]).1.is_empty());
}

/// The modes of `nibble clip`: what is copied stays here for a peer set to `manual`, what is
/// sent by hand goes, and what an asking device gets is only reported until it is taken.
#[test]
fn clip_modes_by_hand_and_ask() {
    let t = tempfile::tempdir().unwrap();
    let (da, db) = (t.path().join("a"), t.path().join("b"));
    pair(&da, "Alpha", &db, "Beta", "pc", &[]);
    let clip = |dir: &Path, name: &str, peer: &str, args: &[&str]| {
        let out = nibble(dir, name, "pc")
            .args(["clip", peer])
            .args(args)
            .output()
            .unwrap();
        (out.status.success(), String::from_utf8(out.stdout).unwrap())
    };
    let shown = |send: &str, receive: &str| (true, format!("send: {send}\nreceive: {receive}\n"));
    assert_eq!(clip(&da, "Alpha", "Beta", &[]), shown("auto", "auto"));
    let manual = clip(&da, "Alpha", "Beta", &["--send", "manual"]);
    assert_eq!(manual, shown("manual", "auto"));
    let ask = clip(&db, "Beta", "Alpha", &["--receive", "ask"]);
    assert_eq!(ask, shown("auto", "ask"));
    assert!(!clip(&da, "Alpha", "Beta", &["--send", "ask"]).0);
    assert_eq!(clip(&da, "Alpha", "Beta", &[]), shown("manual", "auto"));

    let b = run_peer(&db, "Beta", "pc", &["run", "--stdin"]);
    let mut a = run_peer(&da, "Alpha", "pc", &["run", "--stdin"]);
    a.wait_err("connected");
    b.wait_err("connected");
    a.line("only-copied");
    std::thread::sleep(Duration::from_secs(1));
    assert!(a.terminate().success());

    let mut a = run_peer(&da, "Alpha", "pc", &["run", "--stdin", "--by-hand"]);
    a.wait_err("connected");
    a.line("sent-by-hand");
    b.wait_err("waiting: text from Alpha, 12 bytes [");
    assert!(b.recv(Duration::from_millis(500)).is_none());
    let log = b.err_text();
    assert_eq!(log.matches("waiting:").count(), 1, "{log}");
    assert!(!log.contains("by-hand") && !log.contains("only-copied"));
    assert!(b.terminate().success());

    let b = run_peer(&db, "Beta", "pc", &["run", "--take"]);
    b.wait_err("connected");
    a.line("taken");
    let (_, got) = b.recv(WAIT).expect("the taken item");
    assert_eq!(got, b"taken");
    b.wait_err("waiting: text from Alpha, 5 bytes [");
    assert!(a.terminate().success());
    assert!(b.terminate().success());
}
