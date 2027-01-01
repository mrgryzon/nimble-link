// SPDX-License-Identifier: GPL-3.0-or-later
//! Pure text: names from other devices and the words of the window (as in the Android app).

use gtk::glib;

use crate::client::{Error, Kind, PeerState};

const MAX_NAME_CHARS: usize = 64;
const MAX_DETAIL_CHARS: usize = 200;
/// The daemon's limit for this computer's name.
const MAX_NAME_BYTES: usize = 64;

// The same set as the Android app (`Pairing.kt`): controls (and so newlines), bidi,
// zero-width, and the line and paragraph separators.
fn hidden(c: char) -> bool {
    c.is_control()
        || matches!(c,
            '\u{061c}' | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}'
            | '\u{2060}'..='\u{2064}' | '\u{2066}'..='\u{2069}' | '\u{feff}')
}

fn clean(s: &str, max: usize) -> String {
    let kept: String = s.chars().filter(|&c| !hidden(c)).take(max).collect();
    kept.trim().to_owned()
}

/// The word for a kind of device.
pub fn kind_name(kind: Kind) -> &'static str {
    match kind {
        Kind::Phone => "Phone",
        Kind::Tablet => "Tablet",
        Kind::Desktop => "Computer",
        Kind::Laptop => "Laptop",
        Kind::Unknown => "Device",
    }
}

/// A name from another device, safe to show (still not as markup). The kind when nothing
/// visible is left.
pub fn device_name(name: &str, kind: Kind) -> String {
    let name = clean(name, MAX_NAME_CHARS);
    if name.is_empty() {
        kind_name(kind).to_owned()
    } else {
        name
    }
}

/// A new name for this computer as typed, if the daemon takes it unchanged.
pub fn new_name(typed: &str) -> Result<String, &'static str> {
    let name: String = typed.chars().filter(|&c| !hidden(c)).collect();
    let name = name.trim();
    if name.is_empty() {
        Err("Enter a name.")
    } else if name.len() > MAX_NAME_BYTES {
        // The daemon would cut it off without a word.
        Err("The name is too long: 64 letters at most, fewer with accents or emoji.")
    } else {
        Ok(name.to_owned())
    }
}

/// The size limit as typed (KiB), in bytes.
pub fn text_cap(typed: &str) -> Result<u32, &'static str> {
    typed
        .trim()
        .parse::<u32>()
        .ok()
        .filter(|kib| (1..=1024).contains(kib))
        .map(|kib| kib * 1024)
        .ok_or("Enter a whole number from 1 to 1024.")
}

/// The name of a file, safe to show as plain text on one line. Cut in the middle if it is very
/// long, so that the extension stays (a narrow label cuts it further, also in the middle).
pub fn file_name(name: &str, max: usize) -> String {
    let kept: Vec<char> = name.chars().filter(|&c| !hidden(c)).collect();
    if kept.len() <= max {
        return kept.into_iter().collect();
    }
    let head = max.saturating_sub(1) / 2;
    let tail = max.saturating_sub(1) - head;
    let mut out: String = kept[..head].iter().collect();
    out.push('…');
    out.extend(&kept[kept.len() - tail..]);
    out
}

/// The text of another device, safe to show as plain text: its lines and tabs stay. At most
/// `lines` lines and `chars` characters; true if that is not all of it.
pub fn clip_text(text: &str, chars: usize, lines: usize) -> (String, bool) {
    let mut out = String::new();
    let (mut count, mut line, mut last) = (0, 1, ' ');
    for c in text.chars() {
        let c = match c {
            // The second half of "\r\n".
            '\n' if last == '\r' => {
                last = c;
                continue;
            }
            '\n' | '\r' | '\u{2028}' | '\u{2029}' => {
                last = c;
                '\n'
            }
            _ => {
                last = c;
                if c != '\t' && hidden(c) {
                    continue;
                }
                c
            }
        };
        if count >= chars || (c == '\n' && line >= lines) {
            return (out, true);
        }
        out.push(c);
        count += 1;
        line += usize::from(c == '\n');
    }
    (out, false)
}

/// The address if the whole text is one web link, and nothing in it is out of sight.
pub fn link(text: &str) -> Option<&str> {
    let text = text.trim();
    if text.len() > 2048 || text.chars().any(|c| c.is_whitespace() || hidden(c)) {
        return None;
    }
    let uri = glib::Uri::parse(text, glib::UriFlags::NONE).ok()?;
    let web = ["http", "https"].contains(&uri.scheme().to_ascii_lowercase().as_str());
    (web && uri.host().is_some_and(|h| !h.is_empty())).then_some(text)
}

