// SPDX-License-Identifier: GPL-3.0-or-later
//! The tasks that move one file: [`receive`] and [`serve`]. A file is never held as a whole: a
//! few blocks are, and a full channel makes the other side wait. Every access to a file, and all hashing,
//! runs on blocking threads, so a slow disk stops only its own transfer.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use nibble_proto::v1::{FileRequest, FsRequest};
use nibble_transport::{FileItem, FsError, PullError, PullFailure, StreamCode, Transport};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinSet;

use super::records::{Leftover, Records, RecordsFile, is_partial_name};
use super::state::{Receive, Received, Serve};
use super::{
    FREE_SPACE_RESERVE, FileError, FileFailure, FileFolder, FileSource, FileStorage, OpenFile,
    PartialFile,
};

/// Items of up to 64 KiB between the network and the disk, and in one write.
const RECEIVE_ITEMS: usize = 16;
/// Read at once when sending, and blocks waiting for the network.
const SEND_BLOCK: u32 = 256 << 10;
pub(crate) const SEND_ITEMS: usize = 1;
/// Read at once when hashing.
const HASH_BLOCK: u32 = 1 << 20;
/// The free space is looked at again after this many bytes.
const SPACE_CHECK: u64 = 64 << 20;

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    tokio::task::spawn_blocking(f).await.ok()
}

fn stopped(stop: &watch::Receiver<()>) -> bool {
    stop.has_changed().is_err()
}

fn storage_failure(e: FileError) -> FileFailure {
    match e {
        FileError::Missing => FileFailure::FolderMissing,
        FileError::Hidden => FileFailure::FolderHidden,
        FileError::Full => FileFailure::NoSpace,
        FileError::NoSafeName => FileFailure::NoSafeName,
        _ => FileFailure::Storage,
    }
}

/// The unfinished file and the hash of what is in it.
struct Writer {
    folder: Arc<dyn FileFolder>,
    file: Arc<dyn PartialFile>,
    hash: blake3::Hasher,
    at: u64,
    unchecked: u64,
    job: Receive,
}

impl Writer {
    /// Open the folder and the unfinished file, and hash what is there.
    fn open(job: Receive, storage: &dyn FileStorage) -> Result<Self, Received> {
        let fail = |e| Received::Failed(storage_failure(e));
        let folder = storage.open_folder(&job.folder).map_err(fail)?;
        let old = folder.reopen(&job.partial);
        // Something of that name is there, from before.
        if !matches!(old, Err(FileError::Missing)) {
            job.created.store(true, Ordering::Relaxed);
        }
        let old = old.ok().filter(|f| f.size().is_ok_and(|n| n <= job.size));
        let file = match old {
            Some(f) => f,
            None => {
                folder.delete(&job.partial).map_err(fail)?;
                // In a folder that exists, "missing" is not about the folder.
                let new = folder.create(&job.partial).map_err(|e| match e {
                    FileError::Missing => Received::Failed(FileFailure::Storage),
                    e => fail(e),
                })?;
                job.created.store(true, Ordering::Relaxed);
                new
            }
        };
        let len = file.size().map_err(fail)?;
        let mut w = Writer {
            folder,
            file,
            hash: blake3::Hasher::new(),
            at: 0,
            unchecked: 0,
            job,
        };
        w.space(w.job.size - len)?;
        while w.at < len {
            if stopped(&w.job.stop) {
                return Err(Received::Interrupted);
            }
            let max = u32::try_from(len - w.at).unwrap_or(u32::MAX);
            let block = w.file.read_at(w.at, max.min(HASH_BLOCK)).map_err(fail)?;
            if block.is_empty() {
                break;
            }
            w.hash.update(&block);
            w.at += block.len() as u64;
        }
        w.job.progress.store(w.at, Ordering::Relaxed);
        Ok(w)
    }

    /// Is there room for `more` bytes above the reserve?
    fn space(&self, more: u64) -> Result<(), Received> {
        match self.folder.free_space() {
            Ok(free) if free >= more.saturating_add(FREE_SPACE_RESERVE) => Ok(()),
            Ok(_) => Err(Received::Failed(FileFailure::NoSpace)),
            Err(e) => Err(Received::Failed(storage_failure(e))),
        }
    }

