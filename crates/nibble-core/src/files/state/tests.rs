// SPDX-License-Identifier: GPL-3.0-or-later
//! The rules of 11, without a network or a disk.

use super::*;

const HOUR: u64 = 3600;

struct T {
    f: Files,
    now: Now,
}

fn peer(n: u8) -> DeviceId {
    DeviceId::from_bytes(&[n; 16]).unwrap()
}

struct Src;
impl FileSource for Src {
    fn open(&self) -> Result<Arc<dyn super::super::OpenFile>, FileError> {
        Err(FileError::Missing)
    }
}

fn info(name: &str, size: u64) -> Result<FileInfo, FileError> {
    Ok(FileInfo {
        name: name.into(),
        size,
        stamp: "1".into(),
    })
}

fn offer(n: u8, files: &[(&str, u64)]) -> FileOffer {
    FileOffer {
        offer_id: vec![n; 16],
        files: files
            .iter()
            .map(|(name, size)| FileEntry {
                name: (*name).into(),
                size: *size,
            })
            .collect(),
    }
}

impl T {
    /// Peers 1 (save), 2 (ask), 3 (off), connected.
    fn new() -> T {
        let mut t = Self::with(RecordsFile::default(), 1_000_000);
        for n in [1, 2, 3] {
            t.f.session_up(peer(n), (true, true), t.now);
        }
        t
    }

    fn with(records: RecordsFile, unix: u64) -> T {
        let now = Now {
            at: Instant::now(),
            unix,
        };
        let peers = [
            (peer(1), FileAccess::Save),
            (peer(2), FileAccess::Ask),
            (peer(3), FileAccess::Off),
        ];
        T {
            f: Files::new(
                Some("/in".into()),
                None,
                peers.into_iter(),
                records,
                Arc::new(AtomicU64::new(1)),
                now,
            ),
            now,
        }
    }

    fn later(&mut self, secs: u64) -> Vec<Out> {
        self.now.at += Duration::from_secs(secs);
        self.now.unix += secs;
        self.f.tick(self.now)
    }

    fn offer(&mut self, p: u8, o: &FileOffer) -> Vec<Out> {
        self.f.on_offer(peer(p), 9, o, self.now)
    }

    fn done(&mut self, job: &Receive, end: Received) -> Vec<Out> {
        self.f.received(job.peer, job.id, job.index, end, self.now)
    }

    fn reconnect(&mut self, p: u8) -> Vec<Out> {
        self.f.session_down(peer(p));
        self.f.session_up(peer(p), (true, true), self.now)
    }

    /// Offer `files` to peer `p`; its offer ID.
    fn send(&mut self, p: u8, files: &[(&str, u64)]) -> (TransferId, Vec<u8>, Vec<Out>) {
        let id = self.f.new_id();
        let sources = files.iter().map(|_| Arc::new(Src) as _).collect();
        let mut outs = self.f.send(id, peer(p), sources, self.now);
        let infos = files.iter().map(|(n, s)| info(n, *s)).collect();
        outs.extend(self.f.inspected(id, infos, self.now));
        let offer_id = offers(&outs).first().cloned().unwrap_or_default();
        (id, offer_id, outs)
    }

    fn request(&mut self, p: u8, offer: &[u8], index: u32, offset: u64) -> Vec<Out> {
        let r = FileRequest {
            offer_id: offer.to_vec(),
            index,
            offset,
            transfer_id: 1,
        };
        self.f.on_request(peer(p), 7, &r, self.now)
    }
}

fn answers(outs: &[Out]) -> Vec<Answer> {
    outs.iter()
        .filter_map(|o| match o {
            Out::Send(_, Body::FileAnswer(a)) => Answer::try_from(a.status).ok(),
            _ => None,
        })
        .collect()
}

fn dones(outs: &[Out]) -> Vec<(u32, Done)> {
    outs.iter()
        .filter_map(|o| match o {
            Out::Send(_, Body::FileDone(d)) => Some((d.index, Done::try_from(d.status).unwrap())),
            _ => None,
        })
        .collect()
}

fn offers(outs: &[Out]) -> Vec<Vec<u8>> {
    outs.iter()
        .filter_map(|o| match o {
            Out::Send(_, Body::FileOffer(o)) => Some(o.offer_id.clone()),
            _ => None,
        })
        .collect()
}