/// A size as the daemon's notifications say it.
pub fn size(bytes: u64) -> String {
    glib::format_size(bytes).into()
}

/// A time of day in local time, e.g. "14:05"; empty for 0.
pub fn clock(unix: u64) -> String {
    i64::try_from(unix)
        .ok()
        .filter(|&t| t > 0)
        .and_then(|t| glib::DateTime::from_unix_local(t).ok())
        .and_then(|d| d.format("%H:%M").ok())
        .map_or_else(String::new, Into::into)
}

/// A message of the daemon (not of a failed call), safe to show.
pub fn detail(message: &str) -> String {
    clean(message, MAX_DETAIL_CHARS)
}

/// Title and explanation when the user stopped (`stopped`) or refused (`denied`) the clipboard
/// access, by the daemon's `BackendState`.
pub fn no_access(backend_state: &str) -> Option<(&'static str, &'static str)> {
    match backend_state {
        "stopped" => Some((
            "Clipboard sync was stopped",
            "Sharing was stopped on this computer. Nothing is sent or received until you allow \
             it again. A switch in the settings says if the next login does that too.",
        )),
        "denied" => Some((
            "Clipboard access was not allowed",
            "Nothing is sent or received until you allow it. When GNOME asks, turn on “Allow \
             Remote Interaction” and press “Share”.",
        )),
        _ => None,
    }
}

pub fn peer_state(state: PeerState) -> &'static str {
    match state {
        PeerState::Connected => "Connected",
        PeerState::Unconfirmed => "Waiting for the other device",
        PeerState::Offline => "Not connected",
    }
}

/// How long ago `then` (Unix seconds, 0: never) was.
pub fn last_seen(now: u64, then: u64) -> String {
    const MINUTE: u64 = 60;
    const HOUR: u64 = 60 * MINUTE;
    const DAY: u64 = 24 * HOUR;
    let ago = |n: u64, unit: &str| {
        let s = if n == 1 { "" } else { "s" };
        format!("{n} {unit}{s} ago")
    };
    // A clock that was set back reads as "just now".
    match now.saturating_sub(then) {
        _ if then == 0 => "Never".into(),
        d if d < MINUTE => "Just now".into(),
        d if d < HOUR => ago(d / MINUTE, "minute"),
        d if d < DAY => ago(d / HOUR, "hour"),
        d if d < 30 * DAY => ago(d / DAY, "day"),
        _ => date(then),
    }
}

/// Under the icon on a device's page.
pub fn device_state(state: PeerState, now: u64, seen: u64) -> String {
    if state != PeerState::Offline || seen == 0 {
        return peer_state(state).into();
    }
    let seen = last_seen(now, seen);
    // Long ago it is a day, not a distance.
    if seen.ends_with("ago") || seen == "Just now" {
        format!("Last seen {}", seen.to_lowercase())
    } else {
        format!("Last seen on {seen}")
    }
}

/// A day in local time, e.g. "3 March 2026"; "Unknown" for 0.
pub fn date(unix: u64) -> String {
    i64::try_from(unix)
        .ok()
        .filter(|&t| t > 0)
        .and_then(|t| glib::DateTime::from_unix_local(t).ok())
        .and_then(|d| d.format("%-d %B %Y").ok())
        .map_or_else(|| "Unknown".into(), Into::into)
}

/// Title and explanation when nothing is listening, by the daemon's `Silent`.
pub fn silent(silent: &str) -> Option<(&'static str, &'static str)> {
    match silent {
        "waiting-for-device" => Some((
            "Waiting for a paired device",
            "This computer is silent until a paired device announces itself on this network.",
        )),
        "network-not-chosen" => Some((
            "This network is not chosen",
            "This computer is silent here: nothing is announced, sent or received.",
        )),
        _ => None,
    }
}

/// The line under the "Sync" switch.
pub fn sync_status(paused: bool, backend_state: &str, silent: &str, connected: usize) -> String {
    if let (false, Some((title, _))) = (paused, self::silent(silent)) {
        return title.into();
    }
    match (paused, backend_state, connected) {
        (true, ..) => "Paused".into(),
        (_, "unavailable", _) => "Clipboard not available".into(),
        (_, "stopped", _) => "Stopped".into(),
        (_, "denied", _) => "Clipboard access not allowed".into(),
        (_, "disabled", _) => "Clipboard is turned off".into(),
        (_, "connecting", _) => "Waiting for the clipboard…".into(),
        (.., 0) => "No device connected".into(),
        (.., 1) => "Syncing with 1 device".into(),
        (.., n) => format!("Syncing with {n} devices"),
    }
}

