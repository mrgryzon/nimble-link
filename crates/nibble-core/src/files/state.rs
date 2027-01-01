// SPDX-License-Identifier: GPL-3.0-or-later
//! All transfers and what happens next (11). Pure: every input returns [`Out`]s, which the actor
//! carries out in order.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use nibble_crypto::{DeviceId, random_id};
use nibble_proto::limits::{FILE_OFFER_ID_BYTES, MAX_FILE_SIZE, MAX_FS_DEPTH, MAX_OFFER_FILES};
use nibble_proto::v1::{
    ErrorCode, FileAnswer, FileAnswerStatus as Answer, FileCancel, FileDone,
    FileDoneStatus as Done, FileEntry, FileOffer, FileRequest, FsRequest, envelope::Body,
};
use nibble_proto::validate;
use nibble_transport::rate::TokenBucket;
use nibble_transport::{PullFailure, StreamCode};
use tokio::sync::watch;

use super::records::{
    CopyFrom, FileRecord, Leftover, OpenRecord, OverRecord, RecordsFile, hex, partial_name, unhex,
};
use super::{
    FileAccess, FileError, FileEvent, FileFailure, FileInfo, FilePhase, FileSource, FileTransfer,
    TransferId, sendable_name,
};

/// Open offers per peer and direction (11 §11.2).
const MAX_OPEN: usize = 4;
/// Copies from one peer that are not over.
const MAX_COPIES: usize = 8;
/// The other device has too many requests: ask again after this.
const BUSY_WAIT: Duration = Duration::from_secs(1);
/// Offers of each peer that are over and still known (11 §11.2).
const MAX_OVER: usize = 16;
/// An unanswered question ends.
const ASK_TIMEOUT: Duration = Duration::from_secs(5 * 60);
/// The sender repeats its offers at once; one it did not repeat by then is over.
const REPEAT_TIMEOUT: Duration = Duration::from_secs(60);
/// A peer that does not accept files: wait this long for its capabilities, which may change right
/// after pairing.
const CAPS_WAIT: Duration = Duration::from_secs(5);
/// How long an offer and its unfinished file live after the last byte.
const KEEP_SECS: u64 = 24 * 3600;
/// Unfinished files that cannot be deleted (their folder is not mounted) are tried again this often,
/// and this long.
const LEFTOVER_RETRY: Duration = Duration::from_secs(3600);
const LEFTOVER_SECS: u64 = 30 * 24 * 3600;
/// And at most this many are noted; the oldest is forgotten.
const MAX_LEFTOVERS: usize = 256;
/// Files asked for per second; each one this often per session, and served this often per session and in all.
const FILES_PER_SEC: u32 = 20;
const MAX_PULLS: u8 = 3;
const MAX_SERVES: u8 = 3;
const MAX_SERVES_TOTAL: u8 = 100;

/// The time of an input.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Now {
    pub at: Instant,
    pub unix: u64,
}

/// The sender keeps a little below the offer rate of the receiver (10, then one every 2 s).
const OFFER_BURST: u32 = 10;
const OWN_OFFER_BURST: u32 = 8;

/// What the actor has to do.
pub(crate) enum Out {
    Send(DeviceId, Body),
    /// Answer `msg_id` with an `Error`.
    Refuse {
        peer: DeviceId,
        msg_id: u64,
        code: ErrorCode,
    },
    /// Look at the files to send; answer with [`Files::inspected`].
    Inspect(TransferId, Vec<Arc<dyn FileSource>>),
    /// Answer with [`Files::received`].
    Receive(Receive),
    /// Answer with [`Files::served`].
    Serve(Serve),
    /// Answer with [`Files::deleted`].
    Delete(Vec<Leftover>),
    Event(FileEvent),
}

/// Get one file, or the rest of it.
pub(crate) struct Receive {
    pub peer: DeviceId,
    pub id: TransferId,
    pub index: usize,
    pub offer_id: [u8; FILE_OFFER_ID_BYTES],
    pub transfer_id: u64,
    pub name: String,
    pub size: u64,
    pub folder: String,
    pub partial: String,
    /// Copy it from here instead of asking for a file of an offer.
    pub copy: Option<CopyFrom>,
    /// Closed: stop.
    pub stop: watch::Receiver<()>,
    pub progress: Arc<AtomicU64>,
    /// Set by the job once the unfinished file may exist; true from the start if it may already.
    pub created: Arc<AtomicBool>,
}

/// How a [`Receive`] ended.
#[derive(Clone, PartialEq, Eq)]
pub(crate) enum Received {
    /// Stored under this name.
    Saved(String),
    /// Wrong hash. The unfinished file is deleted.
    Corrupt,
    /// Not stored.
    Failed(FileFailure),
    /// The sender did not deliver.
    Lost(PullFailure),
    /// No session, or told to stop. The unfinished file is there.
    Interrupted,
}

impl std::fmt::Debug for Received {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Received::Saved(_) => f.write_str("saved"),
            Received::Corrupt => f.write_str("wrong hash"),
            Received::Failed(why) => write!(f, "{why:?}"),
            Received::Lost(why) => write!(f, "not delivered: {why:?}"),
            Received::Interrupted => f.write_str("interrupted"),
        }
    }
}

/// Send one file from an offset.
pub(crate) struct Serve {
    pub peer: DeviceId,
    pub id: TransferId,
    pub index: usize,
    pub msg_id: u64,
    pub transfer_id: u64,
    pub offset: u64,
    pub size: u64,
    pub stamp: String,
    pub source: Arc<dyn FileSource>,
    pub stop: watch::Receiver<()>,
    pub progress: Arc<AtomicU64>,
}

/// A running job. Dropping `stop` ends it.
struct Running {
    id: TransferId,
    index: usize,
    stop: Option<watch::Sender<()>>,
    progress: Arc<AtomicU64>,
    /// What the last event said.
    reported: u64,
    /// Receiving: the file it may still create after it was told to stop.
    partial: Option<Leftover>,
    /// Receiving: [`Receive::created`].
    created: Arc<AtomicBool>,
}

impl Running {
    fn new(id: TransferId, index: usize) -> (Self, watch::Receiver<()>, Arc<AtomicU64>) {
        let (stop, stopped) = watch::channel(());
        let progress = Arc::new(AtomicU64::new(0));
        let r = Running {
            id,
            index,
            stop: Some(stop),
            progress: progress.clone(),
            reported: 0,
            partial: None,
            created: Arc::default(),
        };
        (r, stopped, progress)
    }
}

struct Item {
    name: String,
    size: u64,
    /// Over: the name it has where it arrived, or why not.
    done: Option<Result<String, FileFailure>>,
    /// The `FileDoneStatus` we reported.
    wire: i32,
}