    fn write(&mut self, data: &[u8]) -> Result<(), Received> {
        let len = data.len() as u64;
        // The transport passes on no more than it was asked for; this is the last place to be sure.
        if len > self.job.size - self.at {
            return Err(Received::Failed(FileFailure::Storage));
        }
        self.unchecked += len;
        if self.unchecked >= SPACE_CHECK {
            self.unchecked = 0;
            self.space(0)?;
        }
        self.file
            .write_at(self.at, data)
            .map_err(|e| Received::Failed(storage_failure(e)))?;
        self.hash.update(data);
        self.at += len;
        self.job.progress.store(self.at, Ordering::Relaxed);
        Ok(())
    }

    /// All bytes are there: verify, and give the file its name.
    fn finish(self, hash: [u8; 32]) -> Received {
        if stopped(&self.job.stop) {
            return Received::Interrupted;
        }
        if self.at != self.job.size || *self.hash.finalize().as_bytes() != hash {
            self.job.progress.store(0, Ordering::Relaxed);
            return match self.folder.delete(&self.job.partial) {
                Ok(()) => Received::Corrupt,
                Err(e) => Received::Failed(storage_failure(e)),
            };
        }
        match self.file.finish(&self.job.name) {
            Ok(name) => Received::Saved(name),
            // The folder was there: only this file is lost.
            Err(FileError::Missing) => Received::Failed(FileFailure::Storage),
            Err(e) => Received::Failed(storage_failure(e)),
        }
    }
}

/// Get the rest of one file. `records` is written first, so that the unfinished file is known also
/// after a crash.
pub(crate) async fn receive(
    job: Receive,
    records: Option<(u64, RecordsFile)>,
    store: Arc<Records>,
    storage: Arc<dyn FileStorage>,
    transport: Transport,
) -> Received {
    let mut stop = job.stop.clone();
    let peer = job.peer;
    let request = FileRequest {
        offer_id: job.offer_id.to_vec(),
        index: job.index as u32,
        offset: 0,
        transfer_id: job.transfer_id,
    };
    let copy = job.copy.clone().map(|c| FsRequest {
        folder: c.folder,
        path: c.path.into_iter().chain([job.name.clone()]).collect(),
        read: true,
        offset: 0,
    });
    let opened = blocking(move || {
        if let Some((seq, r)) = records
            && store.save(seq, r).is_err()
        {
            return Err(Received::Failed(FileFailure::Storage));
        }
        Writer::open(job, &*storage)
    })
    .await;
    let mut w = match opened {
        Some(Ok(w)) => w,
        Some(Err(e)) => return e,
        None => return Received::Failed(FileFailure::Storage),
    };
    let request = FileRequest {
        offset: w.at,
        ..request
    };
    let (tx, mut rx) = mpsc::channel(RECEIVE_ITEMS);
    // Ends with this function.
    let mut reading = JoinSet::new();
    if let Some(mut r) = copy {
        r.offset = w.at;
        let size = w.job.size;
        reading.spawn(async move {
            if let Err(e) = transport.read_shared(peer, &r, size, tx.clone()).await {
                let _ = tx.send(FileItem::Failed(not_copied(e))).await;
            }
        });
    } else {
        let left = w.job.size - w.at;
        if transport.pull_file(peer, request, left, tx).await.is_err() {
            return Received::Interrupted;
        }
    }
    let mut items = Vec::with_capacity(RECEIVE_ITEMS);
    loop {
        tokio::select! {
            // Nothing is ever sent: it changes when the other end is dropped.
            _ = stop.changed() => return Received::Interrupted,
            n = rx.recv_many(&mut items, RECEIVE_ITEMS) => if n == 0 {
                return Received::Lost(PullFailure::SessionEnded);
            },
        }
        let batch = std::mem::replace(&mut items, Vec::with_capacity(RECEIVE_ITEMS));
        let written = blocking(move || {
            for item in batch {
                match item {
                    FileItem::Data(d) => w.write(&d)?,
                    FileItem::End(hash) => return Err(w.finish(hash)),
                    FileItem::Failed(e) => return Err(Received::Lost(e)),
                }
            }
            Ok(w)
        })
        .await;
        w = match written {
            Some(Ok(w)) => w,
            Some(Err(end)) => return end,
            None => return Received::Failed(FileFailure::Storage),
        };
    }
}

