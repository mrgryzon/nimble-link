// SPDX-License-Identifier: GPL-3.0-or-later
//! Where the one pairing attempt of the dialog stands, from the user's steps and the daemon's
//! updates. Updates are broadcast, so another program's pairing must not move it. Also which
//! devices that show a code are listed, and when to look for them.

use std::time::{Duration, Instant};

use crate::client::{FoundDevice, Kind, Update};
use crate::text;

/// What a failed attempt offers next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Again {
    /// A new QR code.
    Code,
    /// A new 8-digit code.
    Numeric,
    Link,
}

/// A device that was just paired.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Paired {
    pub id: String,
    /// Already cleaned for showing.
    pub name: String,
    pub own_key: String,
    pub its_key: String,
    /// `false`: stored here, not yet known to be stored there.
    pub confirmed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    /// We asked for a window.
    Opening,
    /// Our QR code is shown.
    Code,
    /// Our 8-digit code is shown; `renewed` after somebody typed a wrong one.
    Numeric {
        renewed: bool,
    },
    /// Three wrong codes: none can be shown until `until` (`None`: not yet known).
    Locked {
        until: Option<Instant>,
    },
    /// The list of devices that show a code, and the field for it. `busy` while we try one,
    /// `true` once the other device answered.
    Find {
        busy: Option<bool>,
        error: Option<&'static str>,
    },
    /// The user enters the other device's link.
    Entry {
        error: Option<&'static str>,
    },
    /// We use a link; `checking` once the other device answered.
    Connecting {
        checking: bool,
    },
    /// Another device uses our code.
    Checking,
    Paired(Paired),
    Failed {
        message: &'static str,
        again: Again,
    },
}

#[derive(Debug)]
pub struct Flow {
    step: Step,
    /// Our window shows an 8-digit code, not a QR code.
    numeric: bool,
    /// `window-opened` arrived since we asked: what follows is about our window.
    window_seen: bool,
    /// Our attempt with a link or code, once the daemon has named it.
    handle: Option<u64>,
    /// Updates of attempts that arrived before we knew which one is ours.
    held: Vec<Update>,
}

impl Default for Flow {
    fn default() -> Self {
        Self {
            step: Step::Entry { error: None },
            numeric: false,
            window_seen: false,
            handle: None,
            held: Vec::new(),
        }
    }
}

impl Flow {
    pub fn step(&self) -> &Step {
        &self.step
    }

    fn go(&mut self, step: Step) {
        self.step = step;
        self.window_seen = false;
        self.handle = None;
        self.held.clear();
    }

    /// We ask the daemon for a window.
    pub fn open(&mut self) {
        self.go(Step::Opening);
        self.numeric = false;
    }

    /// We ask for a window with an 8-digit code.
    pub fn open_numeric(&mut self) {
        self.go(Step::Opening);
        self.numeric = true;
    }

    /// The daemon answered with our link or code. `false`: it is of no use any more.
    pub fn opened(&mut self) -> bool {
        if self.step == Step::Opening {
            self.step = if self.numeric {
                Step::Numeric { renewed: false }
            } else {
                Step::Code
            };
        }
        matches!(self.step, Step::Code | Step::Numeric { .. })
    }

    /// The daemon answered that it shows no code for now.
    pub fn locked(&mut self) {
        if self.step == Step::Opening {
            self.step = Step::Locked { until: None };
        }
    }

    /// Our window has a new code. `false`: no code of ours is shown.
    pub fn new_code(&mut self) -> bool {
        let shown = matches!(self.step, Step::Numeric { .. });
        if shown {
            self.step = Step::Numeric { renewed: true };
        }
        shown
    }

    /// The list of devices that show a code.
    pub fn find(&mut self, error: Option<&'static str>) {
        self.go(Step::Find { busy: None, error });
    }

    /// We send a code to the daemon.
    pub fn try_code(&mut self) {
        self.go(Step::Find {
            busy: Some(false),
            error: None,
        });
    }

    pub fn enter_link(&mut self, error: Option<&'static str>) {
        self.go(Step::Entry { error });
    }

    /// We send a link to the daemon.
    pub fn connect(&mut self) {
        self.go(Step::Connecting { checking: false });
    }

