//! The provider's filesystem, process-observation, signal, and clock port.

use std::ffi::OsString;
use std::io;
use std::path::Path;
use std::time::Duration;

use time::OffsetDateTime;

use crate::files::LockGuard;

/// Host operations beyond the read-file and program ports.
///
/// One shared reference serves concurrent provider calls. Tests substitute the in-memory host below;
/// file operations belong to the file adapter, and system operations to the program adapter.
pub trait ProviderHost: Sync {
    fn is_dir(&self, path: &Path) -> bool;
    /// Whether a regular file exists, following links.
    fn is_file(&self, path: &Path) -> bool;
    /// Whether executable access is permitted.
    fn is_executable(&self, path: &Path) -> bool;
    fn exists(&self, path: &Path) -> bool;
    fn read(&self, path: &Path) -> io::Result<Vec<u8>>;
    /// Creates one level; an existing directory succeeds.
    fn create_dir(&self, path: &Path) -> io::Result<()>;
    fn create_dir_all(&self, path: &Path, mode: u32) -> io::Result<()>;
    /// Writes a temporary sibling named `<name>.tmp`, then renames it over the target.
    fn replace(&self, path: &Path, bytes: &[u8]) -> io::Result<()>;
    /// A missing file succeeds.
    fn remove(&self, path: &Path) -> io::Result<()>;
    /// A missing directory succeeds.
    fn remove_dir_all(&self, path: &Path) -> io::Result<()>;
    /// A missing directory answers an empty list.
    fn list_dir(&self, path: &Path) -> io::Result<Vec<OsString>>;
    fn file_id(&self, path: &Path) -> Option<FileId>;
    fn read_from(&self, path: &Path, offset: u64, max: usize) -> io::Result<Vec<u8>>;
    /// Opens for append and takes an exclusive advisory lock, waiting until available.
    fn lock(&self, path: &Path) -> io::Result<LockGuard>;
    fn uid(&self) -> u32;
    /// Numeric process-table entries; an unreadable table answers an empty list.
    fn pids(&self) -> Vec<u32>;
    /// The process command line, split at NUL bytes.
    fn cmdline(&self, pid: u32) -> Option<Vec<Vec<u8>>>;
    /// Process fields parsed after the last closing parenthesis of the process name.
    fn stat(&self, pid: u32) -> Option<ProcStat>;
    fn signal(&self, pid: u32, signal: Signal) -> Result<(), SignalError>;
    fn now(&self) -> OffsetDateTime;
    fn monotonic(&self) -> Duration;
    fn sleep(&self, duration: Duration);
    fn os(&self) -> &'static str;
}

/// Identity and current extent of a file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileId {
    pub dev: u64,
    pub ino: u64,
    pub len: u64,
    pub modified: OffsetDateTime,
}

/// The process fields used by providers to recognize and supervise their children.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProcStat {
    pub state: char,
    pub ppid: u32,
    pub pgrp: u32,
    pub session: u32,
    pub start_ticks: u64,
}

/// A process-existence probe or a termination signal.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Signal {
    Probe,
    Term,
    Kill,
}

