// SPDX-License-Identifier: GPL-3.0-or-later
//! The side that shares (11 §11.9–11.11). [`Sharing`] decides whether a request runs and ends it when the
//! permission ends; one task per request answers it.
//!
//! All access to the disk is on blocking threads. A thread cannot be stopped, so each holds the slots of its
//! request until it returns: a disk that hangs uses up the slots of the device that asks, and nothing else.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use nibble_crypto::DeviceId;
use nibble_proto::limits::{MAX_FILE_SIZE, MAX_FS_ENTRIES};
use nibble_proto::v1::{FsEntry, FsEntryKind, FsReply, FsRequest};
use nibble_proto::validate::{fs_entry, fs_request};
use nibble_transport::rate::TokenBucket;
use nibble_transport::{ENTRIES_PER_REPLY, FsAnswer, FsCall};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, watch};
use tokio::time::timeout_at;

use super::{FolderBlock, FolderEntry, FolderSharing, SharedFolder};
use crate::files::jobs::{Reader, SEND_ITEMS};
use crate::files::{FileError, OpenFile};

/// Requests of one device at a time, files among them, and requests of all devices (07 §7.1).
const PER_PEER: usize = 3;
const READS_PER_PEER: usize = 1;
const IN_ALL: usize = 16;
/// Requests per second and at once (07 §7.1).
const RATE: u32 = 30;
/// After this a list ends with "there is more", and what is not open yet is not available.
const TIME: Duration = Duration::from_secs(30);

/// Who looks into the shared folders right now.
pub(crate) struct Sharing {
    platform: Option<Arc<dyn FolderSharing>>,
    all: Arc<Semaphore>,
    /// Kept when a session ends: a new one does not reset the limits.
    lookers: HashMap<DeviceId, Looker>,
    base: Instant,
}

struct Looker {
    rate: TokenBucket,
    slots: Arc<Semaphore>,
    reads: Arc<Semaphore>,
    running: Vec<Running>,
}

struct Running {
    /// The shared folder; 0: the list of them.
    folder: u32,
    /// Dropping it ends the request.
    stop: watch::Sender<()>,
}

/// The right to use a thread; given back when the last one of a request has returned.
type Slots = Arc<(
    OwnedSemaphorePermit,
    OwnedSemaphorePermit,
    Option<OwnedSemaphorePermit>,
)>;

impl Sharing {
    pub(crate) fn new(platform: Option<Arc<dyn FolderSharing>>) -> Self {
        Sharing {
            platform,
            all: Arc::new(Semaphore::new(IN_ALL)),
            lookers: HashMap::new(),
            base: Instant::now(),
        }
    }

    /// This device can share folders.
    pub(crate) fn supported(&self) -> bool {
        self.platform.is_some()
    }

    /// A request of a device that may look (the caller checked). `folders`: what is shared now.
    pub(crate) fn on_request(
        &mut self,
        peer: DeviceId,
        request: FsRequest,
        call: &FsCall,
        folders: &[SharedFolder],
    ) {
        let Some(answer) = call.take() else { return };
        let Some(platform) = &self.platform else {
            return;
        };
        let ms = u64::try_from(self.base.elapsed().as_millis()).unwrap_or(u64::MAX);
        let looker = self.lookers.entry(peer).or_insert_with(|| Looker {
            rate: TokenBucket::new(RATE, RATE, ms),
            slots: Arc::new(Semaphore::new(PER_PEER)),
            reads: Arc::new(Semaphore::new(READS_PER_PEER)),
            running: Vec::new(),
        });
        looker.running.retain(|r| !r.stop.is_closed());
        // The limits first: "busy" then says nothing about the place that was asked for.
        let Some(slots) = looker
            .rate
            .try_take(ms)
            .then(|| looker.slots(&self.all, request.read))
            .flatten()
        else {
            answer.busy();
            return;
        };
        if !fs_request(&request) {
            return; // dropping the answer refuses
        }
        let (stop, mut stopped) = watch::channel(());
        let folder = request.folder;
        let work = if folder == 0 {
            Work::Top(folders.iter().map(top_entry).collect())
        } else {
            let Some(shared) = folders.iter().find(|f| f.id == folder) else {
                return;
            };
            let place = Place {
                platform: platform.clone(),
                location: shared.location.clone(),
                volume: shared.volume,
                path: request.path,
            };
            if request.read {
                Work::File(place, request.offset)
            } else {
                Work::List(place)
            }
        };
        looker.running.push(Running { folder, stop });
        tokio::spawn(async move {
            tokio::select! {
                biased;
                // Nothing is ever sent: it changes when the other end is dropped. The answer goes
                // with the other future, which refuses what is left of it.
                _ = stopped.changed() => {}
                () = work.run(answer, slots) => {}
            }
        });
    }