/// A copy that did not start.
fn not_copied(e: FsError) -> PullFailure {
    match e {
        FsError::Failed(f) => f,
        FsError::Start(PullError::TooLarge) => PullFailure::Reset(StreamCode::NotAvailable),
        FsError::Start(_) => PullFailure::SessionEnded,
        FsError::Invalid => PullFailure::Short,
    }
}

/// The file to send, and the hash of what was read.
pub(crate) struct Reader {
    file: Arc<dyn OpenFile>,
    hash: blake3::Hasher,
    at: u64,
    size: u64,
    stamp: String,
}

impl Reader {
    fn open(job: &Serve) -> Result<Self, FileFailure> {
        let file = job.source.open().map_err(|_| FileFailure::Unreadable)?;
        let stamp = job.stamp.clone();
        Reader::start(file, job.size, stamp, job.offset, &|| stopped(&job.stop))
    }

    /// Read `file` from `offset` on, as long as it has this size and state. `stopped` is asked while the
    /// part before is read.
    pub(crate) fn start(
        file: Arc<dyn OpenFile>,
        size: u64,
        stamp: String,
        offset: u64,
        stopped: &dyn Fn() -> bool,
    ) -> Result<Self, FileFailure> {
        let mut r = Reader {
            file,
            hash: blake3::Hasher::new(),
            at: 0,
            size,
            stamp,
        };
        r.unchanged()?;
        // The hash is of the whole file: read the part the receiver has.
        while r.at < offset {
            if stopped() {
                return Err(FileFailure::Cancelled);
            }
            let max = u32::try_from(offset - r.at).unwrap_or(u32::MAX);
            r.read(max.min(HASH_BLOCK))?;
        }
        Ok(r)
    }

    /// Still the file that was offered?
    fn unchanged(&self) -> Result<(), FileFailure> {
        match self.file.info() {
            Ok(i) if i.size == self.size && i.stamp == self.stamp => Ok(()),
            Ok(_) => Err(FileFailure::Changed),
            Err(_) => Err(FileFailure::Unreadable),
        }
    }

    fn read(&mut self, max: u32) -> Result<Vec<u8>, FileFailure> {
        let block = self
            .file
            .read_at(self.at, max)
            .map_err(|_| FileFailure::Unreadable)?;
        if block.is_empty() {
            return Err(FileFailure::Changed); // it became shorter
        }
        self.hash.update(&block);
        self.at += block.len() as u64;
        Ok(block)
    }

    /// The next piece for the stream; the last one is the hash.
    pub(crate) fn next(&mut self) -> Result<FileItem, FileFailure> {
        if self.at == self.size {
            self.unchanged()?;
            return Ok(FileItem::End(*self.hash.finalize().as_bytes()));
        }
        let max = u32::try_from(self.size - self.at).unwrap_or(u32::MAX);
        Ok(FileItem::Data(self.read(max.min(SEND_BLOCK))?.into()))
    }
}

/// How a [`Serve`] failed.
pub(crate) enum NotServed {
    /// Before the stream started: the request needs an `Error`.
    Refuse(FileFailure),
    /// In the middle; the stream was reset.
    Broken(FileFailure),
}

/// Told to stop while it read the first part again: a newer request or the end of the transfer. That
/// says nothing about the file, and an `Error` now could hit a request of the next session.
fn not_opened(e: FileFailure) -> Result<(), NotServed> {
    match e {
        FileFailure::Cancelled => Ok(()),
        e => Err(NotServed::Refuse(e)),
    }
}

/// Send one file from an offset. `Ok` also if the receiver or the connection went away.
pub(crate) async fn serve(job: Serve, transport: Transport) -> Result<(), NotServed> {
    let mut stop = job.stop.clone();
    let progress = job.progress.clone();
    let (peer, transfer_id, rest) = (job.peer, job.transfer_id, job.size - job.offset);
    let opened = blocking(move || {
        let mut r = Reader::open(&job)?;
        let first = r.next()?;
        Ok((r, first))
    })
    .await
    .unwrap_or(Err(FileFailure::Unreadable));
    let (mut r, mut item) = match opened {
        Ok(x) => x,
        Err(e) => return not_opened(e),
    };
    let (tx, rx) = mpsc::channel(SEND_ITEMS);
    if transport
        .serve_file(peer, transfer_id, rest, rx)
        .await
        .is_err()
    {
        return Ok(());
    }
    loop {
        let last = matches!(item, FileItem::End(_));
        tokio::select! {
            _ = stop.changed() => return Ok(()),
            s = tx.send(item) => if s.is_err() || last {
                return Ok(());
            },
        }
        progress.store(r.at, Ordering::Relaxed);
        let read = blocking(move || {
            let item = r.next();
            (r, item)
        })
        .await;
        (r, item) = match read {
            Some((r, Ok(item))) => (r, item),
            // Dropping `tx` resets the stream.
            Some((_, Err(e))) => return Err(NotServed::Broken(e)),
            None => return Err(NotServed::Broken(FileFailure::Unreadable)),
        };
    }
}

