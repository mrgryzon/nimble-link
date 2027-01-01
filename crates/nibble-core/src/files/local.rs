// SPDX-License-Identifier: GPL-3.0-or-later
//! Files on Linux. A folder is opened once; everything in it is reached through that handle with
//! single names, so nothing outside it can be touched, whatever a peer sends.

use std::fs::{self, File};
use std::io;
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use nibble_proto::limits::MAX_FILE_NAME_BYTES;
use nibble_proto::validate::file_name;
use rustix::fs::{Access, AtFlags, CWD, Mode, OFlags, RenameFlags, ResolveFlags};
use rustix::io::Errno;

use super::names::{sendable_name, stored_name};
use super::{FileError, FileFolder, FileInfo, FileSource, FileStorage, OpenFile, PartialFile};
use crate::share::is_hidden;

/// Numbers tried until a name is free.
const MAX_TRIES: u32 = 1000;
/// Longest names to try, for file systems that allow less than usual (eCryptfs: 143).
const NAME_LIMITS: [usize; 3] = [MAX_FILE_NAME_BYTES, 143, 64];

/// [`FileStorage`] in ordinary folders.
#[derive(Debug, Clone, Default)]
pub struct LocalFiles {
    default: Option<PathBuf>,
}

impl LocalFiles {
    /// The default folder is `Nibble Link` in the user's downloads folder.
    pub fn new() -> Self {
        Self::default()
    }

    /// With another default folder.
    pub fn in_folder(default: impl Into<PathBuf>) -> Self {
        LocalFiles {
            default: Some(default.into()),
        }
    }

    fn default_path(&self) -> Result<PathBuf, FileError> {
        if let Some(d) = &self.default {
            return Ok(d.clone());
        }
        let user = directories::UserDirs::new().ok_or(FileError::Missing)?;
        let downloads = user
            .download_dir()
            .map_or_else(|| user.home_dir().join("Downloads"), Path::to_path_buf);
        Ok(downloads.join("Nibble Link"))
    }
}

impl FileStorage for LocalFiles {
    fn default_folder(&self) -> Result<String, FileError> {
        self.default_path()?
            .into_os_string()
            .into_string()
            .map_err(|_| FileError::Other("the path is not valid UTF-8".into()))
    }

    fn open_folder(&self, folder: &str) -> Result<Arc<dyn FileFolder>, FileError> {
        let path = Path::new(folder);
        if !path.is_absolute() {
            return Err(FileError::Missing);
        }
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
        // The default folder is where the system says downloads go, also if that is hidden or a link.
        let dir = if self.default_path().is_ok_and(|d| d == path) {
            fs::create_dir_all(path)?;
            rustix::fs::openat(CWD, path, flags, Mode::empty())
        } else {
            // A device that sends could start programs from a hidden folder (autostart, units). Both
            // the chosen path and where it leads count: dotfile tools link `~/.config/...` elsewhere.
            not_hidden(path)?;
            let real = fs::canonicalize(path)?;
            not_hidden(&real)?;
            // Without following links: what was checked is what is opened.
            let resolve = ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_MAGICLINKS;
            rustix::fs::openat2(CWD, &real, flags, Mode::empty(), resolve)
        }
        .map_err(io::Error::from)?;
        Ok(Arc::new(Folder(Arc::new(File::from(dir)))))
    }

    fn check_writable(&self, folder: &str) -> Result<(), FileError> {
        // The kernel answers for permissions and read-only mounts, and nothing is written.
        rustix::fs::access(folder, Access::WRITE_OK | Access::EXEC_OK)
            .map_err(|_| FileError::NotWritable)
    }
}

struct Folder(Arc<File>);

fn not_hidden(path: &Path) -> Result<(), FileError> {
    let hidden = |c| matches!(c, Component::Normal(n) if is_hidden(n));
    if path.components().any(hidden) {
        return Err(FileError::Hidden);
    }
    Ok(())
}

/// Only names of our own making reach the file system before a file is complete.
fn own_name(partial: &str) -> Result<&str, FileError> {
    if super::records::is_partial_name(partial) {
        Ok(partial)
    } else {
        Err(FileError::Other("not a partial file".into()))
    }
}