struct Transfer {
    id: TransferId,
    peer: DeviceId,
    offer_id: [u8; FILE_OFFER_ID_BYTES],
    items: Vec<Item>,
    /// Unix time of the last byte.
    touched: u64,
    /// The offer was sent or received in this session.
    announced: bool,
    /// Bytes of the current file when it was last interrupted.
    have: u64,
    side: Side,
}

enum Side {
    In(Incoming),
    Out(Outgoing),
}

struct Incoming {
    list: [u8; 32],
    state: InState,
    tag: String,
    folder: String,
    /// Tries for the current file in this session.
    pulls: u8,
    /// The current file came damaged once.
    damaged: bool,
    /// The unfinished file of the current one may exist: only then is it noted for deletion.
    created: bool,
    /// We copy from a shared folder: there is no offer, and no message about it is ever sent.
    copy: Option<CopyFrom>,
    /// Not before this.
    wait: Option<Instant>,
}

#[derive(PartialEq, Eq, Clone, Copy)]
enum InState {
    /// Another question is asked first.
    Queued,
    Asked(Instant),
    Accepted,
}

struct Outgoing {
    sources: Vec<Arc<dyn FileSource>>,
    /// It was offered before: the receiver does not count it again.
    known: bool,
    /// Empty until the files were looked at.
    stamps: Vec<String>,
    /// Times served: in this session, in all.
    served: Vec<(u8, u8)>,
    /// Why we could not send a file; the receiver only learns that we could not.
    reasons: Vec<Option<FileFailure>>,
}

impl Transfer {
    fn incoming(&self) -> Option<&Incoming> {
        match &self.side {
            Side::In(i) => Some(i),
            Side::Out(_) => None,
        }
    }

    fn is_copy(&self) -> bool {
        self.incoming().is_some_and(|i| i.copy.is_some())
    }

    fn accepted(&self) -> bool {
        self.incoming()
            .is_some_and(|i| i.state == InState::Accepted)
    }

    /// The first file that is not over.
    fn current(&self) -> Option<usize> {
        self.items.iter().position(|i| i.done.is_none())
    }

    fn offer(&self) -> Body {
        Body::FileOffer(FileOffer {
            offer_id: self.offer_id.to_vec(),
            files: self
                .items
                .iter()
                .map(|i| FileEntry {
                    name: i.name.clone(),
                    size: i.size,
                })
                .collect(),
        })
    }

    fn cancel(&self, own: bool) -> Body {
        Body::FileCancel(FileCancel {
            offer_id: self.offer_id.to_vec(),
            own,
        })
    }

    fn done_msg(&self, index: usize) -> Body {
        Body::FileDone(FileDone {
            offer_id: self.offer_id.to_vec(),
            index: index as u32,
            status: self.items[index].wire,
        })
    }

    /// The unfinished file that may exist.
    fn leftover(&self, unix: u64) -> Option<Leftover> {
        let i = self.incoming().filter(|_| self.accepted())?;
        Some(Leftover {
            folder: i.folder.clone(),
            name: partial_name(&i.tag, self.current()?),
            since: unix,
        })
    }
}

/// An offer that is over.
struct Over {
    peer: DeviceId,
    offer_id: [u8; FILE_OFFER_ID_BYTES],
    list: [u8; 32],
    /// The final answer; `Unspecified`: the files are in `done`.
    answer: i32,
    done: Vec<i32>,
    at: u64,
    /// The peer knows it in this session: a repeated offer is not answered with the whole list again.
    told: bool,
}

struct Session {
    since: Instant,
    can_send: bool,
    can_recv: bool,
    /// We may look into its shared folders, and since when that is so.
    can_look: bool,
    look_since: Instant,
    /// Files started per second (11 §11.4).
    starts: TokenBucket,
    /// None is started before this: many were just given up at once.
    quiet_until: Instant,
}

/// See the module docs.
pub(crate) struct Files {
    /// The platform can store files; else the capability is not advertised.
    supported: bool,
    /// The user's folder, and the one without a choice.
    pub folder: Option<String>,
    default_folder: String,
    access: HashMap<DeviceId, FileAccess>,
    transfers: BTreeMap<TransferId, Transfer>,
    sessions: HashMap<DeviceId, Session>,
    /// New offers per peer, theirs and ours; not reset by a new session.
    offers: HashMap<DeviceId, TokenBucket>,
    own_offers: HashMap<DeviceId, TokenBucket>,
    receiving: HashMap<DeviceId, Running>,
    serving: HashMap<DeviceId, Running>,
    over: Vec<Over>,
    leftovers: Vec<Leftover>,
    leftovers_at: Option<Instant>,
    ids: Arc<AtomicU64>,
    next_transfer_id: u64,
    base: Instant,
    /// The records changed; their number.
    dirty: bool,
    seq: u64,
    /// The list of transfers changed.
    changed: bool,
}

fn list_hash(offer: &FileOffer) -> [u8; 32] {
    let mut h = blake3::Hasher::new();
    for f in &offer.files {
        h.update(&(f.name.len() as u64).to_be_bytes());
        h.update(f.name.as_bytes());
        h.update(&f.size.to_be_bytes());
    }
    *h.finalize().as_bytes()
}

/// Can a copy from the records be asked for?
fn copy_place(c: &CopyFrom, files: &[FileRecord]) -> bool {
    c.folder != 0
        && files.iter().all(|f| validate::fs_name(&f.name))
        && validate::fs_request(&FsRequest {
            folder: c.folder,
            path: c.path.clone(),
            read: false,
            offset: 0,
        })
        && c.path.len() < MAX_FS_DEPTH
}

fn answer(offer_id: &[u8], status: i32) -> Body {
    Body::FileAnswer(FileAnswer {
        offer_id: offer_id.to_vec(),
        status,
    })
}

/// The status we report for a file that was not stored.
fn wire_status(f: FileFailure) -> Done {
    match f {
        FileFailure::NoSpace => Done::NoSpace,
        FileFailure::Corrupt => Done::Corrupt,
        FileFailure::Unavailable => Done::Unavailable,
        _ => Done::Storage,
    }
}

/// What a reported status means for the sender.
fn from_wire(status: i32) -> Result<(), FileFailure> {
    match Done::try_from(status) {
        Ok(Done::Saved) => Ok(()),
        Ok(Done::Unavailable) => Err(FileFailure::Unavailable),
        Ok(Done::Corrupt) => Err(FileFailure::Corrupt),
        Ok(Done::NoSpace) => Err(FileFailure::NoSpace),
        _ => Err(FileFailure::Storage),
    }
}