    /// End what `peer` has running: it may not look any more, or its session ended.
    pub(crate) fn stop_peer(&mut self, peer: &DeviceId) {
        if let Some(l) = self.lookers.get_mut(peer) {
            l.running.clear();
        }
    }

    /// End what runs in a folder that is not shared any more.
    pub(crate) fn stop_folder(&mut self, id: u32) {
        for l in self.lookers.values_mut() {
            // Its name is in the list of shared folders.
            l.running.retain(|r| r.folder != id && r.folder != 0);
        }
    }

    /// Not paired any more.
    pub(crate) fn forget(&mut self, peer: &DeviceId) {
        self.lookers.remove(peer);
    }
}

impl Looker {
    fn slots(&self, all: &Arc<Semaphore>, read: bool) -> Option<Slots> {
        let own = self.slots.clone().try_acquire_owned().ok()?;
        let file = match read {
            true => Some(self.reads.clone().try_acquire_owned().ok()?),
            false => None,
        };
        Some(Arc::new((all.clone().try_acquire_owned().ok()?, own, file)))
    }
}

struct Place {
    platform: Arc<dyn FolderSharing>,
    location: String,
    volume: Option<u64>,
    path: Vec<String>,
}

enum Work {
    Top(Vec<FsEntry>),
    List(Place),
    File(Place, u64),
}

/// Run `f` on a blocking thread, which keeps the slots as long as it takes.
async fn on_thread<T: Send + 'static>(
    slots: &Slots,
    f: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    let slots = slots.clone();
    tokio::task::spawn_blocking(move || {
        let _slots = slots;
        f()
    })
    .await
    .ok()
}

impl Work {
    async fn run(self, answer: FsAnswer, slots: Slots) {
        // How it ended is of no interest: the other side knows, and the user sees the counter.
        match self {
            Work::Top(entries) => {
                let (tx, rx) = mpsc::channel(1);
                let _ = tx.try_send(FsReply {
                    entries,
                    end: true,
                    ..FsReply::default()
                });
                let _ = answer.list(rx).await;
            }
            Work::List(place) => {
                let (tx, rx) = mpsc::channel(1);
                let _ = tokio::join!(answer.list(rx), list(place, slots, tx, TIME));
            }
            Work::File(place, offset) => {
                let Some((file, size, stamp)) = open(place, offset, &slots).await else {
                    return;
                };
                let (tx, rx) = mpsc::channel(SEND_ITEMS);
                let read = async move {
                    let gone = tx.clone();
                    let start = move || {
                        let mut r = Reader::start(file, size, stamp, offset, &|| gone.is_closed())?;
                        let item = r.next()?;
                        Ok::<_, crate::FileFailure>((r, item))
                    };
                    let mut next = on_thread(&slots, start).await;
                    // Dropping `tx` before the hash refuses the rest.
                    while let Some(Ok((mut r, item))) = next {
                        let last = matches!(item, nibble_transport::FileItem::End(_));
                        if tx.send(item).await.is_err() || last {
                            return;
                        }
                        next = on_thread(&slots, move || r.next().map(|i| (r, i))).await;
                    }
                };
                let _ = tokio::join!(answer.file(size, rx), read);
            }
        }
    }
}

