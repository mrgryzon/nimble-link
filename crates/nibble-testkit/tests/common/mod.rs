// SPDX-License-Identifier: GPL-3.0-or-later
//! Helpers of the tests that move files.

#![allow(dead_code)] // each test program uses some of them

use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use nibble_core::{FileError, FileFolder, FileStorage, FileTransfer, LocalFiles, PartialFile};
use nibble_testkit::harness::Peer;

/// A file of `len` bytes that do not repeat every block.
pub fn make(dir: &Path, name: &str, len: u64) -> PathBuf {
    fs::create_dir_all(dir).unwrap();
    let path = dir.join(name);
    let mut f = std::io::BufWriter::new(fs::File::create(&path).unwrap());
    for i in 0..len / 8 {
        f.write_all(&i.wrapping_mul(0x9e37_79b9_7f4a_7c15).to_le_bytes())
            .unwrap();
    }
    f.write_all(&[7; 8][..(len % 8) as usize]).unwrap();
    f.into_inner().unwrap();
    path
}

/// The names in the folder, sorted, with unfinished files.
pub fn names(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    v.sort();
    v
}

pub fn no_partial(dir: &Path) {
    let end = Instant::now() + Duration::from_secs(5);
    while names(dir).iter().any(|n| n.ends_with(".part")) {
        assert!(Instant::now() < end, "left behind: {:?}", names(dir));
        std::thread::sleep(Duration::from_millis(20));
    }
}

pub fn incoming(t: &FileTransfer) -> bool {
    t.incoming
}

/// Wait until some transfer of `p` has at least `n` bytes.
pub fn wait_bytes(p: &Peer, n: u64) {
    p.wait_until("bytes of a file", |o| {
        o.files.values().any(|t| t.done_bytes >= n)
    });
}

/// Files on a disk that is slow or full.
#[derive(Default)]
pub struct Disk {
    dir: PathBuf,
    /// Milliseconds for each write.
    pub delay: AtomicU64,
    /// Once this much is written, writes wait until it is 0 again; 0: never.
    pub hold: AtomicU64,
    /// Pretend to have this much space; 0: the real value.
    pub free: AtomicU64,
    /// Writes fail as if the disk were full.
    pub full: AtomicBool,
    pub written: AtomicU64,
}

struct Storage(Arc<Disk>);
struct Folder(Arc<Disk>, Arc<dyn FileFolder>);
struct Partial(Arc<Disk>, Arc<dyn PartialFile>);

impl Disk {
    pub fn install(p: &mut Peer, set: impl FnOnce(&Disk)) -> Arc<Disk> {
        let d = Arc::new(Disk {
            dir: p.received(),
            ..Disk::default()
        });
        set(&d);
        p.restart_with_storage(Arc::new(Storage(d.clone())));
        d
    }
}

impl FileStorage for Storage {
    fn default_folder(&self) -> Result<String, FileError> {
        LocalFiles::in_folder(&self.0.dir).default_folder()
    }
    fn open_folder(&self, folder: &str) -> Result<Arc<dyn FileFolder>, FileError> {
        let inner = LocalFiles::in_folder(&self.0.dir).open_folder(folder)?;
        Ok(Arc::new(Folder(self.0.clone(), inner)))
    }
}

impl FileFolder for Folder {
    fn create(&self, partial: &str) -> Result<Arc<dyn PartialFile>, FileError> {
        Ok(Arc::new(Partial(self.0.clone(), self.1.create(partial)?)))
    }
    fn reopen(&self, partial: &str) -> Result<Arc<dyn PartialFile>, FileError> {
        Ok(Arc::new(Partial(self.0.clone(), self.1.reopen(partial)?)))
    }
    fn delete(&self, partial: &str) -> Result<(), FileError> {
        self.1.delete(partial)
    }
    fn free_space(&self) -> Result<u64, FileError> {
        match self.0.free.load(Ordering::Relaxed) {
            0 => self.1.free_space(),
            n => Ok(n.saturating_sub(self.0.written.load(Ordering::Relaxed))),
        }
    }
}

impl PartialFile for Partial {
    fn size(&self) -> Result<u64, FileError> {
        self.1.size()
    }
    fn read_at(&self, offset: u64, max: u32) -> Result<Vec<u8>, FileError> {
        self.1.read_at(offset, max)
    }
    fn write_at(&self, offset: u64, data: &[u8]) -> Result<(), FileError> {
        if self.0.full.load(Ordering::Relaxed) {
            return Err(FileError::Full);
        }
        std::thread::sleep(Duration::from_millis(self.0.delay.load(Ordering::Relaxed)));
        while (1..=self.0.written.load(Ordering::Relaxed))
            .contains(&self.0.hold.load(Ordering::Relaxed))
        {
            std::thread::sleep(Duration::from_millis(1));
        }
        self.0
            .written
            .fetch_add(data.len() as u64, Ordering::Relaxed);
        self.1.write_at(offset, data)
    }
    fn finish(&self, name: &str) -> Result<String, FileError> {
        self.1.finish(name)
    }
}
