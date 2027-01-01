// SPDX-License-Identifier: GPL-3.0-or-later
//! Small file helpers: private directories (0700), atomic private files (0600: write a temporary
//! file, `fsync`, rename, `fsync` the directory), and the data-directory lock.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};

/// Largest state file read back (peer store, address cache, state): far above any real size.
pub(crate) const MAX_STATE_FILE: u64 = 4 << 20;

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Create `dir` (and parents) and make it mode 0700. The directory must be dedicated to Nibble
/// Link: its mode is changed. A symlink or a non-directory is refused.
pub(crate) fn ensure_private_dir(dir: &Path) -> io::Result<()> {
    let mut b = fs::DirBuilder::new();
    b.recursive(true);
    #[cfg(unix)]
    b.mode(0o700);
    b.create(dir)?;
    let meta = fs::symlink_metadata(dir)?;
    if !meta.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a directory (or a symlink)",
        ));
    }
    #[cfg(unix)]
    if meta.permissions().mode() & 0o777 != 0o700 {
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Write `data` to `path` atomically with mode 0600: a reader sees the old or the new content,
/// never a mix, even after a crash.
pub(crate) fn atomic_write(path: &Path, data: &[u8]) -> io::Result<()> {
    let dir = path.parent().unwrap_or(Path::new("."));
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "bad file name"))?;
    let tmp: PathBuf = dir.join(format!(
        ".{name}.tmp.{}.{}",
        std::process::id(),
        TMP_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let result = (|| {
        let mut o = OpenOptions::new();
        o.write(true).create_new(true);
        #[cfg(unix)]
        o.mode(0o600);
        let mut f = o.open(&tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
        drop(f);
        fs::rename(&tmp, path)?;
        // Make the rename durable. Failing to sync the directory is not fatal.
        if let Ok(d) = File::open(dir) {
            let _ = d.sync_all();
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

/// Read a private file: `None` if it does not exist. Refuses symlinks, non-files, files larger
/// than `max` and (on Unix) files whose mode grants anything to group or others.
pub(crate) fn read_private(path: &Path, max: u64) -> Result<Option<Vec<u8>>, ReadError> {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(ReadError::Io(e)),
    };
    if !meta.is_file() {
        return Err(ReadError::NotAFile);
    }
    let f = File::open(path).map_err(ReadError::Io)?;
    // Check the opened file itself (not the path), so a swap after the check above is caught.
    let meta = f.metadata().map_err(ReadError::Io)?;
    if !meta.is_file() {
        return Err(ReadError::NotAFile);
    }
    #[cfg(unix)]
    if meta.permissions().mode() & 0o077 != 0 {
        return Err(ReadError::Permissions);
    }
    if meta.len() > max {
        return Err(ReadError::TooLarge);
    }
    let mut out = Vec::with_capacity(meta.len() as usize);
    use std::io::Read;
    f.take(max + 1)
        .read_to_end(&mut out)
        .map_err(ReadError::Io)?;
    if out.len() as u64 > max {
        return Err(ReadError::TooLarge);
    }
    Ok(Some(out))
}

/// Why [`read_private`] failed.
#[derive(Debug)]
pub(crate) enum ReadError {
    /// A symlink, directory or other non-regular file.
    NotAFile,
    /// The mode grants access to group or others.
    Permissions,
    /// Larger than allowed.
    TooLarge,
    /// I/O.
    Io(io::Error),
}

impl std::fmt::Display for ReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ReadError::NotAFile => f.write_str("not a regular file"),
            ReadError::Permissions => f.write_str("file mode is wider than 0600"),
            ReadError::TooLarge => f.write_str("file too large"),
            ReadError::Io(e) => write!(f, "{e}"),
        }
    }
}

/// An exclusive lock on the data directory, held for the life of a `Core`.
#[derive(Debug)]
pub(crate) struct DirLock(#[allow(dead_code)] File);

impl DirLock {
    /// Lock `<dir>/lock`. `Ok(None)` if another process or `Core` holds it.
    pub(crate) fn acquire(dir: &Path) -> io::Result<Option<Self>> {
        let mut o = OpenOptions::new();
        o.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        o.mode(0o600);
        let f = o.open(dir.join("lock"))?;
        match f.try_lock() {
            Ok(()) => Ok(Some(Self(f))),
            Err(fs::TryLockError::WouldBlock) => Ok(None),
            Err(fs::TryLockError::Error(e)) => Err(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn atomic_private_files() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join("a/b");
        ensure_private_dir(&dir).unwrap();
        #[cfg(unix)]
        assert_eq!(
            fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        let p = dir.join("x.json");
        atomic_write(&p, b"one").unwrap();
        atomic_write(&p, b"two").unwrap();
        assert_eq!(read_private(&p, 10).unwrap().unwrap(), b"two");
        #[cfg(unix)]
        assert_eq!(
            fs::metadata(&p).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(matches!(read_private(&p, 2), Err(ReadError::TooLarge)));
        assert!(read_private(&dir.join("missing"), 10).unwrap().is_none());
        // No temporary files left behind.
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        #[cfg(unix)]
        {
            fs::set_permissions(&p, fs::Permissions::from_mode(0o644)).unwrap();
            assert!(matches!(read_private(&p, 10), Err(ReadError::Permissions)));
            std::os::unix::fs::symlink(&p, dir.join("link")).unwrap();
            assert!(matches!(
                read_private(&dir.join("link"), 10),
                Err(ReadError::NotAFile)
            ));
        }
    }

    #[test]
    fn dir_lock_is_exclusive() {
        let d = tempfile::tempdir().unwrap();
        let a = DirLock::acquire(d.path()).unwrap();
        assert!(a.is_some());
        assert!(DirLock::acquire(d.path()).unwrap().is_none());
        drop(a);
        assert!(DirLock::acquire(d.path()).unwrap().is_some());
    }
}
