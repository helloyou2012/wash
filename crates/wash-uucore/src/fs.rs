//! The filesystem abstraction used by every tool.
//!
//! Tools never touch `std::fs` directly. They are handed a `&dyn FileSystem`
//! through [`crate::ToolContext`]. This has three benefits:
//!
//! * the same tool code runs against a real filesystem or an in-memory /
//!   sandboxed one (tests, virtual shell roots, future VFS support);
//! * path policy (the POSIX ↔ Win32 dialect contract) lives in one place;
//! * errors are ordinary `io::Error`s with predictable kinds.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// Coarse file kind. Mirrors the distinctions tools actually need.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileKind {
    File,
    Dir,
    Symlink,
    Other,
}

/// Metadata for a filesystem entry.
#[derive(Debug, Clone)]
pub struct Metadata {
    pub kind: FileKind,
    pub len: u64,
    pub readonly: bool,
    /// Unix permission bits (lower 12 bits), when available.
    pub mode: Option<u32>,
    /// Owner user id, when available.
    pub uid: Option<u32>,
    /// Owner group id, when available.
    pub gid: Option<u32>,
    pub modified: Option<SystemTime>,
    pub accessed: Option<SystemTime>,
    pub created: Option<SystemTime>,
}

impl Metadata {
    pub fn is_file(&self) -> bool {
        self.kind == FileKind::File
    }
    pub fn is_dir(&self) -> bool {
        self.kind == FileKind::Dir
    }
    pub fn is_symlink(&self) -> bool {
        self.kind == FileKind::Symlink
    }

    fn from_std(md: &fs::Metadata, kind: FileKind) -> Self {
        #[cfg(unix)]
        let mode = {
            use std::os::unix::fs::PermissionsExt;
            Some(md.permissions().mode() & 0o7777)
        };
        #[cfg(not(unix))]
        let mode = None;
        #[cfg(unix)]
        let (uid, gid) = {
            use std::os::unix::fs::MetadataExt;
            (Some(md.uid()), Some(md.gid()))
        };
        #[cfg(not(unix))]
        let (uid, gid) = (None, None);
        Self {
            kind,
            len: md.len(),
            readonly: md.permissions().readonly(),
            mode,
            uid,
            gid,
            modified: md.modified().ok(),
            accessed: md.accessed().ok(),
            created: md.created().ok(),
        }
    }
}

impl From<&fs::Metadata> for Metadata {
    fn from(md: &fs::Metadata) -> Self {
        let ft = md.file_type();
        let kind = if ft.is_symlink() {
            FileKind::Symlink
        } else if ft.is_dir() {
            FileKind::Dir
        } else if ft.is_file() {
            FileKind::File
        } else {
            FileKind::Other
        };
        Metadata::from_std(md, kind)
    }
}

/// A directory entry returned by [`FileSystem::read_dir`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirEntryInfo {
    pub name: std::ffi::OsString,
    pub path: PathBuf,
    pub kind: FileKind,
}

/// The filesystem interface consumed by tools.
///
/// Implementations must be thread-safe. Operations take paths that have
/// already been resolved against the tool's working directory by the caller
/// (`ToolContext::path`), so implementations may treat relative paths as
/// relative to the process cwd.
pub trait FileSystem: Send + Sync {
    /// Metadata following symlinks (`stat`).
    fn metadata(&self, path: &Path) -> io::Result<Metadata>;
    /// Metadata of the link itself (`lstat`).
    fn symlink_metadata(&self, path: &Path) -> io::Result<Metadata>;
    fn read_dir(&self, path: &Path) -> io::Result<Vec<DirEntryInfo>>;
    fn open_read(&self, path: &Path) -> io::Result<Box<dyn Read + Send>>;
    /// Open for writing. `append` seeks to the end; `truncate` empties an
    /// existing file; `create_new` fails with `AlreadyExists` if it exists.
    fn open_write(
        &self,
        path: &Path,
        append: bool,
        create_new: bool,
        truncate: bool,
    ) -> io::Result<Box<dyn Write + Send>>;
    fn create_dir(&self, path: &Path) -> io::Result<()>;
    fn create_dir_all(&self, path: &Path) -> io::Result<()>;
    fn remove_file(&self, path: &Path) -> io::Result<()>;
    fn remove_dir(&self, path: &Path) -> io::Result<()>;
    fn remove_dir_all(&self, path: &Path) -> io::Result<()>;
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()>;
    fn hard_link(&self, from: &Path, to: &Path) -> io::Result<()>;
    fn read_link(&self, path: &Path) -> io::Result<PathBuf>;
    fn symlink(&self, target: &Path, link: &Path) -> io::Result<()>;
    fn set_permissions(&self, path: &Path, mode: u32) -> io::Result<()>;
    fn set_times(
        &self,
        path: &Path,
        atime: Option<SystemTime>,
        mtime: Option<SystemTime>,
    ) -> io::Result<()>;
    fn canonicalize(&self, path: &Path) -> io::Result<PathBuf>;

