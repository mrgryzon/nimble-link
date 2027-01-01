// SPDX-License-Identifier: GPL-3.0-or-later
//! Shared folders on Linux (11 §11.11, ADR 0016).
//!
//! A request opens the shared folder by its stored path, checks again that it may be shared, and opens
//! what is below with **one** `openat2` call that the kernel resolves without leaving the folder, following a
//! link or entering another mount. There is no second way: without `openat2`, or with any other
//! error, the place is not available. What was opened is then asked what it is; the path is never used twice.

use std::collections::HashSet;
use std::ffi::{CStr, OsStr};
use std::fs::{self, File};
use std::io;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};

use nibble_proto::validate::fs_name;
use rustix::fs::{
    AtFlags, CWD, Dir, FileType, Mode, OFlags, ResolveFlags, StatxAttributes, StatxFlags,
};
use rustix::io::Errno;

use super::{FolderBlock, FolderEntry, FolderReader, FolderSharing, ShareError, SharedRoot};
use crate::files::{FileError, LocalFile, OpenFile};

/// Entries read at once.
const BLOCK: usize = 128;
/// Places of the system that are no ordinary folders.
const SYSTEM: [&str; 4] = ["/proc", "/sys", "/dev", "/run"];
/// Mounted disks are here.
const MEDIA: &str = "/run/media";

/// Links from the file systems' own IDs to their disks, kept by udev.
const BY_UUID: &str = "/dev/disk/by-uuid";

/// Tells folders apart, whatever path leads to them.
type Id = (u64, u64);

/// [`FolderSharing`] in ordinary folders.
#[derive(Debug, Clone)]
pub struct LocalShares {
    home: Option<PathBuf>,
    own: Vec<PathBuf>,
}

impl LocalShares {
    /// `own`: folders of this app (data, configuration, state). They, what is in them and what contains
    /// them cannot be shared.
    pub fn new(own: impl IntoIterator<Item = PathBuf>) -> Self {
        LocalShares {
            home: std::env::home_dir().filter(|h| h.is_absolute()),
            own: own.into_iter().collect(),
        }
    }

    /// With another home folder.
    pub fn with_home(mut self, home: impl Into<PathBuf>) -> Self {
        self.home = Some(home.into());
        self
    }

    /// Open the folder at `path`, a path without links, if it may be shared, and say which disk it is on
    /// if that is not the home folder's ([`SharedRoot::volume`]).
    fn root(&self, path: &Path) -> Result<(OwnedFd, Option<u64>), ShareError> {
        plain_path(path)?;
        let dir = rustix::fs::openat2(
            CWD,
            path,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
            ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_MAGICLINKS,
        )
        .map_err(|e| match e {
            Errno::NOSYS | Errno::PERM => ShareError::Unsupported,
            _ => ShareError::Missing,
        })?;
        let id = fd_id(&dir).map_err(|_| ShareError::Missing)?;
        // Not knowing where the home folder is, nothing can be told apart from it.
        let home = self.home.as_deref().ok_or(ShareError::Home)?;
        if around(home)?.contains(&id) || home.starts_with(path) {
            return Err(ShareError::Home);
        }
        // Another disk may come to the same place. No inode check: a folder that the user deletes
        // and makes again stays shared.
        let volume = if id.0 == fs::metadata(home).map_err(|_| ShareError::Home)?.dev() {
            None
        } else {
            // The kernel's ID of a FAT or XFS disk is only its device number, which the next disk in the
            // same slot gets too: so first the ID that is on the disk.
            match disk_id(Path::new(BY_UUID), id.0) {
                Some(disk) => Some(disk),
                None => {
                    let s = rustix::fs::fstatvfs(&dir).map_err(|_| ShareError::Missing)?;
                    Some(s.f_fsid)
                }
            }
        };
        let above = around(path)?;
        for own in &self.own {
            if around(own)?.contains(&id)
                || own.starts_with(path)
                || path.starts_with(own)
                || path_id(own)?.is_some_and(|own| above.contains(&own))
            {
                return Err(ShareError::Protected);
            }
        }
        Ok((dir, volume))
    }