    /// The daemon named our attempt. `true` if a held update moved the flow.
    pub fn started(&mut self, handle: u64) -> bool {
        if !self.attempting() {
            return false;
        }
        self.handle = Some(handle);
        let held = std::mem::take(&mut self.held);
        held.iter().fold(false, |moved, u| self.apply(u) | moved)
    }

    pub fn fail(&mut self, message: &'static str, again: Again) {
        self.go(Step::Failed { message, again });
    }

    fn attempting(&self) -> bool {
        matches!(
            self.step,
            Step::Connecting { .. } | Step::Find { busy: Some(_), .. }
        )
    }

    /// The daemon has something open for us, which leaving must cancel.
    pub fn active(&self) -> bool {
        self.attempting()
            || matches!(
                self.step,
                Step::Opening | Step::Code | Step::Numeric { .. } | Step::Checking
            )
    }

    /// The session with an unconfirmed device came up.
    pub fn confirm(&mut self, id: &str) -> bool {
        match &mut self.step {
            Step::Paired(p) if !p.confirmed && p.id == id => {
                p.confirmed = true;
                true
            }
            _ => false,
        }
    }

    /// Take an update; `false` if it changes nothing (or is not ours).
    pub fn apply(&mut self, u: &Update) -> bool {
        let next = if u.initiator {
            self.attempt(u)
        } else {
            self.window(u)
        };
        let Some(next) = next else { return false };
        self.step = next;
        true
    }

    fn attempt(&mut self, u: &Update) -> Option<Step> {
        if !self.attempting() {
            return None;
        }
        let code = matches!(self.step, Step::Find { .. });
        if self.handle.is_none() {
            self.held.push(u.clone());
            return None;
        }
        if u.handle != self.handle {
            return None;
        }
        match u.event.as_str() {
            "connected" | "authenticated" if code => Some(Step::Find {
                busy: Some(true),
                error: None,
            }),
            "connected" | "authenticated" => Some(Step::Connecting { checking: true }),
            "finished" if u.success == Some(true) => Some(paired(u)),
            // Back to the field, with the device still chosen.
            "finished" if code => Some(Step::Find {
                busy: None,
                error: Some(text::code_attempt_failure(
                    u.reason.as_deref().unwrap_or_default(),
                )),
            }),
            "finished" => Some(Step::Failed {
                message: text::link_failure(u.reason.as_deref().unwrap_or_default()),
                again: Again::Link,
            }),
            _ => None,
        }
    }

    fn window(&mut self, u: &Update) -> Option<Step> {
        if !matches!(
            self.step,
            Step::Opening
                | Step::Code
                | Step::Numeric { .. }
                | Step::Checking
                | Step::Locked { .. }
        ) {
            return None;
        }
        // The lockout is the daemon's, whoever asked for the window that failed.
        if let Some(seconds) = u.retry_in
            && u.event == "window-failed"
            && self.numeric
            && matches!(self.step, Step::Opening | Step::Locked { .. })
        {
            let until = Instant::now() + Duration::from_secs(seconds.into());
            return Some(Step::Locked { until: Some(until) });
        }
        if matches!(self.step, Step::Locked { .. }) {
            return None;
        }
        let reason = u.reason.as_deref().unwrap_or_default();
        let again = if self.numeric {
            Again::Numeric
        } else {
            Again::Code
        };
        let failed = |message| Some(Step::Failed { message, again });
        match u.event.as_str() {
            "window-opened" => {
                // The news of a window that ours replaces may still be on its way.
                let ours = if self.numeric { "code" } else { "link" };
                if u.method.as_deref().is_none_or(|m| m == ours) {
                    self.window_seen = true;
                }
                None
            }
            // Before our own window is there, updates are about an older or another one.
            _ if !self.window_seen => None,
            "authenticated" => Some(Step::Checking),
            "paired" => Some(paired(u)),
            "failed" => failed(text::code_failure(reason)),
            "window-failed" => failed("Pairing cannot start. Check that the network is on."),
            "window-closed" if reason == "Expired" => failed("The code expired."),
            "window-closed" if reason == "Failures" && self.numeric => {
                Some(Step::Locked { until: None })
            }
            "window-closed" if reason != "Paired" => failed("The code is closed."),
            _ => None,
        }
    }
}