    /// True if anything exists at `path` (symlinks are not followed).
    fn exists(&self, path: &Path) -> bool {
        self.symlink_metadata(path).is_ok()
    }

    /// Lexically absolute form of `path` relative to the process cwd. Does not
    /// touch the filesystem and does not resolve symlinks.
    fn absolute(&self, path: &Path) -> PathBuf {
        if path.is_absolute() {
            path.to_path_buf()
        } else {
            std::env::current_dir()
                .unwrap_or_else(|_| PathBuf::from("."))
                .join(path)
        }
    }

    /// Copy a regular file's contents (not metadata) and return bytes copied.
    /// Implementations may override this with a fast path.
    fn copy_file(&self, from: &Path, to: &Path) -> io::Result<u64> {
        let mut reader = self.open_read(from)?;
        let mut writer = self.open_write(to, false, false, true)?;
        let n = io::copy(&mut reader, &mut writer)?;
        writer.flush()?;
        Ok(n)
    }
}

/// The real, host filesystem.
#[derive(Debug, Clone, Copy, Default)]
pub struct RealFs;

impl RealFs {
    pub fn new() -> Self {
        Self
    }
}

fn kind_of(ft: fs::FileType) -> FileKind {
    if ft.is_symlink() {
        FileKind::Symlink
    } else if ft.is_dir() {
        FileKind::Dir
    } else if ft.is_file() {
        FileKind::File
    } else {
        FileKind::Other
    }
}

impl FileSystem for RealFs {
    fn metadata(&self, path: &Path) -> io::Result<Metadata> {
        fs::metadata(path).map(|m| Metadata::from(&m))
    }

    fn symlink_metadata(&self, path: &Path) -> io::Result<Metadata> {
        fs::symlink_metadata(path).map(|m| Metadata::from(&m))
    }

    fn read_dir(&self, path: &Path) -> io::Result<Vec<DirEntryInfo>> {
        let mut out = Vec::new();
        for entry in fs::read_dir(path)? {
            let entry = entry?;
            let ft = entry.file_type()?;
            out.push(DirEntryInfo {
                name: entry.file_name(),
                path: entry.path(),
                kind: kind_of(ft),
            });
        }
        Ok(out)
    }

    fn open_read(&self, path: &Path) -> io::Result<Box<dyn Read + Send>> {
        Ok(Box::new(File::open(path)?))
    }

    fn open_write(
        &self,
        path: &Path,
        append: bool,
        create_new: bool,
        truncate: bool,
    ) -> io::Result<Box<dyn Write + Send>> {
        let mut opts = OpenOptions::new();
        opts.write(true);
        if create_new {
            opts.create_new(true);
        } else {
            opts.create(true);
        }
        if append {
            opts.append(true);
        }
        if truncate {
            opts.truncate(true);
        }
        Ok(Box::new(opts.open(path)?))
    }

    fn create_dir(&self, path: &Path) -> io::Result<()> {
        fs::create_dir(path)
    }

    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        fs::create_dir_all(path)
    }

    fn remove_file(&self, path: &Path) -> io::Result<()> {
        fs::remove_file(path)
    }

    fn remove_dir(&self, path: &Path) -> io::Result<()> {
        fs::remove_dir(path)
    }

    fn remove_dir_all(&self, path: &Path) -> io::Result<()> {
        // std's remove_dir_all does not follow symlinks. It also handles the
        // read-only-file-on-Windows case since Rust 1.77.
        fs::remove_dir_all(path)
    }

    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        fs::rename(from, to)
    }

    fn hard_link(&self, from: &Path, to: &Path) -> io::Result<()> {
        fs::hard_link(from, to)
    }

    fn read_link(&self, path: &Path) -> io::Result<PathBuf> {
        fs::read_link(path)
    }

    fn symlink(&self, target: &Path, link: &Path) -> io::Result<()> {
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(target, link)
        }
        #[cfg(windows)]
        {
            // Without following the target yet, pick directory symlink when
            // the target currently resolves to a directory.
            if fs::metadata(target).map(|m| m.is_dir()).unwrap_or(false) {
                std::os::windows::fs::symlink_dir(target, link)
            } else {
                std::os::windows::fs::symlink_file(target, link)
            }
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = (target, link);
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "symlinks are not supported on this platform",
            ))
        }
    }

    fn set_permissions(&self, path: &Path, mode: u32) -> io::Result<()> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(path, fs::Permissions::from_mode(mode))
        }
        #[cfg(not(unix))]
        {
            let mut perms = fs::metadata(path)?.permissions();
            // Only the owner-write bit is meaningful for readonly on Windows.
            perms.set_readonly(mode & 0o200 == 0);
            fs::set_permissions(path, perms)
        }
    }

    fn set_times(
        &self,
        path: &Path,
        atime: Option<SystemTime>,
        mtime: Option<SystemTime>,
    ) -> io::Result<()> {
        set_times_impl(path, atime, mtime)
    }

    fn canonicalize(&self, path: &Path) -> io::Result<PathBuf> {
        fs::canonicalize(path)
    }
}