impl Files {
    /// `default_folder`: `None` if the platform cannot store files. `ids`: the counter that
    /// [`crate::Core`] takes the IDs for sending from.
    pub(crate) fn new(
        default_folder: Option<String>,
        folder: Option<String>,
        peers: impl Iterator<Item = (DeviceId, FileAccess)>,
        records: RecordsFile,
        ids: Arc<AtomicU64>,
        now: Now,
    ) -> Self {
        let mut f = Files {
            supported: default_folder.is_some(),
            folder,
            default_folder: default_folder.unwrap_or_default(),
            access: peers.collect(),
            transfers: BTreeMap::new(),
            sessions: HashMap::new(),
            offers: HashMap::new(),
            own_offers: HashMap::new(),
            receiving: HashMap::new(),
            serving: HashMap::new(),
            over: Vec::new(),
            leftovers: Vec::new(),
            leftovers_at: None,
            ids,
            next_transfer_id: 1,
            base: now.at,
            dirty: false,
            seq: 0,
            changed: false,
        };
        for l in records.leftovers {
            f.note(l);
        }
        for r in records.open {
            f.restore(r, now);
        }
        for r in records.over {
            if let (Ok(peer), Some(offer_id), Some(list)) =
                (r.peer.parse(), unhex(&r.offer), unhex(&r.list))
                && f.access.contains_key(&peer)
            {
                f.over.push(Over {
                    peer,
                    offer_id,
                    list,
                    answer: r.answer,
                    done: r.done,
                    at: r.at,
                    told: false,
                });
            }
        }
        f
    }

    /// An accepted offer from the records: goes on when the sender repeats it. Checked like one from the
    /// network.
    fn restore(&mut self, r: OpenRecord, now: Now) {
        if unhex::<16>(&r.tag).is_none() {
            return;
        }
        let offer = FileOffer {
            offer_id: unhex::<16>(&r.offer).map(Vec::from).unwrap_or_default(),
            files: r
                .files
                .iter()
                .map(|f| FileEntry {
                    name: f.name.clone(),
                    size: f.size,
                })
                .collect(),
        };
        let peer = r.peer.parse::<DeviceId>().ok().filter(|p| {
            let access = self.access.get(p);
            access.is_some_and(|a| *a != FileAccess::Off || r.copy.is_some())
        });
        let place = r.copy.as_ref().is_none_or(|c| copy_place(c, &r.files));
        let fresh = now.unix.saturating_sub(r.touched) < KEEP_SECS;
        let id = self.new_id();
        let t = Transfer {
            id,
            peer: peer.unwrap_or(DeviceId::from_bytes(&[0; 16]).expect("16 bytes")),
            offer_id: validate::file_offer_id(&offer.offer_id).unwrap_or_default(),
            items: r
                .files
                .into_iter()
                .map(|f| Item {
                    done: (f.done != 0)
                        .then(|| from_wire(f.done).map(|()| f.stored.unwrap_or(f.name.clone()))),
                    name: f.name,
                    size: f.size,
                    wire: f.done,
                })
                .collect(),
            touched: r.touched.min(now.unix),
            announced: false,
            have: 0,
            side: Side::In(Incoming {
                list: list_hash(&offer),
                state: InState::Accepted,
                tag: r.tag,
                folder: r.folder,
                pulls: 0,
                damaged: false,
                // Not stored: a crash may have come right after it was made.
                created: true,
                copy: r.copy,
                wait: None,
            }),
        };
        if peer.is_none()
            || !fresh
            || !place
            || validate::file_offer(&offer).is_err()
            || !self.supported
        {
            if let Some(l) = t.leftover(now.unix) {
                self.note(l);
            }
            self.dirty = true;
        } else if t.current().is_some() {
            self.transfers.insert(id, t);
        }
    }

    /// Note an unfinished file for deletion.
    fn note(&mut self, l: Leftover) {
        self.leftovers.push(l);
        let over = self.leftovers.len().saturating_sub(MAX_LEFTOVERS);
        self.leftovers.drain(..over);
        self.dirty = true;
    }

    fn new_id(&self) -> TransferId {
        TransferId(self.ids.fetch_add(1, Ordering::Relaxed))
    }

    /// The records, if they changed since the last call, and their number.
    pub(crate) fn take_records(&mut self) -> Option<(u64, RecordsFile)> {
        if !std::mem::take(&mut self.dirty) {
            return None;
        }
        self.seq += 1;
        let open = self
            .transfers
            .values()
            .filter_map(|t| {
                let i = t.incoming().filter(|_| t.accepted())?;
                Some(OpenRecord {
                    peer: t.peer.to_machine(),
                    offer: hex(&t.offer_id),
                    tag: i.tag.clone(),
                    folder: i.folder.clone(),
                    touched: t.touched,
                    files: t
                        .items
                        .iter()
                        .map(|f| FileRecord {
                            name: f.name.clone(),
                            size: f.size,
                            done: f.wire,
                            stored: f.done.clone().and_then(Result::ok),
                        })
                        .collect(),
                    copy: i.copy.clone(),
                })
            })
            .collect();
        let over = self
            .over
            .iter()
            .map(|o| OverRecord {
                peer: o.peer.to_machine(),
                offer: hex(&o.offer_id),
                list: hex(&o.list),
                answer: o.answer,
                done: o.done.clone(),
                at: o.at,
            })
            .collect();
        let r = RecordsFile {
            open,
            over,
            leftovers: self.leftovers.clone(),
            ..RecordsFile::default()
        };
        Some((self.seq, r))
    }

    /// The list of transfers, if it changed since the last call.
    pub(crate) fn take_list(&mut self) -> Option<Vec<FileTransfer>> {
        std::mem::take(&mut self.changed)
            .then(|| self.transfers.values().map(|t| self.view(t)).collect())
    }

    /// `Some` if `file.push` is advertised to `peer`.
    pub(crate) fn advertised(&self, peer: &DeviceId) -> Option<FileAccess> {
        self.supported
            .then(|| self.access.get(peer).copied().unwrap_or_default())
    }

    fn running(&self, t: &Transfer) -> Option<&Running> {
        let map = match t.side {
            Side::In(_) => &self.receiving,
            Side::Out(_) => &self.serving,
        };
        map.get(&t.peer)
            .filter(|r| r.id == t.id && r.stop.is_some())
    }

    fn view(&self, t: &Transfer) -> FileTransfer {
        let running = self.running(t);
        let part = running.map_or(t.have, |r| r.progress.load(Ordering::Relaxed));
        let done = |i: &Item| {
            if i.done.is_some() { i.size } else { 0 }
        };
        FileTransfer {
            id: t.id,
            peer: t.peer,
            incoming: t.incoming().is_some(),
            names: t.items.iter().map(|i| i.name.clone()).collect(),
            total_bytes: t.items.iter().fold(0, |n, i| n.saturating_add(i.size)),
            done_bytes: t.items.iter().fold(part, |n, i| n.saturating_add(done(i))),
            done_files: t.items.iter().filter(|i| i.done.is_some()).count() as u32,
            folder: t
                .incoming()
                .map(|i| i.folder.clone())
                .filter(|f| !f.is_empty()),
            phase: match t.incoming().map(|i| i.state) {
                _ if running.is_some() => FilePhase::Running,
                Some(InState::Asked(_)) => FilePhase::Asking,
                _ => FilePhase::Waiting,
            },
        }
    }