impl Folder {
    fn open(&self, partial: &str, flags: OFlags) -> Result<File, FileError> {
        let fd = rustix::fs::openat(
            &*self.0,
            own_name(partial)?,
            OFlags::RDWR | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC | flags,
            Mode::RUSR | Mode::WUSR,
        )
        .map_err(io::Error::from)?;
        Ok(File::from(fd))
    }

    fn partial(&self, file: File, partial: &str) -> Arc<dyn PartialFile> {
        Arc::new(Partial {
            dir: self.0.clone(),
            file,
            partial: partial.to_owned(),
        })
    }
}

impl FileFolder for Folder {
    fn create(&self, partial: &str) -> Result<Arc<dyn PartialFile>, FileError> {
        let file = self.open(partial, OFlags::CREATE | OFlags::EXCL)?;
        Ok(self.partial(file, partial))
    }

    fn reopen(&self, partial: &str) -> Result<Arc<dyn PartialFile>, FileError> {
        let file = self.open(partial, OFlags::empty())?;
        let meta = file.metadata()?;
        if !meta.is_file() || meta.nlink() != 1 {
            return Err(FileError::WrongKind);
        }
        Ok(self.partial(file, partial))
    }

    fn delete(&self, partial: &str) -> Result<(), FileError> {
        match rustix::fs::unlinkat(&*self.0, own_name(partial)?, AtFlags::empty()) {
            Ok(()) | Err(Errno::NOENT) => Ok(()),
            Err(e) => Err(io::Error::from(e).into()),
        }
    }

    fn free_space(&self) -> Result<u64, FileError> {
        let s = rustix::fs::fstatvfs(&*self.0).map_err(io::Error::from)?;
        Ok(s.f_bavail.saturating_mul(s.f_frsize))
    }
}

struct Partial {
    dir: Arc<File>,
    file: File,
    partial: String,
}

impl PartialFile for Partial {
    fn size(&self) -> Result<u64, FileError> {
        Ok(self.file.metadata()?.len())
    }

    fn read_at(&self, offset: u64, max: u32) -> Result<Vec<u8>, FileError> {
        read_at(&self.file, offset, max)
    }

    fn write_at(&self, offset: u64, data: &[u8]) -> Result<(), FileError> {
        Ok(self.file.write_all_at(data, offset)?)
    }

    fn finish(&self, name: &str) -> Result<String, FileError> {
        if !file_name(name) {
            return Err(FileError::Other("bad name".into()));
        }
        self.file.sync_all()?;
        // Still the file that we wrote and verified?
        let entry = rustix::fs::statat(&*self.dir, &*self.partial, AtFlags::SYMLINK_NOFOLLOW)
            .map_err(io::Error::from)?;
        let own = rustix::fs::fstat(&self.file).map_err(io::Error::from)?;
        if (entry.st_dev, entry.st_ino) != (own.st_dev, own.st_ino) {
            return Err(FileError::Missing);
        }
        let mut limits = NAME_LIMITS.into_iter();
        let mut limit = limits.next().unwrap_or(MAX_FILE_NAME_BYTES);
        let mut name = name.to_owned();
        let mut n = 0;
        while n < MAX_TRIES {
            let target = stored_name(&name, n, limit);
            match self.name_it(&target) {
                Ok(()) => {
                    let _ = self.dir.sync_all();
                    return Ok(target);
                }
                Err(Errno::EXIST) => n += 1,
                Err(Errno::NAMETOOLONG) => limit = limits.next().ok_or(FileError::NoSafeName)?,
                Err(Errno::INVAL | Errno::NOSYS | Errno::OPNOTSUPP | Errno::PERM) => {
                    // FAT and exFAT refuse some characters with the same error.
                    let plain = plain_name(&name);
                    if plain == name {
                        return Err(FileError::NoSafeName);
                    }
                    name = plain;
                }
                Err(e) => return Err(io::Error::from(e).into()),
            }
        }
        Err(FileError::NoSafeName)
    }
}