fn refused(outs: &[Out]) -> Option<ErrorCode> {
    outs.iter().find_map(|o| match o {
        Out::Refuse { code, .. } => Some(*code),
        _ => None,
    })
}

fn job(outs: Vec<Out>) -> Receive {
    job_opt(outs).expect("a file is asked for")
}

/// The job that was started. As most do, it gets as far as the unfinished file; see [`unmade`].
fn job_opt(outs: Vec<Out>) -> Option<Receive> {
    outs.into_iter().find_map(|o| match o {
        Out::Receive(r) => {
            r.created.store(true, Ordering::Relaxed);
            Some(r)
        }
        _ => None,
    })
}

/// The job does not get as far as the unfinished file.
fn unmade(job: Receive) -> Receive {
    job.created.store(false, Ordering::Relaxed);
    job
}

fn deleted(outs: &[Out]) -> Vec<String> {
    outs.iter()
        .filter_map(|o| match o {
            Out::Delete(l) => Some(l.iter().map(|l| l.name.clone())),
            _ => None,
        })
        .flatten()
        .collect()
}

fn asked(outs: &[Out]) -> Vec<TransferId> {
    outs.iter()
        .filter_map(|o| match o {
            Out::Event(FileEvent::Asked(t)) => Some(t.id),
            _ => None,
        })
        .collect()
}

#[allow(clippy::type_complexity)]
fn ended(outs: &[Out]) -> Option<(Vec<String>, Vec<(u32, FileFailure)>)> {
    outs.iter().find_map(|o| match o {
        Out::Event(FileEvent::Ended(t)) => match &t.phase {
            FilePhase::Ended { saved, failed } => Some((saved.clone(), failed.clone())),
            _ => None,
        },
        _ => None,
    })
}

fn stopped(j: &Receive) -> bool {
    j.stop.has_changed().is_err()
}

fn saved(name: &str) -> Received {
    Received::Saved(name.into())
}

#[test]
fn files_of_an_offer_are_asked_for_one_after_the_other() {
    let mut t = T::new();
    let o = offer(1, &[("a", 5), ("b", 0)]);
    let outs = t.offer(1, &o);
    assert_eq!(answers(&outs), [Answer::Accepted]);
    let j = job(outs);
    assert_eq!((j.index, j.size, j.folder.as_str()), (0, 5, "/in"));
    let outs = t.done(&j, saved("a (1)"));
    assert_eq!(dones(&outs), [(0, Done::Saved)]);
    let j = job(outs);
    assert_eq!(j.index, 1);
    let outs = t.done(&j, saved("b"));
    assert_eq!(dones(&outs), [(1, Done::Saved)]);
    let (names, failed) = ended(&outs).unwrap();
    assert_eq!(
        (names.as_slice(), failed.len()),
        (&["a (1)".into(), "b".into()][..], 0)
    );
    // Offered once more in the next session: told again, once, and not stored again.
    t.reconnect(1);
    let outs = t.offer(1, &o);
    assert_eq!(dones(&outs), [(0, Done::Saved), (1, Done::Saved)]);
    assert!(job_opt(outs).is_none());
    assert!(t.offer(1, &o).is_empty());
}

#[test]
fn one_bad_name_refuses_the_whole_offer() {
    let mut t = T::new();
    for (n, bad) in ["../a", "a\\b", "..", "", "a\n", "a\u{202e}b", "a\0"]
        .iter()
        .enumerate()
    {
        let outs = t.offer(1, &offer(n as u8, &[("good", 1), (bad, 1)]));
        assert_eq!(answers(&outs), [Answer::Invalid], "{bad:?}");
        assert!(job_opt(outs).is_none());
    }
    assert!(t.f.transfers.is_empty());
    let outs = t.offer(
        1,
        &FileOffer {
            offer_id: vec![1; 15],
            files: vec![],
        },
    );
    assert_eq!(refused(&outs), Some(ErrorCode::BadRequest));
}

#[test]
fn a_repeated_offer_with_another_list_changes_nothing() {
    let mut t = T::new();
    let j = job(t.offer(1, &offer(1, &[("a", 5)])));
    let outs = t.offer(1, &offer(1, &[("a", 6)]));
    assert_eq!(answers(&outs), [Answer::Invalid]);
    assert!(!stopped(&j));
    // The same ID from another peer is another offer.
    let outs = t.offer(2, &offer(1, &[("z", 6)]));
    assert_eq!(answers(&outs), [Answer::Waiting]);
    // Also after it is over.
    t.done(&j, saved("a"));
    assert_eq!(
        answers(&t.offer(1, &offer(1, &[("b", 5)]))),
        [Answer::Invalid]
    );
}