    fn progress(&mut self, id: TransferId, outs: &mut Vec<Out>) {
        self.changed = true;
        if let Some(t) = self.transfers.get(&id) {
            outs.push(Out::Event(FileEvent::Progress(self.view(t))));
        }
    }

    /// A transfer is over; files that are not yet fail with `why`.
    fn end(&mut self, id: TransferId, why: FileFailure, now: Now, outs: &mut Vec<Out>) {
        let Some(mut t) = self.transfers.remove(&id) else {
            return;
        };
        self.changed = true;
        let mut view = self.view(&t);
        let map = match t.side {
            Side::In(_) => &mut self.receiving,
            Side::Out(_) => &mut self.serving,
        };
        let mut busy = false;
        if let Some(r) = map.get_mut(&t.peer).filter(|r| r.id == id) {
            // The job reports back; until then its file may still be created.
            r.stop = None;
            busy = true;
        }
        // A running job may be creating it right now.
        let may_exist = busy || t.incoming().is_some_and(|i| i.created);
        if may_exist && let Some(l) = t.leftover(now.unix) {
            self.note(l.clone());
            if !busy {
                outs.push(Out::Delete(vec![l]));
            }
        }
        if t.is_copy() {
            self.dirty = true;
        } else if let Side::In(i) = &t.side {
            let complete = t.current().is_none();
            self.dirty = true;
            self.over.push(Over {
                peer: t.peer,
                offer_id: t.offer_id,
                list: i.list,
                answer: if complete {
                    0
                } else if why == FileFailure::NoAnswer {
                    Answer::NoAnswer as i32
                } else {
                    Answer::Declined as i32
                },
                done: if complete {
                    t.items.iter().map(|i| i.wire).collect()
                } else {
                    Vec::new()
                },
                at: now.unix,
                told: t.announced,
            });
            let of_peer: Vec<u64> = self
                .over
                .iter()
                .filter(|o| o.peer == t.peer)
                .map(|o| o.at)
                .collect();
            if of_peer.len() > MAX_OVER
                && let Some(i) = self.over.iter().position(|o| o.peer == t.peer)
            {
                self.over.remove(i);
            }
        }
        let mut saved = Vec::new();
        let mut failed = Vec::new();
        for (i, item) in t.items.iter_mut().enumerate() {
            match item.done.take().unwrap_or(Err(why)) {
                Ok(name) => saved.push(name),
                Err(f) => failed.push((i as u32, f)),
            }
        }
        view.done_files = view.names.len() as u32;
        view.phase = FilePhase::Ended { saved, failed };
        outs.push(Out::Event(FileEvent::Ended(view)));
        self.ask_next(t.peer, now, outs);
    }

    fn find(&self, peer: DeviceId, offer_id: &[u8], incoming: bool) -> Option<TransferId> {
        self.transfers
            .values()
            .find(|t| {
                t.peer == peer
                    && t.offer_id == offer_id
                    && t.incoming().is_some() == incoming
                    && !t.is_copy()
            })
            .map(|t| t.id)
    }

    fn of_peer(&self, peer: DeviceId) -> Vec<TransferId> {
        self.transfers
            .values()
            .filter(|t| t.peer == peer)
            .map(|t| t.id)
            .collect()
    }

    fn ms(&self, now: Now) -> u64 {
        now.at.saturating_duration_since(self.base).as_millis() as u64
    }

    // ----- the user -----

    /// Send files.
    pub(crate) fn send(
        &mut self,
        id: TransferId,
        peer: DeviceId,
        sources: Vec<Arc<dyn FileSource>>,
        now: Now,
    ) -> Vec<Out> {
        let mut outs = Vec::new();
        let n = sources.len();
        let open = self
            .transfers
            .values()
            .filter(|t| t.peer == peer && t.incoming().is_none())
            .count();
        self.transfers.insert(
            id,
            Transfer {
                id,
                peer,
                offer_id: random_id(),
                items: (0..n)
                    .map(|_| Item {
                        name: String::new(),
                        size: 0,
                        done: None,
                        wire: 0,
                    })
                    .collect(),
                touched: now.unix,
                announced: false,
                have: 0,
                side: Side::Out(Outgoing {
                    sources: sources.clone(),
                    known: false,
                    stamps: Vec::new(),
                    served: vec![(0, 0); n],
                    reasons: vec![None; n],
                }),
            },
        );
        self.changed = true;
        if open >= MAX_OPEN {
            self.end(id, FileFailure::Busy, now, &mut outs);
        } else {
            outs.push(Out::Inspect(id, sources));
        }
        outs
    }

    /// The files to send are known; one that cannot be sent ends the transfer.
    pub(crate) fn inspected(
        &mut self,
        id: TransferId,
        infos: Vec<Result<FileInfo, FileError>>,
        now: Now,
    ) -> Vec<Out> {
        let mut outs = Vec::new();
        let Some(t) = self.transfers.get_mut(&id) else {
            return outs; // cancelled meanwhile
        };
        let Side::Out(o) = &mut t.side else {
            return outs;
        };
        let mut bad = infos.len() != t.items.len();
        for (item, info) in t.items.iter_mut().zip(infos) {
            match info {
                Ok(i) if i.size <= MAX_FILE_SIZE => {
                    item.name = sendable_name(&i.name);
                    item.size = i.size;
                    o.stamps.push(i.stamp);
                }
                _ => {
                    item.done = Some(Err(FileFailure::Unreadable));
                    bad = true;
                }
            }
        }
        let peer = t.peer;
        if bad {
            self.end(id, FileFailure::Cancelled, now, &mut outs);
        } else {
            self.offer_all(peer, now, &mut outs);
            self.progress(id, &mut outs);
        }
        outs
    }

    pub(crate) fn answer(&mut self, id: TransferId, accept: bool, now: Now) -> Vec<Out> {
        let mut outs = Vec::new();
        let Some(t) = self.transfers.get(&id) else {
            return outs;
        };
        if t.incoming().is_none() || t.accepted() {
            return outs;
        }
        if accept {
            self.accept(id, now, &mut outs);
        } else {
            self.refuse_offer(id, Answer::Declined, FileFailure::Cancelled, now, &mut outs);
        }
        outs
    }