    /// [`LocalShares::root`] of a stored folder: still on the disk it was shared from?
    fn stored(&self, location: &str, volume: Option<u64>) -> Result<OwnedFd, ShareError> {
        let (dir, now) = self.root(Path::new(location))?;
        if volume.is_some() && now != volume {
            return Err(ShareError::Missing);
        }
        Ok(dir)
    }

    /// Open the folder or file at `names` below a shared folder. `flags` say what it has to be.
    fn below(
        &self,
        location: &str,
        volume: Option<u64>,
        names: &[String],
        folder: bool,
    ) -> Result<File, FileError> {
        let refuse = |_| FileError::Missing;
        // The caller checked them; this is the last place to be sure.
        if !names.iter().all(|n| fs_name(n)) {
            return Err(FileError::Missing);
        }
        let root = self
            .stored(location, volume)
            .map_err(|_| FileError::Missing)?;
        if names.is_empty() {
            return if folder {
                Ok(File::from(root))
            } else {
                Err(FileError::WrongKind)
            };
        }
        let path = names.join("/");
        // Without reading rights to it first, so that a device or pipe is not opened at all.
        let look = File::from(beneath(root.as_fd(), &path, OFlags::PATH).map_err(refuse)?);
        let before = look.metadata()?;
        if !right_kind(&before, folder) {
            return Err(FileError::WrongKind);
        }
        let kind = if folder {
            OFlags::DIRECTORY
        } else {
            OFlags::empty()
        };
        let flags = OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOCTTY | kind;
        let file = File::from(beneath(root.as_fd(), &path, flags).map_err(refuse)?);
        let after = file.metadata()?;
        if !right_kind(&after, folder) || meta_id(&after) != meta_id(&before) {
            return Err(FileError::WrongKind);
        }
        Ok(file)
    }
}

/// The one way to anything below a shared folder.
fn beneath(root: BorrowedFd<'_>, path: &str, flags: OFlags) -> Result<OwnedFd, Errno> {
    rustix::fs::openat2(
        root,
        path,
        flags | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::BENEATH
            | ResolveFlags::NO_SYMLINKS
            | ResolveFlags::NO_MAGICLINKS
            | ResolveFlags::NO_XDEV,
    )
}

fn right_kind(m: &fs::Metadata, folder: bool) -> bool {
    if folder { m.is_dir() } else { m.is_file() }
}

fn meta_id(m: &fs::Metadata) -> Id {
    (m.dev(), m.ino())
}

fn fd_id(fd: &OwnedFd) -> io::Result<Id> {
    let s = rustix::fs::fstat(fd)?;
    Ok((s.st_dev, s.st_ino))
}

/// The folder at `path`, links followed; `None` if there is none.
fn path_id(path: &Path) -> Result<Option<Id>, ShareError> {
    match fs::metadata(path) {
        Ok(m) => Ok(Some(meta_id(&m))),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(ShareError::Protected),
    }
}

/// The folder at `path` and all that contain it, by what they are and not by name: a bind mount has
/// another path. Empty if it does not exist.
fn around(path: &Path) -> Result<HashSet<Id>, ShareError> {
    let real = match fs::canonicalize(path) {
        Ok(p) => p,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(HashSet::new()),
        Err(_) => return Err(ShareError::Protected),
    };
    real.ancestors()
        .filter_map(|p| path_id(p).transpose())
        .collect()
}

/// The ID (UUID, or FAT's serial number) of the file system on device `dev` as a number, by the links in
/// `by_uuid`. None for what is not directly on one disk (btrfs, network), and without udev.
fn disk_id(by_uuid: &Path, dev: u64) -> Option<u64> {
    let entries = fs::read_dir(by_uuid).ok()?.flatten();
    let name = entries
        .filter(|e| fs::metadata(e.path()).is_ok_and(|m| m.rdev() == dev))
        .map(|e| e.file_name())
        .min()?;
    // FNV-1a: it is stored, so it must stay the same. Who can choose the ID of a disk can copy it too.
    let hash = |h: u64, b: &u8| (h ^ u64::from(*b)).wrapping_mul(0x0100_0000_01b3);
    let bytes = name.as_encoded_bytes();
    Some(bytes.iter().fold(0xcbf2_9ce4_8422_2325, hash))
}