fn paired(u: &Update) -> Step {
    let owned = |s: &Option<String>| text::detail(s.as_deref().unwrap_or_default());
    Step::Paired(Paired {
        id: u.peer_id.clone().unwrap_or_default(),
        name: text::device_name(u.peer_name.as_deref().unwrap_or_default(), Kind::Unknown),
        own_key: owned(&u.own_fingerprint),
        its_key: owned(&u.peer_fingerprint),
        confirmed: u.peer_confirmed != Some(false),
    })
}

/// The entry of the list that the user picked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Choice {
    Device(String),
    /// "Not in the list?": the user types the address.
    Address,
}

/// The devices that show a code, and which one is picked.
#[derive(Debug, Default)]
pub struct Devices {
    found: Vec<FoundDevice>,
    choice: Option<Choice>,
}

impl Devices {
    /// A new entry, or new data about one.
    pub fn add(&mut self, device: FoundDevice) {
        match self.found.iter_mut().find(|d| d.id == device.id) {
            Some(old) => *old = device,
            None => self.found.push(device),
        }
    }

    pub fn remove(&mut self, id: &str) {
        self.found.retain(|d| d.id != id);
    }

    /// We stopped looking: the daemon reports what it finds anew. The choice stays.
    pub fn forget_found(&mut self) {
        self.found.clear();
    }

    pub fn choose(&mut self, choice: Choice) {
        self.choice = Some(choice);
    }

    pub fn all(&self) -> &[FoundDevice] {
        &self.found
    }

    /// What is picked and still there.
    pub fn chosen(&self) -> Option<&Choice> {
        self.choice.as_ref().filter(|c| match c {
            Choice::Device(id) => self.found.iter().any(|d| d.id == *id),
            Choice::Address => true,
        })
    }

    /// A device was picked and is gone.
    pub fn lost(&self) -> bool {
        self.choice.is_some() && self.chosen().is_none()
    }

    /// Where to dial: the addresses of the one picked entry, or the typed one. `None`: nothing
    /// is picked, or the typed text is no `ip:port`.
    pub fn target(&self, typed: &str) -> Option<Vec<String>> {
        match self.chosen()? {
            Choice::Device(id) => {
                let device = self.found.iter().find(|d| d.id == *id)?;
                Some(device.addresses.clone())
            }
            Choice::Address => {
                let typed = typed.trim();
                typed.parse::<std::net::SocketAddr>().ok()?;
                Some(vec![typed.to_owned()])
            }
        }
    }
}

/// When to ask the daemon to look for devices: only while the list is on the screen, and again
/// before the daemon stops by itself.
#[derive(Debug, Default)]
pub struct Search {
    /// Looking; ask again then.
    again: Option<Instant>,
}

/// What to tell the daemon now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Turn {
    Start,
    Stop,
}

impl Search {
    /// Until the daemon has said for how long it looks.
    const RETRY: Duration = Duration::from_secs(30);

    pub fn poll(&mut self, wanted: bool, now: Instant) -> Option<Turn> {
        if !wanted {
            return self.again.take().map(|_| Turn::Stop);
        }
        if self.again.is_some_and(|t| now < t) {
            return None;
        }
        self.again = Some(now + Self::RETRY);
        Some(Turn::Start)
    }