/// Open a file: its size and state are what it is now.
async fn open(
    place: Place,
    offset: u64,
    slots: &Slots,
) -> Option<(Arc<dyn OpenFile>, u64, String)> {
    let look = move || {
        let file = place
            .platform
            .open(&place.location, place.volume, place.path)?;
        let info = file.info()?;
        Ok::<_, FileError>((file, info))
    };
    let (file, info) = tokio::time::timeout(TIME, on_thread(slots, look))
        .await
        .ok()??
        .ok()?;
    (info.size <= MAX_FILE_SIZE && offset <= info.size).then_some((file, info.size, info.stamp))
}

/// List a folder block by block. Returning without `end` refuses the request.
async fn list(place: Place, slots: Slots, tx: mpsc::Sender<FsReply>, time: Duration) {
    let deadline = tokio::time::Instant::now() + time;
    let open = move || {
        place
            .platform
            .list(&place.location, place.volume, place.path)
    };
    let Ok(Some(Ok(reader))) = timeout_at(deadline, on_thread(&slots, open)).await else {
        return;
    };
    let mut room = MAX_FS_ENTRIES;
    loop {
        let r = reader.clone();
        let mut replies = match timeout_at(deadline, on_thread(&slots, move || r.next())).await {
            Ok(Some(Ok(Some(block)))) => replies(block, &mut room),
            Ok(Some(Ok(None))) => vec![FsReply {
                end: true,
                ..FsReply::default()
            }],
            Ok(_) => return,
            Err(_) => vec![FsReply {
                end: true,
                more: true,
                ..FsReply::default()
            }],
        };
        for reply in replies.drain(..) {
            let end = reply.end;
            if tx.send(reply).await.is_err() || end {
                return;
            }
        }
    }
}

/// The frames for a block. Whatever the platform returns, only names that may be asked for are listed, and
/// `room` entries at most.
fn replies(block: FolderBlock, room: &mut usize) -> Vec<FsReply> {
    let mut out = vec![FsReply {
        left_out: block.left_out,
        ..FsReply::default()
    }];
    for e in block.entries {
        if e.name.starts_with('.') {
            continue;
        }
        let e = entry(e);
        let mut last = out.last_mut().expect("never empty");
        if fs_entry(&e, false).is_none() {
            last.left_out = last.left_out.saturating_add(1);
            continue;
        }
        if *room == 0 {
            last.more = true;
            last.end = true;
            break;
        }
        *room -= 1;
        if last.entries.len() == ENTRIES_PER_REPLY {
            out.push(FsReply::default());
            last = out.last_mut().expect("never empty");
        }
        last.entries.push(e);
    }
    out.retain(|r| *r != FsReply::default());
    out
}

fn entry(e: FolderEntry) -> FsEntry {
    let kind = if e.folder {
        FsEntryKind::Folder
    } else {
        FsEntryKind::File
    };
    FsEntry {
        name: e.name,
        kind: kind as i32,
        size: if e.folder { 0 } else { e.size },
        modified_ms: e.modified_ms,
        folder: 0,
    }
}

