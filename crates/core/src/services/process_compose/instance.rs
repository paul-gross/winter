//! One process-compose instance per scope: where its state lives, its control endpoint, and the lock that
//! orders actions on it.

use std::fmt::Write as _;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use super::lifecycle::PcFailure;
use crate::diagnostics;
use crate::files::LockGuard;
use crate::scope_env::WORKSPACE_SCOPE;
use crate::services::host::ProviderHost;
use crate::services::provider::Invocation;

/// The directory under a scope root that holds the provider's state.
pub(crate) const STATE_DIR: &str = ".winter/process-compose";

/// The longest control socket path: the Linux `sun_path` size of 108 less its NUL.
const SOCKET_LIMIT: usize = 107;

/// The scope an instance serves: the scope name and the directory that holds its state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PcScope {
    pub name: String,
    pub root: PathBuf,
}

impl PcScope {
    /// The workspace scope is rooted at the workspace; any other scope at the directory of its environment.
    pub fn of(workspace_root: &Path, name: &str) -> Self {
        let root = if name == WORKSPACE_SCOPE {
            workspace_root.to_path_buf()
        } else {
            workspace_root.join(name)
        };
        Self {
            name: name.to_owned(),
            root,
        }
    }

    pub fn is_workspace(&self) -> bool {
        self.name == WORKSPACE_SCOPE
    }

    pub fn state_dir(&self) -> PathBuf {
        self.root.join(STATE_DIR)
    }

    pub fn log_path(&self, service: &str) -> PathBuf {
        self.state_dir().join("logs").join(format!("{service}.log"))
    }
}

/// The control socket of `scope`: `<state>/pc.sock` when it fits, else a socket under a runtime directory
/// named by the scope root. Recomputed on every call and recorded nowhere; no directory is created.
pub fn socket_path(scope: &PcScope, call: &Invocation<'_, '_>) -> Result<PathBuf, PcFailure> {
    let primary = scope.state_dir().join("pc.sock");
    if fits(&primary) {
        return Ok(primary);
    }
    let digest = Sha256::digest(scope.root.as_os_str().as_bytes());
    let mut name = String::with_capacity(21);
    for byte in &digest[..8] {
        let _ = write!(name, "{byte:02x}");
    }
    name.push_str(".sock");
    let fallback = runtime_dir(call)?
        .join(format!("winter-pc-{}", call.host.uid()))
        .join(name);
    if fits(&fallback) {
        Ok(fallback)
    } else {
        Err(PcFailure::EndpointTooLong {
            scope: scope.name.clone(),
            primary,
            fallback,
            limit: SOCKET_LIMIT,
        })
    }
}

fn fits(path: &Path) -> bool {
    path.as_os_str().as_bytes().len() <= SOCKET_LIMIT
}

/// The directory the fallback socket lives under: a non-empty `XDG_RUNTIME_DIR`, else the first writable
/// temporary directory as Python's `tempfile.gettempdir` chooses, ending at the working directory.
fn runtime_dir(call: &Invocation<'_, '_>) -> Result<PathBuf, PcFailure> {
    let set = |name: &str| call.snapshot.get(name).filter(|value| !value.is_empty());
    if let Some(dir) = set("XDG_RUNTIME_DIR") {
        return Ok(PathBuf::from(dir));
    }
    let working = call.host.working_dir();
    let candidates: Vec<PathBuf> = ["TMPDIR", "TEMP", "TMP"]
        .into_iter()
        .filter_map(set)
        .map(|dir| working.join(dir))
        .chain(["/tmp", "/var/tmp", "/usr/tmp"].map(PathBuf::from))
        .chain([working.to_path_buf()])
        .collect();
    let last = candidates.last().cloned().unwrap_or_default();
    candidates
        .into_iter()
        .find(|dir| call.host.is_writable_dir(dir))
        .ok_or(PcFailure::Io {
            path: last,
            cause: "no writable directory for the control socket".to_owned(),
        })
}