    /// End an offer that was not accepted yet.
    fn refuse_offer(
        &mut self,
        id: TransferId,
        status: Answer,
        why: FileFailure,
        now: Now,
        outs: &mut Vec<Out>,
    ) {
        if let Some(t) = self.transfers.get(&id).filter(|t| t.announced) {
            outs.push(Out::Send(t.peer, answer(&t.offer_id, status as i32)));
        }
        self.end(id, why, now, outs);
    }

    pub(crate) fn cancel(&mut self, id: TransferId, now: Now) -> Vec<Out> {
        let mut outs = Vec::new();
        self.cancel_for(id, FileFailure::Cancelled, now, &mut outs);
        outs
    }

    fn cancel_for(&mut self, id: TransferId, why: FileFailure, now: Now, outs: &mut Vec<Out>) {
        let Some(t) = self.transfers.get(&id) else {
            return;
        };
        if t.incoming().is_some() && !t.accepted() {
            self.refuse_offer(id, Answer::Declined, why, now, outs);
            return;
        }
        if t.announced {
            outs.push(Out::Send(t.peer, t.cancel(t.incoming().is_none())));
        }
        self.end(id, why, now, outs);
    }

    /// The setting for a peer changed (or the peer is new).
    pub(crate) fn set_access(&mut self, peer: DeviceId, access: FileAccess, now: Now) -> Vec<Out> {
        let mut outs = Vec::new();
        self.access.insert(peer, access);
        if access == FileAccess::Off {
            for id in self.of_peer(peer) {
                let t = &self.transfers[&id];
                if t.incoming().is_some() && !t.is_copy() {
                    self.cancel_for(id, FileFailure::Cancelled, now, &mut outs);
                }
            }
        }
        outs
    }

    /// Not paired any more: everything between us ends, and nothing is remembered.
    pub(crate) fn peer_removed(&mut self, peer: DeviceId, now: Now) -> Vec<Out> {
        let mut outs = Vec::new();
        self.sessions.remove(&peer);
        self.offers.remove(&peer);
        self.own_offers.remove(&peer);
        for id in self.of_peer(peer) {
            self.end(id, FileFailure::PeerRemoved, now, &mut outs);
        }
        self.access.remove(&peer);
        self.over.retain(|o| o.peer != peer);
        self.dirty = true;
        outs
    }

    // ----- sessions -----

    pub(crate) fn session_up(
        &mut self,
        peer: DeviceId,
        (can_send, can_recv): (bool, bool),
        now: Now,
    ) -> Vec<Out> {
        let mut outs = Vec::new();
        self.new_session_state(peer);
        let ms = self.ms(now);
        self.sessions.insert(
            peer,
            Session {
                since: now.at,
                can_send,
                can_recv,
                can_look: false,
                look_since: now.at,
                starts: TokenBucket::new(FILES_PER_SEC, FILES_PER_SEC, ms),
                quiet_until: now.at,
            },
        );
        self.offer_all(peer, now, &mut outs);
        outs
    }

    pub(crate) fn caps_changed(
        &mut self,
        peer: DeviceId,
        (can_send, can_recv): (bool, bool),
        now: Now,
    ) -> Vec<Out> {
        let mut outs = Vec::new();
        if let Some(s) = self.sessions.get_mut(&peer) {
            if s.can_send != can_send || s.can_recv != can_recv {
                s.since = now.at;
            }
            s.can_send = can_send;
            s.can_recv = can_recv;
            self.offer_all(peer, now, &mut outs);
            self.schedule(peer, now, &mut outs);
        }
        outs
    }

    /// Whether we may look into the shared folders of `peer`; after each of the two above.
    pub(crate) fn set_look(&mut self, peer: DeviceId, can_look: bool, now: Now) -> Vec<Out> {
        let mut outs = Vec::new();
        if let Some(s) = self.sessions.get_mut(&peer) {
            if s.can_look != can_look {
                s.look_since = now.at;
            }
            s.can_look = can_look;
            self.schedule(peer, now, &mut outs);
        }
        outs
    }

    pub(crate) fn session_down(&mut self, peer: DeviceId) {
        self.sessions.remove(&peer);
        self.new_session_state(peer);
    }

    fn new_session_state(&mut self, peer: DeviceId) {
        self.changed = true;
        for o in self.over.iter_mut().filter(|o| o.peer == peer) {
            o.told = false;
        }
        for t in self.transfers.values_mut().filter(|t| t.peer == peer) {
            t.announced = false;
            match &mut t.side {
                Side::In(i) => {
                    i.pulls = 0;
                    i.wait = None;
                }
                Side::Out(o) => o.served.iter_mut().for_each(|s| s.0 = 0),
            }
        }
    }

    /// Send the offers that this session has not seen: the ones from before at once, and before any
    /// new one (11 §11.2).
    fn offer_all(&mut self, peer: DeviceId, now: Now, outs: &mut Vec<Out>) {
        if !self.sessions.get(&peer).is_some_and(|s| s.can_send) {
            return;
        }
        let ms = self.ms(now) / 2;
        let bucket = self
            .own_offers
            .entry(peer)
            .or_insert_with(|| TokenBucket::new(OWN_OFFER_BURST, 1, ms));
        for again in [true, false] {
            for t in self.transfers.values_mut().filter(|t| t.peer == peer) {
                if let Side::Out(o) = &mut t.side
                    && !o.stamps.is_empty()
                    && !t.announced
                    && o.known == again
                    && (again || bucket.try_take(ms))
                {
                    o.known = true;
                    t.announced = true;
                    outs.push(Out::Send(peer, t.offer()));
                }
            }
        }
    }

    // ----- receiving -----