/// Why a signal could not be delivered.
#[derive(Debug, thiserror::Error)]
pub enum SignalError {
    #[error("no such process")]
    NoSuchProcess,
    #[error("signalling the process is not permitted")]
    NotPermitted,
    #[error("{0}")]
    Other(#[source] io::Error),
}

/// A deterministic host shared by provider unit tests. Setup and recorded calls live in `state`.
#[cfg(test)]
#[derive(Default)]
pub(crate) struct MemoryHost {
    pub(crate) state: std::sync::Mutex<MemoryState>,
}

#[cfg(test)]
pub(crate) struct MemoryState {
    files: std::collections::BTreeMap<std::path::PathBuf, (Vec<u8>, FileId)>,
    directories: std::collections::BTreeSet<std::path::PathBuf>,
    pub(crate) executable: std::collections::BTreeSet<std::path::PathBuf>,
    /// Persistent failures keyed by method name and path, independent of other methods.
    pub(crate) errors: std::collections::BTreeMap<(&'static str, std::path::PathBuf), io::Error>,
    pub(crate) pids: Vec<u32>,
    pub(crate) cmdlines: std::collections::BTreeMap<u32, Vec<Vec<u8>>>,
    pub(crate) stats: std::collections::BTreeMap<u32, ProcStat>,
    pub(crate) signals: Vec<(u32, Signal)>,
    pub(crate) signal_results: std::collections::BTreeMap<(u32, Signal), Result<(), SignalError>>,
    pub(crate) uid: u32,
    pub(crate) os: &'static str,
    now: OffsetDateTime,
    monotonic: Duration,
    next_inode: u64,
}

#[cfg(test)]
impl Default for MemoryState {
    fn default() -> Self {
        Self {
            files: Default::default(),
            directories: [std::path::PathBuf::from("/")].into(),
            executable: Default::default(),
            errors: Default::default(),
            pids: Vec::new(),
            cmdlines: Default::default(),
            stats: Default::default(),
            signals: Vec::new(),
            signal_results: Default::default(),
            uid: 1000,
            os: "linux",
            now: OffsetDateTime::UNIX_EPOCH,
            monotonic: Duration::ZERO,
            next_inode: 1,
        }
    }
}

#[cfg(test)]
impl MemoryState {
    fn check(&self, method: &'static str, path: &Path) -> io::Result<()> {
        match self.errors.get(&(method, path.to_path_buf())) {
            Some(error) => Err(io::Error::new(error.kind(), error.to_string())),
            None => Ok(()),
        }
    }

    fn read(&self, path: &Path) -> io::Result<&[u8]> {
        self.files
            .get(path)
            .map(|(bytes, _)| bytes.as_slice())
            .ok_or_else(|| {
                io::Error::from(if self.directories.contains(path) {
                    io::ErrorKind::IsADirectory
                } else {
                    io::ErrorKind::NotFound
                })
            })
    }
}

#[cfg(test)]
impl ProviderHost for MemoryHost {
    fn is_dir(&self, path: &Path) -> bool {
        let state = self.state.lock().expect("host state");
        state.check("is_dir", path).is_ok() && state.directories.contains(path)
    }

    fn is_file(&self, path: &Path) -> bool {
        let state = self.state.lock().expect("host state");
        state.check("is_file", path).is_ok() && state.files.contains_key(path)
    }

    fn is_executable(&self, path: &Path) -> bool {
        let state = self.state.lock().expect("host state");
        state.check("is_executable", path).is_ok() && state.executable.contains(path)
    }

    fn exists(&self, path: &Path) -> bool {
        let state = self.state.lock().expect("host state");
        state.check("exists", path).is_ok()
            && (state.files.contains_key(path) || state.directories.contains(path))
    }

    fn read(&self, path: &Path) -> io::Result<Vec<u8>> {
        let state = self.state.lock().expect("host state");
        state.check("read", path)?;
        state.read(path).map(<[u8]>::to_vec)
    }

    fn create_dir(&self, path: &Path) -> io::Result<()> {
        let mut state = self.state.lock().expect("host state");
        state.check("create_dir", path)?;
        if state.files.contains_key(path) {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
            && !state.directories.contains(parent)
        {
            return Err(io::ErrorKind::NotFound.into());
        }
        state.directories.insert(path.to_path_buf());
        Ok(())
    }

    fn create_dir_all(&self, path: &Path, _mode: u32) -> io::Result<()> {
        let mut state = self.state.lock().expect("host state");
        state.check("create_dir_all", path)?;
        for ancestor in path.ancestors() {
            if state.files.contains_key(ancestor) {
                return Err(io::ErrorKind::NotADirectory.into());
            }
        }
        for ancestor in path.ancestors() {
            state.directories.insert(ancestor.to_path_buf());
        }
        Ok(())
    }

    fn replace(&self, path: &Path, bytes: &[u8]) -> io::Result<()> {
        let mut state = self.state.lock().expect("host state");
        state.check("replace", path)?;
        if state.directories.contains(path) {
            return Err(io::ErrorKind::IsADirectory.into());
        }
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            if parent
                .ancestors()
                .any(|ancestor| state.files.contains_key(ancestor))
            {
                return Err(io::ErrorKind::NotADirectory.into());
            }
            if !state.directories.contains(parent) {
                return Err(io::ErrorKind::NotFound.into());
            }
        }
        let id = FileId {
            dev: 0,
            ino: state.next_inode,
            len: bytes.len() as u64,
            modified: state.now,
        };
        state.next_inode += 1;
        state.files.insert(path.to_path_buf(), (bytes.to_vec(), id));
        Ok(())
    }

