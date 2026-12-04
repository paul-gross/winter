//! The provider's filesystem, process-observation, signal, clock, and HTTP ports.

use std::ffi::OsString;
use std::io;
use std::path::Path;
use std::time::Duration;

use time::OffsetDateTime;

use crate::files::LockGuard;

/// The binary-owned HTTP port. The library never opens a socket.
pub trait HttpGet: Sync {
    /// Returns the final response status for HTTP or HTTPS, using the platform trust store.
    ///
    /// The timeout covers the whole request, including up to ten redirects (301, 302, 303, 307,
    /// and 308). Only the supplied proxies apply; the adapter must not read process proxy variables.
    fn get(&self, url: &str, timeout: Duration, proxies: &Proxies) -> Result<u16, HttpError>;
}

/// Explicit proxy settings; no process environment is consulted by the HTTP adapter.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Proxies {
    /// Proxy addresses keyed by the request URL's scheme.
    pub by_scheme: Vec<(String, String)>,
    /// Comma-separated hosts that bypass the configured proxies, when supplied.
    pub no_proxy: Option<String>,
}

/// Why an HTTP health request did not return a status.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum HttpError {
    #[error("unsupported URL scheme")]
    Scheme,
    #[error("connection failed: {0}")]
    Connect(String),
    #[error("TLS failed: {0}")]
    Tls(String),
    #[error("HTTP request timed out")]
    Timeout,
    #[error("too many HTTP redirects")]
    TooManyRedirects,
}

/// A socket-free port for in-memory invocations that do not script HTTP.
#[cfg(test)]
pub(crate) struct RefusingHttp;

#[cfg(test)]
impl HttpGet for RefusingHttp {
    fn get(&self, _: &str, _: Duration, _: &Proxies) -> Result<u16, HttpError> {
        Err(HttpError::Connect("HTTP is not scripted".into()))
    }
}

/// Host operations beyond the read-file and program ports.
///
/// One shared reference serves concurrent provider calls. Tests substitute the in-memory host below;
/// file operations belong to the file adapter, system operations to the program adapter, and HTTP to
/// the binary-owned port.
pub trait ProviderHost: Sync {
    /// Delegates to the invocation's HTTP port without changing the request or its result.
    fn http_get(&self, url: &str, timeout: Duration, proxies: &Proxies) -> Result<u16, HttpError>;
    fn is_dir(&self, path: &Path) -> bool;
    /// Whether a regular file exists, following links.
    fn is_file(&self, path: &Path) -> bool;
    /// Whether executable access is permitted.
    fn is_executable(&self, path: &Path) -> bool;
    /// Whether `path` is a directory and write access is permitted.
    fn is_writable_dir(&self, path: &Path) -> bool;
    /// The working directory of the invocation the host serves.
    fn working_dir(&self) -> &Path;
    /// The path of the executable the invocation runs as, which a launch line names for the programs it pipes
    /// through.
    fn executable(&self) -> &Path;
    fn exists(&self, path: &Path) -> bool;
    fn read(&self, path: &Path) -> io::Result<Vec<u8>>;
    /// Creates one level; `AlreadyExists` succeeds, including an existing file.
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
pub(crate) struct MemoryHost {
    pub(crate) state: std::sync::Mutex<MemoryState>,
    /// What `working_dir` answers; set by the test, outside the state because it is borrowed.
    pub(crate) working_dir: std::path::PathBuf,
    /// What `executable` answers; a fixed path unless the test sets its own.
    pub(crate) program: std::path::PathBuf,
}

#[cfg(test)]
impl Default for MemoryHost {
    fn default() -> Self {
        Self {
            state: Default::default(),
            working_dir: Default::default(),
            program: "/opt/winter/bin/winter-workspace".into(),
        }
    }
}

#[cfg(test)]
impl MemoryHost {
    /// An empty host whose working directory is `working_dir`.
    pub(crate) fn at(working_dir: &str) -> Self {
        Self {
            working_dir: working_dir.into(),
            ..Self::default()
        }
    }
}

#[cfg(test)]
impl MemoryHost {
    /// Sets the bytes of an existing file in place, keeping its device and inode and updating its length, as a
    /// truncation or an append does; recorded as no mutation, since it stands for a writer outside the call.
    pub(crate) fn rewrite(&self, path: &Path, bytes: &[u8]) {
        let mut state = self.state.lock().expect("host state");
        let now = state.now;
        let (held, id) = state.files.get_mut(path).expect("a file to rewrite");
        *held = bytes.to_vec();
        id.len = bytes.len() as u64;
        id.modified = now;
    }