const FAILED: &str = "Pairing did not finish. Try again with a new code.";

/// Why an attempt with a link failed: the daemon's message, in the app's words.
pub fn link_failure(reason: &str) -> &'static str {
    // The messages of `PairFailure` in the core, by their start.
    const WORDS: [(&str, &str); 12] = [
        ("not a valid pairing link", INVALID_LINK),
        ("this is this device's own", OWN_LINK),
        (
            "the other device is not on this network",
            "The other device is not on this network. Connect both to the same network.",
        ),
        (
            "could not reach",
            "Cannot connect. Check that both devices are on the same network and that the other \
             one still shows its code.",
        ),
        (
            "the device that answered is not",
            "Another device answered. Use a new code.",
        ),
        (
            "the other device refused",
            "The other device refused. Use a new code.",
        ),
        ("the other device could not be verified", BAD_ANSWER),
        ("the other device sent an invalid answer", BAD_ANSWER),
        (
            "the other device did not answer in time",
            "The other device took too long. Try again with a new code.",
        ),
        (
            "the connection to the other device was lost",
            CONNECTION_LOST,
        ),
        ("could not save", NOT_SAVED),
        ("pairing cancelled", "Pairing was cancelled."),
    ];
    WORDS
        .iter()
        .find(|(start, _)| reason.starts_with(start))
        .map_or(FAILED, |(_, words)| words)
}

/// Why pairing with our code failed: the reason of the daemon's `failed` event.
pub fn code_failure(reason: &str) -> &'static str {
    match reason {
        "Timeout" => "The other device took too long. Try again with a new code.",
        "ConnectionLost" => CONNECTION_LOST,
        "StoreFailed" => NOT_SAVED,
        "Cancelled" => "Pairing was cancelled.",
        _ => FAILED,
    }
}

const INVALID_LINK: &str = "This is not a valid pairing link. Copy it again.";
const OWN_LINK: &str = "This is this computer's own link. Use it on the other device.";
const BAD_ANSWER: &str =
    "The other device did not answer as expected. Update both and use a new code.";
const CONNECTION_LOST: &str = "The connection broke. Try again with a new code.";
const NOT_SAVED: &str = "The device could not be saved. Check the free space and try again.";

/// The digits of a code as typed or pasted: eight at most.
pub fn code_digits(typed: &str) -> String {
    typed.chars().filter(char::is_ascii_digit).take(8).collect()
}

/// Digits in groups of four, as a code is shown.
pub fn code_grouped(digits: &str) -> String {
    let mut out = String::with_capacity(digits.len() + 1);
    for (i, c) in digits.chars().enumerate() {
        if i == 4 {
            out.push(' ');
        }
        out.push(c);
    }
    out
}

/// The countdown of the lockout.
pub fn code_locked(seconds: u64) -> String {
    if seconds == 0 {
        "Too many wrong codes. You can show a new code now.".into()
    } else {
        format!("Too many wrong codes. You can show a new code in {seconds} s")
    }
}

/// Why an attempt with a code failed: the daemon's message, in plain words.
pub fn code_attempt_failure(reason: &str) -> &'static str {
    // As in `link_failure`; the rest of the reasons are the same as for a link.
    const WORDS: [(&str, &str); 6] = [
        (
            "wrong code",
            "Wrong code. The other device shows a new one now.",
        ),
        (
            "the other device no longer accepts this code",
            "This code is no longer valid. Type the one the other device shows now.",
        ),
        (
            "the other device does not accept a code",
            "The other device takes no code now: choose Show 8-digit code there, or update \
             Nibble Link on it.",
        ),
        (
            "could not reach",
            "Cannot reach the other device: check that it shows a code and is on the same \
             network.",
        ),
        ("this is this device's own", OWN_ADDRESS),
        (
            "the other device refused",
            "The other device refused: show a new code there and try again.",
        ),
    ];
    WORDS
        .iter()
        .find(|(start, _)| reason.starts_with(start))
        .map_or_else(|| link_failure(reason), |(_, words)| words)
}

const OWN_ADDRESS: &str = "That is this computer's own address. Enter the other device's.";