    fn remove(&self, path: &Path) -> io::Result<()> {
        let mut state = self.state.lock().expect("host state");
        state.check("remove", path)?;
        if state.directories.contains(path) {
            return Err(io::ErrorKind::IsADirectory.into());
        }
        state.files.remove(path);
        state.executable.remove(path);
        Ok(())
    }

    fn remove_dir_all(&self, path: &Path) -> io::Result<()> {
        let mut state = self.state.lock().expect("host state");
        state.check("remove_dir_all", path)?;
        if state.files.contains_key(path) {
            return Err(io::ErrorKind::NotADirectory.into());
        }
        state.files.retain(|name, _| !name.starts_with(path));
        state.directories.retain(|name| !name.starts_with(path));
        state.executable.retain(|name| !name.starts_with(path));
        Ok(())
    }

    fn list_dir(&self, path: &Path) -> io::Result<Vec<OsString>> {
        let state = self.state.lock().expect("host state");
        state.check("list_dir", path)?;
        if state.files.contains_key(path) {
            return Err(io::ErrorKind::NotADirectory.into());
        }
        if !state.directories.contains(path) {
            return Ok(Vec::new());
        }
        Ok(state
            .files
            .keys()
            .chain(state.directories.iter())
            .filter(|name| name.parent() == Some(path))
            .filter_map(|name| name.file_name().map(OsString::from))
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect())
    }

    fn file_id(&self, path: &Path) -> Option<FileId> {
        let state = self.state.lock().expect("host state");
        state.check("file_id", path).ok()?;
        state.files.get(path).map(|(_, id)| id.clone())
    }

    fn read_from(&self, path: &Path, offset: u64, max: usize) -> io::Result<Vec<u8>> {
        let state = self.state.lock().expect("host state");
        state.check("read_from", path)?;
        let bytes = state.read(path)?;
        let start = usize::try_from(offset)
            .unwrap_or(usize::MAX)
            .min(bytes.len());
        Ok(bytes[start..start.saturating_add(max).min(bytes.len())].to_vec())
    }

    fn lock(&self, path: &Path) -> io::Result<LockGuard> {
        self.state.lock().expect("host state").check("lock", path)?;
        Ok(LockGuard::empty())
    }

    fn uid(&self) -> u32 {
        self.state.lock().expect("host state").uid
    }

    fn pids(&self) -> Vec<u32> {
        self.state.lock().expect("host state").pids.clone()
    }

    fn cmdline(&self, pid: u32) -> Option<Vec<Vec<u8>>> {
        self.state
            .lock()
            .expect("host state")
            .cmdlines
            .get(&pid)
            .cloned()
    }

    fn stat(&self, pid: u32) -> Option<ProcStat> {
        self.state
            .lock()
            .expect("host state")
            .stats
            .get(&pid)
            .cloned()
    }

    fn signal(&self, pid: u32, signal: Signal) -> Result<(), SignalError> {
        let mut state = self.state.lock().expect("host state");
        state.signals.push((pid, signal));
        match state.signal_results.get(&(pid, signal)) {
            None | Some(Ok(())) => Ok(()),
            Some(Err(SignalError::NoSuchProcess)) => Err(SignalError::NoSuchProcess),
            Some(Err(SignalError::NotPermitted)) => Err(SignalError::NotPermitted),
            Some(Err(SignalError::Other(error))) => Err(SignalError::Other(io::Error::new(
                error.kind(),
                error.to_string(),
            ))),
        }
    }