    /// Runs `hook` after each `sleep` has advanced the clocks.
    pub(crate) fn set_on_sleep(&self, hook: impl Fn() + Send + Sync + 'static) {
        self.state.lock().expect("state").on_sleep = Some(std::sync::Arc::new(hook));
    }
}

#[cfg(test)]
type Script<T> = Box<dyn Fn() -> T + Send>;

#[cfg(test)]
pub(crate) struct MemoryState {
    /// Attempted filesystem mutations and lock acquisitions, including calls that fail.
    pub(crate) mutations: Vec<(&'static str, std::path::PathBuf)>,
    pub(crate) http_results: std::collections::BTreeMap<String, Result<u16, HttpError>>,
    pub(crate) http_calls: Vec<(String, Duration, Proxies)>,
    files: std::collections::BTreeMap<std::path::PathBuf, (Vec<u8>, FileId)>,
    directories: std::collections::BTreeSet<std::path::PathBuf>,
    pub(crate) executable: std::collections::BTreeSet<std::path::PathBuf>,
    /// Paths with write access; `is_writable_dir` also requires a directory.
    pub(crate) writable: std::collections::BTreeSet<std::path::PathBuf>,
    /// Persistent failure factories keyed by method and path. Each call returns a fresh owned
    /// error, preserving its OS code and custom payload/source without cloning or wrapping it.
    pub(crate) errors:
        std::collections::BTreeMap<(&'static str, std::path::PathBuf), Script<io::Error>>,
    pub(crate) pids: Vec<u32>,
    pub(crate) cmdlines: std::collections::BTreeMap<u32, Vec<Vec<u8>>>,
    pub(crate) stats: std::collections::BTreeMap<u32, ProcStat>,
    pub(crate) signals: Vec<(u32, Signal)>,
    /// Repeatable result factories; returned errors are moved intact to the caller.
    pub(crate) signal_results:
        std::collections::BTreeMap<(u32, Signal), Script<Result<(), SignalError>>>,
    pub(crate) uid: u32,
    pub(crate) os: &'static str,
    /// Run by each `sleep`, after the clocks have advanced and with the state unlocked.
    pub(crate) on_sleep: Option<std::sync::Arc<dyn Fn() + Send + Sync>>,
    /// Each `read_from` that reached a file: its path, offset, and the most it asked for.
    pub(crate) reads: Vec<(std::path::PathBuf, u64, usize)>,
    now: OffsetDateTime,
    monotonic: Duration,
    next_inode: u64,
}

#[cfg(test)]
impl Default for MemoryState {
    fn default() -> Self {
        Self {
            mutations: Vec::new(),
            http_results: Default::default(),
            http_calls: Vec::new(),
            files: Default::default(),
            directories: [std::path::PathBuf::from("/")].into(),
            executable: Default::default(),
            writable: Default::default(),
            errors: Default::default(),
            pids: Vec::new(),
            cmdlines: Default::default(),
            stats: Default::default(),
            signals: Vec::new(),
            signal_results: Default::default(),
            uid: 1000,
            os: "linux",
            on_sleep: None,
            reads: Vec::new(),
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
            Some(error) => Err(error()),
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
    fn http_get(&self, url: &str, timeout: Duration, proxies: &Proxies) -> Result<u16, HttpError> {
        let mut state = self.state.lock().expect("host state");
        state
            .http_calls
            .push((url.to_owned(), timeout, proxies.clone()));
        state
            .http_results
            .get(url)
            .cloned()
            .unwrap_or_else(|| Err(HttpError::Connect("HTTP is not scripted".into())))
    }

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

    fn is_writable_dir(&self, path: &Path) -> bool {
        let state = self.state.lock().expect("host state");
        state.check("is_writable_dir", path).is_ok()
            && state.directories.contains(path)
            && state.writable.contains(path)
    }

    fn working_dir(&self) -> &Path {
        &self.working_dir
    }

    fn executable(&self) -> &Path {
        &self.program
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
        state.mutations.push(("create_dir", path.to_path_buf()));
        if let Err(error) = state.check("create_dir", path) {
            return if error.kind() == io::ErrorKind::AlreadyExists {
                Ok(())
            } else {
                Err(error)
            };
        }
        if state.files.contains_key(path) || state.directories.contains(path) {
            return Ok(());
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
        state.mutations.push(("create_dir_all", path.to_path_buf()));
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
        state.mutations.push(("replace", path.to_path_buf()));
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
        state.mutations.push(("remove", path.to_path_buf()));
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
        state.mutations.push(("remove_dir_all", path.to_path_buf()));
        state.check("remove_dir_all", path)?;
        if state.files.contains_key(path) {
            return Err(io::ErrorKind::NotADirectory.into());
        }
        state.files.retain(|name, _| !name.starts_with(path));
        state.directories.retain(|name| !name.starts_with(path));
        state.executable.retain(|name| !name.starts_with(path));
        state.writable.retain(|name| !name.starts_with(path));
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
        let mut state = self.state.lock().expect("host state");
        state.check("read_from", path)?;
        let bytes = state.read(path)?;
        let start = usize::try_from(offset)
            .unwrap_or(usize::MAX)
            .min(bytes.len());
        let read = bytes[start..start.saturating_add(max).min(bytes.len())].to_vec();
        state.reads.push((path.to_path_buf(), offset, max));
        Ok(read)
    }

    fn lock(&self, path: &Path) -> io::Result<LockGuard> {
        let mut state = self.state.lock().expect("host state");
        state.mutations.push(("lock", path.to_path_buf()));
        state.check("lock", path)?;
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
            None => Ok(()),
            Some(result) => result(),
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
        let hook = state.on_sleep.clone();
        drop(state);
        if let Some(hook) = hook {
            hook();
        }
    }

    fn os(&self) -> &'static str {
        self.state.lock().expect("host state").os
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn http_replies_are_scripted_by_url_and_calls_own_their_inputs() {
        let host = MemoryHost::default();
        let replies = [
            Ok(204),
            Ok(503),
            Err(HttpError::Scheme),
            Err(HttpError::Connect("refused".into())),
            Err(HttpError::Tls("untrusted".into())),
            Err(HttpError::Timeout),
            Err(HttpError::TooManyRedirects),
        ];
        let proxies = Proxies {
            by_scheme: vec![("https".into(), "http://proxy.invalid:80".into())],
            no_proxy: Some("local.invalid".into()),
        };
        let timeout = Duration::from_millis(125);
        let mut expected = Vec::new();
        for (index, reply) in replies.into_iter().enumerate() {
            let url = format!("https://fixture.invalid/{index}");
            host.state
                .lock()
                .expect("state")
                .http_results
                .insert(url.clone(), reply.clone());
            for _ in 0..2 {
                let mut supplied = proxies.clone();
                assert_eq!(host.http_get(&url, timeout, &supplied), reply);
                supplied.by_scheme.clear();
                supplied.no_proxy = None;
                expected.push((url.clone(), timeout, proxies.clone()));
            }
        }
        let url = "http://unscripted.invalid";
        assert!(matches!(
            host.http_get(url, Duration::ZERO, &Proxies::default()),
            Err(HttpError::Connect(_))
        ));
        expected.push((url.into(), Duration::ZERO, Proxies::default()));
        assert_eq!(host.state.lock().expect("state").http_calls, expected);
    }

    #[test]
    fn create_dir_normalizes_existing_files_and_scripted_already_exists() {
        let host = MemoryHost::default();
        let path = Path::new("/file");
        host.replace(path, b"kept").expect("file");
        let id = host.file_id(path);
        host.create_dir(path).expect("existing file succeeds");
        assert!(!host.is_dir(path));
        assert_eq!(host.read(path).expect("unchanged file"), b"kept");
        assert_eq!(host.file_id(path), id);

        let scripted = Path::new("/scripted");
        host.state.lock().expect("state").errors.insert(
            ("create_dir", scripted.into()),
            Box::new(|| io::ErrorKind::AlreadyExists.into()),
        );
        for _ in 0..2 {
            host.create_dir(scripted).expect("AlreadyExists succeeds");
            assert!(!host.exists(scripted));
        }
        host.state.lock().expect("state").errors.insert(
            ("create_dir", scripted.into()),
            Box::new(|| io::ErrorKind::PermissionDenied.into()),
        );
        assert_eq!(
            host.create_dir(scripted).expect_err("other failure").kind(),
            io::ErrorKind::PermissionDenied
        );
    }

    #[derive(Debug, thiserror::Error)]
    #[error("custom payload")]
    struct CustomFailure {
        #[source]
        source: io::Error,
    }

    fn custom_failure() -> io::Error {
        io::Error::other(CustomFailure {
            source: io::Error::from_raw_os_error(13),
        })
    }

    fn assert_custom_failure(error: &io::Error) {
        use std::error::Error;

        assert_eq!(error.kind(), io::ErrorKind::Other);
        let payload = error
            .get_ref()
            .expect("payload")
            .downcast_ref::<CustomFailure>()
            .expect("original custom error type");
        assert_eq!(payload.source.raw_os_error(), Some(13));
        let source = error.source().expect("source");
        assert_eq!(
            source
                .downcast_ref::<io::Error>()
                .expect("OS source")
                .raw_os_error(),
            Some(13)
        );
    }

    #[test]
    fn scripted_path_and_signal_errors_preserve_os_codes_and_custom_sources_repeatedly() {
        use std::error::Error;

        let host = MemoryHost::default();
        let raw = Path::new("/raw");
        let custom = Path::new("/custom");
        {
            let mut state = host.state.lock().expect("state");
            state.errors.insert(
                ("read", raw.into()),
                Box::new(|| io::Error::from_raw_os_error(13)),
            );
            state
                .errors
                .insert(("read", custom.into()), Box::new(custom_failure));
            state.signal_results.insert(
                (7, Signal::Term),
                Box::new(|| Err(SignalError::Other(io::Error::from_raw_os_error(13)))),
            );
            state.signal_results.insert(
                (9, Signal::Term),
                Box::new(|| Err(SignalError::Other(custom_failure()))),
            );
        }
        for _ in 0..2 {
            assert_eq!(
                host.read(raw).expect_err("OS failure").raw_os_error(),
                Some(13)
            );
            assert_custom_failure(&host.read(custom).expect_err("custom failure"));
            let raw_signal = host.signal(7, Signal::Term).expect_err("OS signal failure");
            assert_eq!(
                raw_signal
                    .source()
                    .expect("signal source")
                    .downcast_ref::<io::Error>()
                    .expect("original I/O error")
                    .raw_os_error(),
                Some(13)
            );
            let custom_signal = host
                .signal(9, Signal::Term)
                .expect_err("custom signal failure");
            assert_custom_failure(
                custom_signal
                    .source()
                    .expect("signal source")
                    .downcast_ref::<io::Error>()
                    .expect("original I/O error"),
            );
        }
    }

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
    fn writable_directories_and_the_working_directory_are_scripted() {
        let host = MemoryHost::at("/cwd");
        assert_eq!(host.working_dir(), Path::new("/cwd"));
        assert_eq!(
            host.executable(),
            Path::new("/opt/winter/bin/winter-workspace")
        );
        let directory = Path::new("/dir");
        host.create_dir(directory).expect("directory");
        assert!(!host.is_writable_dir(directory));
        host.state
            .lock()
            .expect("state")
            .writable
            .insert(directory.into());
        assert!(host.is_writable_dir(directory));
        assert!(!host.is_writable_dir(Path::new("/missing")));
        host.replace(Path::new("/file"), b"bytes").expect("file");
        host.state
            .lock()
            .expect("state")
            .writable
            .insert("/file".into());
        assert!(!host.is_writable_dir(Path::new("/file")));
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
            Box::new(|| io::Error::new(io::ErrorKind::PermissionDenied, "scripted")),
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
        host.state.lock().expect("state").signal_results.insert(
            (7, Signal::Term),
            Box::new(|| Err(SignalError::NoSuchProcess)),
        );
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
    fn a_sleep_hook_may_call_the_host() {
        let host = std::sync::Arc::new(MemoryHost::default());
        let (hooked, seen) = (std::sync::Arc::clone(&host), std::sync::mpsc::channel());
        let send = seen.0;
        host.state.lock().expect("state").on_sleep = Some(std::sync::Arc::new(move || {
            // Fails rather than hangs where the state is still held.
            assert!(hooked.state.try_lock().is_ok(), "the state is locked");
            send.send(hooked.monotonic()).expect("a receiver");
        }));
        let duration = Duration::from_secs(1);
        host.sleep(duration);
        assert_eq!(seen.1.try_recv(), Ok(duration));
        // The hook holds the host, so it is dropped to free both.
        host.state.lock().expect("state").on_sleep = None;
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
