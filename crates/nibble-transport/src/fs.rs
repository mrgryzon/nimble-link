// SPDX-License-Identifier: GPL-3.0-or-later
//! `FS_RPC` streams (11 §11.9): one request to look into a shared folder, and its answer.
//!
//! The side that shares gets an [`FsCall`] and answers it with an [`FsAnswer`]. Dropping either one
//! refuses the request: nothing can be answered by mistake. The side that looks gets a list that
//! [`FsListRx`] has checked and bounded, or the pieces of a file.
//!
//! Nothing here logs names (07 §7.6).

use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::BytesMut;
use nibble_proto::limits::MAX_FS_ENTRIES;
use nibble_proto::message::{MessageReader, WireMessage};
use nibble_proto::v1::{FsEntry, FsReply, FsRequest, StreamHeader, StreamKind};
use nibble_proto::{FrameError, ReadError, validate};
use quinn::{Connection, RecvStream, SendStream};
use tokio::sync::mpsc;
use tokio::time::{Instant, timeout, timeout_at};

use crate::codes::StreamCode;
use crate::event::{FileItem, PullError, PullFailure};
use crate::session::{PRIO_FILE, PRIO_LIST, REHASH_PER_SEC, SERVE_CHUNK, read_file};
use crate::stream_rx::FileRx;

/// The side that looks gives up on a list after this (07 §7.1).
pub const LIST_TIMEOUT: Duration = Duration::from_secs(60);
/// Entries that always fit in one `FsReply` frame.
pub const ENTRIES_PER_REPLY: usize = 128;

// ----- the side that shares -----

/// A request that arrived. The one who takes it answers; if nobody does it is refused.
#[derive(Clone)]
pub struct FsCall(Arc<Mutex<Option<FsAnswer>>>);

impl std::fmt::Debug for FsCall {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("FsCall")
    }
}

impl FsCall {
    pub(crate) fn new(send: SendStream, stall: Duration) -> Self {
        Self(Arc::new(Mutex::new(Some(FsAnswer {
            send,
            stall,
            code: Some(StreamCode::NotAvailable),
        }))))
    }

    /// The answer to give; `None` if somebody has it already.
    pub fn take(&self) -> Option<FsAnswer> {
        self.0.lock().unwrap_or_else(|p| p.into_inner()).take()
    }
}

/// The open answer to a request. Dropping it refuses the request with `NOT_AVAILABLE`, also in the
/// middle of an answer.
pub struct FsAnswer {
    send: SendStream,
    stall: Duration,
    /// How the stream is reset when this is dropped; `None` once it is complete.
    code: Option<StreamCode>,
}

impl std::fmt::Debug for FsAnswer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("FsAnswer")
    }
}

impl Drop for FsAnswer {
    // quinn would finish the stream, which looks like a complete answer.
    fn drop(&mut self) {
        if let Some(code) = self.code {
            let _ = self.send.reset(code.varint());
        }
    }
}

impl FsAnswer {
    /// Too many requests now (07 §7.1).
    pub fn busy(mut self) {
        self.code = Some(StreamCode::Busy);
    }

    /// Send the blocks of a list until one has `end`. If the channel closes before, the request is
    /// refused.
    pub async fn list(mut self, mut blocks: mpsc::Receiver<FsReply>) -> Result<(), String> {
        let _ = self.send.set_priority(PRIO_LIST);
        loop {
            let block = self.next(&mut blocks).await?;
            self.reply(&block).await?;
            if block.end {
                return self.finish().await;
            }
        }
    }

    /// Send a file: its whole `size`, then the bytes and the hash from `items`.
    pub async fn file(
        mut self,
        size: u64,
        mut items: mpsc::Receiver<FileItem>,
    ) -> Result<(), String> {
        let _ = self.send.set_priority(PRIO_FILE);
        self.reply(&FsReply {
            size,
            ..FsReply::default()
        })
        .await?;
        loop {
            match self.next(&mut items).await? {
                FileItem::Data(d) => self.write(&d).await?,
                FileItem::End(hash) => {
                    self.write(&hash).await?;
                    return self.finish().await;
                }
                FileItem::Failed(_) => return Err("the file is not available".into()),
            }
        }
    }

    /// The next piece, unless the other side has gone away meanwhile.
    async fn next<T>(&mut self, from: &mut mpsc::Receiver<T>) -> Result<T, String> {
        tokio::select! {
            i = from.recv() => i.ok_or_else(|| "refused".to_owned()),
            _ = self.send.stopped() => Err("not wanted any more".into()),
        }
    }

