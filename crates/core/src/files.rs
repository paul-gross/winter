//! The file port: how the library reads and writes files, and its one adapter over the operating system.
//!
//! Reading and writing are separate authorities: a module that takes only [`ReadFiles`] cannot change a file.

use std::ffi::OsString;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use time::OffsetDateTime;

use crate::programs::ProviderSystem;
use crate::services::host::{
    FileId, HttpError, HttpGet, ProcStat, ProviderHost, Proxies, Signal, SignalError,
};

/// The operating system's provider host, with one monotonic origin per invocation.
pub struct OsProviderHost<'a> {
    system: ProviderSystem,
    working_dir: PathBuf,
    executable: PathBuf,
    http: &'a dyn HttpGet,
}

impl<'a> OsProviderHost<'a> {
    /// A host for the invocation whose working directory is `working_dir` and whose executable is
    /// `executable`, reading HTTP through `http`.
    pub fn new(working_dir: PathBuf, executable: PathBuf, http: &'a dyn HttpGet) -> Self {
        Self {
            system: ProviderSystem::new(),
            working_dir,
            executable,
            http,
        }
    }
}

impl ProviderHost for OsProviderHost<'_> {
    fn http_get(&self, url: &str, timeout: Duration, proxies: &Proxies) -> Result<u16, HttpError> {
        self.http.get(url, timeout, proxies)
    }

    fn is_dir(&self, path: &Path) -> bool {
        path.is_dir()
    }

    fn is_file(&self, path: &Path) -> bool {
        path.is_file()
    }

    fn is_executable(&self, path: &Path) -> bool {
        self.system.is_executable(path)
    }

    fn is_writable_dir(&self, path: &Path) -> bool {
        path.is_dir() && self.system.is_writable(path)
    }

    fn working_dir(&self) -> &Path {
        &self.working_dir
    }

    fn executable(&self) -> &Path {
        &self.executable
    }

    fn exists(&self, path: &Path) -> bool {
        path.exists()
    }

    fn read(&self, path: &Path) -> io::Result<Vec<u8>> {
        std::fs::read(path)
    }

    fn create_dir(&self, path: &Path) -> io::Result<()> {
        accept_kind(std::fs::create_dir(path), io::ErrorKind::AlreadyExists)
    }

    fn create_dir_all(&self, path: &Path, mode: u32) -> io::Result<()> {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(mode)
            .create(path)
    }

    fn replace(&self, path: &Path, bytes: &[u8]) -> io::Result<()> {
        let mut temporary = path.as_os_str().to_owned();
        temporary.push(".tmp");
        std::fs::write(&temporary, bytes)?;
        std::fs::rename(&temporary, path)
    }

    fn remove(&self, path: &Path) -> io::Result<()> {
        accept_kind(std::fs::remove_file(path), io::ErrorKind::NotFound)
    }

    fn remove_dir_all(&self, path: &Path) -> io::Result<()> {
        accept_kind(std::fs::remove_dir_all(path), io::ErrorKind::NotFound)
    }

    fn list_dir(&self, path: &Path) -> io::Result<Vec<OsString>> {
        match std::fs::read_dir(path) {
            Ok(entries) => entries
                .map(|entry| entry.map(|entry| entry.file_name()))
                .collect(),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(error) => Err(error),
        }
    }

    fn file_id(&self, path: &Path) -> Option<FileId> {
        let metadata = std::fs::metadata(path).ok()?;
        Some(FileId {
            dev: metadata.dev(),
            ino: metadata.ino(),
            len: metadata.len(),
            modified: metadata.modified().ok()?.into(),
        })
    }

    fn read_from(&self, path: &Path, offset: u64, max: usize) -> io::Result<Vec<u8>> {
        let mut file = std::fs::File::open(path)?;
        file.seek(SeekFrom::Start(offset))?;
        let mut bytes = Vec::new();
        file.take(max as u64).read_to_end(&mut bytes)?;
        Ok(bytes)
    }

    fn lock(&self, path: &Path) -> io::Result<LockGuard> {
        let file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)?;
        lock_exclusive(&file)?;
        Ok(LockGuard { _file: Some(file) })
    }

    fn uid(&self) -> u32 {
        self.system.uid()
    }

    fn pids(&self) -> Vec<u32> {
        let Ok(entries) = std::fs::read_dir("/proc") else {
            return Vec::new();
        };
        entries
            .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse().ok())
            .collect()
    }

    fn cmdline(&self, pid: u32) -> Option<Vec<Vec<u8>>> {
        let bytes = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
        if bytes.is_empty() {
            return Some(Vec::new());
        }
        let bytes = bytes.strip_suffix(&[0]).unwrap_or(&bytes);
        Some(bytes.split(|byte| *byte == 0).map(<[u8]>::to_vec).collect())
    }

    fn stat(&self, pid: u32) -> Option<ProcStat> {
        let bytes = std::fs::read(format!("/proc/{pid}/stat")).ok()?;
        // comm is arbitrary bytes and may itself contain closing parentheses.
        let end = bytes.iter().rposition(|byte| *byte == b')')?;
        let fields = std::str::from_utf8(&bytes[end + 1..]).ok()?;
        let fields: Vec<_> = fields.split_whitespace().collect();
        Some(ProcStat {
            state: fields.first()?.chars().next()?,
            ppid: fields.get(1)?.parse().ok()?,
            pgrp: fields.get(2)?.parse().ok()?,
            session: fields.get(3)?.parse().ok()?,
            start_ticks: fields.get(19)?.parse().ok()?,
        })
    }

    fn signal(&self, pid: u32, signal: Signal) -> Result<(), SignalError> {
        self.system.signal(pid, signal)
    }

    fn now(&self) -> OffsetDateTime {
        self.system.now()
    }

    fn monotonic(&self) -> Duration {
        self.system.monotonic()
    }

    fn sleep(&self, duration: Duration) {
        self.system.sleep(duration);
    }

    fn os(&self) -> &'static str {
        self.system.os()
    }
}

fn accept_kind(result: io::Result<()>, kind: io::ErrorKind) -> io::Result<()> {
    match result {
        Err(error) if error.kind() == kind => Ok(()),
        other => other,
    }
}

/// An exclusive provider lock, released when its open file is dropped.
#[derive(Debug)]
pub struct LockGuard {
    _file: Option<std::fs::File>,
}

#[cfg(test)]
impl LockGuard {
    /// A lock without an operating-system resource, for in-memory hosts.
    pub(crate) fn empty() -> Self {
        Self { _file: None }
    }
}

/// Reads files.
pub trait ReadFiles: Sync {
    /// The bytes of the file at `path`, or `Ok(None)` when no such file exists.
    fn read(&self, path: &Path) -> io::Result<Option<Vec<u8>>>;

    /// Whether `path` is a regular file, with symbolic links followed.
    fn is_file(&self, path: &Path) -> bool;

    /// Whether there is an entry at `path`, with symbolic links followed: a link whose target is gone does
    /// not exist.
    fn exists(&self, path: &Path) -> bool;

    /// Whether it is known that there is nothing at `path`, with symbolic links followed. Unlike a false
    /// [`exists`](Self::exists), a true answer is never that of a path that could not be looked at.
    fn missing(&self, path: &Path) -> bool;

    /// Whether `path` is a directory, with symbolic links followed.
    fn is_dir(&self, path: &Path) -> bool;

    /// The names of the entries of the directory `path`, with symbolic links followed, in no fixed order. A
    /// name that starts with `.` is among them; `.` and `..` are not. A `path` that is no directory, or one
    /// that cannot be listed, is an error.
    fn entries(&self, path: &Path) -> io::Result<Vec<OsString>>;

    /// The target text of the symbolic link at `path`, as it was written and not followed: `Ok(None)` when
    /// `path` is no symbolic link or does not exist. The directories above `path` are followed.
    fn read_link(&self, path: &Path) -> io::Result<Option<PathBuf>>;

    /// Whether the invoking user may execute `path`, with symbolic links followed: `access(X_OK)`. A path
    /// that does not exist, or cannot be looked at, is not executable.
    fn is_executable(&self, path: &Path) -> bool;

    /// Where the absolute `path` leads with every symbolic link followed: the `resolve` rule of
    /// repository-addition.md, Duplicates.
    ///
    /// The walk is not strict. A component that does not exist, or whose link cannot be read, is kept as
    /// text, and the rest of the path is taken as text after it. `.` is dropped and `..` removes the last
    /// component, lexically, as `os.path.realpath` does. A link met again while it is still being resolved
    /// is a loop: the path reached at that link is kept, and nothing after it is resolved.
    fn resolve(&self, path: &Path) -> PathBuf {
        let mut seen = std::collections::HashMap::new();
        resolve_walk(self, PathBuf::from("/"), path, &mut seen).0
    }
}

/// One walk of [`ReadFiles::resolve`]: `at` followed by the parts of `rest`, and whether every link met
/// was resolved. `seen` maps each link met to its resolution, which is `None` while it is under way.
fn resolve_walk<F: ReadFiles + ?Sized>(
    files: &F,
    mut at: PathBuf,
    rest: &Path,
    seen: &mut std::collections::HashMap<PathBuf, Option<PathBuf>>,
) -> (PathBuf, bool) {
    use std::path::Component;

    let mut parts = rest.components();
    while let Some(part) = parts.next() {
        let name = match part {
            Component::RootDir | Component::Prefix(_) => {
                at = PathBuf::from("/");
                continue;
            }
            Component::CurDir => continue,
            Component::ParentDir => {
                at.pop();
                continue;
            }
            Component::Normal(name) => name,
        };
        let reached = at.join(name);
        let Some(target) = files.read_link(&reached).ok().flatten() else {
            at = reached;
            continue;
        };
        if let Some(resolution) = seen.get(&reached) {
            match resolution {
                Some(resolution) => {
                    at = resolution.clone();
                    continue;
                }
                None => return (reached.join(parts.as_path()), false),
            }
        }
        seen.insert(reached.clone(), None);
        let (resolved, whole) = resolve_walk(files, at, &target, seen);
        if !whole {
            return (resolved.join(parts.as_path()), false);
        }
        seen.insert(reached, Some(resolved.clone()));
        at = resolved;
    }
    (at, true)
}

/// What one update does to a file: it gets the current bytes, `None` when no such file exists, and returns the
/// new bytes, or `None` to leave the file as it is.
pub type Edit<'a> = dyn FnMut(Option<&[u8]>) -> Option<Vec<u8>> + 'a;

/// Writes files.
pub trait WriteFiles: Sync {
    /// Creates `path` and any missing parent directories; an existing directory succeeds.
    fn create_dir_all(&self, path: &Path) -> io::Result<()>;

    /// Removes an entry, recursively for a directory, without following symbolic links in the tree.
    /// A symbolic link is itself removed, even when dangling. A missing entry succeeds.
    /// Ancestor directories are followed; this operation provides neither confinement nor rollback.
    fn remove(&self, path: &Path) -> io::Result<()>;

    /// Removes the directory `path`. It fails, removing nothing, unless `path` is a directory that holds
    /// nothing: a symbolic link is no directory here, and a missing entry is an error.
    fn remove_empty_dir(&self, path: &Path) -> io::Result<()>;