    /// The daemon looks for `seconds` from `now`.
    pub fn lasts(&mut self, seconds: u32, now: Instant) {
        if self.again.is_some() {
            self.again = Some(now + Duration::from_secs(seconds.into()) / 2);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn window(event: &str, reason: &str) -> Update {
        Update {
            event: event.into(),
            reason: Some(reason.into()),
            ..Update::default()
        }
    }

    fn attempt(handle: u64, event: &str) -> Update {
        Update {
            initiator: true,
            handle: Some(handle),
            event: event.into(),
            success: Some(true),
            peer_confirmed: Some(false),
            peer_id: Some("p".into()),
            ..Update::default()
        }
    }

    #[test]
    fn only_our_window_moves_the_flow() {
        let mut flow = Flow::default();
        flow.open();
        // The end of an older window, before ours is there.
        assert!(!flow.apply(&window("window-closed", "Replaced")));
        assert!(!flow.apply(&window("paired", "")));
        assert!(!flow.apply(&window("window-opened", "")));
        assert!(flow.opened());
        assert_eq!(flow.step(), &Step::Code);
        assert!(!flow.apply(&window("refused", "Busy")));
        assert!(!flow.apply(&window("rejected", "AuthFailed")));
        // Attempts of others do not count.
        assert!(!flow.apply(&attempt(1, "finished")));
        // Another program opened a window.
        assert!(flow.apply(&window("window-closed", "Replaced")));
        assert!(matches!(
            flow.step(),
            Step::Failed {
                message: "The code is closed.",
                ..
            }
        ));
        assert!(!flow.active());
        assert!(!flow.apply(&window("paired", "")));
    }

    #[test]
    fn a_device_uses_our_code() {
        let mut flow = Flow::default();
        flow.open();
        flow.apply(&window("window-opened", ""));
        // Its progress may arrive before the reply with our link.
        assert!(flow.apply(&window("authenticated", "")));
        assert!(!flow.opened());
        assert!(flow.active());
        assert!(flow.apply(&window("paired", "")));
        assert!(!flow.apply(&window("window-closed", "Paired")));
        assert!(matches!(flow.step(), Step::Paired(p) if p.confirmed && p.name == "Device"));
    }

    fn opening(method: &str) -> Update {
        Update {
            method: Some(method.into()),
            ..window("window-opened", "")
        }
    }

    fn locked(seconds: u32) -> Update {
        Update {
            retry_in: Some(seconds),
            ..window("window-failed", "too many wrong codes")
        }
    }

    #[test]
    fn switching_between_the_codes_is_no_failure() {
        let mut flow = Flow::default();
        flow.open();
        flow.apply(&opening("link"));
        flow.opened();
        flow.open_numeric();
        // The news of the window that is being replaced.
        assert!(!flow.apply(&opening("link")));
        assert!(!flow.apply(&window("window-closed", "Replaced")));
        flow.apply(&opening("code"));
        assert!(flow.opened());
        assert_eq!(flow.step(), &Step::Numeric { renewed: false });
        assert!(flow.active());
        flow.open();
        assert!(!flow.apply(&window("window-closed", "Replaced")));
        flow.apply(&opening("link"));
        flow.opened();
        assert_eq!(flow.step(), &Step::Code);
    }

    #[test]
    fn wrong_codes_and_the_lockout() {
        let mut flow = Flow::default();
        // Only a shown code is renewed.
        assert!(!flow.new_code());
        flow.open_numeric();
        flow.apply(&opening("code"));
        flow.opened();
        assert!(!flow.apply(&window("rejected", "AuthFailed")));
        assert!(flow.new_code());
        assert_eq!(flow.step(), &Step::Numeric { renewed: true });
        assert!(flow.apply(&window("window-closed", "Failures")));
        assert_eq!(flow.step(), &Step::Locked { until: None });
        assert!(!flow.active());
        assert!(!flow.new_code());
        assert!(flow.apply(&locked(30)));
        assert!(matches!(flow.step(), Step::Locked { until: Some(_) }));
        // Asked again while locked: the signal may come before or after the reply.
        flow.open_numeric();
        assert!(flow.apply(&locked(20)));
        flow.locked();
        assert!(matches!(flow.step(), Step::Locked { until: Some(_) }));
        flow.open_numeric();
        flow.locked();
        assert!(flow.apply(&locked(20)));
        // A QR code works at once, and another's lockout is nothing to it.
        flow.open();
        assert!(!flow.apply(&locked(20)));
        flow.apply(&opening("link"));
        assert!(flow.opened());
    }

    #[test]
    fn a_failed_code_window() {
        let mut flow = Flow::default();
        flow.open_numeric();
        flow.apply(&opening("code"));
        flow.opened();
        assert!(flow.apply(&window("window-closed", "Expired")));
        assert!(matches!(
            flow.step(),
            Step::Failed {
                again: Again::Numeric,
                ..
            }
        ));
    }

    #[test]
    fn an_attempt_with_a_code() {
        let mut flow = Flow::default();
        flow.find(None);
        assert!(!flow.active());
        assert!(!flow.apply(&attempt(3, "finished")));
        flow.try_code();
        assert!(flow.active());
        assert!(!flow.apply(&attempt(3, "connected")));
        assert!(flow.started(3));
        assert!(matches!(
            flow.step(),
            Step::Find {
                busy: Some(true),
                ..
            }
        ));
        let wrong = Update {
            success: Some(false),
            reason: Some("wrong code; use the new one the other device shows".into()),
            ..attempt(3, "finished")
        };
        assert!(flow.apply(&wrong));
        assert_eq!(
            flow.step(),
            &Step::Find {
                busy: None,
                error: Some("Wrong code. The other device shows a new one now."),
            }
        );
        // Nothing is tried again by itself, and a late update changes nothing.
        assert!(!flow.active());
        assert!(!flow.apply(&wrong));
        flow.try_code();
        flow.started(4);
        assert!(flow.apply(&attempt(4, "finished")));
        assert!(matches!(flow.step(), Step::Paired(_)));
    }

    fn device(id: &str, address: &str) -> FoundDevice {
        FoundDevice {
            id: id.into(),
            name: "PC".into(),
            addresses: vec![address.into()],
            ..FoundDevice::default()
        }
    }

    #[test]
    fn the_list_of_devices() {
        let mut list = Devices::default();
        assert_eq!(list.target("192.0.2.9:1"), None, "nothing is picked");
        // The same name twice stays two entries.
        list.add(device("a", "192.0.2.1:1"));
        list.add(device("b", "192.0.2.2:1"));
        list.add(device("a", "192.0.2.3:1"));
        assert_eq!(list.all().len(), 2);
        list.choose(Choice::Device("a".into()));
        assert_eq!(list.target("192.0.2.9:1").unwrap(), ["192.0.2.3:1"]);
        list.remove("a");
        assert!(list.lost());
        assert_eq!(list.chosen(), None);
        assert_eq!(list.target(""), None, "no other entry's addresses");
        list.forget_found();
        list.add(device("a", "192.0.2.4:1"));
        assert_eq!(list.chosen(), Some(&Choice::Device("a".into())));
        list.choose(Choice::Address);
        assert!(!list.lost());
        assert_eq!(list.target(" 192.0.2.9:1 ").unwrap(), ["192.0.2.9:1"]);
        assert_eq!(list.target("[2001:db8::1]:1").unwrap(), ["[2001:db8::1]:1"]);
        for bad in ["", "192.0.2.9", "host:1", "192.0.2.9:x"] {
            assert_eq!(list.target(bad), None, "{bad}");
        }
    }

    #[test]
    fn looking_for_devices() {
        let start = Instant::now();
        let at = |seconds| start + Duration::from_secs(seconds);
        let mut search = Search::default();
        assert_eq!(search.poll(false, at(0)), None);
        assert_eq!(search.poll(true, at(0)), Some(Turn::Start));
        search.lasts(300, at(0));
        assert_eq!(search.poll(true, at(149)), None);
        assert_eq!(
            search.poll(true, at(150)),
            Some(Turn::Start),
            "again in time"
        );
        assert_eq!(search.poll(false, at(151)), Some(Turn::Stop));
        assert_eq!(search.poll(false, at(152)), None);
        // A late reply does not start it again.
        search.lasts(300, at(152));
        assert_eq!(search.poll(false, at(153)), None);
    }

    #[test]
    fn an_attempt_with_a_link() {
        let mut flow = Flow::default();
        flow.connect();
        // Held until the daemon names our attempt; another's is dropped then.
        assert!(!flow.apply(&attempt(7, "finished")));
        assert!(!flow.apply(&attempt(8, "connected")));
        assert!(flow.started(8));
        assert_eq!(flow.step(), &Step::Connecting { checking: true });
        assert!(!flow.apply(&attempt(7, "finished")));
        assert!(!flow.apply(&window("window-closed", "Cancelled")));
        assert!(flow.apply(&attempt(8, "finished")));
        assert!(matches!(flow.step(), Step::Paired(p) if !p.confirmed));
        assert!(!flow.confirm("other"));
        assert!(flow.confirm("p"));
        assert!(matches!(flow.step(), Step::Paired(p) if p.confirmed));
    }
}