    fn now(&self) -> OffsetDateTime {
        self.state.lock().expect("host state").now
    }

    fn monotonic(&self) -> Duration {
        self.state.lock().expect("host state").monotonic
    }

    fn sleep(&self, duration: Duration) {
        let mut state = self.state.lock().expect("host state");
        state.now += duration;
        state.monotonic += duration;
    }

    fn os(&self) -> &'static str {
        self.state.lock().expect("host state").os
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replace_requires_a_directory_parent_and_root_exists_initially() {
        let host = MemoryHost::default();
        assert!(host.is_dir(Path::new("/")));
        assert!(host.list_dir(Path::new("/")).expect("root").is_empty());
        let missing = Path::new("/missing/item");
        assert_eq!(
            host.replace(missing, b"bytes")
                .expect_err("missing parent")
                .kind(),
            io::ErrorKind::NotFound
        );
        assert!(!host.exists(missing));
        host.replace(Path::new("/file"), b"kept")
            .expect("root file");
        for path in ["/file/item", "/file/missing/item"] {
            assert_eq!(
                host.replace(Path::new(path), b"bytes")
                    .expect_err("file ancestor")
                    .kind(),
                io::ErrorKind::NotADirectory
            );
            assert!(!host.exists(Path::new(path)));
        }
        assert_eq!(host.read(Path::new("/file")).expect("unchanged"), b"kept");
        host.create_dir(Path::new("/missing")).expect("parent");
        host.replace(missing, b"bytes").expect("existing parent");
        host.remove(missing).expect("remove file");
        assert!(
            host.list_dir(Path::new("/missing"))
                .expect("empty parent")
                .is_empty()
        );
        host.remove_dir_all(Path::new("/missing"))
            .expect("remove parent");
        assert!(!host.exists(Path::new("/missing")));
        assert_eq!(
            host.replace(missing, b"bytes")
                .expect_err("removed parent")
                .kind(),
            io::ErrorKind::NotFound
        );
    }

    #[test]
    fn a_missing_directory_lists_nothing_even_with_an_orphaned_entry() {
        let host = MemoryHost::default();
        let parent = Path::new("/parent");
        let child = parent.join("child");
        host.create_dir(parent).expect("parent");
        host.replace(&child, b"bytes").expect("child");
        // Deliberately corrupt the fixture to exercise the missing-directory contract.
        host.state.lock().expect("state").directories.remove(parent);
        assert!(host.list_dir(parent).expect("missing directory").is_empty());
        host.remove(&child).expect("remove orphan");
        assert!(!host.exists(&child));
        assert!(host.list_dir(parent).expect("still missing").is_empty());
    }

    #[test]
    fn files_replace_read_remove_and_list_without_disk_access() {
        let host = MemoryHost::default();
        let path = Path::new("/files/item");
        host.create_dir_all(Path::new("/files"), 0o700)
            .expect("parents");
        host.replace(path, b"abcdef").expect("replace");
        assert_eq!(host.read(path).expect("read"), b"abcdef");
        assert_eq!(host.read_from(path, 2, 3).expect("range"), b"cde");
        assert_eq!(host.read_from(path, u64::MAX, 3).expect("past end"), b"");
        assert_eq!(host.list_dir(Path::new("/files")).expect("list"), ["item"]);
        assert_eq!(host.file_id(path).expect("identity").len, 6);
        host.remove(path).expect("remove");
        host.remove(path).expect("absent succeeds");
        assert!(
            host.list_dir(Path::new("/absent"))
                .expect("absent")
                .is_empty()
        );
        assert!(host.file_id(path).is_none());
    }

    #[test]
    fn executable_access_is_explicitly_scripted() {
        let host = MemoryHost::default();
        let path = Path::new("/program");
        host.replace(path, b"program").expect("file");
        assert!(!host.is_executable(path));
        host.state
            .lock()
            .expect("state")
            .executable
            .insert(path.into());
        assert!(host.is_executable(path));
    }