    /// One read-modify-write of the file at `path`, and whether the file was replaced.
    ///
    /// `edit` is given the current bytes and decides the new ones. An exclusive advisory lock on the directory
    /// that holds `path` is held from before the read until the call returns, and a caller that cannot take it
    /// waits. The new bytes are written to a temporary file beside the target, which is then renamed over it,
    /// so a reader sees the old file or the new one; when the write fails the temporary file is removed. A
    /// target that exists keeps its permission bits. A target that is a symbolic link stays one: the file it
    /// points to is the one replaced.
    ///
    /// When `edit` returns new bytes, a target that exists and cannot be opened for writing is an error, and so
    /// is one that is a symbolic link to a file that does not exist; neither is replaced. When `edit` returns
    /// `None`, neither is an error: nothing is to be written, and the call reports that the file was not
    /// replaced.
    fn update(&self, path: &Path, edit: &mut Edit<'_>) -> io::Result<bool>;

    /// Creates a symbolic link at `link` holding the text `target` as given, resolved against nothing. It never
    /// replaces: anything already at `link`, a link included, is an error that leaves that entry as it was.
    fn symlink(&self, target: &Path, link: &Path) -> io::Result<()>;

    /// Renames `from` to `to`. A file or a symbolic link at `to` is replaced, the link itself and never what it
    /// points to; a directory at `to` that holds anything is an error (`ENOTEMPTY`).
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()>;

    /// Renames `from` to `to` only when nothing is at `to`: anything there, a dangling link and an empty
    /// directory included, is an `EEXIST` error and both entries remain. The check and the rename are one
    /// system call (`renameat2` with `RENAME_NOREPLACE`, `renamex_np` with `RENAME_EXCL`).
    fn rename_new(&self, from: &Path, to: &Path) -> io::Result<()>;

    /// Swaps two entries of one directory in one system call (`RENAME_EXCHANGE`, `RENAME_SWAP`). A missing
    /// entry is an error that changes nothing, and so is a filesystem that cannot swap: its `EINVAL` or
    /// `ENOTSUP` is returned as it is.
    fn exchange(&self, first: &Path, second: &Path) -> io::Result<()>;

    /// Copies the tree at `from` to `to`, which must not exist. Symbolic links are followed, so each one
    /// becomes what it points to, and a link that dangles is an error. Permission bits and modification times
    /// are kept. The OS adapter adds operation/path context to errors, preserving their `kind()`.
    /// For contextual errors, the original OS error (and its raw errno) is accessible through the wrapped
    /// error's cause, not the outer `io::Error::raw_os_error()`.
    fn copy_tree(&self, from: &Path, to: &Path) -> io::Result<()>;

    /// Writes `content` to `path` through a temporary file beside it, renamed over whatever is there; a
    /// symbolic link is replaced, never followed. The new file gets the permission bits `mode`, or those of a
    /// plain create without one. It takes the directory lock [`update`](Self::update) takes, and a temporary
    /// file does not outlive a failed call.
    fn replace(&self, path: &Path, mode: Option<u32>, content: &[u8]) -> io::Result<()>;

    /// The permission bits of `path`, which must be a file that can be opened for writing. A rename asks only
    /// the directory for permission, so this is how a file that refuses a plain write is told from one that
    /// does not.
    fn writable_mode(&self, path: &Path) -> io::Result<u32>;
}

/// Makes scratch files: a file in a directory of its own, which is removed with its handle.
pub trait ScratchFiles {
    /// A copy of the file at `source` in a new directory under `temp`, with the bytes and the modification time
    /// of the source, to the nanosecond.
    fn scratch_copy(&self, temp: &Path, source: &Path) -> io::Result<ScratchFile>;