    async fn reply(&mut self, r: &FsReply) -> Result<(), String> {
        let mut buf = BytesMut::new();
        r.encode_frame(&mut buf).map_err(|e| e.to_string())?;
        self.write(&buf).await
    }

    async fn write(&mut self, data: &[u8]) -> Result<(), String> {
        for chunk in data.chunks(SERVE_CHUNK) {
            timeout(self.stall, self.send.write_all(chunk))
                .await
                .map_err(|_| "no progress".to_owned())?
                .map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    async fn finish(&mut self) -> Result<(), String> {
        self.send.finish().map_err(|e| e.to_string())?;
        match timeout(self.stall, self.send.stopped()).await {
            Ok(Ok(None)) => {
                self.code = None;
                Ok(())
            }
            Ok(Ok(Some(_))) => Err("not wanted any more".into()),
            Ok(Err(e)) => Err(e.to_string()),
            Err(_) => Err("no progress".into()),
        }
    }
}

/// Why a request stream is not a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BadRequest {
    /// Reset with this code; the session goes on.
    Reset(StreamCode),
    /// Not a message: `PROTOCOL_VIOLATION` (03 §3.6).
    Violation,
}

/// Reads the `FsRequest` after the header. Sans-I/O.
#[derive(Debug, Default)]
pub struct FsRequestRx {
    reader: MessageReader<FsRequest>,
    request: Option<FsRequest>,
}

impl FsRequestRx {
    /// A fresh reader.
    pub fn new() -> Self {
        Self::default()
    }

    /// The next bytes of the stream.
    pub fn feed(&mut self, mut chunk: &[u8]) -> Result<(), BadRequest> {
        if self.request.is_none() {
            self.request = self.reader.read(&mut chunk).map_err(|e| match e {
                ReadError::Frame(FrameError::FrameTooLarge { .. }) => {
                    BadRequest::Reset(StreamCode::TooLarge)
                }
                ReadError::Frame(_) => BadRequest::Reset(StreamCode::Cancelled),
                ReadError::Message(_) => BadRequest::Violation,
            })?;
        }
        if chunk.is_empty() {
            Ok(())
        } else {
            // One request per stream.
            Err(BadRequest::Reset(StreamCode::Cancelled))
        }
    }

    /// FIN: the request.
    pub fn finish(self) -> Result<FsRequest, BadRequest> {
        self.request.ok_or(BadRequest::Reset(StreamCode::Cancelled))
    }
}

/// Read the rest of a request stream after its header.
pub(crate) async fn read_request(
    recv: &mut RecvStream,
    rest: &[u8],
    deadline: Instant,
) -> Result<FsRequest, BadRequest> {
    let mut rx = FsRequestRx::new();
    rx.feed(rest)?;
    let mut buf = [0u8; 4096];
    loop {
        match timeout_at(deadline, recv.read(&mut buf)).await {
            Ok(Ok(Some(n))) => rx.feed(&buf[..n])?,
            Ok(Ok(None)) => return rx.finish(),
            Ok(Err(_)) | Err(_) => return Err(BadRequest::Reset(StreamCode::Cancelled)),
        }
    }
}

// ----- the side that looks -----

/// A checked list (11 §11.10): every entry passes [`validate::fs_entry`].
#[derive(Debug, Clone, Default, PartialEq)]
pub struct FsList {
    /// At most [`MAX_FS_ENTRIES`], in the order they came.
    pub entries: Vec<FsEntry>,
    /// There are more.
    pub more: bool,
    /// Left out because of their names, by the other side or by us.
    pub left_out: u32,
}

/// Why looking failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum FsError {
    /// It could not be asked.
    #[error(transparent)]
    Start(#[from] PullError),
    /// The other side refused, or the connection ended.
    #[error("the request failed: {0:?}")]
    Failed(PullFailure),
    /// The answer breaks the rules.
    #[error("the answer is not valid")]
    Invalid,
}

/// Collects the answer to a list request. Sans-I/O: it bounds what is kept, whatever comes.
#[derive(Debug)]
pub struct FsListRx {
    reader: MessageReader<FsReply>,
    top: bool,
    seen: usize,
    ended: bool,
    list: FsList,
}

impl FsListRx {
    /// `top`: the list of shared folders was asked for.
    pub fn new(top: bool) -> Self {
        Self {
            reader: MessageReader::new(),
            top,
            seen: 0,
            ended: false,
            list: FsList::default(),
        }
    }