impl Partial {
    /// Give the file the name `target`; fails with `EXIST` if anything has it. Both ways are one step
    /// in the file system. There is no third way: checking first and renaming then could replace a file
    /// that appeared in between.
    fn name_it(&self, target: &str) -> Result<(), Errno> {
        let (dir, partial) = (&*self.dir, &*self.partial);
        match rustix::fs::renameat_with(dir, partial, dir, target, RenameFlags::NOREPLACE) {
            Err(Errno::INVAL | Errno::NOSYS | Errno::OPNOTSUPP) => {}
            r => return r,
        }
        rustix::fs::linkat(dir, partial, dir, target, AtFlags::empty())?;
        let _ = rustix::fs::unlinkat(dir, partial, AtFlags::empty());
        Ok(())
    }
}

/// Without the characters that FAT and exFAT refuse.
fn plain_name(name: &str) -> String {
    let s: String = name
        .chars()
        .map(|c| if "\"*:<>?|".contains(c) { '_' } else { c })
        .collect();
    let end = s.trim_end_matches(['.', ' ']).len();
    format!("{}{}", &s[..end], "_".repeat(s.len() - end))
}

fn read_at(file: &File, offset: u64, max: u32) -> Result<Vec<u8>, FileError> {
    let mut buf = vec![0; max as usize];
    let mut len = 0;
    while len < buf.len() {
        match file.read_at(&mut buf[len..], offset + len as u64) {
            Ok(0) => break,
            Ok(n) => len += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e.into()),
        }
    }
    buf.truncate(len);
    Ok(buf)
}

/// A file to send, by path. A symlink is followed: the user picked it.
#[derive(Clone)]
pub struct LocalFile(PathBuf);

impl LocalFile {
    /// The file at `path`.
    pub fn new(path: impl Into<PathBuf>) -> Self {
        LocalFile(path.into())
    }

    /// An open regular file for sending, however it was opened.
    pub(crate) fn opened(file: File, name: &str) -> Arc<dyn OpenFile> {
        Arc::new(Opened {
            file,
            name: sendable_name(name),
        })
    }
}

impl std::fmt::Debug for LocalFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("LocalFile")
    }
}

impl FileSource for LocalFile {
    fn open(&self) -> Result<Arc<dyn OpenFile>, FileError> {
        // Not blocking, so that a named pipe without a writer cannot hold us up; what it is, is asked
        // of the handle.
        let fd = rustix::fs::openat(
            CWD,
            &self.0,
            OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOCTTY | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(io::Error::from)?;
        let file = File::from(fd);
        if !file.metadata()?.is_file() {
            return Err(FileError::WrongKind);
        }
        let name = self
            .0
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        Ok(Self::opened(file, &name))
    }
}

struct Opened {
    file: File,
    name: String,
}

impl OpenFile for Opened {
    fn info(&self) -> Result<FileInfo, FileError> {
        let m = self.file.metadata()?;
        Ok(FileInfo {
            name: self.name.clone(),
            size: m.len(),
            // The time of the last change of the inode too: it cannot be set back.
            stamp: format!(
                "{}:{}:{}.{}:{}.{}",
                m.dev(),
                m.ino(),
                m.mtime(),
                m.mtime_nsec(),
                m.ctime(),
                m.ctime_nsec()
            ),
        })
    }