    pub(crate) fn on_offer(
        &mut self,
        peer: DeviceId,
        msg_id: u64,
        offer: &FileOffer,
        now: Now,
    ) -> Vec<Out> {
        let mut outs = Vec::new();
        let refuse = |code| Out::Refuse { peer, msg_id, code };
        let access = match self.advertised(&peer) {
            None | Some(FileAccess::Off) => return vec![refuse(ErrorCode::NotNegotiated)],
            Some(a) => a,
        };
        let Some(offer_id) = validate::file_offer_id(&offer.offer_id) else {
            return vec![refuse(ErrorCode::BadRequest)];
        };
        let say = |s: Answer| Out::Send(peer, answer(&offer_id, s as i32));
        let list = list_hash(offer);
        // Repeated.
        if let Some(id) = self.find(peer, &offer_id, true) {
            let t = self.transfers.get_mut(&id).expect("found");
            if t.incoming().is_some_and(|i| i.list != list) {
                return vec![say(Answer::Invalid)];
            }
            let first = !std::mem::replace(&mut t.announced, true);
            outs.push(say(if t.accepted() {
                Answer::Accepted
            } else {
                Answer::Waiting
            }));
            let before = outs.len();
            for i in (0..t.items.len()).filter(|i| first && t.items[*i].done.is_some()) {
                outs.push(Out::Send(peer, t.done_msg(i)));
            }
            // Four such lists and files at full speed could look like a flood (07 §7.2).
            let ms = self.ms(now);
            if outs.len() - before > 60
                && let Some(s) = self.sessions.get_mut(&peer)
            {
                s.starts = TokenBucket::new(FILES_PER_SEC, FILES_PER_SEC, ms + 10_000);
            }
            self.schedule(peer, now, &mut outs);
            return outs;
        }
        if let Some(o) = self
            .over
            .iter_mut()
            .find(|o| o.peer == peer && o.offer_id == offer_id)
        {
            if o.list != list {
                return vec![say(Answer::Invalid)];
            }
            if o.answer != 0 {
                return vec![Out::Send(peer, answer(&offer_id, o.answer))];
            }
            if std::mem::replace(&mut o.told, true) {
                return outs;
            }
            return o
                .done
                .iter()
                .enumerate()
                .map(|(i, status)| {
                    Out::Send(
                        peer,
                        Body::FileDone(FileDone {
                            offer_id: offer_id.to_vec(),
                            index: i as u32,
                            status: *status,
                        }),
                    )
                })
                .collect();
        }
        // New: 10 at once, then one every 2 s (half the milliseconds, one per second).
        let ms = self.ms(now) / 2;
        let bucket = self
            .offers
            .entry(peer)
            .or_insert_with(|| TokenBucket::new(OFFER_BURST, 1, ms));
        if !bucket.try_take(ms) {
            return vec![say(Answer::RateLimited)];
        }
        if validate::file_offer(offer).is_err() {
            return vec![say(Answer::Invalid)];
        }
        let mine: Vec<&Transfer> = self
            .transfers
            .values()
            .filter(|t| t.peer == peer && t.incoming().is_some() && !t.is_copy())
            .collect();
        if mine.len() >= MAX_OPEN {
            // The sender repeats its offers before it makes new ones: one it did not is over.
            let Some(stale) = mine.iter().find(|t| !t.announced).map(|t| t.id) else {
                return vec![say(Answer::Busy)];
            };
            self.end(stale, FileFailure::Unavailable, now, &mut outs);
        }
        let id = self.new_id();
        self.transfers.insert(
            id,
            Transfer {
                id,
                peer,
                offer_id,
                items: offer
                    .files
                    .iter()
                    .map(|f| Item {
                        name: f.name.clone(),
                        size: f.size,
                        done: None,
                        wire: 0,
                    })
                    .collect(),
                touched: now.unix,
                announced: true,
                have: 0,
                side: Side::In(Incoming {
                    list,
                    state: InState::Queued,
                    tag: hex(&random_id()),
                    folder: String::new(),
                    pulls: 0,
                    damaged: false,
                    created: false,
                    copy: None,
                    wait: None,
                }),
            },
        );
        self.changed = true;
        if access == FileAccess::Save {
            self.accept(id, now, &mut outs);
        } else {
            outs.push(say(Answer::Waiting));
            self.ask_next(peer, now, &mut outs);
        }
        outs
    }

    /// One question at a time per peer.
    fn ask_next(&mut self, peer: DeviceId, now: Now, outs: &mut Vec<Out>) {
        let state = |t: &Transfer| t.incoming().filter(|_| t.peer == peer).map(|i| i.state);
        if self
            .transfers
            .values()
            .any(|t| matches!(state(t), Some(InState::Asked(_))))
        {
            return;
        }
        let Some(id) = self
            .transfers
            .values()
            .find(|t| state(t) == Some(InState::Queued))
            .map(|t| t.id)
        else {
            return;
        };
        if let Some(t) = self.transfers.get_mut(&id)
            && let Side::In(i) = &mut t.side
        {
            i.state = InState::Asked(now.at);
            i.folder = self.folder.clone().unwrap_or(self.default_folder.clone());
        }
        self.changed = true;
        outs.push(Out::Event(FileEvent::Asked(
            self.view(&self.transfers[&id]),
        )));
    }

    fn accept(&mut self, id: TransferId, now: Now, outs: &mut Vec<Out>) {
        let Some(t) = self.transfers.get_mut(&id) else {
            return;
        };
        let Side::In(i) = &mut t.side else { return };
        i.state = InState::Accepted;
        // It stays with this folder, also if the setting changes.
        i.folder = self.folder.clone().unwrap_or(self.default_folder.clone());
        t.touched = now.unix;
        let peer = t.peer;
        if t.announced {
            outs.push(Out::Send(
                peer,
                answer(&t.offer_id, Answer::Accepted as i32),
            ));
        }
        self.dirty = true;
        self.progress(id, outs);
        self.schedule(peer, now, outs);
        self.ask_next(peer, now, outs);
    }

    /// Copy `files` from a shared folder of `peer`. The caller checked the names.
    pub(crate) fn copy(
        &mut self,
        id: TransferId,
        peer: DeviceId,
        from: CopyFrom,
        files: Vec<(String, u64)>,
        now: Now,
    ) -> Vec<Out> {
        let mut outs = Vec::new();
        let open = self
            .transfers
            .values()
            .filter(|t| t.peer == peer && t.is_copy())
            .count();
        let item = |(name, size)| Item {
            name,
            size,
            done: None,
            wire: 0,
        };
        let side = Side::In(Incoming {
            list: [0; 32],
            state: InState::Queued,
            tag: hex(&random_id()),
            folder: String::new(),
            pulls: 0,
            damaged: false,
            created: false,
            copy: Some(from),
            wait: None,
        });
        self.transfers.insert(
            id,
            Transfer {
                id,
                peer,
                offer_id: random_id(),
                items: files.into_iter().map(item).collect(),
                touched: now.unix,
                announced: false,
                have: 0,
                side,
            },
        );
        self.changed = true;
        if open >= MAX_COPIES {
            self.end(id, FileFailure::Busy, now, &mut outs);
        } else {
            self.accept(id, now, &mut outs);
        }
        outs
    }