/// Is this part of a path hidden? Programs start from some hidden folders, so nothing is shared from
/// one, and nothing received is stored in one.
pub(crate) fn is_hidden(name: &OsStr) -> bool {
    name.as_encoded_bytes().starts_with(b".")
}

/// Checks on the path itself: absolute, text, not hidden, not of the system.
fn plain_path(path: &Path) -> Result<(), ShareError> {
    if !path.is_absolute() {
        return Err(ShareError::Missing);
    }
    let mut parts = 0;
    for c in path.components() {
        match c {
            Component::RootDir => {}
            Component::Normal(n) => match n.to_str() {
                None => return Err(ShareError::Path),
                Some(_) if is_hidden(n) => return Err(ShareError::Hidden),
                Some(_) => parts += 1,
            },
            _ => return Err(ShareError::Missing),
        }
    }
    if parts == 0 {
        return Err(ShareError::Root);
    }
    let media = path.starts_with(MEDIA) && path != Path::new(MEDIA);
    if SYSTEM.iter().any(|s| path.starts_with(s)) && !media {
        return Err(ShareError::Protected);
    }
    Ok(())
}

impl FolderSharing for LocalShares {
    fn resolve(&self, folder: &str) -> Result<SharedRoot, ShareError> {
        if !Path::new(folder).is_absolute() {
            return Err(ShareError::Missing);
        }
        // A link is followed once, now; what is stored and shown is where it leads.
        let path = fs::canonicalize(folder).map_err(|_| ShareError::Missing)?;
        let (_, volume) = self.root(&path)?;
        let text = |s: &std::ffi::OsStr| s.to_str().map(str::to_owned).ok_or(ShareError::Path);
        Ok(SharedRoot {
            name: text(path.file_name().ok_or(ShareError::Root)?)?,
            location: text(path.as_os_str())?,
            volume,
        })
    }

    fn list(
        &self,
        location: &str,
        volume: Option<u64>,
        path: Vec<String>,
    ) -> Result<Arc<dyn FolderReader>, FileError> {
        let dir = self.below(location, volume, &path, true)?;
        let entries = Dir::new(dir.try_clone()?).map_err(io::Error::from)?;
        Ok(Arc::new(Reader {
            dir,
            entries: Mutex::new(entries),
        }))
    }

    fn open(
        &self,
        location: &str,
        volume: Option<u64>,
        path: Vec<String>,
    ) -> Result<Arc<dyn OpenFile>, FileError> {
        let file = self.below(location, volume, &path, false)?;
        Ok(LocalFile::opened(file, path.last().map_or("", |n| n)))
    }
}

struct Reader {
    dir: File,
    entries: Mutex<Dir>,
}

impl Reader {
    /// What `name` is; `None` if it is not for others.
    fn look(&self, name: &CStr, hint: FileType) -> Option<(bool, u64, i64)> {
        if !matches!(
            hint,
            FileType::RegularFile | FileType::Directory | FileType::Unknown
        ) {
            return None;
        }
        let s = rustix::fs::statx(
            &self.dir,
            name,
            AtFlags::SYMLINK_NOFOLLOW | AtFlags::NO_AUTOMOUNT,
            StatxFlags::TYPE | StatxFlags::SIZE | StatxFlags::MTIME,
        )
        .ok()?;
        // Another file system is mounted there: it was not picked, and cannot be opened.
        if s.stx_attributes.contains(StatxAttributes::MOUNT_ROOT) {
            return None;
        }
        let folder = match FileType::from_raw_mode(s.stx_mode.into()) {
            FileType::RegularFile => false,
            FileType::Directory => true,
            _ => return None,
        };
        let ms = s
            .stx_mtime
            .tv_sec
            .saturating_mul(1000)
            .saturating_add(i64::from(s.stx_mtime.tv_nsec / 1_000_000));
        Some((folder, if folder { 0 } else { s.stx_size }, ms))
    }
}