    /// The path of a file `name` that does not exist, in a new directory under `temp`.
    fn scratch_path(&self, temp: &Path, name: &str) -> io::Result<ScratchFile>;
}

/// A path in a scratch directory. Dropping the handle removes the directory and what it holds, and ignores a
/// failure to do so.
#[derive(Debug)]
pub struct ScratchFile {
    directory: PathBuf,
    path: PathBuf,
}

impl ScratchFile {
    /// The path of the scratch file.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for ScratchFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}

/// Creates a directory that did not exist under `temp`, named for this process and a sequence number, and
/// returns the handle of `name` in it.
fn scratch_directory(temp: &Path, name: &str) -> io::Result<ScratchFile> {
    static SEQUENCE: AtomicU64 = AtomicU64::new(0);

    loop {
        let directory = temp.join(format!(
            "winter-fingerprint.{}.{}",
            std::process::id(),
            SEQUENCE.fetch_add(1, Ordering::Relaxed)
        ));
        match std::fs::create_dir(&directory) {
            Ok(()) => {
                let path = directory.join(name);
                return Ok(ScratchFile { directory, path });
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
    }
}

impl ScratchFiles for OsFiles {
    fn scratch_copy(&self, temp: &Path, source: &Path) -> io::Result<ScratchFile> {
        let name = source
            .file_name()
            .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
        let scratch = scratch_directory(temp, &name.to_string_lossy())?;
        let modified = std::fs::metadata(source)?.modified()?;
        std::fs::copy(source, scratch.path())?;
        std::fs::File::options()
            .write(true)
            .open(scratch.path())?
            .set_modified(modified)?;
        Ok(scratch)
    }

    fn scratch_path(&self, temp: &Path, name: &str) -> io::Result<ScratchFile> {
        scratch_directory(temp, name)
    }
}

/// The files of a log that is appended to and rotated into numbered segments.
pub(crate) trait LogFiles {
    /// Creates `path` and any missing parent directories; an existing directory succeeds.
    fn create_dir_all(&self, path: &Path) -> io::Result<()>;

    /// The bytes the file at `path` holds, with symbolic links followed, or `None` when no such file exists. A
    /// directory is an error, so that none is rotated as a log.
    fn len(&self, path: &Path) -> io::Result<Option<u64>>;

    /// A handle that appends to the file at `path`, which is created when absent.
    fn open_append(&self, path: &Path) -> io::Result<Box<dyn Write>>;

    /// Renames the entry `from` to `to`, replacing a file at `to`.
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()>;

    /// Removes the file at `path`; a missing one succeeds.
    fn remove(&self, path: &Path) -> io::Result<()>;
}

/// The log files of the operating system.
pub(crate) struct OsLogFiles;

impl LogFiles for OsLogFiles {
    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        std::fs::create_dir_all(path)
    }

    fn len(&self, path: &Path) -> io::Result<Option<u64>> {
        match std::fs::metadata(path) {
            Ok(metadata) if metadata.is_dir() => Err(io::Error::from(io::ErrorKind::IsADirectory)),
            Ok(metadata) => Ok(Some(metadata.len())),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn open_append(&self, path: &Path) -> io::Result<Box<dyn Write>> {
        let file = std::fs::File::options()
            .append(true)
            .create(true)
            .open(path)?;
        Ok(Box::new(file))
    }

    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        std::fs::rename(from, to)
    }

    fn remove(&self, path: &Path) -> io::Result<()> {
        accept_kind(std::fs::remove_file(path), io::ErrorKind::NotFound)
    }
}

/// The files of the operating system.
pub struct OsFiles;

impl ReadFiles for OsFiles {
    fn read(&self, path: &Path) -> io::Result<Option<Vec<u8>>> {
        match std::fs::read(path) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn is_file(&self, path: &Path) -> bool {
        std::fs::metadata(path).is_ok_and(|metadata| metadata.is_file())
    }

    fn exists(&self, path: &Path) -> bool {
        std::fs::metadata(path).is_ok()
    }

    fn missing(&self, path: &Path) -> bool {
        std::fs::metadata(path).is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
    }

    fn is_dir(&self, path: &Path) -> bool {
        std::fs::metadata(path).is_ok_and(|metadata| metadata.is_dir())
    }

    fn is_executable(&self, path: &Path) -> bool {
        rustix::fs::access(path, rustix::fs::Access::EXEC_OK).is_ok()
    }

    fn entries(&self, path: &Path) -> io::Result<Vec<OsString>> {
        std::fs::read_dir(path)?
            .map(|entry| entry.map(|entry| entry.file_name()))
            .collect()
    }

    fn read_link(&self, path: &Path) -> io::Result<Option<PathBuf>> {
        match std::fs::read_link(path) {
            Ok(target) => Ok(Some(target)),
            // An entry that is no link, no entry at all, and a path through something that is no directory.
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::InvalidInput
                        | io::ErrorKind::NotFound
                        | io::ErrorKind::NotADirectory
                ) =>
            {
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }
}

impl WriteFiles for OsFiles {
    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        std::fs::create_dir_all(path)
    }

    fn remove(&self, path: &Path) -> io::Result<()> {
        let metadata = match std::fs::symlink_metadata(path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        };
        let result = if metadata.is_dir() {
            std::fs::remove_dir_all(path)
        } else {
            std::fs::remove_file(path)
        };
        match result {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            result => result,
        }
    }

    fn remove_empty_dir(&self, path: &Path) -> io::Result<()> {
        std::fs::remove_dir(path)
    }

    fn update(&self, path: &Path, edit: &mut Edit<'_>) -> io::Result<bool> {
        let directory = path
            .parent()
            .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
        std::fs::create_dir_all(directory)?;
        // The lock ends when this handle closes, which is when the function returns.
        let lock = std::fs::File::open(directory)?;
        lock_exclusive(&lock)?;

        let resolved = match std::fs::canonicalize(path) {
            Ok(resolved) => Some(resolved),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(error),
        };
        let current = match &resolved {
            Some(resolved) => Some(std::fs::read(resolved)?),
            None => None,
        };
        // Asked of the file just read, and answered only when there is something to write.
        let kept_mode = resolved
            .as_deref()
            .map(|resolved| self.writable_mode(resolved));
        let Some(replacement) = edit(current.as_deref()) else {
            return Ok(false);
        };
        match resolved {
            Some(target) => replace_unlocked(&target, kept_mode.transpose()?, &replacement)?,
            // Nothing resolves, yet an entry is there: a symbolic link to a file that does not exist. Renaming
            // over it would replace the link itself.
            None if std::fs::symlink_metadata(path).is_ok() => {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    "a symbolic link to a file that does not exist",
                ));
            }
            None => replace_unlocked(path, None, &replacement)?,
        }
        Ok(true)
    }

    fn symlink(&self, target: &Path, link: &Path) -> io::Result<()> {
        std::os::unix::fs::symlink(target, link)
    }

    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        std::fs::rename(from, to)
    }

    fn rename_new(&self, from: &Path, to: &Path) -> io::Result<()> {
        rename_flagged(from, to, Swap::NoReplace)
    }

    fn exchange(&self, first: &Path, second: &Path) -> io::Result<()> {
        rename_flagged(first, second, Swap::Exchange)
    }

    fn copy_tree(&self, from: &Path, to: &Path) -> io::Result<()> {
        copy_entry(from, to)
    }

    fn replace(&self, path: &Path, mode: Option<u32>, content: &[u8]) -> io::Result<()> {
        let directory = path
            .parent()
            .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
        // The lock ends when this handle closes, which is when the function returns.
        let lock = std::fs::File::open(directory)?;
        lock_exclusive(&lock)?;
        replace_unlocked(path, mode, content)
    }

    fn writable_mode(&self, path: &Path) -> io::Result<u32> {
        let file = std::fs::OpenOptions::new().write(true).open(path)?;
        Ok(file.metadata()?.permissions().mode() & 0o7777)
    }
}

/// What a flagged rename refuses or does.
#[derive(Clone, Copy)]
enum Swap {
    /// Fail when anything is at the destination.
    NoReplace,
    /// Swap the two entries.
    Exchange,
}

#[cfg(target_os = "linux")]
fn rename_flagged(from: &Path, to: &Path, swap: Swap) -> io::Result<()> {
    use rustix::fs::{CWD, RenameFlags, renameat_with};

    let flags = match swap {
        Swap::NoReplace => RenameFlags::NOREPLACE,
        Swap::Exchange => RenameFlags::EXCHANGE,
    };
    renameat_with(CWD, from, CWD, to, flags).map_err(io::Error::from)
}

#[cfg(target_os = "macos")]
fn rename_flagged(from: &Path, to: &Path, swap: Swap) -> io::Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let c_path = |path: &Path| {
        CString::new(path.as_os_str().as_bytes())
            .map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))
    };
    let (from, to) = (c_path(from)?, c_path(to)?);
    let flags = match swap {
        Swap::NoReplace => libc::RENAME_EXCL,
        Swap::Exchange => libc::RENAME_SWAP,
    };
    // SAFETY: both arguments are NUL-terminated strings that outlive the call.
    match unsafe { libc::renamex_np(from.as_ptr(), to.as_ptr(), flags) } {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

/// Copies one entry, following links, and keeps its permission bits and modification time.
fn copy_entry(from: &Path, to: &Path) -> io::Result<()> {
    let source_error = |operation, error| copy_io_error(operation, from, error);
    let destination_error = |operation, error| copy_io_error(operation, to, error);
    let metadata = std::fs::metadata(from).map_err(|e| source_error("metadata", e))?;
    let modified = metadata
        .modified()
        .map_err(|e| source_error("modified", e))?;
    if metadata.is_dir() {
        std::fs::create_dir(to).map_err(|e| destination_error("create_dir", e))?;
        // Held across the copy, since a directory that refuses reads could not be opened afterwards.
        let handle = std::fs::File::open(to).map_err(|e| destination_error("open directory", e))?;
        for entry in std::fs::read_dir(from).map_err(|e| source_error("read_dir", e))? {
            let name = entry
                .map_err(|e| source_error("read_dir entry", e))?
                .file_name();
            copy_entry(&from.join(&name), &to.join(&name))?;
        }
        handle
            .set_modified(modified)
            .map_err(|e| destination_error("set_modified", e))?;
        // The permissions come last: a directory that refuses writes could not be filled.
        std::fs::set_permissions(to, metadata.permissions())
            .map_err(|e| destination_error("set_permissions", e))
    } else {
        let mut source = std::fs::File::open(from).map_err(|e| source_error("open file", e))?;
        let mut copy =
            std::fs::File::create_new(to).map_err(|e| destination_error("create_new", e))?;
        // Both handles are open; an I/O failure here does not identify either path as missing.
        io::copy(&mut source, &mut copy).map_err(|e| copy_bytes_error(from, to, e))?;
        copy.set_permissions(metadata.permissions())
            .map_err(|e| destination_error("set_permissions", e))?;
        copy.set_modified(modified)
            .map_err(|e| destination_error("set_modified", e))
    }
}

#[derive(Debug, thiserror::Error)]
#[error("{operation} {}: {source}", path.display())]
struct CopyIoError {
    operation: &'static str,
    path: PathBuf,
    #[source]
    source: io::Error,
}

fn copy_io_error(operation: &'static str, path: &Path, source: io::Error) -> io::Error {
    io::Error::new(
        source.kind(),
        CopyIoError {
            operation,
            path: path.to_path_buf(),
            source,
        },
    )
}

#[derive(Debug, thiserror::Error)]
#[error("copy bytes from {} to {}: {source}", from.display(), to.display())]
struct CopyBytesError {
    from: PathBuf,
    to: PathBuf,
    #[source]
    source: io::Error,
}

fn copy_bytes_error(from: &Path, to: &Path, source: io::Error) -> io::Error {
    io::Error::new(
        source.kind(),
        CopyBytesError {
            from: from.to_path_buf(),
            to: to.to_path_buf(),
            source,
        },
    )
}

/// Takes the exclusive advisory lock of `directory`, waiting for as long as another handle holds it.
fn lock_exclusive(directory: &std::fs::File) -> io::Result<()> {
    loop {
        match directory.lock() {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            result => return result,
        }
    }
}

/// Replaces `target` with `content` through a temporary file beside it, which does not outlive the call.
/// The new file gets the permission bits `mode`, or those of a plain create without one.
fn replace_unlocked(target: &Path, mode: Option<u32>, content: &[u8]) -> io::Result<()> {
    let (temporary, file) = create_beside(target)?;
    let replaced =
        write_whole(file, mode, content).and_then(|()| std::fs::rename(&temporary, target));
    if replaced.is_err() {
        // The failure of the write is the one reported; the removal has nothing to add to it.
        let _ = std::fs::remove_file(&temporary);
    }
    replaced
}

/// Creates a file that did not exist in the directory of `target`, under a name derived from the target's.
fn create_beside(target: &Path) -> io::Result<(PathBuf, std::fs::File)> {
    static SEQUENCE: AtomicU64 = AtomicU64::new(0);

    let name = target
        .file_name()
        .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
    loop {
        let mut temporary_name = OsString::from(".");
        temporary_name.push(name);
        temporary_name.push(format!(
            ".{}.{}.tmp",
            std::process::id(),
            SEQUENCE.fetch_add(1, Ordering::Relaxed)
        ));
        let temporary = target.with_file_name(temporary_name);
        match std::fs::File::create_new(&temporary) {
            Ok(file) => return Ok((temporary, file)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
    }
}

/// Gives `file` the permission bits `mode` when there is one, writes `content`, and flushes it to the device.
fn write_whole(mut file: std::fs::File, mode: Option<u32>, content: &[u8]) -> io::Result<()> {
    if let Some(mode) = mode {
        file.set_permissions(std::fs::Permissions::from_mode(mode))?;
    }
    file.write_all(content)?;
    file.sync_all()
}

/// Files held in memory, for the unit tests of the modules that read through the port.
///
/// Each path holds one entry. Every directory above an added path is a directory, unless an entry was added
/// there. The reads follow a symbolic link, at any part of a path, as [`OsFiles`] does: its target text is read
/// from the directory that holds the link.
#[cfg(test)]
#[derive(Default)]
pub(crate) struct MemoryFiles(std::collections::BTreeMap<PathBuf, MemoryEntry>);

/// One entry of [`MemoryFiles`].
#[cfg(test)]
enum MemoryEntry {
    /// A regular file with its content and its permission mode.
    File(Vec<u8>, u32),
    /// A regular file whose every read fails.
    FailingFile(io::ErrorKind),
    /// An entry that is no regular file and no directory, and whose every read fails.
    NotAFile(io::ErrorKind),
    /// A directory.
    Dir,
    /// A directory whose listing fails.
    FailingDir(io::ErrorKind),
    /// A symbolic link with its target text.
    Link(PathBuf),
}

#[cfg(test)]
impl MemoryFiles {
    /// How many symbolic links one read follows before it takes the path for one that leads nowhere.
    const LINKS_FOLLOWED: usize = 40;

    /// Adds the regular file `path` with `content`.
    pub(crate) fn with(self, path: &str, content: &[u8]) -> Self {
        self.with_mode(path, content, 0o644)
    }

    /// Adds the regular file `path` with `content` and the permission `mode`.
    pub(crate) fn with_mode(self, path: &str, content: &[u8], mode: u32) -> Self {
        self.holding(path, MemoryEntry::File(content.to_vec(), mode))
    }

    /// Adds the regular file `path`, which fails every read with `kind`.
    pub(crate) fn failing(self, path: &str, kind: io::ErrorKind) -> Self {
        self.holding(path, MemoryEntry::FailingFile(kind))
    }

    /// Adds an entry at `path` that exists, is no regular file and no directory, and fails every read with
    /// `kind`.
    pub(crate) fn unreadable(self, path: &str, kind: io::ErrorKind) -> Self {
        self.holding(path, MemoryEntry::NotAFile(kind))
    }

    /// Adds the directory `path`.
    pub(crate) fn dir(self, path: &str) -> Self {
        self.holding(path, MemoryEntry::Dir)
    }

    /// Adds the directory `path`, whose listing fails with `kind`.
    pub(crate) fn failing_dir(self, path: &str, kind: io::ErrorKind) -> Self {
        self.holding(path, MemoryEntry::FailingDir(kind))
    }

    /// Adds the symbolic link `path` with the target text `target`.
    pub(crate) fn link(self, path: &str, target: &str) -> Self {
        self.holding(path, MemoryEntry::Link(target.into()))
    }

    /// Puts `entry` at `path`, and a directory at every path above it that holds no entry yet.
    fn holding(mut self, path: &str, entry: MemoryEntry) -> Self {
        let path = PathBuf::from(path);
        for above in path.ancestors().skip(1) {
            if !above.as_os_str().is_empty() {
                self.0
                    .entry(above.to_path_buf())
                    .or_insert(MemoryEntry::Dir);
            }
        }
        self.0.insert(path, entry);
        self
    }

    /// Where `path` leads with every symbolic link followed, or `None` when it follows more links than a read
    /// does. The path answered need not hold an entry.
    fn followed(&self, path: &Path) -> Option<PathBuf> {
        let mut ahead: std::collections::VecDeque<PathBuf> = parts(path).collect();
        let mut at = PathBuf::new();
        let mut links = 0;
        while let Some(part) = ahead.pop_front() {
            if part == Path::new("..") {
                at.pop();
                continue;
            }
            // A root replaces what was walked so far, which is how an absolute target leaves its directory.
            at.push(part);
            if let Some(MemoryEntry::Link(target)) = self.0.get(&at) {
                links += 1;
                if links > Self::LINKS_FOLLOWED {
                    return None;
                }
                at.pop();
                for part in parts(target).rev() {
                    ahead.push_front(part);
                }
            }
        }
        Some(at)
    }

    /// The entry `path` leads to with every symbolic link followed, and the path that holds it.
    fn entry(&self, path: &Path) -> Option<(PathBuf, &MemoryEntry)> {
        let at = self.followed(path)?;
        let entry = self.0.get(&at)?;
        Some((at, entry))
    }
}

/// The parts of `path` a walk takes one at a time: its root, its names, and each `..`.
#[cfg(test)]
fn parts(path: &Path) -> impl DoubleEndedIterator<Item = PathBuf> + '_ {
    path.components()
        .filter(|part| !matches!(part, std::path::Component::CurDir))
        .map(|part| PathBuf::from(part.as_os_str()))
}

#[cfg(test)]
impl ReadFiles for MemoryFiles {
    fn read(&self, path: &Path) -> io::Result<Option<Vec<u8>>> {
        match self.entry(path) {
            Some((_, MemoryEntry::File(bytes, _))) => Ok(Some(bytes.clone())),
            Some((_, MemoryEntry::FailingFile(kind) | MemoryEntry::NotAFile(kind))) => {
                Err(io::Error::from(*kind))
            }
            Some((_, MemoryEntry::Dir | MemoryEntry::FailingDir(_))) => {
                Err(io::Error::from(io::ErrorKind::IsADirectory))
            }
            Some((_, MemoryEntry::Link(_))) | None => Ok(None),
        }
    }

    fn is_file(&self, path: &Path) -> bool {
        matches!(
            self.entry(path),
            Some((_, MemoryEntry::File(..) | MemoryEntry::FailingFile(_)))
        )
    }

    fn exists(&self, path: &Path) -> bool {
        self.entry(path).is_some()
    }

    fn missing(&self, path: &Path) -> bool {
        // A loop of links is not followed to an end, so nothing is known of what is there.
        self.followed(path)
            .is_some_and(|at| !self.0.contains_key(&at))
    }

    fn is_dir(&self, path: &Path) -> bool {
        matches!(
            self.entry(path),
            Some((_, MemoryEntry::Dir | MemoryEntry::FailingDir(_)))
        )
    }

    fn is_executable(&self, path: &Path) -> bool {
        matches!(
            self.entry(path),
            Some((_, MemoryEntry::File(_, mode))) if mode & 0o111 != 0
        )
    }

    fn entries(&self, path: &Path) -> io::Result<Vec<OsString>> {
        match self.entry(path) {
            Some((directory, MemoryEntry::Dir)) => Ok(self
                .0
                .keys()
                .filter(|held| held.parent() == Some(directory.as_path()))
                .filter_map(|held| held.file_name().map(OsString::from))
                .collect()),
            Some((_, MemoryEntry::FailingDir(kind))) => Err(io::Error::from(*kind)),
            Some(_) => Err(io::Error::from(io::ErrorKind::NotADirectory)),
            None => Err(io::Error::from(io::ErrorKind::NotFound)),
        }
    }

    fn read_link(&self, path: &Path) -> io::Result<Option<PathBuf>> {
        let (Some(above), Some(name)) = (path.parent(), path.file_name()) else {
            return Ok(None);
        };
        let held = self.followed(above).map(|above| above.join(name));
        match held.and_then(|held| self.0.get(&held)) {
            Some(MemoryEntry::Link(target)) => Ok(Some(target.clone())),
            _ => Ok(None),
        }
    }
}

/// A write of [`MemoryTree`] a test can have it refuse.
#[cfg(test)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Refused {
    /// `update` and `replace`.
    Writes,
    /// `remove`.
    Removals,
    /// `create_dir_all`.
    Directories,
}

/// [`MemoryFiles`] that can also be written, for the unit tests of the modules that write through the port.
///
/// It reads as the [`MemoryFiles`] it was built over, and `create_dir_all`, `update`, `replace`,
/// `writable_mode`, and `remove` change or answer from those entries; every other write is `Unsupported`. A
/// write of a refused kind whose path contains a refused fragment is `PermissionDenied` and changes nothing.
/// It models no lock, no temporary file, and no permission check of its own.
#[cfg(test)]
#[derive(Default)]
pub(crate) struct MemoryTree(std::sync::Mutex<MemoryTreeState>);

/// What a [`MemoryTree`] holds: its entries, and each kind of write it refuses with the path fragment it
/// refuses it under.
#[cfg(test)]
#[derive(Default)]
struct MemoryTreeState {
    files: MemoryFiles,
    refused: Vec<(Refused, String)>,
}

#[cfg(test)]
impl MemoryTree {
    /// A tree that holds the entries of `files` and refuses nothing.
    pub(crate) fn over(files: MemoryFiles) -> Self {
        Self(std::sync::Mutex::new(MemoryTreeState {
            files,
            refused: Vec::new(),
        }))
    }

    /// Refuses from now on each write of `kind` whose path contains `fragment`.
    pub(crate) fn refuse(&self, kind: Refused, fragment: &str) {
        self.held().refused.push((kind, fragment.to_owned()));
    }

    /// Refuses nothing from now on.
    pub(crate) fn permit_all(&self) {
        self.held().refused.clear();
    }

    fn held(&self) -> std::sync::MutexGuard<'_, MemoryTreeState> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The entries, to change by a write of `kind` at `path`, unless that write is refused.
    fn writing(
        &self,
        kind: Refused,
        path: &Path,
    ) -> io::Result<std::sync::MutexGuard<'_, MemoryTreeState>> {
        let held = self.held();
        let text = path.to_string_lossy();
        if held
            .refused
            .iter()
            .any(|(refused, fragment)| *refused == kind && text.contains(fragment.as_str()))
        {
            return Err(io::Error::from(io::ErrorKind::PermissionDenied));
        }
        Ok(held)
    }
}