    /// Ask for the next file, if none is on its way.
    fn schedule(&mut self, peer: DeviceId, now: Now, outs: &mut Vec<Out>) {
        let ms = self.ms(now);
        let Some(s) = self.sessions.get_mut(&peer) else {
            return;
        };
        let ready = |t: &Transfer| match t.incoming() {
            Some(i) if i.copy.is_some() => s.can_look && i.wait.is_none_or(|w| now.at >= w),
            _ => s.can_recv && t.announced,
        };
        if self.receiving.contains_key(&peer) || now.at < s.quiet_until {
            return;
        }
        let Some((t, index)) = self
            .transfers
            .values()
            .filter(|t| t.peer == peer && t.accepted() && ready(t))
            .find_map(|t| Some((t, t.current()?)))
        else {
            return;
        };
        if !s.starts.try_take(ms) {
            return; // the next tick tries again
        }
        let Side::In(i) = &t.side else { return };
        let (mut running, stop, progress) = Running::new(t.id, index);
        running.partial = t.leftover(now.unix);
        running.created.store(i.created, Ordering::Relaxed);
        let created = running.created.clone();
        progress.store(t.have, Ordering::Relaxed);
        let transfer_id = self.next_transfer_id;
        self.next_transfer_id += 1;
        outs.push(Out::Receive(Receive {
            peer,
            id: t.id,
            index,
            offer_id: t.offer_id,
            transfer_id,
            name: t.items[index].name.clone(),
            size: t.items[index].size,
            folder: i.folder.clone(),
            partial: partial_name(&i.tag, index),
            copy: i.copy.clone(),
            stop,
            progress,
            created,
        }));
        self.receiving.insert(peer, running);
    }

    pub(crate) fn received(
        &mut self,
        peer: DeviceId,
        id: TransferId,
        index: usize,
        end: Received,
        now: Now,
    ) -> Vec<Out> {
        let mut outs = Vec::new();
        let have = match self.receiving.get(&peer) {
            Some(r) if r.id == id && r.index == index => r.progress.load(Ordering::Relaxed),
            _ => return outs,
        };
        let Some(running) = self.receiving.remove(&peer) else {
            return outs;
        };
        let created = running.created.load(Ordering::Relaxed);
        let Some(t) = self.transfers.get_mut(&id) else {
            // Ended while it ran: now nothing creates its file any more.
            if created {
                outs.push(Out::Delete(running.partial.into_iter().collect()));
            } else if let Some(p) = running.partial {
                self.deleted(&[p]);
            }
            self.schedule(peer, now, &mut outs);
            return outs;
        };
        let Side::In(i) = &mut t.side else {
            return outs;
        };
        i.created = created;
        t.have = 0;
        let mut fail = None;
        let mut touched = true;
        match end {
            Received::Saved(name) => {
                t.items[index].done = Some(Ok(name));
                t.items[index].wire = Done::Saved as i32;
            }
            Received::Corrupt if !i.damaged => i.damaged = true,
            Received::Corrupt => fail = Some(FileFailure::Corrupt),
            Received::Failed(f) => fail = Some(f),
            Received::Interrupted | Received::Lost(PullFailure::SessionEnded) => t.have = have,
            // Says nothing about the file. It may last, but not longer than an interrupted copy.
            Received::Lost(PullFailure::Reset(StreamCode::Busy)) if i.copy.is_some() => {
                i.wait = Some(now.at + BUSY_WAIT);
                t.have = have;
                touched = false;
            }
            Received::Lost(PullFailure::SizeMismatch) if i.copy.is_some() => {
                fail = Some(FileFailure::Changed);
            }
            Received::Lost(why) => {
                i.pulls += 1;
                t.have = have;
                let final_ = matches!(
                    why,
                    PullFailure::PeerError(_)
                        | PullFailure::Reset(StreamCode::NotAvailable)
                        | PullFailure::TooLong
                        | PullFailure::SizeMismatch
                );
                if final_ || i.pulls >= MAX_PULLS {
                    fail = Some(FileFailure::Unavailable);
                }
            }
        }
        if touched {
            t.touched = now.unix;
        }
        let mut over = Vec::new();
        let mut noted = None;
        if let Some(f) = fail {
            if created {
                noted = t.leftover(now.unix);
            }
            // The folder cannot be used: none of the others would fare better, and trying each one
            // writes the records each time.
            let all = matches!(f, FileFailure::FolderMissing | FileFailure::FolderHidden);
            for (n, item) in t.items.iter_mut().enumerate() {
                if item.done.is_none() && (n == index || all) {
                    item.done = Some(Err(f));
                    item.wire = wire_status(f) as i32;
                    over.push(n);
                }
            }
            t.have = 0;
        } else if t.items[index].done.is_some() {
            over.push(index);
        }
        if !over.is_empty() {
            if let Side::In(i) = &mut t.side {
                i.pulls = 0;
                i.damaged = false;
                i.created = false;
            }
            if t.announced {
                outs.extend(over.iter().map(|n| Out::Send(peer, t.done_msg(*n))));
            }
            // As slowly as one after the other, so that many at once are not a flood (07 §7.2).
            if over.len() > 1
                && let Some(s) = self.sessions.get_mut(&peer)
            {
                let wait = Duration::from_secs(1) * over.len() as u32 / FILES_PER_SEC;
                s.quiet_until = now.at + wait;
            }
        }
        self.dirty = true;
        if t.current().is_none() {
            self.end(id, FileFailure::Storage, now, &mut outs);
        } else {
            self.progress(id, &mut outs);
        }
        if let Some(l) = noted {
            self.note(l.clone());
            outs.push(Out::Delete(vec![l]));
        }
        self.schedule(peer, now, &mut outs);
        outs
    }

    /// These unfinished files are gone.
    pub(crate) fn deleted(&mut self, gone: &[Leftover]) {
        let n = self.leftovers.len();
        // Not by the time it was noted, which differs between the two places that name a file.
        let same = |a: &Leftover, b: &Leftover| a.folder == b.folder && a.name == b.name;
        self.leftovers.retain(|l| !gone.iter().any(|g| same(l, g)));
        self.dirty |= self.leftovers.len() != n;
    }

    // ----- sending -----

    pub(crate) fn on_answer(&mut self, peer: DeviceId, a: &FileAnswer, now: Now) -> Vec<Out> {
        let mut outs = Vec::new();
        let Some(id) = self.find(peer, &a.offer_id, false) else {
            return outs;
        };
        let why = match Answer::try_from(a.status) {
            Ok(Answer::Accepted | Answer::Waiting) => return outs,
            Ok(Answer::NoAnswer) => FileFailure::NoAnswer,
            Ok(Answer::Busy | Answer::RateLimited) => FileFailure::Busy,
            Ok(Answer::Invalid) => FileFailure::Invalid,
            _ => FileFailure::Declined,
        };
        self.end(id, why, now, &mut outs);
        outs
    }