#[test]
fn offers_are_limited_per_peer() {
    let mut t = T::new();
    for n in 0..4 {
        assert_eq!(
            answers(&t.offer(1, &offer(n, &[("a", 1)]))),
            [Answer::Accepted]
        );
    }
    for n in 4..10 {
        assert_eq!(answers(&t.offer(1, &offer(n, &[("a", 1)]))), [Answer::Busy]);
    }
    assert_eq!(
        answers(&t.offer(1, &offer(10, &[("a", 1)]))),
        [Answer::RateLimited]
    );
    // A new session does not help, and another peer is not affected.
    t.reconnect(1);
    assert_eq!(
        answers(&t.offer(1, &offer(10, &[("a", 1)]))),
        [Answer::RateLimited]
    );
    assert_eq!(
        answers(&t.offer(2, &offer(10, &[("a", 1)]))),
        [Answer::Waiting]
    );
    t.later(2);
    // Now nothing was repeated in this session: an old offer makes room.
    let outs = t.offer(1, &offer(10, &[("a", 1)]));
    assert_eq!(answers(&outs), [Answer::Accepted]);
    assert!(ended(&outs).is_some());
    assert_eq!(t.f.of_peer(peer(1)).len(), 4);
}

#[test]
fn one_question_at_a_time_and_it_ends() {
    let mut t = T::new();
    let (o1, o2) = (offer(1, &[("a", 1)]), offer(2, &[("b", 1)]));
    let outs = t.offer(2, &o1);
    assert_eq!(answers(&outs), [Answer::Waiting]);
    let first = asked(&outs)[0];
    let outs = t.offer(2, &o2);
    assert_eq!(answers(&outs), [Answer::Waiting]);
    assert!(asked(&outs).is_empty());
    // A repeated offer does not ask again.
    t.reconnect(2);
    let outs = t.offer(2, &o1);
    assert_eq!(answers(&outs), [Answer::Waiting]);
    assert!(asked(&outs).is_empty());
    t.offer(2, &o2);
    let outs = t.f.answer(first, true, t.now);
    assert_eq!(answers(&outs), [Answer::Accepted]);
    let second = asked(&outs)[0];
    let j = job(outs);
    assert_eq!(j.id, first);
    let outs = t.later(301);
    assert_eq!(answers(&outs), [Answer::NoAnswer]);
    assert_eq!(ended(&outs).unwrap().1, [(0, FileFailure::NoAnswer)]);
    assert!(!t.f.transfers.contains_key(&second));
    assert!(!stopped(&j));
    // The answer stays the same.
    assert_eq!(answers(&t.offer(2, &o2)), [Answer::NoAnswer]);
    let id = asked(&t.offer(2, &offer(3, &[("c", 1)])))[0];
    assert_eq!(answers(&t.f.answer(id, false, t.now)), [Answer::Declined]);
}

#[test]
fn a_peer_that_may_not_send_is_refused() {
    let mut t = T::new();
    let outs = t.offer(3, &offer(1, &[("a", 1)]));
    assert_eq!(refused(&outs), Some(ErrorCode::NotNegotiated));
    assert!(t.f.transfers.is_empty());
    // "Do not accept" stops what is running and what waits, not what we send.
    let j = job(t.offer(1, &offer(1, &[("a", 1)])));
    t.offer(1, &offer(2, &[("b", 1)]));
    let (sent, ..) = t.send(1, &[("c", 1)]);
    let outs = t.f.set_access(peer(1), FileAccess::Off, t.now);
    assert!(stopped(&j));
    let cancels = outs
        .iter()
        .filter(|o| matches!(o, Out::Send(_, Body::FileCancel(c)) if !c.own))
        .count();
    assert_eq!(cancels, 2);
    assert_eq!(t.f.of_peer(peer(1)), [sent]);
    // Its unfinished file goes when the job has reported.
    let outs = t.done(&j, Received::Interrupted);
    assert_eq!(deleted(&outs), [j.partial]);
}