    /// The next bytes. True: that is enough, more is not wanted.
    pub fn feed(&mut self, mut chunk: &[u8]) -> Result<bool, FsError> {
        while !chunk.is_empty() {
            if self.ended {
                return Err(FsError::Invalid);
            }
            let Some(reply) = self.reader.read(&mut chunk).map_err(|_| FsError::Invalid)? else {
                break;
            };
            self.list.left_out = self.list.left_out.saturating_add(reply.left_out);
            for e in reply.entries {
                if self.seen == MAX_FS_ENTRIES {
                    self.list.more = true;
                    self.ended = true;
                    return Ok(true);
                }
                self.seen += 1;
                if validate::fs_entry(&e, self.top).is_some() {
                    self.list.entries.push(e);
                } else {
                    self.list.left_out = self.list.left_out.saturating_add(1);
                }
            }
            self.list.more |= reply.more;
            self.ended = reply.end;
        }
        Ok(false)
    }

    /// FIN, or [`feed`](Self::feed) said it is enough: the list, if it is complete.
    pub fn finish(self) -> Result<FsList, FsError> {
        if self.ended {
            Ok(self.list)
        } else {
            Err(FsError::Failed(PullFailure::Short))
        }
    }
}

fn read_failure(e: &quinn::ReadError) -> PullFailure {
    match e {
        quinn::ReadError::Reset(code) => {
            PullFailure::Reset(StreamCode::from_u64(code.into_inner()))
        }
        _ => PullFailure::SessionEnded,
    }
}

/// Stops the stream with `CANCELLED` unless it was read to its end.
struct Reading(RecvStream);

impl Drop for Reading {
    fn drop(&mut self) {
        let _ = self.0.stop(StreamCode::Cancelled.varint());
    }
}

async fn ask(conn: &Connection, request: &FsRequest, wait: Duration) -> Result<Reading, FsError> {
    let lost = FsError::Failed(PullFailure::SessionEnded);
    let mut buf = BytesMut::new();
    StreamHeader {
        kind: StreamKind::FsRpc as i32,
        transfer_id: 0,
        size: 0,
    }
    .encode_frame(&mut buf)
    .and_then(|()| request.encode_frame(&mut buf))
    .map_err(|_| FsError::Start(PullError::TooLarge))?;
    // Opening waits only while too many of our streams are open, so this too is "busy".
    let (mut send, recv) = timeout(wait, conn.open_bi())
        .await
        .map_err(|_| FsError::Failed(PullFailure::Reset(StreamCode::Busy)))?
        .map_err(|_| lost)?;
    let recv = Reading(recv);
    // A refusal before everything is written shows in the answer.
    let _ = timeout(wait, send.write_all(&buf)).await;
    let _ = send.finish();
    Ok(recv)
}

/// Ask for a list and collect it.
pub(crate) async fn list(
    conn: &Connection,
    request: &FsRequest,
    stall: Duration,
) -> Result<FsList, FsError> {
    let whole = async {
        let mut recv = ask(conn, request, stall).await?;
        let mut rx = FsListRx::new(request.folder == 0);
        let mut buf = vec![0u8; 16 << 10];
        loop {
            match recv.0.read(&mut buf).await {
                Ok(Some(n)) => {
                    if rx.feed(&buf[..n])? {
                        break;
                    }
                }
                Ok(None) => break,
                Err(e) => return Err(FsError::Failed(read_failure(&e))),
            }
        }
        rx.finish()
    };
    timeout(LIST_TIMEOUT, whole)
        .await
        .unwrap_or(Err(FsError::Failed(PullFailure::Stalled)))
}

/// Ask for a file of `size` bytes from `request.offset` on. After `Ok` the pieces arrive in `items`.
pub(crate) async fn read(
    conn: &Connection,
    request: &FsRequest,
    size: u64,
    items: mpsc::Sender<FileItem>,
    stall: Duration,
) -> Result<(), FsError> {
    let left = size
        .checked_sub(request.offset)
        .ok_or(FsError::Failed(PullFailure::SizeMismatch))?;
    let mut recv = ask(conn, request, stall).await?;
    let mut reader = MessageReader::<FsReply>::new();
    let mut buf = [0u8; 1024];
    let deadline = Instant::now() + stall;
    let (reply, rest) = loop {
        let n = match timeout_at(deadline, recv.0.read(&mut buf)).await {
            Err(_) => return Err(FsError::Failed(PullFailure::Stalled)),
            Ok(Ok(Some(n))) => n,
            Ok(Ok(None)) => return Err(FsError::Failed(PullFailure::Short)),
            Ok(Err(e)) => return Err(FsError::Failed(read_failure(&e))),
        };
        let mut chunk = &buf[..n];
        if let Some(r) = reader.read(&mut chunk).map_err(|_| FsError::Invalid)? {
            break (r, chunk.to_vec());
        }
    };
    if reply.size != size {
        return Err(FsError::Failed(PullFailure::SizeMismatch));
    }
    // The other side reads the part we have again, for the hash (11 §11.5).
    let first = Instant::now() + stall + Duration::from_secs(request.offset / REHASH_PER_SEC);
    read_file(&mut recv.0, FileRx::new(left), rest, items, first, stall).await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use nibble_proto::v1::FsEntryKind;

    fn entry(name: &str) -> FsEntry {
        FsEntry {
            name: name.into(),
            kind: FsEntryKind::File as i32,
            ..FsEntry::default()
        }
    }

    fn frames(replies: &[FsReply]) -> BytesMut {
        let mut b = BytesMut::new();
        for r in replies {
            r.encode_frame(&mut b).unwrap();
        }
        b
    }

    fn list(replies: &[FsReply], chunk: usize) -> Result<FsList, FsError> {
        let mut rx = FsListRx::new(false);
        for c in frames(replies).chunks(chunk) {
            if rx.feed(c)? {
                break;
            }
        }
        rx.finish()
    }

    fn block(entries: Vec<FsEntry>, end: bool) -> FsReply {
        FsReply {
            entries,
            end,
            ..FsReply::default()
        }
    }

    #[test]
    fn a_list_is_checked_and_joined() {
        let mut last = block(vec![entry("../b"), entry(".c"), entry("d")], true);
        last.left_out = 3;
        for chunk in [1, 7, 4096] {
            let l = list(&[block(vec![entry("a")], false), last.clone()], chunk).unwrap();
            let names: Vec<_> = l.entries.iter().map(|e| e.name.as_str()).collect();
            assert_eq!(names, ["a", "d"]);
            assert_eq!((l.left_out, l.more), (5, false));
        }
    }

    #[test]
    fn a_list_without_an_end_or_with_something_after_it_fails() {
        assert_eq!(list(&[], 9), Err(FsError::Failed(PullFailure::Short)));
        let open = block(vec![entry("a")], false);
        assert_eq!(list(&[open], 9), Err(FsError::Failed(PullFailure::Short)));
        let end = block(vec![], true);
        assert_eq!(list(&[end.clone(), end], 9), Err(FsError::Invalid));
    }

    #[test]
    fn an_endless_list_is_cut() {
        for name in ["a", "../a"] {
            let mut rx = FsListRx::new(false);
            let b = frames(&[block(vec![entry(name); 1000], false)]);
            let n = (0..1000).position(|_| rx.feed(&b).unwrap()).unwrap();
            assert_eq!(n, 10);
            let l = rx.finish().unwrap();
            assert!(l.more && l.entries.len() <= MAX_FS_ENTRIES);
            assert_eq!(l.entries.len() + l.left_out as usize, MAX_FS_ENTRIES);
        }
    }

    #[test]
    fn a_full_block_fits_in_a_frame() {
        let e = FsEntry {
            name: "\u{1f984}".repeat(63) + "abc",
            kind: FsEntryKind::Folder as i32,
            size: u64::MAX,
            modified_ms: -1,
            folder: u32::MAX,
        };
        let mut r = block(vec![e; ENTRIES_PER_REPLY], true);
        r.more = true;
        r.left_out = u32::MAX;
        let mut b = BytesMut::new();
        r.encode_frame(&mut b).unwrap();
    }

    #[test]
    fn one_request_and_nothing_else() {
        let req = FsRequest {
            folder: 3,
            path: vec!["a".into()],
            ..FsRequest::default()
        };
        let mut b = BytesMut::new();
        req.encode_frame(&mut b).unwrap();
        let mut rx = FsRequestRx::new();
        for c in b.chunks(1) {
            rx.feed(c).unwrap();
        }
        assert_eq!(rx.finish(), Ok(req));
        let cancelled = BadRequest::Reset(StreamCode::Cancelled);
        assert_eq!(FsRequestRx::new().finish(), Err(cancelled));
        let mut twice = b.to_vec();
        twice.extend_from_slice(&b);
        assert_eq!(FsRequestRx::new().feed(&twice), Err(cancelled));
        assert_eq!(
            FsRequestRx::new().feed(&[0xff, 0xff, 0x7f]),
            Err(BadRequest::Reset(StreamCode::TooLarge))
        );
        assert_eq!(
            FsRequestRx::new().feed(&[2, 0x12, 0x05]),
            Err(BadRequest::Violation)
        );
    }
}