    fn read_at(&self, offset: u64, max: u32) -> Result<Vec<u8>, FileError> {
        read_at(&self.file, offset, max)
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::{PermissionsExt, symlink};

    use super::*;

    const PART: &str = ".nibble-00112233445566778899aabbccddeeff-0.part";

    /// The usual name of a temporary folder is hidden.
    fn temp() -> tempfile::TempDir {
        tempfile::Builder::new()
            .prefix("nibble-files-")
            .tempdir()
            .unwrap()
    }

    fn folder() -> (tempfile::TempDir, Arc<dyn FileFolder>) {
        let d = temp();
        let f = LocalFiles::new()
            .open_folder(d.path().to_str().unwrap())
            .unwrap();
        (d, f)
    }

    fn store(f: &dyn FileFolder, name: &str, data: &[u8]) -> Result<String, FileError> {
        let p = f.create(PART)?;
        p.write_at(0, data)?;
        p.finish(name)
    }

    #[test]
    fn a_folder_without_write_permission_is_not_for_received_files() {
        let d = temp();
        let path = d.path().to_str().unwrap();
        let mode = |m| fs::set_permissions(d.path(), fs::Permissions::from_mode(m)).unwrap();
        let storage = LocalFiles::new();
        storage.check_writable(path).unwrap();
        // No write, and no search.
        for m in [0o500, 0o600] {
            mode(m);
            // Root may do it all the same.
            if fs::File::create(d.path().join("probe")).is_err() {
                assert_eq!(storage.check_writable(path), Err(FileError::NotWritable));
            }
        }
        mode(0o700);
        assert_eq!(fs::read_dir(d.path()).unwrap().count(), 0);
    }

    #[test]
    fn nothing_is_replaced_and_nothing_is_executable() {
        let (d, f) = folder();
        assert_eq!(store(&*f, "a.sh", b"one").unwrap(), "a.sh");
        assert_eq!(store(&*f, "a.sh", b"two").unwrap(), "a (1).sh");
        // A dangling link and a folder have the name too.
        symlink("/nonexistent/target", d.path().join("b")).unwrap();
        fs::create_dir(d.path().join("c")).unwrap();
        assert_eq!(store(&*f, "b", b"x").unwrap(), "b (1)");
        assert_eq!(store(&*f, "c", b"x").unwrap(), "c (1)");
        assert_eq!(store(&*f, ".profile", b"x").unwrap(), "_.profile");
        assert_eq!(fs::read(d.path().join("a.sh")).unwrap(), b"one");
        assert_eq!(fs::read(d.path().join("a (1).sh")).unwrap(), b"two");
        let mode = |n: &str| fs::metadata(d.path().join(n)).unwrap().permissions().mode();
        assert_eq!(mode("a.sh") & 0o7777, 0o600);
        assert!(!d.path().join(PART).exists());
    }

    #[test]
    fn a_name_that_is_a_path_is_refused_here_too() {
        let (d, f) = folder();
        for bad in ["../x", "/tmp/x", "a/b", "..", ""] {
            assert!(store(&*f, bad, b"x").is_err(), "{bad:?}");
            f.delete(PART).unwrap();
        }
        assert_eq!(fs::read_dir(d.path()).unwrap().count(), 0);
        for bad in ["x", "../x", ".nibble-zz-0.part", "/etc/passwd"] {
            assert!(f.create(bad).is_err());
            assert!(f.reopen(bad).is_err());
            assert!(f.delete(bad).is_err());
        }
    }

    #[test]
    fn a_planted_partial_is_not_followed() {
        let (d, f) = folder();
        let victim = d.path().join("victim");
        fs::write(&victim, b"mine").unwrap();
        symlink(&victim, d.path().join(PART)).unwrap();
        assert!(f.create(PART).is_err());
        assert!(f.reopen(PART).is_err());
        f.delete(PART).unwrap();
        fs::hard_link(&victim, d.path().join(PART)).unwrap();
        assert!(f.create(PART).is_err());
        assert_eq!(f.reopen(PART).err(), Some(FileError::WrongKind));
        f.delete(PART).unwrap();
        assert_eq!(fs::read(&victim).unwrap(), b"mine");
        // Swapped while we wrote: what gets the name is what we wrote, or nothing.
        let p = f.create(PART).unwrap();
        fs::remove_file(d.path().join(PART)).unwrap();
        fs::write(d.path().join(PART), b"other").unwrap();
        assert_eq!(p.finish("a"), Err(FileError::Missing));
        assert!(!d.path().join("a").exists());
    }

    #[test]
    fn the_folder_stays_the_same_when_its_path_changes() {
        let root = temp();
        let (dir, elsewhere) = (root.path().join("in"), root.path().join("elsewhere"));
        fs::create_dir(&dir).unwrap();
        fs::create_dir(&elsewhere).unwrap();
        let f = LocalFiles::new()
            .open_folder(dir.to_str().unwrap())
            .unwrap();
        let p = f.create(PART).unwrap();
        fs::rename(&dir, root.path().join("moved")).unwrap();
        symlink(&elsewhere, &dir).unwrap();
        p.finish("a").unwrap();
        assert!(root.path().join("moved/a").exists());
        assert_eq!(fs::read_dir(&elsewhere).unwrap().count(), 0);
    }

    #[test]
    fn a_missing_folder_is_only_created_if_it_is_the_default() {
        let root = temp();
        let default = root.path().join("a/b");
        let s = LocalFiles::in_folder(&default);
        assert!(s.open_folder(&s.default_folder().unwrap()).is_ok());
        assert!(default.is_dir());
        let other = root.path().join("other");
        assert_eq!(
            s.open_folder(other.to_str().unwrap()).err(),
            Some(FileError::Missing)
        );
        assert!(s.open_folder("relative").is_err());
        assert!(!other.exists());
    }

    #[test]
    fn a_hidden_folder_is_refused_unless_it_is_the_default() {
        let root = temp();
        let r = root.path();
        for dir in [
            ".config/autostart",
            "dotfiles/autostart",
            "plain",
            ".data/Downloads",
        ] {
            fs::create_dir_all(r.join(dir)).unwrap();
        }
        symlink(r.join(".config/autostart"), r.join("to-hidden")).unwrap();
        symlink(r.join("dotfiles/autostart"), r.join(".config/linked")).unwrap();
        symlink(r.join("plain"), r.join("to-plain")).unwrap();
        symlink(r.join(".data/Downloads"), r.join("Downloads")).unwrap();
        let s = LocalFiles::in_folder(r.join(".data/Downloads"));
        let open = |p: &str| s.open_folder(r.join(p).to_str().unwrap()).map(drop);
        for bad in [
            ".config/autostart",
            "to-hidden",
            ".config/linked",
            // The default, but by another path.
            "Downloads",
        ] {
            assert_eq!(open(bad), Err(FileError::Hidden), "{bad}");
        }
        for good in ["plain", "to-plain", "dotfiles/autostart", ".data/Downloads"] {
            assert_eq!(open(good), Ok(()), "{good}");
        }
        // The default may be a link.
        let s = LocalFiles::in_folder(r.join("Downloads"));
        assert!(s.open_folder(&s.default_folder().unwrap()).is_ok());
        // Nothing is wrong with these for receiving; the system says what may be written.
        assert!(s.open_folder("/").is_ok() && s.open_folder("/proc").is_ok());
    }

    /// The way without `RENAME_NOREPLACE`.
    #[test]
    fn a_hard_link_does_not_replace_either() {
        let (d, f) = folder();
        fs::write(d.path().join("a"), b"old").unwrap();
        f.create(PART).unwrap();
        let dir = File::open(d.path()).unwrap();
        assert_eq!(
            rustix::fs::linkat(&dir, PART, &dir, "a", AtFlags::empty()),
            Err(Errno::EXIST)
        );
        assert_eq!(fs::read(d.path().join("a")).unwrap(), b"old");
    }

    #[test]
    fn fat_names() {
        assert_eq!(plain_name("a 12:30?.png"), "a 12_30_.png");
        assert_eq!(plain_name("a. ."), "a___");
        assert_eq!(plain_name("a.png"), "a.png");
    }

    #[test]
    fn only_regular_files_are_sent() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("a.txt");
        fs::write(&p, b"hello").unwrap();
        let link = d.path().join("link");
        symlink(&p, &link).unwrap();
        let open = |p: &Path| LocalFile::new(p).open();
        let f = open(&link).unwrap();
        let i = f.info().unwrap();
        assert_eq!((i.name.as_str(), i.size), ("link", 5));
        assert_eq!(f.read_at(1, 3).unwrap(), b"ell");
        assert_eq!(f.read_at(4, 100).unwrap(), b"o");
        assert_eq!(f.read_at(5, 100).unwrap(), b"");
        assert_eq!(open(d.path()).err(), Some(FileError::WrongKind));
        assert_eq!(
            open(Path::new("/dev/null")).err(),
            Some(FileError::WrongKind)
        );
        let fifo = d.path().join("fifo");
        rustix::fs::mknodat(CWD, &fifo, rustix::fs::FileType::Fifo, Mode::RUSR, 0).unwrap();
        assert_eq!(open(&fifo).err(), Some(FileError::WrongKind));
        assert_eq!(open(&d.path().join("no")).err(), Some(FileError::Missing));
        // The clock of the file system may be a few milliseconds coarse.
        std::thread::sleep(std::time::Duration::from_millis(20));
        fs::write(&p, b"hellO").unwrap();
        assert_ne!(open(&p).unwrap().info().unwrap().stamp, i.stamp);
    }
}