#[test]
fn unpairing_ends_everything_with_this_peer() {
    let mut t = T::new();
    let j = job(t.offer(1, &offer(1, &[("a", 1)])));
    let other = job_opt(t.offer(2, &offer(1, &[("a", 1)])));
    assert!(other.is_none());
    let (_, id, _) = t.send(1, &[("c", 1)]);
    let Some(Out::Serve(s)) = t.request(1, &id, 0, 0).into_iter().next() else {
        panic!("served");
    };
    t.f.peer_removed(peer(1), t.now);
    assert!(stopped(&j));
    assert!(s.stop.has_changed().is_err());
    assert!(t.f.of_peer(peer(1)).is_empty());
    assert_eq!(t.f.of_peer(peer(2)).len(), 1);
    let (_, r) = t.f.take_records().unwrap();
    assert!(r.open.is_empty() && r.over.is_empty());
    assert_eq!(r.leftovers.len(), 1);
    assert_eq!(deleted(&t.done(&j, Received::Interrupted)), [j.partial]);
}

#[test]
fn a_damaged_file_is_tried_once_more() {
    let mut t = T::new();
    let j = job(t.offer(1, &offer(1, &[("a", 1), ("b", 1)])));
    let outs = t.done(&j, Received::Corrupt);
    assert!(dones(&outs).is_empty());
    let j = job(outs);
    assert_eq!(j.index, 0);
    let outs = t.done(&j, Received::Corrupt);
    assert_eq!(dones(&outs), [(0, Done::Corrupt)]);
    assert_eq!(job(outs).index, 1);
}

#[test]
fn a_file_that_is_not_delivered_is_given_up() {
    let mut t = T::new();
    let mut j = job(t.offer(1, &offer(1, &[("a", 9), ("b", 1), ("c", 1)])));
    for _ in 0..2 {
        j = job(t.done(&j, Received::Lost(PullFailure::Stalled)));
        assert_eq!(j.index, 0);
    }
    let outs = t.done(&j, Received::Lost(PullFailure::Stalled));
    assert_eq!(dones(&outs), [(0, Done::Unavailable)]);
    assert_eq!(deleted(&outs), [j.partial.clone()]);
    // Refused by the sender: not again.
    let j = job(outs);
    let end = Received::Lost(PullFailure::Reset(StreamCode::NotAvailable));
    let outs = t.done(&j, end);
    assert_eq!(dones(&outs), [(1, Done::Unavailable)]);
    let j = job(outs);
    let outs = t.done(&j, Received::Failed(FileFailure::NoSpace));
    assert_eq!(dones(&outs), [(2, Done::NoSpace)]);
    assert_eq!(ended(&outs).unwrap().1.len(), 3);
}

#[test]
fn a_lost_connection_does_not_end_a_file() {
    let mut t = T::new();
    let o = offer(1, &[("a", 9)]);
    let mut j = job(t.offer(1, &o));
    for _ in 0..10 {
        t.f.session_down(peer(1));
        assert!(job_opt(t.done(&j, Received::Interrupted)).is_none());
        assert!(job_opt(t.f.session_up(peer(1), (true, true), t.now)).is_none());
        t.later(1);
        let again = job(t.offer(1, &o));
        assert_eq!(again.partial, j.partial);
        j = again;
    }
    t.f.session_down(peer(1));
    t.done(&j, Received::Interrupted);
    // A sender that does not repeat it has forgotten it.
    t.f.session_up(peer(1), (true, true), t.now);
    let outs = t.later(61);
    assert_eq!(ended(&outs).unwrap().1, [(0, FileFailure::Unavailable)]);
    assert_eq!(deleted(&outs), [j.partial]);
}

#[test]
fn accepted_offers_survive_a_restart_and_old_ones_are_cleaned_up() {
    let mut t = T::new();
    let o = offer(1, &[("a", 9), ("b", 9)]);
    let j = job(t.offer(1, &o));
    let j = job(t.done(&j, saved("a (3)")));
    t.offer(2, &o); // only asked: not remembered
    let (_, r) = t.f.take_records().unwrap();
    assert_eq!(r.open.len(), 1);

    let mut t = T::with(r.clone(), 1_000_000 + HOUR);
    t.f.session_up(peer(1), (true, true), t.now);
    let outs = t.offer(1, &o);
    assert_eq!(answers(&outs), [Answer::Accepted]);
    assert_eq!(dones(&outs), [(0, Done::Saved)]);
    let again = job(outs);
    assert_eq!((again.index, &again.partial), (1, &j.partial));
    let outs = t.done(&again, saved("b"));
    assert_eq!(ended(&outs).unwrap().0, ["a (3)", "b"]);

    // A day later, or not paired any more: only deleted.
    let mut old = T::with(r.clone(), 1_000_000 + 25 * HOUR);
    assert!(old.f.transfers.is_empty());
    assert_eq!(deleted(&old.later(0))[0], j.partial);
    let mut gone = r;
    gone.open[0].peer = peer(9).to_machine();
    let mut gone = T::with(gone, 1_000_000);
    assert!(gone.f.transfers.is_empty());
    let outs = gone.later(0);
    assert_eq!(deleted(&outs), [j.partial]);
    // Tried again until it worked.
    assert!(deleted(&gone.later(60)).is_empty());
    let l = gone.f.leftovers.clone();
    assert_eq!(deleted(&gone.later(HOUR)).len(), 1);
    gone.f.deleted(&l);
    assert!(deleted(&gone.later(2 * HOUR)).is_empty());
}