#[cfg(test)]
impl MemoryFiles {
    /// Where the entry named by `path` is held: the links above it followed, and the name itself not.
    fn unfollowed(&self, path: &Path) -> io::Result<PathBuf> {
        let above = path.parent().and_then(|above| self.followed(above));
        match (above, path.file_name()) {
            (Some(above), Some(name)) => Ok(above.join(name)),
            _ => Err(io::Error::from(io::ErrorKind::InvalidInput)),
        }
    }

    /// Puts `entry` at `at`, and a directory at every path above it that holds no entry yet.
    fn put(&mut self, at: PathBuf, entry: MemoryEntry) {
        for above in at.ancestors().skip(1) {
            if !above.as_os_str().is_empty() {
                self.0
                    .entry(above.to_path_buf())
                    .or_insert(MemoryEntry::Dir);
            }
        }
        self.0.insert(at, entry);
    }
}

#[cfg(test)]
impl ReadFiles for MemoryTree {
    fn read(&self, path: &Path) -> io::Result<Option<Vec<u8>>> {
        self.held().files.read(path)
    }

    fn is_file(&self, path: &Path) -> bool {
        self.held().files.is_file(path)
    }

    fn exists(&self, path: &Path) -> bool {
        self.held().files.exists(path)
    }

    fn missing(&self, path: &Path) -> bool {
        self.held().files.missing(path)
    }

    fn is_dir(&self, path: &Path) -> bool {
        self.held().files.is_dir(path)
    }

    fn is_executable(&self, path: &Path) -> bool {
        self.held().files.is_executable(path)
    }

    fn entries(&self, path: &Path) -> io::Result<Vec<OsString>> {
        self.held().files.entries(path)
    }

    fn read_link(&self, path: &Path) -> io::Result<Option<PathBuf>> {
        self.held().files.read_link(path)
    }
}

#[cfg(test)]
impl WriteFiles for MemoryTree {
    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        let mut held = self.writing(Refused::Directories, path)?;
        let files = &mut held.files;
        let at = files
            .followed(path)
            .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
        match files.0.get(&at) {
            Some(MemoryEntry::Dir | MemoryEntry::FailingDir(_)) => {}
            Some(_) => return Err(io::Error::from(io::ErrorKind::AlreadyExists)),
            None => files.put(at, MemoryEntry::Dir),
        }
        Ok(())
    }

    fn remove(&self, path: &Path) -> io::Result<()> {
        let mut held = self.writing(Refused::Removals, path)?;
        let at = held.files.unfollowed(path)?;
        held.files.0.retain(|held, _| !held.starts_with(&at));
        Ok(())
    }

    fn remove_empty_dir(&self, _: &Path) -> io::Result<()> {
        Err(io::Error::from(io::ErrorKind::Unsupported))
    }

    fn update(&self, path: &Path, edit: &mut Edit<'_>) -> io::Result<bool> {
        let mut held = self.writing(Refused::Writes, path)?;
        let files = &mut held.files;
        let at = files
            .followed(path)
            .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
        let (current, mode) = match files.0.get(&at) {
            Some(MemoryEntry::File(bytes, mode)) => (Some(bytes.as_slice()), *mode),
            Some(_) => return Err(io::Error::from(io::ErrorKind::PermissionDenied)),
            None => (None, 0o644),
        };
        let Some(bytes) = edit(current) else {
            return Ok(false);
        };
        files.put(at, MemoryEntry::File(bytes, mode));
        Ok(true)
    }

    fn symlink(&self, _: &Path, _: &Path) -> io::Result<()> {
        Err(io::Error::from(io::ErrorKind::Unsupported))
    }

    fn rename(&self, _: &Path, _: &Path) -> io::Result<()> {
        Err(io::Error::from(io::ErrorKind::Unsupported))
    }

    fn rename_new(&self, _: &Path, _: &Path) -> io::Result<()> {
        Err(io::Error::from(io::ErrorKind::Unsupported))
    }

    fn exchange(&self, _: &Path, _: &Path) -> io::Result<()> {
        Err(io::Error::from(io::ErrorKind::Unsupported))
    }

    fn copy_tree(&self, _: &Path, _: &Path) -> io::Result<()> {
        Err(io::Error::from(io::ErrorKind::Unsupported))
    }

    fn replace(&self, path: &Path, mode: Option<u32>, content: &[u8]) -> io::Result<()> {
        let mut held = self.writing(Refused::Writes, path)?;
        let at = held.files.unfollowed(path)?;
        if matches!(
            held.files.0.get(&at),
            Some(MemoryEntry::Dir | MemoryEntry::FailingDir(_))
        ) {
            return Err(io::Error::from(io::ErrorKind::IsADirectory));
        }
        held.files.put(
            at,
            MemoryEntry::File(content.to_vec(), mode.unwrap_or(0o644)),
        );
        Ok(())
    }

    fn writable_mode(&self, path: &Path) -> io::Result<u32> {
        match self.held().files.entry(path) {
            Some((_, MemoryEntry::File(_, mode))) => Ok(*mode),
            Some(_) => Err(io::Error::from(io::ErrorKind::PermissionDenied)),
            None => Err(io::Error::from(io::ErrorKind::NotFound)),
        }
    }
}

/// The files of a dashboard session under test: one lock-guarded store that the test edits while the session's
/// workers read it, with a read gate the test releases.
///
/// It reads and writes as the [`MemoryTree`] it wraps. [`hold`](Self::hold) makes each read of a path wait at the
/// gate until [`release`](Self::release); reads of other paths pass. A held read waits outside the store's lock,
/// so the test can write while it is held, and [`wait_held`](Self::wait_held) returns once a read has reached the
/// gate, so a check made while it is held is deterministic.
#[cfg(test)]
pub(crate) struct SessionFiles {
    tree: MemoryTree,
    gate: std::sync::Mutex<GateState>,
    changed: std::sync::Condvar,
}

#[cfg(test)]
#[derive(Default)]
struct GateState {
    held: Vec<PathBuf>,
    /// The paths of the reads waiting at the gate.
    waiting: Vec<PathBuf>,
    /// Every path read, in order.
    reads: Vec<PathBuf>,
    /// Every mutating port call, including failed and no-op calls.
    writes: Vec<(&'static str, PathBuf)>,
}

#[cfg(test)]
impl SessionFiles {
    pub(crate) fn over(files: MemoryFiles) -> Self {
        Self {
            tree: MemoryTree::over(files),
            gate: std::sync::Mutex::default(),
            changed: std::sync::Condvar::new(),
        }
    }

    fn gated(&self) -> std::sync::MutexGuard<'_, GateState> {
        self.gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Writes `content` at `path`, as a worker's next read of it sees.
    pub(crate) fn put(&self, path: &str, content: &[u8]) {
        self.tree
            .replace(Path::new(path), None, content)
            .expect("the tree takes the write");
    }