/// An address that was typed by hand, if it is one.
pub const BAD_ADDRESS: &str = "Enter the address as the other device shows it, like \
    192.0.2.7:54650.";

/// Why `PairFromLink` or `OpenPairingWindow` was refused.
pub fn pairing_error(e: Error) -> &'static str {
    match e {
        Error::InvalidLink | Error::InvalidArgument => INVALID_LINK,
        Error::OwnLink => OWN_LINK,
        Error::InvalidAddress => BAD_ADDRESS,
        Error::InvalidCode => "Enter the 8 digits that the other device shows.",
        Error::PairingBusy => "Another pairing attempt is still running. Try again in a moment.",
        Error::NotRunning | Error::Failed => "Pairing cannot start. Check that the network is on.",
        _ => error(e),
    }
}

/// The countdown under a code.
pub fn valid_for(seconds: u64) -> String {
    let s = if seconds == 1 { "" } else { "s" };
    format!("Valid for {seconds} second{s}")
}

/// A failed action in plain words.
pub fn error(e: Error) -> &'static str {
    match e {
        Error::AccessDenied => "The background service refused: it belongs to another user",
        Error::NotRunning | Error::Unreachable => "The background service is not running",
        Error::Timeout => "The background service did not answer in time",
        Error::Paused => "Sync is off",
        Error::UnknownClip => "It is no longer there",
        Error::ClipboardUnavailable => "The clipboard is not available",
        _ => "That did not work",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_cleaned() {
        let name = |n| device_name(n, Kind::Phone);
        assert_eq!(name("Anna's phone"), "Anna's phone");
        assert_eq!(name("Zoë 📱"), "Zoë 📱");
        assert_eq!(
            name("<b>x</b>\u{202e}cod.exe\r\n\t\u{200b}\u{2028}!"),
            "<b>x</b>cod.exe!"
        );
        assert_eq!(name(""), "Phone");
        assert_eq!(name(" \n\u{feff}\u{2066} "), "Phone");
        assert_eq!(name(&"é".repeat(100)).chars().count(), 64);
        assert_eq!(device_name("\0", Kind::Unknown), "Device");
        assert_eq!(detail(&"x".repeat(1000)).len(), 200);
    }

    #[test]
    fn file_names() {
        assert_eq!(file_name("a\u{202e}fdp.exe\nb", 40), "afdp.exeb");
        let long = format!("{}.tar.gz", "x".repeat(300));
        let cut = file_name(&long, 40);
        assert_eq!(cut.chars().count(), 40);
        assert!(cut.starts_with("xx") && cut.contains('…') && cut.ends_with("x.tar.gz"));
    }

    #[test]
    fn text_of_another_device() {
        let shown = |t: &str| clip_text(t, 100, 4).0;
        assert_eq!(
            shown("a\r\nb\rc\u{2028}\td\u{202e}\u{0}\u{200b}<i>"),
            "a\nb\nc\n\td<i>"
        );
        assert_eq!(
            clip_text("1\n2\n3\n4\n5", 100, 4),
            ("1\n2\n3\n4".into(), true)
        );
        assert!(!clip_text("1\n2\n3\n4", 100, 4).1);
        assert_eq!(clip_text(&"é".repeat(50), 10, 4), ("é".repeat(10), true));
        assert_eq!(clip_text("abc", 3, 1), ("abc".into(), false));
    }

    #[test]
    fn only_a_whole_web_link_can_be_opened() {
        for ok in ["https://example.org/a?b=1#c", " HTTP://192.0.2.1:8/ \n"] {
            assert_eq!(link(ok), Some(ok.trim()), "{ok}");
        }
        for bad in [
            "see https://example.org",
            "https://example.org https://example.net",
            "file:///etc/passwd",
            "javascript:alert(1)",
            "nibble://pair?x=1",
            "https://",
            "https://exa\u{202e}mple.org",
            "example.org",
        ] {
            assert_eq!(link(bad), None, "{bad}");
        }
    }

    #[test]
    fn typed_values() {
        assert_eq!(new_name("  Desk\u{202e} PC\n"), Ok("Desk PC".into()));
        assert!(new_name(" \u{200b} ").is_err());
        assert_eq!(new_name(&"x".repeat(64)).map(|n| n.len()), Ok(64));
        assert!(new_name(&"x".repeat(65)).is_err());
        assert!(new_name(&"é".repeat(33)).is_err());
        assert_eq!(text_cap(" 64 "), Ok(65_536));
        assert_eq!(text_cap("1024"), Ok(1 << 20));
        for bad in ["", "0", "1025", "1.5", "-1", "many", "99999999999"] {
            assert!(text_cap(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn times() {
        let now = 1_800_000_000;
        let seen = |ago| last_seen(now, now - ago);
        assert_eq!(last_seen(now, 0), "Never");
        assert_eq!(seen(0), "Just now");
        assert_eq!(last_seen(now, now + 500), "Just now");
        assert_eq!(seen(60), "1 minute ago");
        assert_eq!(seen(59 * 60), "59 minutes ago");
        assert_eq!(seen(3600), "1 hour ago");
        assert_eq!(seen(23 * 3600), "23 hours ago");
        assert_eq!(seen(86_400), "1 day ago");
        assert_eq!(seen(29 * 86_400), "29 days ago");
        assert_eq!(seen(30 * 86_400), date(now - 30 * 86_400));
        assert!(date(now).ends_with("2027"), "{}", date(now));
        assert_eq!(date(0), "Unknown");
        assert_eq!(date(u64::MAX), "Unknown");
    }

    #[test]
    fn device_states() {
        let now = 1_800_000_000;
        let offline = |seen| device_state(PeerState::Offline, now, seen);
        assert_eq!(device_state(PeerState::Connected, now, 5), "Connected");
        assert_eq!(offline(0), "Not connected");
        assert_eq!(offline(now), "Last seen just now");
        assert_eq!(offline(now - 86_400), "Last seen 1 day ago");
        let long_ago = now - 40 * 86_400;
        assert_eq!(
            offline(long_ago),
            format!("Last seen on {}", date(long_ago))
        );
    }

    #[test]
    fn pairing_failures() {
        assert_eq!(
            link_failure("not a valid pairing link (bad_key)"),
            INVALID_LINK
        );
        assert_eq!(
            link_failure("could not reach the other device; is its pairing code still shown?"),
            link_failure("could not reach")
        );
        assert_ne!(link_failure("could not reach"), FAILED);
        assert_eq!(link_failure("something newer"), FAILED);
        assert_eq!(code_failure("Timeout").split(' ').next(), Some("The"));
        assert_eq!(code_failure("?"), FAILED);
        assert_eq!(valid_for(1), "Valid for 1 second");
        assert_eq!(valid_for(90), "Valid for 90 seconds");
    }

    #[test]
    fn codes() {
        for typed in ["12345678", "1234 5678", " 1234-5678\n", "1234567890"] {
            assert_eq!(code_digits(typed), "12345678", "{typed}");
        }
        assert_eq!(code_digits("a1b²"), "1");
        assert_eq!(code_grouped("1234"), "1234");
        assert_eq!(code_grouped("12345"), "1234 5");
        assert_eq!(code_grouped("12345678"), "1234 5678");
        assert!(code_locked(29).ends_with("in 29 s"));
        assert!(code_locked(0).ends_with("now."));
        // The daemon's messages (`PairFailure` in the core).
        for (reason, start) in [
            (
                "wrong code; use the new one the other device shows",
                "Wrong code.",
            ),
            (
                "the other device no longer accepts this code; use",
                "This code",
            ),
            (
                "the other device does not accept a code: it",
                "The other device takes",
            ),
            ("could not reach the other device; is", "Cannot reach"),
            ("this is this device's own pairing link", "That is this"),
            (
                "the other device refused pairing",
                "The other device refused",
            ),
            (
                "the other device did not answer in time",
                "The other device took",
            ),
        ] {
            assert!(code_attempt_failure(reason).starts_with(start), "{reason}");
        }
    }

    #[test]
    fn sync_line() {
        assert_eq!(sync_status(true, "unavailable", "", 2), "Paused");
        assert_eq!(
            sync_status(false, "unavailable", "", 2),
            "Clipboard not available"
        );
        assert_eq!(sync_status(false, "running", "", 0), "No device connected");
        assert_eq!(
            sync_status(false, "running", "network-not-chosen", 0),
            "This network is not chosen"
        );
        assert_eq!(
            sync_status(true, "running", "waiting-for-device", 0),
            "Paused"
        );
        assert_eq!(
            sync_status(false, "running", "", 1),
            "Syncing with 1 device"
        );
        assert_eq!(
            sync_status(false, "running", "", 2),
            "Syncing with 2 devices"
        );
    }
}