#[test]
fn records_that_were_tampered_with_do_not_name_other_files() {
    let mut t = T::new();
    t.offer(1, &offer(1, &[("a", 9)]));
    let (_, r) = t.f.take_records().unwrap();
    let mut bad_tag = r.clone();
    bad_tag.open[0].tag = "../../x".into();
    let mut bad_name = r;
    bad_name.open[0].files[0].name = "../x".into();
    for r in [bad_tag, bad_name] {
        let t = T::with(r, 1_000_000);
        assert!(t.f.transfers.is_empty());
        let names = t.f.leftovers.iter();
        assert!(
            names
                .map(|l| &l.name)
                .all(|n| super::super::records::is_partial_name(n))
        );
    }
}

#[test]
fn a_peer_gets_only_files_that_were_offered_to_it() {
    let mut t = T::new();
    let (_, id, outs) = t.send(1, &[("a/b", 5), ("b", 5)]);
    assert!(outs.iter().any(
        |o| matches!(o, Out::Send(p, Body::FileOffer(o)) if *p == peer(1) && o.files[0].name == "a_b")
    ));
    let no = Some(ErrorCode::NotAvailable);
    assert_eq!(refused(&t.request(2, &id, 0, 0)), no);
    assert_eq!(refused(&t.request(1, &[9; 16], 0, 0)), no);
    assert_eq!(refused(&t.request(1, &id, 2, 0)), no);
    assert_eq!(
        refused(&t.request(1, &id, 0, 6)),
        Some(ErrorCode::BadRequest)
    );
    // An offer that peer made is not one of ours.
    t.offer(1, &offer(7, &[("x", 1)]));
    assert_eq!(refused(&t.request(1, &[7; 16], 0, 0)), no);
    // Three times per session, 100 in all, and not after it is done.
    for _ in 0..3 {
        assert_eq!(refused(&t.request(1, &id, 0, 5)), None);
    }
    assert_eq!(refused(&t.request(1, &id, 0, 0)), no);
    let mut n = 3;
    while n < 200 {
        t.reconnect(1);
        if refused(&t.request(1, &id, 0, 0)).is_some() {
            break;
        }
        n += 1;
    }
    assert_eq!(n, 100);
    let d = FileDone {
        offer_id: id.clone(),
        index: 1,
        status: Done::Saved as i32,
    };
    t.f.on_done(peer(1), &d, t.now);
    assert_eq!(refused(&t.request(1, &id, 1, 0)), no);
}

#[test]
fn what_we_offer_is_repeated_and_ends() {
    let mut t = T::new();
    t.f.session_down(peer(1));
    let (a, _, outs) = t.send(1, &[("a", 5)]);
    assert!(offers(&outs).is_empty());
    let outs = t.f.session_up(peer(1), (true, true), t.now);
    let id = offers(&outs)[0].clone();
    assert_eq!(offers(&t.reconnect(1))[0], id);
    // At most four at once.
    for _ in 0..3 {
        t.send(1, &[("b", 5)]);
    }
    let (_, _, outs) = t.send(1, &[("b", 5)]);
    assert_eq!(ended(&outs).unwrap().1, [(0, FileFailure::Busy)]);
    // The reason we know is better than the one we are told.
    t.request(1, &id, 0, 0);
    t.f.served(a, 0, FileFailure::Changed);
    let d = FileDone {
        offer_id: id,
        index: 0,
        status: Done::Unavailable as i32,
    };
    let outs = t.f.on_done(peer(1), &d, t.now);
    assert_eq!(ended(&outs).unwrap().1, [(0, FileFailure::Changed)]);
    // Not accepted by the peer: known after a few seconds of a session.
    t.f.caps_changed(peer(1), (false, true), t.now);
    assert!(ended(&t.later(2)).is_none());
    assert_eq!(
        ended(&t.later(5)).unwrap().1,
        [(0, FileFailure::NotAccepted)]
    );
    // Never connected: a day.
    t.f.session_down(peer(2));
    t.send(2, &[("a", 5)]);
    assert!(ended(&t.later(23 * HOUR)).is_none());
    assert_eq!(
        ended(&t.later(2 * HOUR)).unwrap().1,
        [(0, FileFailure::Unreachable)]
    );
}