#[cfg(unix)]
fn set_times_impl(path: &Path, atime: Option<SystemTime>, mtime: Option<SystemTime>) -> io::Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::MetadataExt;

    let cpath = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL byte"))?;
    let times = [
        timespec_for(atime),
        timespec_for(mtime),
    ];
    // AT_FDCWD == -100, AT_SYMLINK_NOFOLLOW == 0x2000 on Linux; we want to
    // follow symlinks (touch semantics), so no flags.
    let rc = unsafe { libc::utimensat(libc::AT_FDCWD, cpath.as_ptr(), times.as_ptr(), 0) };
    if rc == 0 {
        return Ok(());
    }
    let err = io::Error::last_os_error();
    // Some filesystems do not support utimensat on directories opened via
    // path: fall back to the metadata-free futimens on an open handle.
    if let (Ok(file), Some(mtime)) = (File::open(path), mtime) {
        let _ = file.set_modified(mtime);
        let _ = (file.metadata().map(|m| m.ino()), err.kind());
    }
    Err(err)
}

#[cfg(unix)]
fn timespec_for(t: Option<SystemTime>) -> libc::timespec {
    match t {
        None => libc::timespec {
            tv_sec: 0,
            tv_nsec: libc::UTIME_OMIT,
        },
        Some(t) => match t.duration_since(SystemTime::UNIX_EPOCH) {
            Ok(d) => libc::timespec {
                tv_sec: d.as_secs() as libc::time_t,
                tv_nsec: d.subsec_nanos() as libc::c_long,
            },
            Err(e) => {
                let d = e.duration();
                let (sec, nsec) = (d.as_secs() as libc::time_t, d.subsec_nanos() as libc::c_long);
                if nsec == 0 {
                    libc::timespec {
                        tv_sec: -sec,
                        tv_nsec: 0,
                    }
                } else {
                    libc::timespec {
                        tv_sec: -sec - 1,
                        tv_nsec: 1_000_000_000 - nsec,
                    }
                }
            }
        },
    }
}

#[cfg(not(unix))]
fn set_times_impl(path: &Path, atime: Option<SystemTime>, mtime: Option<SystemTime>) -> io::Result<()> {
    let file = OpenOptions::new()
        .write(true)
        .open(path)
        .or_else(|_| File::open(path))?;
    let mut times = fs::FileTimes::new();
    if let Some(a) = atime {
        times = times.set_accessed(a);
    }
    if let Some(m) = mtime {
        times = times.set_modified(m);
    }
    file.set_times(times)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    #[test]
    fn real_fs_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let fs = RealFs::new();
        let sub = dir.path().join("sub");
        fs.create_dir_all(&sub).unwrap();
        assert!(fs.metadata(&sub).unwrap().is_dir());

        let file = sub.join("a.txt");
        {
            let mut w = fs.open_write(&file, false, true, true).unwrap();
            w.write_all(b"hello").unwrap();
        }
        // create_new refuses to overwrite.
        assert!(fs.open_write(&file, false, true, true).is_err());
        let mut r = fs.open_read(&file).unwrap();
        let mut buf = String::new();
        r.read_to_string(&mut buf).unwrap();
        assert_eq!(buf, "hello");

        let entries = fs.read_dir(&sub).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "a.txt");
        assert_eq!(entries[0].kind, FileKind::File);

        let dst = sub.join("b.txt");
        assert_eq!(fs.copy_file(&file, &dst).unwrap(), 5);
        fs.rename(&dst, &sub.join("c.txt")).unwrap();
        assert!(!fs.exists(&dst));

        // Append mode.
        {
            let mut w = fs.open_write(&file, true, false, false).unwrap();
            w.write_all(b" world").unwrap();
        }
        let mut r = fs.open_read(&file).unwrap();
        let mut buf = String::new();
        r.read_to_string(&mut buf).unwrap();
        assert_eq!(buf, "hello world");

        // set_times then read back mtime.
        let target = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_600_000_000);
        fs.set_times(&file, Some(target), Some(target)).unwrap();
        let md = fs.metadata(&file).unwrap();
        let delta = md
            .modified
            .unwrap()
            .duration_since(target)
            .unwrap_or_else(|e| e.duration());
        assert!(delta.as_secs() < 2, "mtime delta too large: {:?}", delta);

        fs.remove_file(&file).unwrap();
        fs.remove_dir_all(&dir.path().join("sub")).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_and_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let fs = RealFs::new();
        let target = dir.path().join("target");
        fs.open_write(&target, false, true, true).unwrap().write_all(b"x").unwrap();
        fs.set_permissions(&target, 0o640).unwrap();
        let link = dir.path().join("link");
        fs.symlink(Path::new("target"), &link).unwrap();
        assert_eq!(fs.symlink_metadata(&link).unwrap().kind, FileKind::Symlink);
        assert_eq!(fs.metadata(&link).unwrap().kind, FileKind::File);
        assert_eq!(fs.read_link(&link).unwrap(), PathBuf::from("target"));
        let md = fs.metadata(&target).unwrap();
        assert_eq!(md.mode.unwrap() & 0o777, 0o640);
        assert!(!md.readonly);
    }

}