    pub(crate) fn on_request(
        &mut self,
        peer: DeviceId,
        msg_id: u64,
        r: &FileRequest,
        now: Now,
    ) -> Vec<Out> {
        let refuse = |code| vec![Out::Refuse { peer, msg_id, code }];
        // Whatever this is, the transport ended the file before it.
        self.serving.remove(&peer);
        self.changed = true;
        let Some(t) = self
            .find(peer, &r.offer_id, false)
            .and_then(|id| self.transfers.get_mut(&id))
            .filter(|t| t.announced)
        else {
            return refuse(ErrorCode::NotAvailable);
        };
        let index = r.index as usize;
        let Side::Out(o) = &mut t.side else {
            return refuse(ErrorCode::NotAvailable);
        };
        let Some(item) = t.items.get(index).filter(|i| i.done.is_none()) else {
            return refuse(ErrorCode::NotAvailable);
        };
        if r.offset > item.size {
            return refuse(ErrorCode::BadRequest);
        }
        let (session, total) = &mut o.served[index];
        if *session >= MAX_SERVES || *total >= MAX_SERVES_TOTAL || o.reasons[index].is_some() {
            return refuse(ErrorCode::NotAvailable);
        }
        *session += 1;
        *total += 1;
        t.touched = now.unix;
        t.have = r.offset;
        let (mut running, stop, progress) = Running::new(t.id, index);
        progress.store(r.offset, Ordering::Relaxed);
        running.reported = r.offset;
        let id = t.id;
        let serve = Serve {
            peer,
            id,
            index,
            msg_id,
            transfer_id: r.transfer_id,
            offset: r.offset,
            size: item.size,
            stamp: o.stamps[index].clone(),
            source: o.sources[index].clone(),
            stop,
            progress,
        };
        self.serving.insert(peer, running);
        let mut outs = vec![Out::Serve(serve)];
        self.progress(id, &mut outs);
        outs
    }

    /// We could not send a file: remember why, for when the receiver gives up on it.
    pub(crate) fn served(&mut self, id: TransferId, index: usize, why: FileFailure) {
        if let Some(t) = self.transfers.get_mut(&id)
            && let Side::Out(o) = &mut t.side
        {
            o.reasons[index] = Some(why);
        }
    }

    pub(crate) fn on_done(&mut self, peer: DeviceId, d: &FileDone, now: Now) -> Vec<Out> {
        let mut outs = Vec::new();
        let Some(id) = self.find(peer, &d.offer_id, false) else {
            return outs;
        };
        let t = self.transfers.get_mut(&id).expect("found");
        let index = d.index as usize;
        let Side::Out(o) = &t.side else { return outs };
        let Some(item) = t.items.get_mut(index).filter(|i| i.done.is_none()) else {
            return outs;
        };
        item.done = Some(match from_wire(d.status) {
            Ok(()) => Ok(item.name.clone()),
            Err(f @ FileFailure::Unavailable) => Err(o.reasons[index].unwrap_or(f)),
            Err(f) => Err(f),
        });
        t.have = 0;
        if self
            .serving
            .get(&peer)
            .is_some_and(|r| r.id == id && r.index == index)
        {
            self.serving.remove(&peer);
        }
        if self.transfers[&id].current().is_none() {
            self.end(id, FileFailure::Storage, now, &mut outs);
        } else {
            self.progress(id, &mut outs);
        }
        outs
    }

    pub(crate) fn on_cancel(&mut self, peer: DeviceId, c: &FileCancel, now: Now) -> Vec<Out> {
        let mut outs = Vec::new();
        // `own` is the other side's: an offer it made is one we receive.
        if let Some(id) = self.find(peer, &c.offer_id, c.own) {
            self.end(id, FileFailure::CancelledByPeer, now, &mut outs);
        }
        outs
    }

    // ----- time -----

    pub(crate) fn tick(&mut self, now: Now) -> Vec<Out> {
        let mut outs = Vec::new();
        let mut moved = Vec::new();
        for r in self
            .receiving
            .values_mut()
            .chain(self.serving.values_mut())
            .filter(|r| r.stop.is_some())
        {
            let p = r.progress.load(Ordering::Relaxed);
            if p != r.reported {
                r.reported = p;
                moved.push((r.id, p));
            }
        }
        for (id, p) in moved {
            if let Some(t) = self.transfers.get_mut(&id) {
                t.touched = now.unix;
                t.have = p;
            }
            self.progress(id, &mut outs);
        }
        let mut over: Vec<(TransferId, FileFailure)> = Vec::new();
        for t in self.transfers.values() {
            let session = self.sessions.get(&t.peer);
            let up = session.map(|s| now.at.saturating_duration_since(s.since));
            let old = now.unix.saturating_sub(t.touched) > KEEP_SECS;
            let why = match &t.side {
                Side::In(Incoming {
                    state: InState::Asked(at),
                    ..
                }) if now.at.saturating_duration_since(*at) > ASK_TIMEOUT => FileFailure::NoAnswer,
                Side::In(i) if i.copy.is_some() => {
                    let refused = session.filter(|s| !s.can_look).map(|s| s.look_since);
                    if refused.is_some_and(|t| now.at.saturating_duration_since(t) > CAPS_WAIT) {
                        FileFailure::Unavailable
                    } else if old {
                        FileFailure::Unreachable
                    } else {
                        continue;
                    }
                }
                Side::In(_) if !t.announced && up.is_some_and(|d| d > REPEAT_TIMEOUT) => {
                    FileFailure::Unavailable
                }
                Side::Out(_)
                    if session.is_some_and(|s| !s.can_send)
                        && up.is_some_and(|d| d > CAPS_WAIT) =>
                {
                    FileFailure::NotAccepted
                }
                _ if old => FileFailure::Unreachable,
                _ => continue,
            };
            over.push((t.id, why));
        }
        for (id, why) in over {
            if why == FileFailure::NoAnswer {
                self.refuse_offer(id, Answer::NoAnswer, why, now, &mut outs);
            } else {
                self.cancel_for(id, why, now, &mut outs);
            }
        }
        let peers: Vec<DeviceId> = self.sessions.keys().copied().collect();
        for peer in peers {
            self.offer_all(peer, now, &mut outs);
            self.schedule(peer, now, &mut outs);
        }
        if self
            .leftovers_at
            .is_none_or(|t| now.at.saturating_duration_since(t) >= LEFTOVER_RETRY)
        {
            self.leftovers_at = Some(now.at);
            let n = self.leftovers.len() + self.over.len();
            self.leftovers
                .retain(|l| now.unix.saturating_sub(l.since) < LEFTOVER_SECS);
            self.over
                .retain(|o| now.unix.saturating_sub(o.at) < KEEP_SECS);
            self.dirty |= self.leftovers.len() + self.over.len() != n;
            // A file whose job still runs is deleted when that ends.
            if !self.leftovers.is_empty() && self.receiving.is_empty() {
                outs.push(Out::Delete(self.leftovers.clone()));
            } else if !self.leftovers.is_empty() {
                self.leftovers_at = None;
            }
        }
        outs
    }
}

/// The most files of one [`Files::send`].
pub(crate) const MAX_SEND: usize = MAX_OFFER_FILES;

#[cfg(test)]
mod tests;