#[test]
fn answers_and_cancels_of_the_peer() {
    let mut t = T::new();
    for (status, why) in [
        (Answer::Declined as i32, FileFailure::Declined),
        (Answer::NoAnswer as i32, FileFailure::NoAnswer),
        (Answer::Invalid as i32, FileFailure::Invalid),
        (Answer::Busy as i32, FileFailure::Busy),
        (99, FileFailure::Declined),
    ] {
        let (_, id, _) = t.send(1, &[("a", 5)]);
        let a = FileAnswer {
            offer_id: id,
            status,
        };
        // Another peer cannot answer for it.
        assert!(t.f.on_answer(peer(2), &a, t.now).is_empty());
        assert_eq!(
            ended(&t.f.on_answer(peer(1), &a, t.now)).unwrap().1,
            [(0, why)]
        );
    }
    let j = job(t.offer(1, &offer(1, &[("a", 5)])));
    let c = |own| FileCancel {
        offer_id: vec![1; 16],
        own,
    };
    assert!(t.f.on_cancel(peer(1), &c(false), t.now).is_empty());
    assert!(t.f.on_cancel(peer(2), &c(true), t.now).is_empty());
    let outs = t.f.on_cancel(peer(1), &c(true), t.now);
    assert_eq!(ended(&outs).unwrap().1, [(0, FileFailure::CancelledByPeer)]);
    assert!(stopped(&j));
}

#[test]
fn many_small_files_are_not_a_flood() {
    let mut t = T::new();
    let files: Vec<(String, u64)> = (0..128).map(|i| (format!("f{i}"), 0)).collect();
    let files: Vec<(&str, u64)> = files.iter().map(|(n, s)| (n.as_str(), *s)).collect();
    let mut next = job_opt(t.offer(1, &offer(1, &files)));
    let mut n = 0;
    while let Some(j) = next {
        n += 1;
        next = job_opt(t.done(&j, saved("x")));
    }
    assert_eq!(n, 20);
    assert!(job_opt(t.later(1)).is_some());
}

#[test]
fn progress_is_reported_when_there_is_some() {
    let mut t = T::new();
    let j = job(t.offer(1, &offer(1, &[("a", 9)])));
    t.later(1);
    let events = |outs: &[Out]| outs.iter().filter(|o| matches!(o, Out::Event(_))).count();
    assert_eq!(events(&t.later(1)), 0);
    j.progress.store(4, Ordering::Relaxed);
    assert_eq!(events(&t.later(1)), 1);
    assert_eq!(t.f.take_list().unwrap()[0].done_bytes, 4);
}

// ----- copies from a shared folder -----

fn from() -> CopyFrom {
    CopyFrom {
        folder: 7,
        path: vec!["sub".into()],
    }
}

impl T {
    fn copy(&mut self, p: u8, files: &[(&str, u64)]) -> (TransferId, Vec<Out>) {
        let id = self.f.new_id();
        let files = files.iter().map(|(n, s)| ((*n).into(), *s)).collect();
        let outs = self.f.copy(id, peer(p), from(), files, self.now);
        (id, outs)
    }

    fn look(&mut self, p: u8, on: bool) -> Vec<Out> {
        self.f.set_look(peer(p), on, self.now)
    }
}

fn sends(outs: &[Out]) -> usize {
    outs.iter()
        .filter(|o| matches!(o, Out::Send(..) | Out::Refuse { .. }))
        .count()
}