    #[test]
    fn errors_are_scoped_to_one_method_and_path() {
        let host = MemoryHost::default();
        let path = Path::new("/denied");
        host.replace(path, b"readable").expect("file");
        host.state.lock().expect("state").errors.insert(
            ("create_dir_all", path.into()),
            io::Error::new(io::ErrorKind::PermissionDenied, "scripted"),
        );
        let error = host
            .create_dir_all(path, 0o700)
            .expect_err("scripted failure");
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(error.to_string(), "scripted");
        assert_eq!(host.read(path).expect("independent read"), b"readable");
        host.create_dir_all(Path::new("/allowed"), 0o700)
            .expect("other path");
    }

    #[test]
    fn process_observations_are_scripted_and_missing_processes_are_absent() {
        let host = MemoryHost::default();
        let stat = ProcStat {
            state: 'S',
            ppid: 1,
            pgrp: 9,
            session: 9,
            start_ticks: 42,
        };
        {
            let mut state = host.state.lock().expect("state");
            state.pids = vec![7, 9];
            state
                .cmdlines
                .insert(7, vec![b"program".to_vec(), b"argument".to_vec()]);
            state.stats.insert(9, stat.clone());
        }
        assert_eq!(host.pids(), [7, 9]);
        assert_eq!(
            host.cmdline(7),
            Some(vec![b"program".to_vec(), b"argument".to_vec()])
        );
        assert_eq!(host.stat(9), Some(stat));
        assert_eq!(host.cmdline(8), None);
        assert_eq!(host.stat(8), None);
    }

    #[test]
    fn signals_record_calls_in_order_and_return_scripted_failures() {
        let host = MemoryHost::default();
        host.state
            .lock()
            .expect("state")
            .signal_results
            .insert((7, Signal::Term), Err(SignalError::NoSuchProcess));
        assert!(matches!(
            host.signal(7, Signal::Term),
            Err(SignalError::NoSuchProcess)
        ));
        host.signal(9, Signal::Probe).expect("default success");
        host.signal(9, Signal::Kill).expect("default success");
        assert_eq!(
            host.state.lock().expect("state").signals,
            [(7, Signal::Term), (9, Signal::Probe), (9, Signal::Kill)]
        );
    }

    #[test]
    fn only_sleep_advances_both_clocks() {
        let host = MemoryHost::default();
        let now = host.now();
        let monotonic = host.monotonic();
        assert_eq!(host.now(), now);
        assert_eq!(host.monotonic(), monotonic);
        let duration = Duration::from_millis(1500);
        host.sleep(duration);
        assert_eq!(host.now(), now + duration);
        assert_eq!(host.monotonic(), monotonic + duration);
    }

    #[test]
    fn operating_system_and_user_are_scripted() {
        let host = MemoryHost::default();
        for os in ["macos", "linux"] {
            host.state.lock().expect("state").os = os;
            assert_eq!(host.os(), os);
        }
        host.state.lock().expect("state").uid = 42;
        assert_eq!(host.uid(), 42);
    }

    #[test]
    fn directories_and_empty_locks_are_usable_through_a_shared_host() {
        let memory = MemoryHost::default();
        let host: &dyn ProviderHost = &memory;
        host.create_dir_all(Path::new("/tree"), 0o700)
            .expect("root");
        host.create_dir(Path::new("/tree/child")).expect("child");
        host.create_dir(Path::new("/tree/child"))
            .expect("existing child");
        assert!(host.is_dir(Path::new("/tree/child")));
        host.replace(Path::new("/tree/child/file"), b"bytes")
            .expect("file");
        assert!(host.is_file(Path::new("/tree/child/file")));
        assert!(host.exists(Path::new("/tree/child/file")));
        drop(host.lock(Path::new("/tree/lock")).expect("empty lock"));
        host.remove_dir_all(Path::new("/tree"))
            .expect("remove tree");
        host.remove_dir_all(Path::new("/tree"))
            .expect("missing tree");
        assert!(!host.exists(Path::new("/tree/child/file")));
    }
}