    /// Holds each read of `path` at the gate from now on.
    pub(crate) fn hold(&self, path: &str) {
        self.gated().held.push(PathBuf::from(path));
    }

    /// The path of every read so far, in order.
    pub(crate) fn reads(&self) -> Vec<PathBuf> {
        self.gated().reads.clone()
    }

    /// Mutating port calls in order; fixture setup through `put` is not included.
    pub(crate) fn writes(&self) -> Vec<(&'static str, PathBuf)> {
        self.gated().writes.clone()
    }

    fn note_write(&self, operation: &'static str, path: &Path) {
        self.gated().writes.push((operation, path.to_path_buf()));
    }

    /// Lets the reads of `path` through, those waiting and those to come.
    pub(crate) fn release(&self, path: &str) {
        self.gated().held.retain(|held| held != Path::new(path));
        self.changed.notify_all();
    }

    /// Waits until a read of `path` is at the gate.
    pub(crate) fn wait_held(&self, path: &str) {
        let mut state = self.gated();
        while !state
            .waiting
            .iter()
            .any(|waiting| waiting == Path::new(path))
        {
            state = self
                .changed
                .wait(state)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
    }
}

#[cfg(test)]
impl ReadFiles for SessionFiles {
    fn read(&self, path: &Path) -> io::Result<Option<Vec<u8>>> {
        let mut state = self.gated();
        state.reads.push(path.to_path_buf());
        if state.held.iter().any(|held| held == path) {
            state.waiting.push(path.to_path_buf());
            self.changed.notify_all();
            while state.held.iter().any(|held| held == path) {
                state = self
                    .changed
                    .wait(state)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
            }
            if let Some(at) = state.waiting.iter().position(|waiting| waiting == path) {
                state.waiting.remove(at);
            }
        }
        drop(state);
        self.tree.read(path)
    }

    fn is_file(&self, path: &Path) -> bool {
        self.tree.is_file(path)
    }

    fn exists(&self, path: &Path) -> bool {
        self.tree.exists(path)
    }

    fn missing(&self, path: &Path) -> bool {
        self.tree.missing(path)
    }

    fn is_dir(&self, path: &Path) -> bool {
        self.tree.is_dir(path)
    }

    fn is_executable(&self, path: &Path) -> bool {
        self.tree.is_executable(path)
    }

    fn entries(&self, path: &Path) -> io::Result<Vec<OsString>> {
        self.tree.entries(path)
    }

    fn read_link(&self, path: &Path) -> io::Result<Option<PathBuf>> {
        self.tree.read_link(path)
    }
}

#[cfg(test)]
impl WriteFiles for SessionFiles {
    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        self.note_write("create_dir_all", path);
        self.tree.create_dir_all(path)
    }

    fn remove(&self, path: &Path) -> io::Result<()> {
        self.note_write("remove", path);
        self.tree.remove(path)
    }

    fn remove_empty_dir(&self, path: &Path) -> io::Result<()> {
        self.note_write("remove_empty_dir", path);
        self.tree.remove_empty_dir(path)
    }

    fn update(&self, path: &Path, edit: &mut Edit<'_>) -> io::Result<bool> {
        self.note_write("update", path);
        self.tree.update(path, edit)
    }

    fn symlink(&self, target: &Path, link: &Path) -> io::Result<()> {
        self.note_write("symlink", link);
        self.tree.symlink(target, link)
    }

    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        self.note_write("rename", to);
        self.tree.rename(from, to)
    }

    fn rename_new(&self, from: &Path, to: &Path) -> io::Result<()> {
        self.note_write("rename_new", to);
        self.tree.rename_new(from, to)
    }

    fn exchange(&self, first: &Path, second: &Path) -> io::Result<()> {
        self.note_write("exchange", first);
        self.tree.exchange(first, second)
    }

    fn copy_tree(&self, from: &Path, to: &Path) -> io::Result<()> {
        self.note_write("copy_tree", to);
        self.tree.copy_tree(from, to)
    }

    fn replace(&self, path: &Path, mode: Option<u32>, content: &[u8]) -> io::Result<()> {
        self.note_write("replace", path);
        self.tree.replace(path, mode, content)
    }

    fn writable_mode(&self, path: &Path) -> io::Result<u32> {
        self.tree.writable_mode(path)
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use winter_workspace_test_support::TempTree;

    use super::*;

    #[test]
    fn a_write_the_test_makes_is_read_by_the_next_read() {
        let files = SessionFiles::over(MemoryFiles::default().with("/ws/a", b"one"));
        assert_eq!(
            files.read(Path::new("/ws/a")).expect("read"),
            Some(b"one".to_vec())
        );
        files.put("/ws/a", b"two");
        assert_eq!(
            files.read(Path::new("/ws/a")).expect("read"),
            Some(b"two".to_vec())
        );
    }

    #[test]
    fn session_files_record_mutating_calls_even_when_bytes_do_not_change() {
        let files = SessionFiles::over(MemoryFiles::default().with("/ws/a", b"one"));
        files.replace(Path::new("/ws/a"), None, b"one").unwrap();
        files.replace(Path::new("/ws/other"), None, b"two").unwrap();
        assert_eq!(
            files.writes(),
            [
                ("replace", PathBuf::from("/ws/a")),
                ("replace", PathBuf::from("/ws/other"))
            ]
        );
    }

    #[test]
    fn a_held_read_returns_once_the_test_releases_it_and_not_before() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let files = SessionFiles::over(
            MemoryFiles::default()
                .with("/ws/a", b"one")
                .with("/ws/b", b"b"),
        );
        files.hold("/ws/a");
        let returned = AtomicBool::new(false);
        std::thread::scope(|scope| {
            let reader = scope.spawn(|| {
                let read = files.read(Path::new("/ws/a")).expect("read");
                returned.store(true, Ordering::SeqCst);
                read
            });
            files.wait_held("/ws/a");
            assert!(!returned.load(Ordering::SeqCst), "held at the gate");
            assert_eq!(
                files.read(Path::new("/ws/b")).expect("read"),
                Some(b"b".to_vec()),
                "another path passes"
            );
            files.put("/ws/a", b"two");
            assert!(
                !returned.load(Ordering::SeqCst),
                "a write does not release it"
            );
            files.release("/ws/a");
            assert_eq!(reader.join().expect("joined"), Some(b"two".to_vec()));
            assert!(returned.load(Ordering::SeqCst));
        });
    }

    #[test]
    fn a_log_file_is_created_appended_to_measured_renamed_and_removed() {
        let tree = TempTree::new().expect("an isolated tree");
        let directory = tree.root().join("logs/nested");
        let (path, segment) = (directory.join("a.log"), directory.join("a.log.1"));
        OsLogFiles.create_dir_all(&directory).expect("parents");
        OsLogFiles.create_dir_all(&directory).expect("existing");
        assert_eq!(OsLogFiles.len(&path).expect("absent"), None);

        let mut file = OsLogFiles.open_append(&path).expect("created");
        assert_eq!(OsLogFiles.len(&path).expect("empty"), Some(0));
        file.write_all(b"one").expect("written");
        drop(file);
        let mut file = OsLogFiles.open_append(&path).expect("reopened");
        file.write_all(b"two").expect("appended");
        drop(file);
        assert_eq!(OsLogFiles.len(&path).expect("held"), Some(6));

        OsLogFiles.rename(&path, &segment).expect("renamed");
        assert_eq!(std::fs::read(&segment).expect("segment"), b"onetwo");
        assert_eq!(OsLogFiles.len(&path).expect("gone"), None);

        OsLogFiles.remove(&segment).expect("removed");
        OsLogFiles.remove(&segment).expect("already absent");
        assert!(!segment.exists());
    }

    #[test]
    fn a_directory_is_no_log_file_to_measure_or_remove() {
        let tree = TempTree::new().expect("an isolated tree");
        let path = tree.root().join("held");
        std::fs::create_dir_all(&path).expect("a directory");

        assert_eq!(
            OsLogFiles.len(&path).expect_err("a directory").kind(),
            io::ErrorKind::IsADirectory
        );
        assert!(OsLogFiles.remove(&path).is_err());
        assert!(path.is_dir());
    }

    #[test]
    fn directories_are_created_recursively_and_an_existing_directory_succeeds() {
        let tree = TempTree::new().expect("an isolated tree");
        let path = tree.root().join("created/child");
        OsFiles.create_dir_all(&path).expect("create parents");
        OsFiles.create_dir_all(&path).expect("existing directory");
        assert!(path.is_dir());
        let file = path.join("file");
        std::fs::write(&file, b"kept").expect("file");
        assert!(OsFiles.create_dir_all(&file).is_err());
        assert!(OsFiles.create_dir_all(&file.join("child")).is_err());
        assert_eq!(std::fs::read(file).expect("unchanged file"), b"kept");
    }

    #[test]
    fn an_empty_directory_removal_refuses_whatever_holds_an_entry_and_removes_nothing() {
        let tree = TempTree::new().expect("an isolated tree");
        let path = tree.root().join("held");
        std::fs::create_dir_all(&path).expect("a directory");
        std::fs::write(path.join("file"), b"kept").expect("a file");
        assert!(OsFiles.remove_empty_dir(&path).is_err());
        assert_eq!(std::fs::read(path.join("file")).expect("kept"), b"kept");
        assert!(OsFiles.remove_empty_dir(&path.join("file")).is_err());

        std::fs::remove_file(path.join("file")).expect("emptied");
        let link = tree.root().join("link");
        std::os::unix::fs::symlink(&path, &link).expect("a link");
        assert!(OsFiles.remove_empty_dir(&link).is_err());
        assert!(path.is_dir() && link.is_symlink());

        OsFiles.remove_empty_dir(&path).expect("an empty directory");
        assert!(!path.exists());
        assert!(OsFiles.remove_empty_dir(&path).is_err());
    }

    #[test]
    fn removal_handles_files_directories_and_missing_entries() {
        let tree = TempTree::new().expect("an isolated tree");
        let path = tree.root().join("removed");
        OsFiles.remove(&path).expect("missing entry");
        std::fs::write(&path, b"bytes").expect("file");
        OsFiles.remove(&path).expect("remove file");
        assert!(!path.exists());
        std::fs::create_dir_all(path.join("nested")).expect("directories");
        std::fs::write(path.join("nested/file"), b"bytes").expect("nested file");
        OsFiles.remove(&path).expect("remove whole directory");
        assert!(!path.exists());
        OsFiles.remove(&path).expect("already removed");
    }

    #[test]
    fn removal_unlinks_live_and_dangling_links_without_touching_their_targets() {
        let tree = TempTree::new().expect("an isolated tree");
        let target = tree.root().join("kept");
        std::fs::create_dir(&target).expect("target directory");
        std::fs::write(target.join("file"), b"kept").expect("target file");
        for target in [target.clone(), target.join("file"), target.join("missing")] {
            let link = tree.root().join("link");
            std::os::unix::fs::symlink(&target, &link).expect("link");
            OsFiles.remove(&link).expect("unlink");
            assert!(std::fs::symlink_metadata(link).is_err());
        }
        assert!(target.is_dir());
        assert_eq!(
            std::fs::read(target.join("file")).expect("kept file"),
            b"kept"
        );

        let removed = tree.root().join("removed");
        std::fs::create_dir_all(removed.join("nested")).expect("subtree");
        for (name, destination) in [
            ("directory", target.clone()),
            ("file", target.join("file")),
            ("dangling", target.join("missing")),
        ] {
            std::os::unix::fs::symlink(destination, removed.join("nested").join(name))
                .expect("nested link");
        }
        OsFiles
            .remove(&removed)
            .expect("remove subtree without following links");
        assert!(!removed.exists());
        assert!(target.is_dir());
        assert_eq!(
            std::fs::read(target.join("file")).expect("kept file"),
            b"kept"
        );
    }