#[test]
fn a_copy_is_an_incoming_transfer_without_messages() {
    let mut t = T::new();
    // Peer 3 may not send us files; that says nothing about what we fetch.
    t.look(3, true);
    let (id, outs) = t.copy(3, &[("a", 5), ("b", 6)]);
    assert_eq!(sends(&outs), 0);
    let j = job(outs);
    assert!(j.copy == Some(from()) && j.name == "a" && j.size == 5 && j.folder == "/in");
    let list = t.f.take_list().unwrap();
    assert!(list[0].incoming && list[0].phase == FilePhase::Running);
    // The other side cannot end it, or offer something into it.
    let offer_id = t.f.transfers[&id].offer_id.to_vec();
    let c = FileCancel {
        offer_id: offer_id.clone(),
        own: true,
    };
    assert!(t.f.on_cancel(peer(3), &c, t.now).is_empty());
    assert!(t.f.find(peer(3), &offer_id, true).is_none());
    let outs = t.f.set_access(peer(3), FileAccess::Off, t.now);
    assert!(outs.is_empty() && !stopped(&j));

    let outs = t.done(&j, saved("a (1)"));
    assert_eq!(sends(&outs), 0);
    let j = job(outs);
    let outs = t.done(
        &j,
        Received::Lost(PullFailure::Reset(StreamCode::NotAvailable)),
    );
    assert_eq!(sends(&outs), 0);
    let end = ended(&outs).unwrap();
    assert_eq!(end.0, ["a (1)"]);
    assert_eq!(end.1, [(1, FileFailure::Unavailable)]);
    assert!(t.f.over.is_empty());
}

#[test]
fn copies_and_sent_files_come_one_at_a_time() {
    let mut t = T::new();
    t.look(1, true);
    let (_, outs) = t.copy(1, &[("a", 5)]);
    let j = job(outs);
    assert!(job_opt(t.offer(1, &offer(1, &[("x", 1)]))).is_none());
    let next = job(t.done(&j, saved("a")));
    assert!(next.copy.is_none() && next.name == "x");
    // Copies do not count as offers of the peer, and have their own limit.
    for _ in 0..MAX_COPIES {
        assert!(ended(&t.copy(1, &[("a", 5)]).1).is_none());
    }
    let end = ended(&t.copy(1, &[("a", 5)]).1).unwrap();
    assert_eq!(end.1, [(0, FileFailure::Busy)]);
    assert_eq!(
        answers(&t.offer(1, &offer(2, &[("y", 1)]))),
        [Answer::Accepted]
    );
}

#[test]
fn a_busy_or_unreachable_device_is_asked_again() {
    let mut t = T::new();
    t.look(1, true);
    let (_, outs) = t.copy(1, &[("a", 5)]);
    let mut j = job(outs);
    for _ in 0..20 {
        let outs = t.done(&j, Received::Lost(PullFailure::Reset(StreamCode::Busy)));
        assert!(job_opt(outs).is_none());
        j = job(t.later(1));
    }
    j.progress.store(3, Ordering::Relaxed);
    t.f.session_down(peer(1));
    t.done(&j, Received::Interrupted);
    assert_eq!(t.f.take_list().unwrap()[0].done_bytes, 3);
    assert!(ended(&t.later(5 * HOUR)).is_none());
    // Not before we know that we may look; if we may not, it ends.
    assert!(job_opt(t.reconnect(1)).is_none());
    let j = job(t.look(1, true));
    assert_eq!(t.done(&j, Received::Interrupted).len(), 2);
    t.reconnect(1);
    t.look(1, false);
    assert!(ended(&t.later(3)).is_none());
    let end = ended(&t.later(3)).unwrap();
    assert_eq!(end.1, [(0, FileFailure::Unavailable)]);
}

#[test]
fn a_changed_or_damaged_copy_ends() {
    let mut t = T::new();
    t.look(1, true);
    let (_, outs) = t.copy(1, &[("a", 5)]);
    let outs = t.done(&job(outs), Received::Lost(PullFailure::SizeMismatch));
    assert_eq!(ended(&outs).unwrap().1, [(0, FileFailure::Changed)]);
    assert_eq!(deleted(&outs).len(), 1);
    let (_, outs) = t.copy(1, &[("a", 5)]);
    let again = job(t.done(&job(outs), Received::Corrupt));
    let outs = t.done(&again, Received::Corrupt);
    assert_eq!(ended(&outs).unwrap().1, [(0, FileFailure::Corrupt)]);
}