fn top_entry(f: &SharedFolder) -> FsEntry {
    FsEntry {
        name: f.name.clone(),
        kind: FsEntryKind::Folder as i32,
        folder: f.id,
        ..FsEntry::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str) -> FolderEntry {
        FolderEntry {
            name: name.into(),
            folder: false,
            size: 1,
            modified_ms: 0,
        }
    }

    /// Lists for ever, or takes long where it says so.
    #[derive(Clone, Copy, Default)]
    struct Fake {
        slow_open: bool,
        slow_next: bool,
    }

    const LONG: Duration = Duration::from_millis(1500);

    impl FolderSharing for Fake {
        fn resolve(&self, _: &str) -> Result<super::super::SharedRoot, super::super::ShareError> {
            Err(super::super::ShareError::Missing)
        }
        fn list(
            &self,
            _: &str,
            _: Option<u64>,
            _: Vec<String>,
        ) -> Result<Arc<dyn super::super::FolderReader>, FileError> {
            if self.slow_open {
                std::thread::sleep(LONG);
            }
            Ok(Arc::new(*self))
        }
        fn open(
            &self,
            _: &str,
            _: Option<u64>,
            _: Vec<String>,
        ) -> Result<Arc<dyn OpenFile>, FileError> {
            Err(FileError::Missing)
        }
    }

    impl super::super::FolderReader for Fake {
        fn next(&self) -> Result<Option<FolderBlock>, FileError> {
            std::thread::sleep(if self.slow_next {
                LONG
            } else {
                Duration::from_millis(1)
            });
            Ok(Some(FolderBlock {
                entries: vec![entry("again")],
                left_out: 0,
            }))
        }
    }

    fn looker() -> Looker {
        Looker {
            rate: TokenBucket::new(RATE, RATE, 0),
            slots: Arc::new(Semaphore::new(PER_PEER)),
            reads: Arc::new(Semaphore::new(READS_PER_PEER)),
            running: Vec::new(),
        }
    }

    #[tokio::test]
    async fn a_list_ends_when_its_time_is_over() {
        for (slow_open, slow_next) in [(false, false), (false, true), (true, false)] {
            let platform = Arc::new(Fake {
                slow_open,
                slow_next,
            });
            let (all, l) = (Arc::new(Semaphore::new(1)), looker());
            let place = Place {
                platform,
                location: String::new(),
                volume: None,
                path: Vec::new(),
            };
            let (tx, mut rx) = mpsc::channel(1);
            let start = Instant::now();
            let slots = l.slots(&all, false).unwrap();
            let job = tokio::spawn(list(place, slots, tx, Duration::from_millis(200)));
            let mut last = None;
            while let Some(r) = rx.recv().await {
                last = Some(r);
            }
            job.await.unwrap();
            assert!(start.elapsed() < LONG);
            if slow_open {
                assert_eq!(last, None);
            } else {
                assert!(last.is_some_and(|r| r.end && r.more));
            }
            // The thread that is still busy keeps the slots.
            if slow_open || slow_next {
                assert_eq!(all.available_permits(), 0);
            }
            while all.available_permits() == 0 {
                assert!(start.elapsed() < 4 * LONG);
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
    }

    #[test]
    fn slots_per_peer_and_in_all() {
        let all = Arc::new(Semaphore::new(IN_ALL));
        let one = looker();
        let read = one.slots(&all, true).unwrap();
        assert!(one.slots(&all, true).is_none());
        let lists: Vec<_> = (0..2).map(|_| one.slots(&all, false).unwrap()).collect();
        assert!(one.slots(&all, false).is_none());
        drop(read);
        // What was not given out was not lost either.
        assert!(one.slots(&all, true).is_some());
        drop(lists);
        let peers: Vec<_> = (0..6).map(|_| looker()).collect();
        let given = peers
            .iter()
            .flat_map(|p| (0..PER_PEER).map(|_| p.slots(&all, false)))
            .collect::<Vec<_>>();
        assert_eq!(given.iter().flatten().count(), IN_ALL);
    }

    #[test]
    fn what_a_platform_lists_is_checked_and_bounded() {
        let mut room = 300;
        let mut entries: Vec<FolderEntry> = (0..290).map(|i| entry(&format!("a{i}"))).collect();
        entries.push(entry(".hidden"));
        entries.push(entry("a/b"));
        entries.push(entry("a\nb"));
        let out = replies(
            FolderBlock {
                entries,
                left_out: 2,
            },
            &mut room,
        );
        let sizes: Vec<usize> = out.iter().map(|r| r.entries.len()).collect();
        assert_eq!(sizes, [128, 128, 34]);
        assert_eq!(out.iter().map(|r| r.left_out).sum::<u32>(), 4);
        assert!(out.iter().all(|r| !r.end && !r.more));

        let rest = FolderBlock {
            entries: (0..20).map(|i| entry(&format!("b{i}"))).collect(),
            left_out: 0,
        };
        let out = replies(rest, &mut room);
        assert_eq!(out.len(), 1);
        assert!(out[0].entries.len() == 10 && out[0].end && out[0].more);

        let hidden = FolderBlock {
            entries: vec![entry(".a")],
            left_out: 0,
        };
        assert!(replies(hidden, &mut room).is_empty());
    }
}