    fn names(directory: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(directory)
            .expect("a readable directory")
            .map(|entry| {
                let name = entry.expect("a directory entry").file_name();
                name.to_string_lossy().into_owned()
            })
            .collect();
        names.sort();
        names
    }

    #[test]
    fn a_scratch_copy_keeps_the_bytes_and_the_modification_time_and_goes_with_its_handle() {
        let tree = TempTree::new().expect("an isolated tree");
        let temp = tree.root().join("temp");
        std::fs::create_dir(&temp).expect("a temp directory");
        let source = tree.root().join("index");
        std::fs::write(&source, b"bytes").expect("a source");
        let when = std::time::SystemTime::UNIX_EPOCH
            + std::time::Duration::new(1_700_000_000, 123_456_789);
        std::fs::File::options()
            .write(true)
            .open(&source)
            .expect("the source")
            .set_modified(when)
            .expect("a set time");

        let copy = OsFiles.scratch_copy(&temp, &source).expect("a copy");

        assert_eq!(std::fs::read(copy.path()).expect("the copy"), b"bytes");
        let modified = std::fs::metadata(copy.path())
            .expect("the copy")
            .modified()
            .expect("a time");
        assert_eq!(modified, when);
        assert_eq!(
            copy.path().parent().and_then(Path::parent),
            Some(temp.as_path())
        );
        let directory = copy.path().parent().expect("a directory").to_path_buf();
        drop(copy);
        assert!(!directory.exists());
        assert!(names(&temp).is_empty());
    }

    #[test]
    fn a_scratch_path_names_nothing_and_its_directory_goes_with_its_handle() {
        let tree = TempTree::new().expect("an isolated tree");
        let path = OsFiles
            .scratch_path(tree.root(), "index")
            .expect("a scratch path");

        assert!(!path.path().exists());
        assert!(path.path().parent().expect("a directory").is_dir());
        let directory = path.path().parent().expect("a directory").to_path_buf();
        drop(path);
        assert!(!directory.exists());
    }

    #[test]
    fn two_scratch_handles_in_one_directory_get_distinct_directories() {
        let tree = TempTree::new().expect("an isolated tree");
        let first = OsFiles.scratch_path(tree.root(), "index").expect("one");
        let second = OsFiles.scratch_path(tree.root(), "index").expect("two");

        assert_ne!(first.path(), second.path());
    }

    #[test]
    fn an_absent_directory_and_target_are_created_with_the_mode_of_a_plain_create() {
        let tree = TempTree::new().expect("an isolated tree");
        let target = tree.root().join("made/deeper/state.toml");
        let plain = tree.root().join("plain");
        std::fs::write(&plain, b"").expect("a plain file");
        let mut seen = Vec::new();

        let replaced = OsFiles.update(&target, &mut |current| {
            seen.push(current.map(<[u8]>::to_vec));
            Some(b"a = 1\n".to_vec())
        });

        assert!(matches!(replaced, Ok(true)), "{replaced:?}");
        assert_eq!(seen, [None]);
        assert_eq!(std::fs::read(&target).expect("the target"), b"a = 1\n");
        assert_eq!(names(&tree.root().join("made/deeper")), ["state.toml"]);
        let mode = |path: &Path| {
            std::fs::metadata(path)
                .expect("metadata")
                .permissions()
                .mode()
        };
        assert_eq!(mode(&target), mode(&plain));
    }

    #[test]
    fn an_absent_target_the_edit_leaves_alone_is_not_created() {
        let tree = TempTree::new().expect("an isolated tree");
        let directory = tree.root().join("held");
        std::fs::create_dir(&directory).expect("a directory");

        let replaced = OsFiles.update(&directory.join("state.toml"), &mut |_| None);

        assert!(matches!(replaced, Ok(false)), "{replaced:?}");
        assert_eq!(names(&directory), [] as [&str; 0]);
    }

    #[test]
    fn a_link_to_a_file_that_does_not_exist_is_not_written_through_and_stays() {
        let tree = TempTree::new().expect("an isolated tree");
        let directory = tree.root().join("held");
        std::fs::create_dir(&directory).expect("a directory");
        let link = directory.join("config.toml");
        std::os::unix::fs::symlink("gone/config.toml", &link).expect("a link");
        let mut seen = Vec::new();

        let replaced = OsFiles.update(&link, &mut |current| {
            seen.push(current.map(<[u8]>::to_vec));
            Some(b"a = 1\n".to_vec())
        });

        assert_eq!(
            replaced.map_err(|error| error.kind()),
            Err(io::ErrorKind::NotFound)
        );
        assert_eq!(seen, [None]);
        assert_eq!(names(&directory), ["config.toml"]);
        assert_eq!(
            std::fs::read_link(&link).expect("still a link"),
            Path::new("gone/config.toml")
        );
        assert!(
            OsFiles.update(&link, &mut |_| None).is_ok(),
            "the lock is free"
        );
    }

    #[test]
    fn the_temporary_file_is_removed_when_the_rename_fails() {
        let tree = TempTree::new().expect("an isolated tree");
        let directory = tree.root().join("held");
        std::fs::create_dir(&directory).expect("a directory");
        let target = directory.join("config.toml");
        std::fs::write(&target, b"a = 1\n").expect("the target");

        // The edit puts a directory that is not empty where the target was: no file can be renamed over it.
        let replaced = OsFiles.update(&target, &mut |_| {
            std::fs::remove_file(&target).expect("the target removed");
            std::fs::create_dir(&target).expect("a directory in its place");
            std::fs::write(target.join("child"), b"").expect("a child");
            Some(b"a = 2\n".to_vec())
        });

        assert!(replaced.is_err(), "{replaced:?}");
        assert_eq!(names(&directory), ["config.toml"]);
        assert_eq!(names(&target), ["child"]);
        assert!(OsFiles.update(&target.join("child"), &mut |_| None).is_ok());
    }