#[test]
fn copies_survive_a_restart() {
    let mut t = T::new();
    t.look(3, true);
    t.copy(3, &[("a", 5), ("b", 6)]);
    let (_, records) = t.f.take_records().unwrap();
    let text = serde_json::to_string(&records).unwrap();
    let load = |text: &str| T::with(serde_json::from_str(text).unwrap(), 1_000_100);
    let mut again = load(&text);
    again.f.session_up(peer(3), (true, true), again.now);
    assert!(job(again.look(3, true)).copy == Some(from()));
    // The sender of files gets no say in it after that either.
    assert!(ended(&again.later(120)).is_none());
    // Records that were tampered with ask for nothing.
    for (from, to) in [
        ("\"sub\"", "\"..\""),
        ("\"name\":\"b\"", "\"name\":\".b\""),
        ("\"folder\":7", "\"folder\":0"),
    ] {
        assert!(text.contains(from));
        assert!(load(&text.replace(from, to)).f.transfers.is_empty());
    }
}

#[test]
fn a_folder_that_is_not_there_ends_the_whole_offer_and_notes_nothing() {
    for why in [FileFailure::FolderMissing, FileFailure::FolderHidden] {
        let mut t = T::new();
        let files: Vec<String> = (0..128).map(|n| n.to_string()).collect();
        let files: Vec<(&str, u64)> = files.iter().map(|n| (n.as_str(), 1)).collect();
        let first = unmade(job(t.offer(1, &offer(1, &files))));
        let outs = t.done(&first, Received::Failed(why));
        let told = dones(&outs);
        assert_eq!(told.len(), 128);
        assert!(told.iter().all(|(_, d)| *d == Done::Storage));
        assert_eq!(ended(&outs).unwrap().1.len(), 128);
        assert!(deleted(&outs).is_empty() && t.f.leftovers.is_empty());
        // The next offer waits as long as these files would have taken one by one.
        assert!(job_opt(t.offer(1, &offer(2, &[("a", 1)]))).is_none());
        assert!(job_opt(t.later(6)).is_none());
        assert!(job_opt(t.later(1)).is_some());
    }
}

#[test]
fn only_a_file_that_may_exist_is_noted() {
    let mut t = T::new();
    // Made or not, then the connection is lost and the transfer cancelled.
    for (n, made) in [(1, true), (2, false)] {
        let mut j = job(t.offer(1, &offer(n, &[("a", 1)])));
        if !made {
            j = unmade(j);
        }
        t.f.session_down(peer(1));
        t.done(&j, Received::Interrupted);
        let outs = t.f.cancel(j.id, t.now);
        assert_eq!(t.f.leftovers.len(), usize::from(made));
        assert_eq!(deleted(&outs).len(), usize::from(made));
        t.f.leftovers.clear();
        t.f.session_up(peer(1), (true, true), t.now);
    }

    // Cancelled while the job runs: noted until the job says that it made nothing.
    let second = unmade(job(t.offer(1, &offer(3, &[("a", 1)]))));
    t.f.cancel(second.id, t.now);
    assert_eq!(t.f.leftovers.len(), 1);
    let outs = t.done(&second, Received::Failed(FileFailure::FolderMissing));
    assert!(deleted(&outs).is_empty() && t.f.leftovers.is_empty());
    // It made the file: noted until it is deleted, whenever it was noted.
    let third = job(t.offer(1, &offer(4, &[("a", 1)])));
    t.now.unix += 1;
    t.f.cancel(third.id, t.now);
    let outs = t.done(&third, Received::Interrupted);
    assert_eq!(deleted(&outs), std::slice::from_ref(&third.partial));
    let Some(Out::Delete(gone)) = outs.iter().find(|o| matches!(o, Out::Delete(_))) else {
        panic!("no deletion");
    };
    t.f.deleted(gone);
    assert!(t.f.leftovers.is_empty());
}

#[test]
fn the_oldest_notes_are_dropped() {
    let leftovers = (0..1000)
        .map(|n| Leftover {
            folder: "/in".into(),
            name: partial_name(&"0".repeat(32), n),
            since: 1_000_000,
        })
        .collect();
    let records = RecordsFile {
        leftovers,
        ..RecordsFile::default()
    };
    let mut t = T::with(records, 1_000_000);
    assert_eq!(t.f.leftovers.len(), MAX_LEFTOVERS);
    let kept = t.f.take_records().unwrap().1.leftovers;
    assert_eq!(
        kept[0].name,
        partial_name(&"0".repeat(32), 1000 - MAX_LEFTOVERS)
    );
}