/// Look at the files to send.
pub(crate) async fn inspect(
    sources: Vec<Arc<dyn FileSource>>,
) -> Vec<Result<super::FileInfo, FileError>> {
    blocking(move || {
        sources
            .iter()
            .map(|s| s.open().and_then(|f| f.info()))
            .collect()
    })
    .await
    .unwrap_or_default()
}

/// Delete unfinished files; returns those that are gone.
pub(crate) async fn delete(list: Vec<Leftover>, storage: Arc<dyn FileStorage>) -> Vec<Leftover> {
    blocking(move || {
        list.into_iter()
            .filter(|l| {
                !is_partial_name(&l.name)
                    || storage
                        .open_folder(&l.folder)
                        .and_then(|f| f.delete(&l.name))
                        .is_ok()
            })
            .collect()
    })
    .await
    .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicBool;

    use super::super::{DeviceId, FileInfo, TransferId};
    use super::*;

    struct Zeros;
    impl FileSource for Zeros {
        fn open(&self) -> Result<Arc<dyn OpenFile>, FileError> {
            Ok(Arc::new(Zeros))
        }
    }
    impl OpenFile for Zeros {
        fn info(&self) -> Result<FileInfo, FileError> {
            Ok(FileInfo {
                name: "a".into(),
                size: 10,
                stamp: "s".into(),
            })
        }
        fn read_at(&self, _: u64, max: u32) -> Result<Vec<u8>, FileError> {
            Ok(vec![0; max as usize])
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_unfinished_file_is_reported_once_it_may_exist() {
        // The usual name of a temporary folder is hidden.
        let d = tempfile::Builder::new()
            .prefix("nibble-jobs-")
            .tempdir()
            .unwrap();
        let open = |folder: &std::path::Path| {
            let created = Arc::new(AtomicBool::new(false));
            let (_stop, stop) = watch::channel(());
            let job = Receive {
                peer: DeviceId::from_bytes(&[1; 16]).unwrap(),
                id: TransferId(1),
                index: 0,
                offer_id: [1; 16],
                transfer_id: 1,
                name: "a".into(),
                size: 1,
                folder: folder.to_str().unwrap().into(),
                partial: ".nibble-00112233445566778899aabbccddeeff-0.part".into(),
                copy: None,
                stop,
                progress: Arc::default(),
                created: created.clone(),
            };
            let ok = Writer::open(job, &super::super::LocalFiles::new()).is_ok();
            (ok, created.load(Ordering::Relaxed))
        };
        assert_eq!(open(&d.path().join("unplugged")), (false, false));
        // The test may run with less than the reserve free: then the file is made all the same.
        assert!(open(d.path()).1);
        assert!(open(d.path()).1, "it is there from before");
    }

    #[test]
    fn a_request_replaced_while_it_reads_the_first_part_is_not_a_failure() {
        let job = |stamp: &str| {
            let (stop, stopped) = watch::channel(());
            let job = Serve {
                peer: DeviceId::from_bytes(&[1; 16]).unwrap(),
                id: TransferId(1),
                index: 0,
                msg_id: 1,
                transfer_id: 1,
                offset: 5,
                size: 10,
                stamp: stamp.into(),
                source: Arc::new(Zeros),
                stop: stopped,
                progress: Arc::default(),
            };
            (stop, job)
        };
        let (stop, replaced) = job("s");
        drop(stop);
        let e = Reader::open(&replaced).err().unwrap();
        assert!(not_opened(e).is_ok());
        let (_stop, changed) = job("other");
        let e = Reader::open(&changed).err().unwrap();
        assert!(matches!(
            not_opened(e),
            Err(NotServed::Refuse(FileFailure::Changed))
        ));
    }
}