/// Takes the exclusive lock of `scope`, creating `<root>/.winter` and the state directory one level each;
/// a missing root is never recreated. The workspace scope then ignores its own directory.
pub fn take_lock(scope: &PcScope, host: &dyn ProviderHost) -> Result<LockGuard, PcFailure> {
    let state = scope.state_dir();
    for dir in [scope.root.join(".winter"), state.clone()] {
        host.create_dir(&dir).map_err(|error| {
            if error.kind() == io::ErrorKind::NotFound {
                PcFailure::MissingRoot {
                    scope: scope.name.clone(),
                    root: scope.root.clone(),
                }
            } else {
                io_failure(&dir, &error)
            }
        })?;
    }
    let lock = state.join("lock");
    let guard = host
        .lock(&lock)
        .map_err(|error| io_failure(&lock, &error))?;
    if scope.is_workspace() {
        let ignore = state.join(".gitignore");
        if !host.exists(&ignore) {
            host.replace(&ignore, b"*\n")
                .map_err(|error| io_failure(&ignore, &error))?;
        }
    }
    Ok(guard)
}

fn io_failure(path: &Path, error: &io::Error) -> PcFailure {
    PcFailure::Io {
        path: path.to_path_buf(),
        cause: error.to_string(),
    }
}

/// The lock of an action that may outlive its scope root: taken when the root is a directory; otherwise one
/// warning is written and no guard is answered.
pub fn lock_or_unlocked(
    scope: &PcScope,
    call: &mut Invocation<'_, '_>,
) -> Result<Option<LockGuard>, PcFailure> {
    if call.host.is_dir(&scope.root) {
        return take_lock(scope, call.host).map(Some);
    }
    diagnostics::notice(
        call.diagnostics.err,
        &format!(
            "warning: scope {}: its root {} is not a directory; the action runs without the scope \
             lock, so a concurrent action on it is not excluded",
            scope.name,
            scope.root.display()
        ),
    );
    Ok(None)
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::path::{Path, PathBuf};

    use super::*;
    use crate::diagnostics::Diagnostics;
    use crate::files::MemoryFiles;
    use crate::logging::Log;
    use crate::process::{Interrupts, ProcessEnv};
    use crate::services::host::MemoryHost;
    use crate::services::testing::Lookup;

    /// Runs `act` with an invocation over `host` and a snapshot of `vars`; answers it and what was warned.
    fn with<T>(
        host: &MemoryHost,
        vars: &[(&str, &str)],
        act: impl FnOnce(&mut Invocation<'_, '_>) -> T,
    ) -> (T, String) {
        let files = MemoryFiles::default();
        let programs = Lookup::default();
        let snapshot = ProcessEnv::from_vars(
            vars.iter()
                .map(|(name, value)| (OsString::from(name), OsString::from(value))),
        );
        let interrupts = Interrupts::new();
        let mut err = Vec::new();
        let answer = {
            let mut diagnostics = Diagnostics {
                err: &mut err,
                log: Log::DEFAULT,
            };
            let mut call = Invocation {
                root: Path::new("/ws"),
                service_prefix: "acme",
                ports_per_env: 10,
                snapshot: &snapshot,
                files: &files,
                host,
                programs: &programs,
                interrupts: &interrupts,
                diagnostics: &mut diagnostics,
            };
            act(&mut call)
        };
        (answer, String::from_utf8(err).expect("utf-8 warnings"))
    }

    fn host_with_dirs(dirs: &[&str]) -> MemoryHost {
        let host = MemoryHost::default();
        {
            let mut state = host.state.lock().expect("state");
            state.uid = 1000;
        }
        for dir in dirs {
            host.create_dir_all(Path::new(dir), 0o700).expect("dir");
        }
        host
    }

    fn writable(host: &MemoryHost, dir: &str) {
        host.create_dir_all(Path::new(dir), 0o700).expect("dir");
        host.state
            .lock()
            .expect("state")
            .writable
            .insert(dir.into());
    }

    fn hash(root: &str) -> String {
        Sha256::digest(root.as_bytes())[..8]
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }

    #[test]
    fn scopes_are_rooted_and_name_their_state() {
        let workspace = PcScope::of(Path::new("/ws"), "workspace");
        assert_eq!(workspace.root, Path::new("/ws"));
        assert!(workspace.is_workspace());
        let alpha = PcScope::of(Path::new("/ws"), "alpha");
        assert_eq!(alpha.root, Path::new("/ws/alpha"));
        assert!(!alpha.is_workspace());
        assert_eq!(
            alpha.state_dir(),
            Path::new("/ws/alpha/.winter/process-compose")
        );
        assert_eq!(
            alpha.log_path("api"),
            Path::new("/ws/alpha/.winter/process-compose/logs/api.log")
        );
    }

    #[test]
    fn a_short_root_has_its_socket_in_the_state_directory() {
        let host = MemoryHost::default();
        let scope = PcScope::of(Path::new("/ws"), "alpha");
        let (path, _) = with(&host, &[], |call| socket_path(&scope, call));
        assert_eq!(
            path.expect("a path"),
            Path::new("/ws/alpha/.winter/process-compose/pc.sock")
        );
    }

    /// A root whose primary socket path is exactly `length` bytes.
    fn root_for_primary(length: usize) -> PathBuf {
        let suffix = "/.winter/process-compose/pc.sock";
        let fill = length - suffix.len() - 1;
        PathBuf::from(format!("/{}", "r".repeat(fill)))
    }

    #[test]
    fn the_limit_is_107_bytes_inclusive() {
        let host = MemoryHost::default();
        let exact = PcScope {
            name: "alpha".to_owned(),
            root: root_for_primary(107),
        };
        let (path, _) = with(&host, &[], |call| socket_path(&exact, call));
        assert_eq!(path.expect("fits").as_os_str().len(), 107);

        let over = PcScope {
            name: "alpha".to_owned(),
            root: root_for_primary(108),
        };
        let (path, _) = with(&host, &[("XDG_RUNTIME_DIR", "/run/u")], |call| {
            socket_path(&over, call)
        });
        let expected = format!(
            "/run/u/winter-pc-1000/{}.sock",
            hash(over.root.to_str().unwrap())
        );
        assert_eq!(path.expect("fallback"), Path::new(&expected));
    }

    fn long_scope() -> PcScope {
        PcScope {
            name: "alpha".to_owned(),
            root: root_for_primary(120),
        }
    }

    #[test]
    fn the_runtime_directory_falls_back_through_the_temporary_candidates() {
        let scope = long_scope();
        let name = format!("{}.sock", hash(scope.root.to_str().unwrap()));

        // An empty XDG_RUNTIME_DIR is ignored; an unwritable TMPDIR is skipped.
        let host = MemoryHost::default();
        host.create_dir_all(Path::new("/nope"), 0o700).expect("dir");
        writable(&host, "/var/tmp");
        let (path, _) = with(
            &host,
            &[("XDG_RUNTIME_DIR", ""), ("TMPDIR", "/nope")],
            |call| socket_path(&scope, call),
        );
        assert_eq!(
            path.expect("path"),
            Path::new("/var/tmp/winter-pc-1000").join(&name)
        );

        // A relative TMPDIR is taken from the working directory.
        let host = MemoryHost::at("/cwd");
        writable(&host, "/cwd/t");
        let (path, _) = with(&host, &[("TMPDIR", "t")], |call| socket_path(&scope, call));
        assert_eq!(
            path.expect("path"),
            Path::new("/cwd/t/winter-pc-1000").join(&name)
        );

        // The working directory is the last candidate.
        let host = MemoryHost::at("/cwd");
        writable(&host, "/cwd");
        let (path, _) = with(&host, &[], |call| socket_path(&scope, call));
        assert_eq!(
            path.expect("path"),
            Path::new("/cwd/winter-pc-1000").join(&name)
        );

        // With nothing writable, the working directory is named.
        let host = MemoryHost::at("/cwd");
        let (path, _) = with(&host, &[], |call| socket_path(&scope, call));
        match path.expect_err("no candidate") {
            PcFailure::Io { path, .. } => assert_eq!(path, Path::new("/cwd")),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn fallbacks_are_per_scope_root_and_stable() {
        let host = MemoryHost::default();
        let vars = [("XDG_RUNTIME_DIR", "/run/u")];
        let one = long_scope();
        let two = PcScope {
            name: "beta".to_owned(),
            root: PathBuf::from(format!("{}x", one.root.display())),
        };
        let (first, _) = with(&host, &vars, |call| socket_path(&one, call));
        let (again, _) = with(&host, &vars, |call| socket_path(&one, call));
        let (other, _) = with(&host, &vars, |call| socket_path(&two, call));
        assert_eq!(first, again);
        assert_ne!(first, other);
    }

    #[test]
    fn a_runtime_directory_too_long_for_both_paths_names_both_and_the_limit() {
        let host = MemoryHost::default();
        let scope = long_scope();
        let runtime = format!("/{}", "d".repeat(100));
        let (path, _) = with(&host, &[("XDG_RUNTIME_DIR", runtime.as_str())], |call| {
            socket_path(&scope, call)
        });
        match path.expect_err("too long") {
            PcFailure::EndpointTooLong {
                primary,
                fallback,
                limit,
                ..
            } => {
                assert_eq!(primary, scope.state_dir().join("pc.sock"));
                assert!(fallback.starts_with(&runtime));
                assert_eq!(limit, 107);
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_missing_root_is_never_created() {
        let host = host_with_dirs(&[]);
        let scope = PcScope::of(Path::new("/ws"), "alpha");
        let failure = take_lock(&scope, &host).map(drop).expect_err("missing");
        assert_eq!(
            failure,
            PcFailure::MissingRoot {
                scope: "alpha".to_owned(),
                root: PathBuf::from("/ws/alpha"),
            }
        );
        assert!(!host.exists(Path::new("/ws")));
        assert!(!host.exists(Path::new("/ws/alpha/.winter")));
    }

    #[test]
    fn an_existing_root_gains_the_state_directory_and_the_lock() {
        let host = host_with_dirs(&["/ws/alpha"]);
        let scope = PcScope::of(Path::new("/ws"), "alpha");
        take_lock(&scope, &host).expect("lock");
        assert!(host.is_dir(&scope.state_dir()));
        assert!(!host.exists(&scope.state_dir().join(".gitignore")));
    }

    #[test]
    fn the_workspace_scope_ignores_its_directory_once() {
        let host = host_with_dirs(&["/ws"]);
        let scope = PcScope::of(Path::new("/ws"), "workspace");
        let ignore = scope.state_dir().join(".gitignore");
        take_lock(&scope, &host).expect("lock");
        assert_eq!(host.read(&ignore).expect("ignore"), b"*\n");
        host.replace(&ignore, b"custom\n").expect("edit");
        take_lock(&scope, &host).expect("lock again");
        assert_eq!(host.read(&ignore).expect("ignore"), b"custom\n");
    }

    #[test]
    fn a_failed_ignore_write_names_the_file() {
        let host = host_with_dirs(&["/ws"]);
        let scope = PcScope::of(Path::new("/ws"), "workspace");
        let ignore = scope.state_dir().join(".gitignore");
        host.state.lock().expect("state").errors.insert(
            ("replace", ignore.clone()),
            Box::new(|| std::io::ErrorKind::PermissionDenied.into()),
        );
        match take_lock(&scope, &host).map(drop).expect_err("io") {
            PcFailure::Io { path, .. } => assert_eq!(path, ignore),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn an_existing_root_is_locked_without_a_warning() {
        let host = host_with_dirs(&["/ws/alpha"]);
        let scope = PcScope::of(Path::new("/ws"), "alpha");
        let (guard, warned) = with(&host, &[], |call| lock_or_unlocked(&scope, call));
        assert!(guard.expect("answer").is_some());
        assert_eq!(warned, "");
    }

    #[test]
    fn a_missing_root_runs_unlocked_with_one_warning() {
        let host = host_with_dirs(&[]);
        let scope = PcScope::of(Path::new("/ws"), "alpha");
        let (guard, warned) = with(&host, &[], |call| lock_or_unlocked(&scope, call));
        assert!(guard.expect("answer").is_none());
        assert_eq!(warned.lines().count(), 1, "{warned}");
        assert!(warned.contains("alpha") && warned.contains("without the scope lock"));
        assert!(!host.exists(Path::new("/ws")));
    }
}