impl FolderReader for Reader {
    fn next(&self) -> Result<Option<FolderBlock>, FileError> {
        let mut entries = self.entries.lock().unwrap_or_else(|p| p.into_inner());
        let mut block = FolderBlock::default();
        for _ in 0..BLOCK {
            let Some(e) = entries.read() else {
                return Ok((block != FolderBlock::default()).then_some(block));
            };
            let e = e.map_err(io::Error::from)?;
            let name = e.file_name();
            // Also `.` and `..`.
            if name.to_bytes().starts_with(b".") {
                continue;
            }
            let Some((folder, size, modified_ms)) = self.look(name, e.file_type()) else {
                continue;
            };
            match name.to_str() {
                Ok(name) => block.entries.push(FolderEntry {
                    name: name.to_owned(),
                    folder,
                    size,
                    modified_ms,
                }),
                Err(_) => block.left_out += 1,
            }
        }
        Ok(Some(block))
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::symlink;
    use std::os::unix::net::UnixListener;

    use rustix::fs::{RenameFlags, mknodat, renameat_with};

    use super::*;

    /// `home/Share` is the shared folder, `home/data` belongs to the app.
    struct Setup {
        _dir: tempfile::TempDir,
        home: PathBuf,
        shares: LocalShares,
    }

    fn setup() -> Setup {
        // The usual name of a temporary folder is hidden.
        let dir = tempfile::Builder::new()
            .prefix("nibble-share-")
            .tempdir()
            .unwrap();
        let home = dir.path().canonicalize().unwrap().join("home");
        fs::create_dir_all(home.join("Share/sub/deeper")).unwrap();
        fs::create_dir_all(home.join("data/inside")).unwrap();
        fs::write(home.join("Share/a.txt"), "aaa").unwrap();
        fs::write(home.join("Share/sub/b.txt"), "b").unwrap();
        fs::write(home.join("secret"), "secret").unwrap();
        let shares = LocalShares::new([home.join("data")]).with_home(&home);
        Setup {
            _dir: dir,
            home,
            shares,
        }
    }

    impl Setup {
        fn share(&self) -> PathBuf {
            self.home.join("Share")
        }

        fn resolve(&self, p: impl AsRef<Path>) -> Result<SharedRoot, ShareError> {
            self.shares.resolve(p.as_ref().to_str().unwrap())
        }

        fn open(&self, names: &[&str]) -> Result<Arc<dyn OpenFile>, FileError> {
            let names = names.iter().map(|n| (*n).to_owned()).collect();
            self.shares
                .open(self.share().to_str().unwrap(), None, names)
        }

        fn list(&self, names: &[&str]) -> Result<(Vec<String>, u32), FileError> {
            let names = names.iter().map(|n| (*n).to_owned()).collect();
            let share = self.share();
            let r = self.shares.list(share.to_str().unwrap(), None, names)?;
            Ok(collect(&*r))
        }
    }

    fn collect(r: &dyn FolderReader) -> (Vec<String>, u32) {
        let (mut names, mut left_out) = (Vec::new(), 0);
        while let Some(b) = r.next().unwrap() {
            assert!(b.entries.len() <= BLOCK);
            names.extend(b.entries.into_iter().map(|e| e.name));
            left_out += b.left_out;
        }
        names.sort();
        (names, left_out)
    }

    #[test]
    fn only_ordinary_folders_can_be_picked() {
        let s = setup();
        let h = &s.home;
        fs::create_dir_all(h.join(".hidden/in")).unwrap();
        let ok = s.resolve(s.share()).unwrap();
        assert_eq!(ok.name, "Share");
        assert_eq!(Path::new(&ok.location), s.share());
        for (path, why) in [
            (PathBuf::from("/"), ShareError::Root),
            (h.clone(), ShareError::Home),
            (h.join("Share/.."), ShareError::Home),
            (h.parent().unwrap().to_path_buf(), ShareError::Home),
            ("/tmp".into(), ShareError::Home),
            (h.join(".hidden"), ShareError::Hidden),
            (h.join(".hidden/in"), ShareError::Hidden),
            (h.join("data"), ShareError::Protected),
            (h.join("data/inside"), ShareError::Protected),
            ("/proc/self".into(), ShareError::Protected),
            ("/dev".into(), ShareError::Protected),
            ("/sys".into(), ShareError::Protected),
            (h.join("missing"), ShareError::Missing),
            (h.join("secret"), ShareError::Missing),
            ("Share".into(), ShareError::Missing),
            ("".into(), ShareError::Missing),
        ] {
            assert_eq!(s.resolve(&path).unwrap_err(), why, "{}", path.display());
        }
        // A folder that contains one of ours.
        let outer = LocalShares::new([s.share().join("sub/deeper")]).with_home(h);
        let e = outer.resolve(s.share().to_str().unwrap()).unwrap_err();
        assert_eq!(e, ShareError::Protected);
        assert!(
            outer
                .list(s.share().to_str().unwrap(), None, Vec::new())
                .is_err()
        );
        let inner = outer.resolve(s.share().join("sub").to_str().unwrap());
        assert_eq!(inner.unwrap_err(), ShareError::Protected);
        // Without a known home folder nothing is shared.
        let lost = LocalShares {
            home: None,
            own: Vec::new(),
        };
        let e = lost.resolve(s.share().to_str().unwrap()).unwrap_err();
        assert_eq!(e, ShareError::Home);
        // A name that is no text.
        let odd = h.join(OsStr::from_bytes(b"b\xffd"));
        fs::create_dir(&odd).unwrap();
        symlink(&odd, h.join("to-odd")).unwrap();
        let e = s.resolve(h.join("to-odd")).unwrap_err();
        assert_eq!(e, ShareError::Path);
    }

    /// Two file systems without mounting anything: the home folder is in `/dev/shm`.
    #[test]
    fn another_disk_at_the_same_place_is_not_shared() {
        let s = setup();
        let shm = tempfile::Builder::new()
            .prefix("nibble-share-")
            .tempdir_in("/dev/shm")
            .unwrap();
        let other = shm.path().canonicalize().unwrap();
        assert_ne!(
            fs::metadata(&other).unwrap().dev(),
            fs::metadata(s.share()).unwrap().dev(),
            "the test needs two file systems"
        );
        // On the disk of the home folder nothing is remembered.
        assert_eq!(s.resolve(s.share()).unwrap().volume, None);
        let away = s.shares.clone().with_home(&other);
        let root = away.resolve(s.share().to_str().unwrap()).unwrap();
        let volume = root.volume.expect("another file system than home");
        let there = |shares: &LocalShares, volume| {
            let names = vec!["a.txt".to_owned()];
            let file = shares.open(&root.location, volume, names).is_ok();
            let list = shares.list(&root.location, volume, Vec::new()).is_ok();
            assert_eq!(
                (file, list),
                (shares.available(&root.location, volume), file)
            );
            file
        };
        assert!(there(&away, Some(volume)));
        // Another disk there.
        assert!(!there(&away, Some(volume ^ 1)));
        // The disk is gone: the place is on the home folder's file system.
        assert!(!there(&s.shares, Some(volume)));
        // A folder that is made again, and one that was shared without the ID.
        fs::rename(s.share(), s.home.join("old")).unwrap();
        fs::create_dir(s.share()).unwrap();
        fs::write(s.share().join("a.txt"), "new").unwrap();
        assert!(there(&away, Some(volume)) && there(&away, None) && there(&s.shares, None));
    }

    /// Two sticks that get the same device number one after the other. `/dev/null` stands in for the disk.
    #[test]
    fn disks_are_told_apart_by_their_own_id() {
        let d = tempfile::tempdir().unwrap();
        let dev = fs::metadata("/dev/null").unwrap().rdev();
        let id = || disk_id(d.path(), dev);
        assert_eq!(id(), None);
        symlink("/dev/zero", d.path().join("0000-0001")).unwrap();
        symlink("gone", d.path().join("0000-0002")).unwrap();
        assert_eq!(id(), None);
        symlink("/dev/null", d.path().join("1234-ABCD")).unwrap();
        let first = id();
        assert!(first.is_some() && first == id());
        fs::rename(d.path().join("1234-ABCD"), d.path().join("1234-ABCE")).unwrap();
        assert!(id().is_some() && id() != first);
        // The reference value of FNV-1a for "a": the stored number means the same in every version.
        fs::rename(d.path().join("1234-ABCE"), d.path().join("a")).unwrap();
        assert_eq!(id(), Some(0xaf63_dc4c_8601_ec8c));
        assert_eq!(disk_id(&d.path().join("no-udev"), dev), None);
    }

    #[test]
    fn a_link_is_followed_once_when_it_is_picked() {
        let s = setup();
        let link = s.home.join("Link");
        symlink(s.share(), &link).unwrap();
        let r = s.resolve(&link).unwrap();
        assert_eq!(
            (r.name.as_str(), Path::new(&r.location)),
            ("Share", &*s.share())
        );
        // A link to what cannot be shared does not help.
        fs::remove_file(&link).unwrap();
        symlink(s.home.join("data"), &link).unwrap();
        assert_eq!(s.resolve(&link).unwrap_err(), ShareError::Protected);
        // A stored place that became a link, or whose parent did, is not available.
        let moved = s.home.join("Moved");
        fs::rename(s.share(), &moved).unwrap();
        symlink(&moved, s.share()).unwrap();
        assert!(s.list(&[]).is_err() && s.open(&["a.txt"]).is_err());
        let through = link.join("inside");
        assert!(
            s.shares
                .list(through.to_str().unwrap(), None, Vec::new())
                .is_err()
        );
    }

    #[test]
    fn a_folder_is_checked_again_at_each_use() {
        let s = setup();
        assert!(s.list(&[]).is_ok());
        // The app's folder is moved into the shared one; only what it is tells, not where it was.
        fs::rename(s.home.join("data"), s.share().join("data")).unwrap();
        symlink(s.share().join("data"), s.home.join("data")).unwrap();
        assert!(s.list(&[]).is_err() && s.open(&["a.txt"]).is_err());
    }

    #[test]
    fn hidden_things_links_and_special_files_are_not_there() {
        let s = setup();
        let share = s.share();
        fs::write(share.join(".hidden"), "x").unwrap();
        fs::create_dir(share.join(".dir")).unwrap();
        fs::write(share.join(".dir/x"), "x").unwrap();
        symlink(s.home.join("secret"), share.join("link")).unwrap();
        symlink(&s.home, share.join("up")).unwrap();
        symlink("sub", share.join("inner")).unwrap();
        symlink("a.txt", share.join("same")).unwrap();
        let _socket = UnixListener::bind(share.join("socket")).unwrap();
        let dir = File::open(&share).unwrap();
        mknodat(&dir, "pipe", FileType::Fifo, Mode::RUSR | Mode::WUSR, 0).unwrap();
        // Only root can make one; then it is tested too.
        let null = rustix::fs::makedev(1, 3);
        let mode = Mode::RUSR | Mode::WUSR;
        let _ = mknodat(&dir, "device", FileType::CharacterDevice, mode, null);
        fs::write(share.join("new\nline"), "x").unwrap();
        fs::write(share.join(OsStr::from_bytes(b"b\xffd")), "x").unwrap();
        fs::write(share.join(OsStr::from_bytes(b".b\xffd")), "x").unwrap();
        symlink("a.txt", share.join(OsStr::from_bytes(b"l\xff"))).unwrap();

        // The core counts the name with the line break.
        let (names, left_out) = s.list(&[]).unwrap();
        assert_eq!(names, ["a.txt", "new\nline", "sub"]);
        assert_eq!(left_out, 1);
        for file in [
            &[".hidden"][..],
            &[".dir", "x"],
            &["link"],
            &["up", "secret"],
            &["inner", "b.txt"],
            &["same"],
            &["socket"],
            &["pipe"],
            &["device"],
            &["new\nline"],
            &["sub"],
            &["missing"],
            &["a.txt", "x"],
            &[".."],
            &["..", "secret"],
            &["sub", "..", "a.txt"],
            &["sub/b.txt"],
            &["/etc/passwd"],
            &["a.txt\0"],
            &["."],
            &[""],
            &[],
        ] {
            assert!(s.open(file).is_err(), "{file:?}");
        }
        for folder in [
            &[".dir"][..],
            &["up"],
            &["inner"],
            &["a.txt"],
            &["pipe"],
            &[".."],
            &["sub", ".."],
            &["/"],
            &["missing"],
        ] {
            assert!(s.list(folder).is_err(), "{folder:?}");
        }
        assert_eq!(s.list(&["sub"]).unwrap().0, ["b.txt", "deeper"]);
        let f = s.open(&["sub", "b.txt"]).unwrap();
        assert_eq!(f.read_at(0, 10).unwrap(), b"b");
        assert_eq!(f.info().unwrap().size, 1);
    }

    #[test]
    fn what_is_mounted_below_is_not_there() {
        // `/proc` is one; `/` cannot be shared, so this asks the functions below that check.
        let root = File::open("/").unwrap();
        let open = |p| beneath(root.as_fd(), p, OFlags::PATH);
        assert_eq!(open("proc/version").unwrap_err(), Errno::XDEV);
        assert_eq!(open("proc").unwrap_err(), Errno::XDEV);
        let r = Reader {
            entries: Mutex::new(Dir::new(root.try_clone().unwrap()).unwrap()),
            dir: root,
        };
        let (names, _) = collect(&r);
        assert!(names.contains(&"etc".to_owned()) && !names.contains(&"proc".to_owned()));
    }

    #[test]
    fn swapping_a_folder_for_a_link_never_leads_outside() {
        let s = setup();
        let share = s.share();
        fs::create_dir(s.home.join("outside")).unwrap();
        fs::write(s.home.join("outside/b.txt"), "secret").unwrap();
        symlink(s.home.join("outside"), share.join("other")).unwrap();
        let dir = File::open(&share).unwrap();
        let stop = std::sync::atomic::AtomicBool::new(false);
        let (mut read, mut refused) = (0, 0);
        std::thread::scope(|t| {
            t.spawn(|| {
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    renameat_with(&dir, "sub", &dir, "other", RenameFlags::EXCHANGE).unwrap();
                }
            });
            let end = std::time::Instant::now() + std::time::Duration::from_secs(20);
            while (read < 200 || refused < 200) && std::time::Instant::now() < end {
                match s.open(&["sub", "b.txt"]) {
                    Ok(f) => {
                        assert_eq!(f.read_at(0, 10).unwrap(), b"b");
                        read += 1;
                    }
                    Err(_) => refused += 1,
                }
                if let Ok((names, _)) = s.list(&["sub"]) {
                    assert_eq!(names, ["b.txt", "deeper"]);
                }
            }
            stop.store(true, std::sync::atomic::Ordering::Relaxed);
        });
        assert!(read > 0 && refused > 0, "{read} {refused}");
    }

    #[test]
    fn a_large_folder_comes_in_blocks() {
        let s = setup();
        for i in 0..300 {
            fs::write(s.share().join(format!("sub/deeper/f{i}")), "").unwrap();
        }
        assert_eq!(s.list(&["sub", "deeper"]).unwrap().0.len(), 300);
    }
}