    #[test]
    fn a_target_that_cannot_be_opened_for_writing_is_not_replaced() {
        let tree = TempTree::new().expect("an isolated tree");
        let directory = tree.root().join("held");
        std::fs::create_dir(&directory).expect("a directory");
        let target = directory.join("config.toml");
        std::fs::write(&target, b"a = 1\n").expect("the target");
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o444)).expect("a mode");
        if std::fs::OpenOptions::new()
            .write(true)
            .open(&target)
            .is_ok()
        {
            // This user may write any file, and then no mode refuses a plain write either.
            return;
        }

        let replaced = OsFiles.update(&target, &mut |_| Some(b"a = 2\n".to_vec()));

        assert_eq!(
            replaced.map_err(|error| error.kind()),
            Err(io::ErrorKind::PermissionDenied)
        );
        assert_eq!(std::fs::read(&target).expect("the target"), b"a = 1\n");
        assert_eq!(names(&directory), ["config.toml"]);
        let mode = std::fs::metadata(&target)
            .expect("metadata")
            .permissions()
            .mode();
        assert_eq!(mode & 0o7777, 0o444);
    }

    #[test]
    fn a_second_hard_link_of_the_target_keeps_the_old_content() {
        let tree = TempTree::new().expect("an isolated tree");
        let directory = tree.root().join("held");
        std::fs::create_dir(&directory).expect("a directory");
        let target = directory.join("config.toml");
        let other = directory.join("other.toml");
        std::fs::write(&target, b"a = 1\n").expect("the target");
        std::fs::hard_link(&target, &other).expect("a second link");

        let replaced = OsFiles.update(&target, &mut |_| Some(b"a = 2\n".to_vec()));

        assert!(matches!(replaced, Ok(true)), "{replaced:?}");
        assert_eq!(std::fs::read(&target).expect("the target"), b"a = 2\n");
        assert_eq!(std::fs::read(&other).expect("the other name"), b"a = 1\n");
        assert_eq!(names(&directory), ["config.toml", "other.toml"]);
    }

    #[test]
    fn a_target_in_a_directory_that_takes_no_new_file_is_refused_and_left_as_it_was() {
        let tree = TempTree::new().expect("an isolated tree");
        let directory = tree.root().join("held");
        std::fs::create_dir(&directory).expect("a directory");
        let target = directory.join("config.toml");
        std::fs::write(&target, b"a = 1\n").expect("the target");
        let mode =
            |mode| std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(mode));
        mode(0o555).expect("a mode");
        let probe = directory.join("probe");
        if std::fs::File::create_new(&probe).is_ok() {
            // This user may write any file, and then no mode keeps a file out of a directory either.
            std::fs::remove_file(&probe).expect("the probe removed");
            mode(0o755).expect("the mode restored");
            return;
        }
        let mut seen = Vec::new();

        let replaced = OsFiles.update(&target, &mut |current| {
            seen.push(current.map(<[u8]>::to_vec));
            Some(b"a = 2\n".to_vec())
        });
        mode(0o755).expect("the mode restored");

        assert_eq!(
            replaced.map_err(|error| error.kind()),
            Err(io::ErrorKind::PermissionDenied)
        );
        assert_eq!(seen, [Some(b"a = 1\n".to_vec())]);
        assert_eq!(std::fs::read(&target).expect("the target"), b"a = 1\n");
        assert_eq!(names(&directory), ["config.toml"]);
    }

    #[test]
    fn a_target_in_a_directory_that_cannot_be_read_is_refused_and_left_as_it_was() {
        let tree = TempTree::new().expect("an isolated tree");
        let directory = tree.root().join("held");
        std::fs::create_dir(&directory).expect("a directory");
        let target = directory.join("config.toml");
        std::fs::write(&target, b"a = 1\n").expect("the target");
        let mode =
            |mode| std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(mode));
        // Written and searched, and not read.
        mode(0o333).expect("a mode");
        if std::fs::File::open(&directory).is_ok() {
            // This user may read any file, and then no mode keeps a directory from being opened either.
            mode(0o755).expect("the mode restored");
            return;
        }
        let mut asked = 0;

        let replaced = OsFiles.update(&target, &mut |_| {
            asked += 1;
            Some(b"a = 2\n".to_vec())
        });
        mode(0o755).expect("the mode restored");

        assert_eq!(
            replaced.map_err(|error| error.kind()),
            Err(io::ErrorKind::PermissionDenied)
        );
        assert_eq!(asked, 0, "the edit was asked before the lock was taken");
        assert_eq!(std::fs::read(&target).expect("the target"), b"a = 1\n");
        assert_eq!(names(&directory), ["config.toml"]);
    }

    /// A tree of each kind of entry the reads tell apart, on the file system, and its root.
    fn kinds_on_disk(tree: &TempTree) -> PathBuf {
        let root = tree.root().join("kinds");
        std::fs::create_dir_all(root.join("dir/inner")).expect("directories");
        std::fs::write(root.join("file"), b"content").expect("a file");
        std::fs::write(root.join("dir/plain"), b"").expect("a file");
        std::fs::write(root.join("dir/.hidden"), b"").expect("a dot-entry");
        for (link, target) in [("to-file", "file"), ("to-dir", "dir"), ("dangling", "gone")] {
            std::os::unix::fs::symlink(target, root.join(link)).expect("a link");
        }
        root
    }

    /// The same tree held in memory.
    fn kinds_in_memory() -> (MemoryFiles, PathBuf) {
        let files = MemoryFiles::default()
            .with("/kinds/file", b"content")
            .dir("/kinds/dir/inner")
            .with("/kinds/dir/plain", b"")
            .with("/kinds/dir/.hidden", b"")
            .link("/kinds/to-file", "file")
            .link("/kinds/to-dir", "dir")
            .link("/kinds/dangling", "gone");
        (files, PathBuf::from("/kinds"))
    }

    /// Asserts what the reads of `files` answer for each kind of entry under `root`.
    fn assert_the_reads_tell_the_kinds_apart(files: &dyn ReadFiles, root: &Path) {
        for (name, exists, is_file, is_dir) in [
            ("file", true, true, false),
            ("dir", true, false, true),
            ("to-file", true, true, false),
            ("to-dir", true, false, true),
            ("dangling", false, false, false),
            ("absent", false, false, false),
        ] {
            let path = root.join(name);
            assert_eq!(files.exists(&path), exists, "exists: {name}");
            assert_eq!(files.is_file(&path), is_file, "is_file: {name}");
            assert_eq!(files.is_dir(&path), is_dir, "is_dir: {name}");
        }
        for directory in ["dir", "to-dir"] {
            let mut entries = files
                .entries(&root.join(directory))
                .expect("a listed directory");
            entries.sort();
            assert_eq!(entries, [".hidden", "inner", "plain"], "{directory}");
        }
        for (name, kind) in [
            ("absent", io::ErrorKind::NotFound),
            ("dangling", io::ErrorKind::NotFound),
            ("file", io::ErrorKind::NotADirectory),
        ] {
            assert_eq!(
                files
                    .entries(&root.join(name))
                    .map_err(|error| error.kind()),
                Err(kind),
                "{name}"
            );
        }
        assert!(files.is_file(&root.join("to-dir/plain")), "through a link");
        assert_eq!(
            files
                .read(&root.join("to-file"))
                .expect("a read through a link"),
            Some(b"content".to_vec())
        );
        assert!(matches!(files.read(&root.join("dangling")), Ok(None)));
    }

    #[test]
    fn the_reads_of_the_file_system_tell_a_file_a_directory_and_a_link_to_each_apart() {
        let tree = TempTree::new().expect("an isolated tree");
        let root = kinds_on_disk(&tree);

        assert_the_reads_tell_the_kinds_apart(&OsFiles, &root);
    }

    #[test]
    fn the_reads_of_the_memory_files_tell_a_file_a_directory_and_a_link_to_each_apart() {
        let (files, root) = kinds_in_memory();

        assert_the_reads_tell_the_kinds_apart(&files, &root);
    }

    /// Asserts what `read_link` of `files` answers for each kind of entry under `root`, which holds the tree of
    /// the kinds and the link `absolute`, whose target text is `/somewhere/else`.
    fn assert_a_link_gives_its_target_as_written_and_nothing_else_gives_one(
        files: &dyn ReadFiles,
        root: &Path,
    ) {
        for (name, target) in [
            ("to-file", Some("file")),
            ("to-dir", Some("dir")),
            ("dangling", Some("gone")),
            ("absolute", Some("/somewhere/else")),
            ("to-dir/plain", None),
            ("file", None),
            ("dir", None),
            ("absent", None),
            ("file/below", None),
        ] {
            assert_eq!(
                files
                    .read_link(&root.join(name))
                    .map_err(|error| error.kind()),
                Ok(target.map(PathBuf::from)),
                "{name}"
            );
        }
    }

    #[test]
    fn a_link_of_the_file_system_gives_its_target_as_written_and_nothing_else_gives_one() {
        let tree = TempTree::new().expect("an isolated tree");
        let root = kinds_on_disk(&tree);
        std::os::unix::fs::symlink("/somewhere/else", root.join("absolute")).expect("a link");

        assert_a_link_gives_its_target_as_written_and_nothing_else_gives_one(&OsFiles, &root);
    }

    #[test]
    fn a_link_of_the_memory_files_gives_its_target_as_written_and_nothing_else_gives_one() {
        let (files, root) = kinds_in_memory();
        let files = files.link("/kinds/absolute", "/somewhere/else");

        assert_a_link_gives_its_target_as_written_and_nothing_else_gives_one(&files, &root);
    }

    /// Asserts what `resolve` of `files` answers for paths under `root`, which holds the links `via -> real`,
    /// `up -> ..`, `abs -> <root>/real`, `a -> b`, `b -> a`, `c -> a`, and the directory `real`.
    fn assert_resolve_follows_links_and_keeps_the_rest_as_text(files: &dyn ReadFiles, root: &Path) {
        let at = |name: &str| root.join(name);
        for (given, resolved) in [
            ("real", at("real")),
            ("real/", at("real")),
            ("via", at("real")),
            ("via/x/y", at("real/x/y")),
            ("abs", at("real")),
            ("absent/deeper", at("absent/deeper")),
            ("absent/../real", at("real")),
            ("./real/./x", at("real/x")),
            ("real/..", root.to_path_buf()),
            ("up", root.parent().expect("a parent").to_path_buf()),
            ("c", at("a")),
            ("b", at("b")),
            ("a", at("a")),
        ] {
            assert_eq!(files.resolve(&root.join(given)), resolved, "{given}");
        }
    }

    #[test]
    fn resolve_of_the_file_system_follows_links_and_keeps_the_rest_as_text() {
        let tree = TempTree::new().expect("an isolated tree");
        let root = tree.root().join("resolving");
        std::fs::create_dir_all(root.join("real")).expect("a directory");
        for (link, target) in [
            ("via", "real".into()),
            ("up", "..".into()),
            ("abs", root.join("real")),
            ("a", "b".into()),
            ("b", "a".into()),
            ("c", "a".into()),
        ] {
            std::os::unix::fs::symlink(target, root.join(link)).expect("a link");
        }

        assert_resolve_follows_links_and_keeps_the_rest_as_text(&OsFiles, &root);
    }

    #[test]
    fn resolve_of_the_memory_files_follows_links_and_keeps_the_rest_as_text() {
        let files = MemoryFiles::default()
            .dir("/resolving/real")
            .link("/resolving/via", "real")
            .link("/resolving/up", "..")
            .link("/resolving/abs", "/resolving/real")
            .link("/resolving/a", "b")
            .link("/resolving/b", "a")
            .link("/resolving/c", "a");

        assert_resolve_follows_links_and_keeps_the_rest_as_text(&files, Path::new("/resolving"));
    }

    #[test]
    fn a_directory_above_an_added_path_is_a_directory_of_the_memory_files() {
        let files = MemoryFiles::default().with("/ws/.winter/config.toml", b"");

        for above in ["/", "/ws", "/ws/.winter"] {
            assert!(files.is_dir(Path::new(above)), "{above}");
            assert!(!files.is_file(Path::new(above)), "{above}");
        }
        assert_eq!(
            files.entries(Path::new("/ws")).expect("a listing"),
            [".winter"]
        );
        assert_eq!(
            files
                .read(Path::new("/ws/.winter"))
                .map_err(|error| error.kind()),
            Err(io::ErrorKind::IsADirectory)
        );
    }

    #[test]
    fn an_entry_that_fails_reads_is_no_directory_and_a_failing_directory_is_one() {
        let files = MemoryFiles::default()
            .unreadable("/ws/odd", io::ErrorKind::PermissionDenied)
            .failing("/ws/file", io::ErrorKind::PermissionDenied)
            .failing_dir("/ws/shut", io::ErrorKind::PermissionDenied);

        for (path, exists, is_file, is_dir, listing) in [
            ("/ws/odd", true, false, false, io::ErrorKind::NotADirectory),
            ("/ws/file", true, true, false, io::ErrorKind::NotADirectory),
            (
                "/ws/shut",
                true,
                false,
                true,
                io::ErrorKind::PermissionDenied,
            ),
        ] {
            let path = Path::new(path);
            assert_eq!(files.exists(path), exists, "{path:?}");
            assert_eq!(files.is_file(path), is_file, "{path:?}");
            assert_eq!(files.is_dir(path), is_dir, "{path:?}");
            assert_eq!(
                files.entries(path).map_err(|error| error.kind()),
                Err(listing),
                "{path:?}"
            );
        }
    }

    #[test]
    fn a_link_of_the_memory_files_is_followed_from_its_own_directory_and_a_loop_leads_nowhere() {
        let files = MemoryFiles::default()
            .with("/ws/real/file", b"x")
            .link("/ws/links/up", "../real")
            .link("/ws/links/absolute", "/ws/real/file")
            .link("/ws/links/again", "up/file")
            .link("/ws/links/loop", "loop");

        for path in [
            "/ws/links/up/file",
            "/ws/links/absolute",
            "/ws/links/again",
            "/ws/links/./up/../real/file",
        ] {
            assert!(files.is_file(Path::new(path)), "{path}");
        }
        // `..` after a link is the directory above the link's target, not the one that holds the link.
        assert!(!files.exists(Path::new("/ws/links/up/../up")));
        assert!(!files.exists(Path::new("/ws/links/loop")));
        let mut entries = files
            .entries(Path::new("/ws/links"))
            .expect("a listed directory");
        entries.sort();
        assert_eq!(entries, ["absolute", "again", "loop", "up"]);
    }

    fn tree_with(files: &[(&str, &str)]) -> (TempTree, PathBuf) {
        let tree = TempTree::new().expect("an isolated tree");
        let root = tree.root().join("work");
        std::fs::create_dir_all(&root).expect("root");
        for (name, content) in files {
            std::fs::write(root.join(name), content).expect("file");
        }
        (tree, root)
    }

    fn raw(error: io::Error) -> Option<i32> {
        error.raw_os_error()
    }

    #[test]
    fn a_symlink_keeps_its_target_text_and_never_replaces() {
        let (_tree, root) = tree_with(&[("file", "bytes")]);
        OsFiles
            .symlink(Path::new("../nowhere/x"), &root.join("new"))
            .expect("a link");
        assert_eq!(
            std::fs::read_link(root.join("new")).expect("link"),
            Path::new("../nowhere/x")
        );
        std::fs::create_dir(root.join("dir")).expect("dir");
        for name in ["file", "dir", "new"] {
            let error = OsFiles
                .symlink(Path::new("other"), &root.join(name))
                .expect_err("occupied");
            assert_eq!(error.kind(), io::ErrorKind::AlreadyExists, "{name}");
        }
        assert_eq!(std::fs::read(root.join("file")).expect("file"), b"bytes");
        assert!(root.join("dir").is_dir());
        assert_eq!(
            std::fs::read_link(root.join("new")).expect("link"),
            Path::new("../nowhere/x")
        );
    }

    #[test]
    fn a_rename_replaces_a_link_itself_and_refuses_a_non_empty_directory() {
        let (tree, root) = tree_with(&[("from", "new")]);
        let outside = tree.root().join("outside");
        std::fs::write(&outside, "kept").expect("outside");
        std::os::unix::fs::symlink(&outside, root.join("link")).expect("link");
        OsFiles
            .rename(&root.join("from"), &root.join("link"))
            .expect("renamed");
        assert!(
            !std::fs::symlink_metadata(root.join("link"))
                .expect("entry")
                .is_symlink()
        );
        assert_eq!(std::fs::read(root.join("link")).expect("bytes"), b"new");
        assert_eq!(std::fs::read(&outside).expect("outside"), b"kept");

        std::fs::create_dir(root.join("again")).expect("dir");
        std::fs::create_dir(root.join("full")).expect("dir");
        std::fs::write(root.join("full/inside"), "x").expect("inside");
        let error = OsFiles
            .rename(&root.join("again"), &root.join("full"))
            .expect_err("not empty");
        assert_eq!(raw(error), Some(rustix::io::Errno::NOTEMPTY.raw_os_error()));
        assert!(root.join("again").exists() && root.join("full/inside").exists());
    }

    #[test]
    fn a_rename_new_fails_on_anything_at_the_destination() {
        let (_tree, root) = tree_with(&[("from", "moved"), ("taken", "old")]);
        std::fs::create_dir(root.join("empty")).expect("dir");
        std::os::unix::fs::symlink("missing", root.join("dangling")).expect("link");
        for name in ["taken", "empty", "dangling"] {
            let error = OsFiles
                .rename_new(&root.join("from"), &root.join(name))
                .expect_err("occupied");
            assert_eq!(error.kind(), io::ErrorKind::AlreadyExists, "{name}");
            assert!(root.join("from").exists(), "{name}");
        }
        assert_eq!(std::fs::read(root.join("taken")).expect("old"), b"old");
        assert!(root.join("empty").is_dir());
        assert!(std::fs::symlink_metadata(root.join("dangling")).is_ok());

        OsFiles
            .rename_new(&root.join("from"), &root.join("free"))
            .expect("a free name");
        assert_eq!(std::fs::read(root.join("free")).expect("moved"), b"moved");
        assert!(!root.join("from").exists());
    }

    #[test]
    fn an_exchange_swaps_two_directories_and_fails_on_a_missing_name() {
        let (_tree, root) = tree_with(&[]);
        for (name, content) in [("a", "one"), ("b", "two")] {
            std::fs::create_dir(root.join(name)).expect("dir");
            std::fs::write(root.join(name).join("f"), content).expect("file");
        }
        OsFiles
            .exchange(&root.join("a"), &root.join("b"))
            .expect("swapped");
        assert_eq!(std::fs::read(root.join("a/f")).expect("a"), b"two");
        assert_eq!(std::fs::read(root.join("b/f")).expect("b"), b"one");

        let error = OsFiles
            .exchange(&root.join("a"), &root.join("missing"))
            .expect_err("missing");
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert_eq!(std::fs::read(root.join("a/f")).expect("a"), b"two");
        assert!(!root.join("missing").exists());
    }

    #[test]
    fn copy_bytes_error_names_both_operands_and_preserves_the_original_cause() {
        // Exercise the mapping without trying to induce a device failure in the isolated filesystem.
        let from = Path::new("source/asset");
        let to = Path::new("staging/asset");
        let original = io::Error::from_raw_os_error(rustix::io::Errno::IO.raw_os_error());
        let expected = format!("copy bytes from source/asset to staging/asset: {original}");
        let kind = original.kind();
        let error = copy_bytes_error(from, to, original);
        assert_eq!(error.kind(), kind);
        assert_eq!(error.raw_os_error(), None);
        assert_eq!(error.to_string(), expected);
        let context = error
            .get_ref()
            .expect("copy context")
            .downcast_ref::<CopyBytesError>()
            .expect("two-operand context");
        assert_eq!(context.from, from);
        assert_eq!(context.to, to);
        let cause = std::error::Error::source(context)
            .expect("original cause")
            .downcast_ref::<io::Error>()
            .expect("original I/O error");
        assert_eq!(
            cause.raw_os_error(),
            Some(rustix::io::Errno::IO.raw_os_error())
        );
        assert_eq!(cause.kind(), kind);
    }

    #[test]
    fn copy_errors_identify_missing_source_entries_including_nested_links() {
        let (_tree, root) = tree_with(&[]);
        let missing = root.join("missing");
        let destination = root.join("copy");
        let error = OsFiles
            .copy_tree(&missing, &destination)
            .expect_err("missing source");
        assert_copy_error(&error, "metadata", &missing, rustix::io::Errno::NOENT);
        assert!(!destination.exists());

        let source = root.join("source");
        std::fs::create_dir_all(source.join("nested")).expect("source tree");
        let dangling = source.join("nested/dangling");
        std::os::unix::fs::symlink(&missing, &dangling).expect("dangling source link");
        let error = OsFiles
            .copy_tree(&source, &destination)
            .expect_err("missing nested source");
        assert_copy_error(&error, "metadata", &dangling, rustix::io::Errno::NOENT);
        assert!(destination.join("nested").is_dir());
        assert!(!destination.join("nested/dangling").exists());
    }

    #[test]
    fn copy_errors_identify_occupied_destination_directories_and_files() {
        let (_tree, root) = tree_with(&[("source-file", "source"), ("destination-file", "kept")]);
        let source = root.join("source");
        let destination = root.join("destination");
        std::fs::create_dir(&source).expect("source directory");
        std::fs::create_dir(&destination).expect("destination directory");
        let error = OsFiles
            .copy_tree(&source, &destination)
            .expect_err("occupied directory");
        assert_copy_error(&error, "create_dir", &destination, rustix::io::Errno::EXIST);

        let destination = root.join("destination-file");
        let error = OsFiles
            .copy_tree(&root.join("source-file"), &destination)
            .expect_err("occupied file");
        assert_copy_error(&error, "create_new", &destination, rustix::io::Errno::EXIST);
        assert_eq!(
            std::fs::read(&destination).expect("unchanged destination"),
            b"kept"
        );
    }

    #[test]
    fn copy_errors_identify_a_missing_destination_parent_without_blaming_the_source() {
        let (_tree, root) = tree_with(&[("source", "source bytes")]);
        let source = root.join("source");
        let destination = root.join("missing/copy");
        let error = OsFiles
            .copy_tree(&source, &destination)
            .expect_err("missing parent");
        assert_copy_error(&error, "create_new", &destination, rustix::io::Errno::NOENT);
        assert_eq!(
            std::fs::read(&source).expect("unchanged source"),
            b"source bytes"
        );
    }

    fn assert_copy_error(
        error: &io::Error,
        operation: &str,
        path: &Path,
        errno: rustix::io::Errno,
    ) {
        let original = io::Error::from_raw_os_error(errno.raw_os_error());
        assert_eq!(error.kind(), original.kind());
        let context = error
            .get_ref()
            .expect("operation context")
            .downcast_ref::<CopyIoError>()
            .expect("typed copy context");
        assert_eq!(context.operation, operation);
        assert_eq!(context.path, path);
        assert_eq!(
            error.to_string(),
            format!("{operation} {}: {original}", path.display())
        );
        let cause = std::error::Error::source(context)
            .expect("original cause")
            .downcast_ref::<io::Error>()
            .expect("original I/O error");
        assert_eq!(cause.raw_os_error(), Some(errno.raw_os_error()));
        assert_eq!(cause.kind(), error.kind());
    }

    #[test]
    fn a_copy_tree_follows_links_and_keeps_modes_and_times() {
        let (tree, root) = tree_with(&[]);
        let outside = tree.root().join("outside");
        std::fs::write(&outside, "linked bytes").expect("outside");
        let source = root.join("src");
        std::fs::create_dir_all(source.join("nested/deeper")).expect("tree");
        std::fs::write(source.join("nested/deeper/leaf"), "leaf").expect("leaf");
        std::os::unix::fs::symlink(&outside, source.join("link")).expect("link");
        let script = source.join("run.sh");
        std::fs::write(&script, "#!/bin/sh").expect("script");
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o750)).expect("mode");
        let stamp = std::time::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
        for path in [&script, &source.join("nested/deeper/leaf")] {
            std::fs::File::open(path)
                .expect("open")
                .set_modified(stamp)
                .expect("time");
        }

        let copy = root.join("copy");
        OsFiles.copy_tree(&source, &copy).expect("copied");
        let linked = std::fs::symlink_metadata(copy.join("link")).expect("linked");
        assert!(linked.is_file());
        assert_eq!(
            std::fs::read(copy.join("link")).expect("bytes"),
            b"linked bytes"
        );
        let run = std::fs::metadata(copy.join("run.sh")).expect("script");
        assert_eq!(run.permissions().mode() & 0o7777, 0o750);
        assert_eq!(run.modified().expect("time"), stamp);
        assert_eq!(
            std::fs::read(copy.join("nested/deeper/leaf")).expect("leaf"),
            b"leaf"
        );

        let error = OsFiles.copy_tree(&source, &copy).expect_err("exists");
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);

        std::os::unix::fs::symlink("missing", source.join("dangling")).expect("dangling");
        assert!(OsFiles.copy_tree(&source, &root.join("second")).is_err());
    }

    #[test]
    fn a_replace_writes_a_regular_file_over_a_link_and_sets_the_mode() {
        let (tree, root) = tree_with(&[]);
        let outside = tree.root().join("outside");
        std::fs::write(&outside, "kept").expect("outside");
        let target = root.join("target");
        std::os::unix::fs::symlink(&outside, &target).expect("link");
        OsFiles.replace(&target, None, b"fresh").expect("replaced");
        let metadata = std::fs::symlink_metadata(&target).expect("entry");
        assert!(metadata.is_file());
        assert_eq!(std::fs::read(&target).expect("bytes"), b"fresh");
        assert_eq!(std::fs::read(&outside).expect("outside"), b"kept");

        let plain = root.join("plain");
        std::fs::File::create(&plain).expect("plain create");
        let plain_mode = std::fs::metadata(&plain).expect("mode").mode() & 0o7777;
        assert_eq!(metadata.mode() & 0o7777, plain_mode);

        OsFiles
            .replace(&target, Some(0o640), b"again")
            .expect("replaced");
        assert_eq!(
            std::fs::metadata(&target).expect("mode").mode() & 0o7777,
            0o640
        );
    }

    #[test]
    fn a_failed_replace_leaves_no_temporary_file() {
        let (_tree, root) = tree_with(&[]);
        let target = root.join("target");
        std::fs::create_dir(&target).expect("dir");
        std::fs::write(target.join("inside"), "x").expect("inside");
        assert!(OsFiles.replace(&target, None, b"new").is_err());
        let mut names: Vec<_> = std::fs::read_dir(&root)
            .expect("listing")
            .map(|entry| entry.expect("entry").file_name())
            .collect();
        names.sort();
        assert_eq!(names, ["target"]);
    }

    #[test]
    fn a_writable_mode_is_the_permission_bits_of_a_writable_file() {
        let (_tree, root) = tree_with(&[("file", "x")]);
        let file = root.join("file");
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).expect("mode");
        assert_eq!(OsFiles.writable_mode(&file).expect("mode"), 0o644);
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o444)).expect("mode");
        // A superuser opens a read-only file for writing all the same.
        if rustix::process::getuid().is_root() {
            return;
        }
        assert!(OsFiles.writable_mode(&file).is_err());
    }
}
