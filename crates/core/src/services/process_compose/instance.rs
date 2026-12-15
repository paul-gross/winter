//! One process-compose instance per scope: where its state lives, its control endpoint, the lock that
//! orders actions on it, the supervisor calls, and how an instance is classified.

use std::ffi::OsStr;
use std::fmt::Write as _;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::Value as Json;
use sha2::{Digest, Sha256};

use super::lifecycle::PcFailure;
use crate::diagnostics::{self, Diagnostics};
use crate::files::LockGuard;
use crate::process::ProcessEnv;
use crate::programs::{Call, Exit, Finished, Group, Program, RunPrograms, Stdin, find_program};
use crate::scope_env::{LaunchEnvironment, WORKSPACE_SCOPE};
use crate::services::host::{ProviderHost, Signal, SignalError};
use crate::services::provider::{Invocation, MANAGED_REMOVED};

/// The directory under a scope root that holds the provider's state.
pub(crate) const STATE_DIR: &str = ".winter/process-compose";

/// The longest control socket path: the Linux `sun_path` size of 108 less its NUL.
const SOCKET_LIMIT: usize = 107;

/// The supervisor program, looked up on the `PATH` of the child.
const BINARY: &str = "process-compose";

/// How long a launched daemon has to answer its first list call, and the wait between two tries.
const LAUNCH_WAIT: Duration = Duration::from_secs(15);
const LAUNCH_POLL: Duration = Duration::from_millis(100);

/// The lines of `daemon.log` a launch failure carries.
const DAEMON_LOG_TAIL: usize = 20;

/// How long `reap` waits for the members of a session to end after `Term`, and the wait between two looks.
const REAP_WAIT: Duration = Duration::from_secs(3);
const REAP_POLL: Duration = Duration::from_millis(100);

/// The file name of the daemon's identity under the state directory.
const STATE_FILE: &str = "state.json";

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

    /// The project file the daemon is launched over and updated from.
    pub fn config_path(&self) -> PathBuf {
        self.state_dir().join("config.json")
    }

    /// The log the daemon itself writes.
    pub fn daemon_log(&self) -> PathBuf {
        self.state_dir().join("daemon.log")
    }

    /// The directory the supervisor writes each process's log in.
    pub fn log_dir(&self) -> PathBuf {
        self.state_dir().join("logs")
    }

    pub fn log_path(&self, service: &str) -> PathBuf {
        self.log_dir().join(format!("{service}.log"))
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
/// directory of `TMPDIR`, `TEMP`, `TMP` (each when non-empty, and relative to the working directory when not
/// absolute), `/tmp`, `/var/tmp`, `/usr/tmp`, and then the working directory.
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
        create_below_root(scope, &dir, host)?;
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

/// The failure of a scope whose root is gone; a removed root is never recreated.
pub(crate) fn missing_root(scope: &PcScope) -> PcFailure {
    PcFailure::MissingRoot {
        scope: scope.name.clone(),
        root: scope.root.clone(),
    }
}

/// Creates the one directory `dir` under the root of `scope`, whose parent must exist: a missing parent means
/// the root is gone.
pub(crate) fn create_below_root(
    scope: &PcScope,
    dir: &Path,
    host: &dyn ProviderHost,
) -> Result<(), PcFailure> {
    host.create_dir(dir).map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound {
            missing_root(scope)
        } else {
            io_failure(dir, &error)
        }
    })
}

pub(crate) fn io_failure(path: &Path, error: &io::Error) -> PcFailure {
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

/// What the control socket of a scope says of its instance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Instance {
    /// No socket file.
    Absent { socket: PathBuf },
    Live {
        socket: PathBuf,
        processes: Vec<ProcessInfo>,
    },
    /// A socket file, and the list call failed.
    Stale {
        socket: PathBuf,
        cause: ControlFailure,
    },
    /// A socket file, a list call that exited 0, and a stdout that is not a process list.
    Malformed { socket: PathBuf, cause: String },
}

/// Why a control call did not answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ControlFailure {
    Exit { exit: Exit, stderr: String },
}

/// One process of `process list -o json`, its fields as the supervisor spells them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessInfo {
    pub name: String,
    pub status: String,
    /// `-` when the supervisor gives none.
    pub is_ready: String,
    pub has_ready_probe: bool,
    /// 0 when the process has none.
    pub pid: u32,
    pub restarts: u32,
    pub start_time: Option<String>,
}

impl ProcessInfo {
    /// Whether the supervisor reports the process as not running, and not to run unless started: status
    /// `Completed`, `Error`, `Skipped`, or `Disabled`.
    pub fn is_stopped(&self) -> bool {
        matches!(
            self.status.as_str(),
            "Completed" | "Error" | "Skipped" | "Disabled"
        )
    }

    /// Reads one element of the list; `None` unless it is an object with a string `name`. Any other field
    /// that is absent, `null`, or of another type reads as its default.
    fn read(value: &Json) -> Option<Self> {
        let object = value.as_object()?;
        let text = |key: &str| object.get(key).and_then(Json::as_str);
        let number = |key: &str| {
            object
                .get(key)
                .and_then(Json::as_u64)
                .and_then(|number| u32::try_from(number).ok())
                .unwrap_or(0)
        };
        Some(Self {
            name: text("name")?.to_owned(),
            status: text("status").unwrap_or_default().to_owned(),
            is_ready: text("is_ready").unwrap_or("-").to_owned(),
            has_ready_probe: object
                .get("has_ready_probe")
                .and_then(Json::as_bool)
                .unwrap_or(false),
            pid: number("pid"),
            restarts: number("restarts"),
            start_time: text("process_start_time")
                .filter(|time| !time.is_empty())
                .map(str::to_owned),
        })
    }
}

/// The processes a list call's stdout names: none for an empty stdout, else those of a JSON array of
/// objects that each have a `name`. The error says what did not parse.
fn read_processes(stdout: &[u8]) -> Result<Vec<ProcessInfo>, String> {
    if stdout.is_empty() {
        return Ok(Vec::new());
    }
    let parsed: Json = serde_json::from_slice(stdout).map_err(|error| error.to_string())?;
    let Json::Array(elements) = parsed else {
        return Err("the process list is not a JSON array".to_owned());
    };
    elements
        .iter()
        .enumerate()
        .map(|(index, element)| {
            ProcessInfo::read(element)
                .ok_or_else(|| format!("element {index} is not an object with a string \"name\""))
        })
        .collect()
}

/// The environment a supervisor call's child is given.
#[derive(Debug, Clone, Copy)]
pub enum CallEnvironment<'a> {
    /// The launch environment of the scope: its names removed, then its variables laid over.
    Launch(&'a LaunchEnvironment),
    /// The environment of the invocation without the managed names, for a call that carries no scope values.
    Base,
}

/// The `process-compose` command line: every call runs in the workspace root with inherited stdin, in the
/// group of this process, captured whole, and with no timeout of its own.
pub struct Supervisor<'a, 'd> {
    pub programs: &'a dyn RunPrograms,
    pub environment: CallEnvironment<'a>,
    pub diagnostics: &'a mut Diagnostics<'d>,
    /// The workspace root, the working directory of every call.
    pub root: &'a Path,
}

impl Supervisor<'_, '_> {
    /// `up -D`: starts the daemon of `socket` detached, over `config`, logging to `daemon_log`.
    pub fn launch(
        &mut self,
        socket: &Path,
        config: &Path,
        daemon_log: &Path,
    ) -> Result<Finished, PcFailure> {
        self.run(&[
            "up".as_ref(),
            "-D".as_ref(),
            "-t=false".as_ref(),
            "-U".as_ref(),
            "-u".as_ref(),
            socket.as_os_str(),
            "-f".as_ref(),
            config.as_os_str(),
            "-L".as_ref(),
            daemon_log.as_os_str(),
        ])
    }

    /// `process list -o json` of the daemon at `socket`.
    pub fn list(&mut self, socket: &Path) -> Result<Finished, PcFailure> {
        self.control(socket, &["process", "list", "-o", "json"], None)
    }

    /// `project update -f <config>`.
    pub fn update(&mut self, socket: &Path, config: &Path) -> Result<(), PcFailure> {
        let finished = self.control(socket, &["project", "update", "-f"], Some(config.as_ref()))?;
        self.must("project update".to_owned(), &finished)
    }

    pub fn down(&mut self, socket: &Path) -> Result<(), PcFailure> {
        let finished = self.control(socket, &["down"], None)?;
        self.must("down".to_owned(), &finished)
    }

    pub fn start(&mut self, socket: &Path, name: &str) -> Result<(), PcFailure> {
        self.process(socket, "start", name)
    }

    pub fn stop(&mut self, socket: &Path, name: &str) -> Result<(), PcFailure> {
        self.process(socket, "stop", name)
    }

    pub fn restart(&mut self, socket: &Path, name: &str) -> Result<(), PcFailure> {
        self.process(socket, "restart", name)
    }

    /// `version`, however it ended.
    pub fn version(&mut self) -> Result<Finished, PcFailure> {
        self.run(&["version".as_ref()])
    }

    /// `process <verb> <name>`, which must succeed.
    fn process(&mut self, socket: &Path, verb: &str, name: &str) -> Result<(), PcFailure> {
        let finished = self.control(socket, &["process", verb], Some(name.as_ref()))?;
        self.must(format!("{verb} {name}"), &finished)
    }

    /// A call to the daemon at `socket`: `-U -u <socket>`, then `words` and `last`.
    fn control(
        &mut self,
        socket: &Path,
        words: &[&str],
        last: Option<&OsStr>,
    ) -> Result<Finished, PcFailure> {
        let args: Vec<&OsStr> = ["-U".as_ref(), "-u".as_ref(), socket.as_os_str()]
            .into_iter()
            .chain(words.iter().map(OsStr::new))
            .chain(last)
            .collect();
        self.run(&args)
    }

    /// Runs `process-compose` with `args`; a program that cannot be started is the failure.
    fn run(&mut self, args: &[&OsStr]) -> Result<Finished, PcFailure> {
        let args: Vec<&OsStr> = std::iter::once(OsStr::new(BINARY))
            .chain(args.iter().copied())
            .collect();
        let (env, remove): (Vec<(&OsStr, &OsStr)>, Vec<&OsStr>) = match self.environment {
            CallEnvironment::Launch(launch) => (
                launch
                    .env
                    .iter()
                    .map(|(name, value)| (OsStr::new(name), OsStr::new(value)))
                    .collect(),
                launch.remove.iter().map(OsStr::new).collect(),
            ),
            CallEnvironment::Base => (Vec::new(), MANAGED_REMOVED.to_vec()),
        };
        self.programs
            .run(&Call {
                program: Program::Argv,
                args: &args,
                cwd: self.root,
                timeout: None,
                env: &env,
                remove: &remove,
                stdin: Stdin::Inherit,
                group: Group::Inherit,
                interrupts: None,
            })
            .map_err(|error| PcFailure::Start {
                cause: error.to_string(),
            })
    }

    /// Forwards what `finished` wrote on stderr, then judges its exit: anything but 0 fails as `call`.
    fn must(&mut self, call: String, finished: &Finished) -> Result<(), PcFailure> {
        let stderr = String::from_utf8_lossy(&finished.stderr);
        for line in stderr.lines() {
            if !line.trim().is_empty() && !line.contains("\"level\":\"debug\"") {
                diagnostics::notice(self.diagnostics.err, line);
            }
        }
        if finished.exit == Exit::Code(0) {
            Ok(())
        } else {
            Err(PcFailure::Call {
                call,
                exit: finished.exit,
                stderr: stderr.into_owned(),
            })
        }
    }
}

/// Whether `process-compose` is on the `PATH` of `snapshot`, its entries read from `root`.
pub fn presence(
    snapshot: &ProcessEnv,
    root: &Path,
    host: &dyn ProviderHost,
) -> Result<(), PcFailure> {
    let executable = |path: &Path| host.is_executable(path);
    match find_program(BINARY, snapshot.get("PATH"), root, &executable) {
        Some(_) => Ok(()),
        None => Err(PcFailure::BinaryMissing { left: None }),
    }
}

/// Classifies the instance behind `socket`. Without a socket file no call is made; nothing is created or
/// written.
pub fn inspect(
    socket: &Path,
    sup: &mut Supervisor<'_, '_>,
    host: &dyn ProviderHost,
) -> Result<Instance, PcFailure> {
    let socket = socket.to_path_buf();
    if !host.exists(&socket) {
        return Ok(Instance::Absent { socket });
    }
    let listed = sup.list(&socket)?;
    if listed.exit != Exit::Code(0) {
        return Ok(Instance::Stale {
            socket,
            cause: ControlFailure::Exit {
                exit: listed.exit,
                stderr: String::from_utf8_lossy(&listed.stderr).into_owned(),
            },
        });
    }
    Ok(match read_processes(&listed.stdout) {
        Ok(processes) => Instance::Live { socket, processes },
        Err(cause) => Instance::Malformed { socket, cause },
    })
}

/// Launches the daemon of `scope` at `socket`: creates the socket's directory, starts the daemon over the
/// scope's `config.json`, and polls until its instance is live.
pub fn launch(
    scope: &PcScope,
    socket: &Path,
    sup: &mut Supervisor<'_, '_>,
    host: &dyn ProviderHost,
) -> Result<(), PcFailure> {
    if let Some(directory) = socket.parent() {
        host.create_dir_all(directory, 0o700)
            .map_err(|error| io_failure(directory, &error))?;
    }
    let daemon_log = scope.daemon_log();
    let failed = |headline: &str| PcFailure::Launch {
        headline: headline.to_owned(),
        daemon_log_tail: log_tail(host, &daemon_log),
    };
    let launched = sup.launch(socket, &scope.config_path(), &daemon_log)?;
    if launched.exit != Exit::Code(0) {
        return Err(failed("process-compose up failed"));
    }
    let deadline = host.monotonic() + LAUNCH_WAIT;
    while host.monotonic() < deadline {
        if let Instance::Live { .. } = inspect(socket, sup, host)? {
            return Ok(());
        }
        host.sleep(LAUNCH_POLL);
    }
    Err(failed("process-compose daemon did not come up"))
}

/// The identity of a launched daemon: the session it leads and the socket it serves, as `state.json` records
/// them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstanceState {
    pub sid: u32,
    pub socket: PathBuf,
}

fn state_path(scope: &PcScope) -> PathBuf {
    scope.state_dir().join(STATE_FILE)
}

/// Records the identity of the daemon just launched at `socket`. Linux only: elsewhere nothing is read or
/// written and one warning says crash recovery is not supported. On Linux the first process whose command
/// line holds `socket` as an argument and whose program is named `process-compose` is the daemon; it is
/// recorded when it leads its own session, else one warning says recovery is limited and nothing is written.
pub fn record_identity(
    scope: &PcScope,
    socket: &Path,
    host: &dyn ProviderHost,
    diagnostics: &mut Diagnostics<'_>,
) -> Result<(), PcFailure> {
    if host.os() != "linux" {
        diagnostics::notice(
            diagnostics.err,
            &format!(
                "warning: scope {}: crash recovery is not supported on this system",
                scope.name
            ),
        );
        return Ok(());
    }
    let sid = host
        .pids()
        .into_iter()
        .find(|&pid| is_daemon_of(host, pid, socket))
        .filter(|&pid| host.stat(pid).is_some_and(|stat| stat.session == pid));
    let Some(sid) = sid else {
        diagnostics::notice(
            diagnostics.err,
            &format!(
                "warning: scope {}: the daemon's session could not be recorded; crash recovery is limited",
                scope.name
            ),
        );
        return Ok(());
    };
    let path = state_path(scope);
    let body = serde_json::json!({ "sid": sid, "socket": socket.to_string_lossy() });
    host.replace(&path, body.to_string().as_bytes())
        .map_err(|error| io_failure(&path, &error))
}

/// Whether `pid` is a `process-compose` whose arguments include `socket`.
fn is_daemon_of(host: &dyn ProviderHost, pid: u32, socket: &Path) -> bool {
    let Some(argv) = host.cmdline(pid) else {
        return false;
    };
    let named = argv.first().is_some_and(|program| {
        Path::new(OsStr::from_bytes(program)).file_name() == Some(OsStr::new(BINARY))
    });
    named
        && argv
            .iter()
            .skip(1)
            .any(|argument| argument.as_slice() == socket.as_os_str().as_bytes())
}

/// The identity `state.json` records; none when the file is absent, unreadable, unparsable, or of the wrong
/// shape.
pub fn read_state(scope: &PcScope, host: &dyn ProviderHost) -> Option<InstanceState> {
    let bytes = host.read(&state_path(scope)).ok()?;
    let parsed: Json = serde_json::from_slice(&bytes).ok()?;
    let sid = u32::try_from(parsed.get("sid")?.as_u64()?).ok()?;
    let socket = PathBuf::from(parsed.get("socket")?.as_str()?);
    Some(InstanceState { sid, socket })
}

/// Whether the process `pid` exists and is not a zombie.
pub fn alive(host: &dyn ProviderHost, pid: u32) -> bool {
    match host.signal(pid, Signal::Probe) {
        Err(SignalError::NoSuchProcess) => false,
        Err(SignalError::NotPermitted) => true,
        _ => host.stat(pid).is_none_or(|stat| stat.state != 'Z'),
    }
}

/// Every live process of session `sid`.
fn members(host: &dyn ProviderHost, sid: u32) -> Vec<u32> {
    host.pids()
        .into_iter()
        .filter(|&pid| host.stat(pid).is_some_and(|stat| stat.session == sid) && alive(host, pid))
        .collect()
}

/// Ends every process of session `sid`: `Term` each, a wait of up to three seconds for them to go, then
/// `Kill` each that is left. Answers how many were found first.
pub fn reap(host: &dyn ProviderHost, sid: u32) -> usize {
    let found = members(host, sid);
    for &pid in &found {
        let _ = host.signal(pid, Signal::Term);
    }
    let deadline = host.monotonic() + REAP_WAIT;
    while host.monotonic() < deadline && !members(host, sid).is_empty() {
        host.sleep(REAP_POLL);
    }
    for pid in members(host, sid) {
        let _ = host.signal(pid, Signal::Kill);
    }
    found.len()
}

/// Clears a stale `instance` of `scope`: reaps the session its recorded daemon led when that daemon is gone,
/// then removes the socket file and `state.json`. A recorded daemon that is alive but did not answer is a
/// failure that removes and signals nothing. Off Linux a stale instance is refused with its socket kept;
/// an absent one has only its files removed.
pub fn recover(
    scope: &PcScope,
    instance: &Instance,
    host: &dyn ProviderHost,
    diagnostics: &mut Diagnostics<'_>,
) -> Result<(), PcFailure> {
    let socket = match instance {
        Instance::Absent { socket }
        | Instance::Live { socket, .. }
        | Instance::Stale { socket, .. }
        | Instance::Malformed { socket, .. } => socket,
    };
    let linux = host.os() == "linux";
    if !linux && matches!(instance, Instance::Stale { .. }) {
        return Err(PcFailure::RecoveryUnsupported {
            scope: scope.name.clone(),
            socket: socket.clone(),
        });
    }
    if linux && let Some(state) = read_state(scope, host) {
        if alive(host, state.sid) {
            return Err(PcFailure::AliveNotAnswering {
                scope: scope.name.clone(),
                sid: state.sid,
                socket: socket.clone(),
            });
        }
        let reaped = reap(host, state.sid);
        if reaped > 0 {
            diagnostics::notice(
                diagnostics.err,
                &format!(
                    "warning: scope {}: ended {reaped} leftover process(es) of the daemon at {}",
                    scope.name,
                    socket.display()
                ),
            );
        }
    }
    remove_files(scope, socket, host)
}

/// Removes the socket file and `state.json` of `scope`; one already gone is not a failure.
pub fn remove_files(
    scope: &PcScope,
    socket: &Path,
    host: &dyn ProviderHost,
) -> Result<(), PcFailure> {
    remove_present(socket, host)?;
    remove_state(scope, host)
}

/// Removes `state.json` of `scope`; one already gone is not a failure.
pub(crate) fn remove_state(scope: &PcScope, host: &dyn ProviderHost) -> Result<(), PcFailure> {
    remove_present(&state_path(scope), host)
}

/// Removes the file at `path`; one already gone is not a failure.
fn remove_present(path: &Path, host: &dyn ProviderHost) -> Result<(), PcFailure> {
    host.remove(path).or_else(|error| {
        if error.kind() == io::ErrorKind::NotFound {
            Ok(())
        } else {
            Err(io_failure(path, &error))
        }
    })
}

/// Whether `state.json` of `scope` exists, readable or not.
pub fn has_state(scope: &PcScope, host: &dyn ProviderHost) -> bool {
    host.exists(&state_path(scope))
}

/// The last lines of the daemon's log; none when it cannot be read.
fn log_tail(host: &dyn ProviderHost, daemon_log: &Path) -> Vec<String> {
    let Ok(bytes) = host.read(daemon_log) else {
        return Vec::new();
    };
    let text = String::from_utf8_lossy(&bytes);
    let lines: Vec<&str> = text.lines().collect();
    lines[lines.len().saturating_sub(DAEMON_LOG_TAIL)..]
        .iter()
        .map(|&line| line.to_owned())
        .collect()
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::path::{Path, PathBuf};

    use super::*;
    use crate::diagnostics::Diagnostics;
    use crate::files::MemoryFiles;
    use crate::logging::Log;
    use crate::programs::{Group, Program, Stdin};
    use crate::scope_env::MANAGED_NAMES;
    use crate::services::host::MemoryHost;
    use crate::services::testing::{Made, Scripted, ended, invoking};

    /// Runs `act` with an invocation over `host`, `programs`, and a snapshot of `vars`; answers it and what
    /// was warned.
    fn with<T>(
        host: &MemoryHost,
        programs: &Scripted,
        vars: &[(&str, &str)],
        act: impl FnOnce(&mut Invocation<'_, '_>) -> T,
    ) -> (T, String) {
        invoking(&MemoryFiles::default(), host, programs, vars, act)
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
        let (path, _) = with(&host, &Scripted::default(), &[], |call| {
            socket_path(&scope, call)
        });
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
        let (path, _) = with(&host, &Scripted::default(), &[], |call| {
            socket_path(&exact, call)
        });
        assert_eq!(path.expect("fits").as_os_str().len(), 107);

        let over = PcScope {
            name: "alpha".to_owned(),
            root: root_for_primary(108),
        };
        let (path, _) = with(
            &host,
            &Scripted::default(),
            &[("XDG_RUNTIME_DIR", "/run/u")],
            |call| socket_path(&over, call),
        );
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
            &Scripted::default(),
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
        let (path, _) = with(&host, &Scripted::default(), &[("TMPDIR", "t")], |call| {
            socket_path(&scope, call)
        });
        assert_eq!(
            path.expect("path"),
            Path::new("/cwd/t/winter-pc-1000").join(&name)
        );

        // The working directory is the last candidate.
        let host = MemoryHost::at("/cwd");
        writable(&host, "/cwd");
        let (path, _) = with(&host, &Scripted::default(), &[], |call| {
            socket_path(&scope, call)
        });
        assert_eq!(
            path.expect("path"),
            Path::new("/cwd/winter-pc-1000").join(&name)
        );

        // With nothing writable, the working directory is named.
        let host = MemoryHost::at("/cwd");
        let (path, _) = with(&host, &Scripted::default(), &[], |call| {
            socket_path(&scope, call)
        });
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
        let (first, _) = with(&host, &Scripted::default(), &vars, |call| {
            socket_path(&one, call)
        });
        let (again, _) = with(&host, &Scripted::default(), &vars, |call| {
            socket_path(&one, call)
        });
        let (other, _) = with(&host, &Scripted::default(), &vars, |call| {
            socket_path(&two, call)
        });
        assert_eq!(first, again);
        assert_ne!(first, other);
    }

    #[test]
    fn a_runtime_directory_too_long_for_both_paths_names_both_and_the_limit() {
        let host = MemoryHost::default();
        let scope = long_scope();
        let runtime = format!("/{}", "d".repeat(100));
        let (path, _) = with(
            &host,
            &Scripted::default(),
            &[("XDG_RUNTIME_DIR", runtime.as_str())],
            |call| socket_path(&scope, call),
        );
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
        let (guard, warned) = with(&host, &Scripted::default(), &[], |call| {
            lock_or_unlocked(&scope, call)
        });
        assert!(guard.expect("answer").is_some());
        assert_eq!(warned, "");
    }

    #[test]
    fn a_missing_root_runs_unlocked_with_one_warning() {
        let host = host_with_dirs(&[]);
        let scope = PcScope::of(Path::new("/ws"), "alpha");
        let (guard, warned) = with(&host, &Scripted::default(), &[], |call| {
            lock_or_unlocked(&scope, call)
        });
        assert!(guard.expect("answer").is_none());
        assert_eq!(warned.lines().count(), 1, "{warned}");
        assert!(warned.contains("alpha") && warned.contains("without the scope lock"));
        assert!(!host.exists(Path::new("/ws")));
    }

    const SOCKET: &str = "/ws/alpha/.winter/process-compose/pc.sock";

    /// A supervisor over the ports of `call`.
    fn supervisor<'a, 'd>(
        call: &'a mut Invocation<'_, 'd>,
        environment: CallEnvironment<'a>,
    ) -> Supervisor<'a, 'd> {
        Supervisor {
            programs: call.programs,
            environment,
            diagnostics: &mut *call.diagnostics,
            root: call.root,
        }
    }

    /// Runs `act` with a `Base` supervisor over `programs`; answers it and what was written.
    fn supervising<T>(
        programs: &Scripted,
        act: impl FnOnce(&mut Supervisor<'_, '_>) -> T,
    ) -> (T, String) {
        with(&MemoryHost::default(), programs, &[], |call| {
            act(&mut supervisor(call, CallEnvironment::Base))
        })
    }

    /// A host that holds the socket file of scope `alpha`.
    fn host_with_socket() -> MemoryHost {
        let host = host_with_dirs(&["/ws/alpha/.winter/process-compose"]);
        host.replace(Path::new(SOCKET), b"").expect("socket");
        host
    }

    /// Classifies the instance at `SOCKET` on `host`, with `programs` answering.
    fn inspected(host: &MemoryHost, programs: &Scripted) -> (Result<Instance, PcFailure>, String) {
        with(host, programs, &[], |call| {
            let host = call.host;
            inspect(
                Path::new(SOCKET),
                &mut supervisor(call, CallEnvironment::Base),
                host,
            )
        })
    }

    /// Launches scope `alpha` at `SOCKET` on `host`, with `programs` answering.
    fn launched(host: &MemoryHost, programs: &Scripted) -> Result<(), PcFailure> {
        let scope = PcScope::of(Path::new("/ws"), "alpha");
        with(host, programs, &[], |call| {
            let host = call.host;
            launch(
                &scope,
                Path::new(SOCKET),
                &mut supervisor(call, CallEnvironment::Base),
                host,
            )
        })
        .0
    }

    fn words(made: &Made) -> Vec<&str> {
        made.words()
    }

    #[test]
    fn each_call_has_its_command_line_in_the_workspace_root() {
        let programs = Scripted::answering((0..8).map(|_| ended(0, "", "")));
        let socket = Path::new(SOCKET);
        let config = Path::new("/ws/alpha/.winter/process-compose/config.json");
        let log = Path::new("/ws/alpha/.winter/process-compose/daemon.log");
        supervising(&programs, |sup| {
            sup.launch(socket, config, log).expect("launch");
            sup.list(socket).expect("list");
            sup.update(socket, config).expect("update");
            sup.down(socket).expect("down");
            sup.start(socket, "api").expect("start");
            sup.stop(socket, "api").expect("stop");
            sup.restart(socket, "api").expect("restart");
            sup.version().expect("version");
        });
        let made = programs.made();
        let expected: [&[&str]; 8] = [
            &[
                "up",
                "-D",
                "-t=false",
                "-U",
                "-u",
                SOCKET,
                "-f",
                "/ws/alpha/.winter/process-compose/config.json",
                "-L",
                "/ws/alpha/.winter/process-compose/daemon.log",
            ],
            &["-U", "-u", SOCKET, "process", "list", "-o", "json"],
            &[
                "-U",
                "-u",
                SOCKET,
                "project",
                "update",
                "-f",
                "/ws/alpha/.winter/process-compose/config.json",
            ],
            &["-U", "-u", SOCKET, "down"],
            &["-U", "-u", SOCKET, "process", "start", "api"],
            &["-U", "-u", SOCKET, "process", "stop", "api"],
            &["-U", "-u", SOCKET, "process", "restart", "api"],
            &["version"],
        ];
        assert_eq!(made.len(), expected.len());
        for (made, expected) in made.iter().zip(expected) {
            let words = words(made);
            assert_eq!(words[0], "process-compose");
            assert_eq!(&words[1..], expected);
            assert_eq!(made.program, Program::Argv);
            assert_eq!(made.cwd, Path::new("/ws"));
            assert_eq!(made.stdin, Stdin::Inherit);
            assert_eq!(made.group, Group::Inherit);
            assert_eq!(made.timeout, None);
            assert!(!made.interruptible);
        }
    }

    #[test]
    fn a_base_call_removes_the_managed_names_and_lays_nothing_over() {
        let programs = Scripted::answering([ended(0, "", "")]);
        with(
            &MemoryHost::default(),
            &programs,
            &[("WINTER_ENV", "stale")],
            |call| {
                supervisor(call, CallEnvironment::Base)
                    .version()
                    .expect("version")
            },
        );
        let made = &programs.made()[0];
        assert_eq!(made.env, []);
        assert_eq!(made.remove, MANAGED_NAMES.map(OsString::from));
        assert!(made.remove.contains(&OsString::from("WINTER_ENV")));
    }

    #[test]
    fn a_launch_call_carries_the_launch_environment() {
        let programs = Scripted::answering([ended(0, "", "")]);
        let environment = LaunchEnvironment {
            remove: vec!["WINTER_ENV", "WINTER_PORT_BASE"],
            env: vec![
                ("WINTER_ENV".to_owned(), "alpha".to_owned()),
                ("API_PORT".to_owned(), "4010".to_owned()),
            ],
        };
        with(&MemoryHost::default(), &programs, &[], |call| {
            supervisor(call, CallEnvironment::Launch(&environment))
                .down(Path::new(SOCKET))
                .expect("down")
        });
        let made = &programs.made()[0];
        assert_eq!(
            made.env,
            [
                (OsString::from("WINTER_ENV"), OsString::from("alpha")),
                (OsString::from("API_PORT"), OsString::from("4010")),
            ]
        );
        assert_eq!(
            made.remove,
            [
                OsString::from("WINTER_ENV"),
                OsString::from("WINTER_PORT_BASE")
            ]
        );
    }

    /// A call that must succeed, made at a socket.
    type MustCall = fn(&mut Supervisor<'_, '_>, &Path) -> Result<(), PcFailure>;

    const NOISY: &str = "x\n\n{\"level\":\"debug\"}\ny";

    #[test]
    fn kept_stderr_is_forwarded_without_blank_and_debug_lines_whatever_the_exit() {
        let socket = Path::new(SOCKET);
        let calls: [(&str, MustCall); 5] = [
            ("project update", |sup, socket| {
                sup.update(socket, Path::new("/ws/config.json"))
            }),
            ("down", |sup, socket| sup.down(socket)),
            ("start api", |sup, socket| sup.start(socket, "api")),
            ("stop api", |sup, socket| sup.stop(socket, "api")),
            ("restart api", |sup, socket| sup.restart(socket, "api")),
        ];
        for (name, call) in calls {
            let programs = Scripted::answering([ended(0, "", NOISY)]);
            let (answer, written) = supervising(&programs, |sup| call(sup, socket));
            assert_eq!(answer, Ok(()), "{name}");
            assert_eq!(written, "x\ny\n", "{name}");

            let programs = Scripted::answering([ended(2, "", NOISY)]);
            let (answer, written) = supervising(&programs, |sup| call(sup, socket));
            assert_eq!(
                answer,
                Err(PcFailure::Call {
                    call: name.to_owned(),
                    exit: Exit::Code(2),
                    stderr: NOISY.to_owned(),
                })
            );
            assert_eq!(written, "x\ny\n", "{name}");
        }
    }

    #[test]
    fn launch_list_and_version_forward_nothing_and_answer_what_ended() {
        let socket = Path::new(SOCKET);
        let programs = Scripted::answering((0..3).map(|_| ended(1, "out", NOISY)));
        let (answers, written) = supervising(&programs, |sup| {
            [
                sup.launch(socket, Path::new("/c"), Path::new("/l")),
                sup.list(socket),
                sup.version(),
            ]
        });
        assert_eq!(written, "");
        for answer in answers {
            assert_eq!(
                Ok(answer.expect("ended")),
                ended(1, "out", NOISY).map_err(drop)
            );
        }
    }

    #[test]
    fn a_program_that_cannot_be_started_is_a_start_failure_with_its_message() {
        let refused = || Err(io::Error::other("no such program"));
        let programs = Scripted::answering([refused(), refused()]);
        let (answers, written) = supervising(&programs, |sup| {
            (sup.down(Path::new(SOCKET)), sup.version().map(drop))
        });
        let failure = PcFailure::Start {
            cause: "no such program".to_owned(),
        };
        assert_eq!(answers, (Err(failure.clone()), Err(failure)));
        assert_eq!(written, "");
    }

    #[test]
    fn presence_looks_on_the_path_of_the_snapshot() {
        let host = MemoryHost::default();
        host.state
            .lock()
            .expect("state")
            .executable
            .insert("/ws/tools/process-compose".into());
        let found = |vars: &[(&str, &str)]| {
            with(&host, &Scripted::default(), vars, |call| {
                presence(call.snapshot, call.root, call.host)
            })
            .0
        };
        assert_eq!(found(&[("PATH", "/nowhere:tools")]), Ok(()));
        assert_eq!(
            found(&[("PATH", "/nowhere")]),
            Err(PcFailure::BinaryMissing { left: None })
        );
    }

    #[test]
    fn no_socket_file_is_absent_without_a_call() {
        let host = MemoryHost::default();
        let programs = Scripted::default();
        let (instance, written) = inspected(&host, &programs);
        assert_eq!(
            instance,
            Ok(Instance::Absent {
                socket: PathBuf::from(SOCKET)
            })
        );
        assert_eq!(programs.made(), []);
        assert_eq!(written, "");
        assert!(!host.exists(Path::new("/ws")));
    }

    #[test]
    fn a_failed_list_is_stale_and_forwards_nothing() {
        let host = host_with_socket();
        let programs = Scripted::answering([ended(1, "", "connection refused\n")]);
        let (instance, written) = inspected(&host, &programs);
        assert_eq!(
            instance,
            Ok(Instance::Stale {
                socket: PathBuf::from(SOCKET),
                cause: ControlFailure::Exit {
                    exit: Exit::Code(1),
                    stderr: "connection refused\n".to_owned(),
                },
            })
        );
        assert_eq!(written, "");
    }

    #[test]
    fn an_empty_stdout_is_live_with_no_process() {
        let host = host_with_socket();
        let (instance, _) = inspected(&host, &Scripted::answering([ended(0, "", "")]));
        assert_eq!(
            instance,
            Ok(Instance::Live {
                socket: PathBuf::from(SOCKET),
                processes: Vec::new(),
            })
        );
    }

    #[test]
    fn a_process_reads_its_fields_and_defaults_what_is_missing() {
        let host = host_with_socket();
        let stdout = r#"[
            {"name": "api", "status": "Running", "is_ready": "Ready", "has_ready_probe": true,
             "pid": 4321, "restarts": 2, "process_start_time": "2026-01-02T03:04:05Z"},
            {"name": "job", "pid": null, "process_start_time": "", "restarts": "many"}
        ]"#;
        let (instance, _) = inspected(&host, &Scripted::answering([ended(0, stdout, "")]));
        let Ok(Instance::Live { processes, .. }) = instance else {
            panic!("{instance:?}")
        };
        assert_eq!(
            processes,
            [
                ProcessInfo {
                    name: "api".to_owned(),
                    status: "Running".to_owned(),
                    is_ready: "Ready".to_owned(),
                    has_ready_probe: true,
                    pid: 4321,
                    restarts: 2,
                    start_time: Some("2026-01-02T03:04:05Z".to_owned()),
                },
                ProcessInfo {
                    name: "job".to_owned(),
                    status: String::new(),
                    is_ready: "-".to_owned(),
                    has_ready_probe: false,
                    pid: 0,
                    restarts: 0,
                    start_time: None,
                },
            ]
        );
    }

    #[test]
    fn a_stdout_that_is_no_process_list_is_malformed_and_never_stale() {
        for stdout in ["not json", r#"[{"x":1}]"#, r#"{"name":"api"}"#, "[7]", "\n"] {
            let host = host_with_socket();
            let (instance, _) = inspected(&host, &Scripted::answering([ended(0, stdout, "")]));
            match instance {
                Ok(Instance::Malformed { socket, cause }) => {
                    assert_eq!(socket, Path::new(SOCKET));
                    assert!(!cause.is_empty(), "{stdout}");
                }
                other => panic!("{stdout}: {other:?}"),
            }
        }
    }

    #[test]
    fn inspection_creates_and_writes_nothing() {
        let host = host_with_socket();
        let listing = |host: &MemoryHost| {
            let state = Path::new("/ws/alpha/.winter/process-compose");
            (
                host.list_dir(state).expect("entries"),
                host.file_id(Path::new(SOCKET)),
            )
        };
        let before = listing(&host);
        for answer in [ended(0, "[]", ""), ended(1, "", ""), ended(0, "no", "")] {
            inspected(&host, &Scripted::answering([answer]))
                .0
                .expect("classified");
        }
        assert_eq!(listing(&host), before);
    }

    #[test]
    fn launch_polls_until_the_list_answers() {
        let host = host_with_socket();
        let programs = Scripted::answering([
            ended(0, "", ""),
            ended(1, "", ""),
            ended(1, "", ""),
            ended(0, "[]", ""),
        ]);
        assert_eq!(launched(&host, &programs), Ok(()));
        let made = programs.made();
        assert_eq!(made.len(), 4);
        assert_eq!(words(&made[0])[1], "up");
        assert_eq!(
            words(&made[0])[7..],
            [
                "-f",
                "/ws/alpha/.winter/process-compose/config.json",
                "-L",
                "/ws/alpha/.winter/process-compose/daemon.log",
            ]
        );
        assert!(
            made[1..]
                .iter()
                .all(|made| words(made)[4..6] == ["process", "list"])
        );
        assert_eq!(host.monotonic(), Duration::from_millis(200));
    }

    #[test]
    fn launch_creates_the_directory_of_the_socket_and_calls_nothing_while_no_file_is_there() {
        let host = host_with_dirs(&["/ws/alpha"]);
        let programs = Scripted::answering([ended(0, "", "")]);
        assert_eq!(
            launched(&host, &programs),
            Err(PcFailure::Launch {
                headline: "process-compose daemon did not come up".to_owned(),
                daemon_log_tail: Vec::new(),
            })
        );
        assert!(host.is_dir(Path::new("/ws/alpha/.winter/process-compose")));
        assert_eq!(programs.made().len(), 1);
        assert_eq!(host.monotonic(), Duration::from_secs(15));
    }

    #[test]
    fn a_daemon_that_never_answers_fails_after_15_seconds_with_the_log_tail() {
        let host = host_with_socket();
        let log: String = (1..=25).map(|line| format!("line {line}\n")).collect();
        host.replace(
            Path::new("/ws/alpha/.winter/process-compose/daemon.log"),
            log.as_bytes(),
        )
        .expect("log");
        let programs = Scripted::answering(
            std::iter::once(ended(0, "", "")).chain((0..150).map(|_| ended(1, "", ""))),
        );
        let failure = launched(&host, &programs).expect_err("no answer");
        let tail: Vec<String> = (6..=25).map(|line| format!("line {line}")).collect();
        assert_eq!(
            failure,
            PcFailure::Launch {
                headline: "process-compose daemon did not come up".to_owned(),
                daemon_log_tail: tail,
            }
        );
        assert_eq!(programs.made().len(), 151);
        assert_eq!(host.monotonic(), Duration::from_secs(15));
    }

    #[test]
    fn a_failed_launch_call_fails_at_once_without_a_list_call() {
        let host = host_with_socket();
        host.replace(
            Path::new("/ws/alpha/.winter/process-compose/daemon.log"),
            b"boom\n",
        )
        .expect("log");
        let programs = Scripted::answering([ended(1, "", "bad flag\n")]);
        assert_eq!(
            launched(&host, &programs),
            Err(PcFailure::Launch {
                headline: "process-compose up failed".to_owned(),
                daemon_log_tail: vec!["boom".to_owned()],
            })
        );
        assert_eq!(programs.made().len(), 1);
        assert_eq!(host.monotonic(), Duration::ZERO);
    }

    #[test]
    fn a_socket_directory_that_cannot_be_made_names_it() {
        let host = host_with_dirs(&["/ws/alpha"]);
        let directory = PathBuf::from("/ws/alpha/.winter/process-compose");
        host.state.lock().expect("state").errors.insert(
            ("create_dir_all", directory.clone()),
            Box::new(|| io::ErrorKind::PermissionDenied.into()),
        );
        let programs = Scripted::default();
        match launched(&host, &programs).expect_err("io") {
            PcFailure::Io { path, .. } => assert_eq!(path, directory),
            other => panic!("{other:?}"),
        }
        assert_eq!(programs.made(), []);
    }

    const SOCK: &str = "/ws/alpha/.winter/process-compose/pc.sock";
    const STATE: &str = "/ws/alpha/.winter/process-compose/state.json";

    fn alpha() -> PcScope {
        PcScope::of(Path::new("/ws"), "alpha")
    }

    fn process(host: &MemoryHost, pid: u32, argv: &[&str], session: u32, state: char) {
        let mut inner = host.state.lock().expect("state");
        inner.pids.push(pid);
        inner.cmdlines.insert(
            pid,
            argv.iter().map(|word| word.as_bytes().to_vec()).collect(),
        );
        inner.stats.insert(
            pid,
            crate::services::host::ProcStat {
                state,
                ppid: 1,
                pgrp: session,
                session,
                start_ticks: 0,
            },
        );
    }

    fn record(host: &MemoryHost) -> String {
        let mut err = Vec::new();
        let mut diagnostics = Diagnostics {
            err: &mut err,
            log: Log::DEFAULT,
        };
        record_identity(&alpha(), Path::new(SOCK), host, &mut diagnostics).expect("recorded");
        String::from_utf8(err).expect("utf-8")
    }

    fn state_host() -> MemoryHost {
        host_with_dirs(&["/ws/alpha/.winter/process-compose"])
    }

    fn terms_and_kills(host: &MemoryHost) -> Vec<(u32, Signal)> {
        let mut signals = host.state.lock().expect("state").signals.clone();
        signals.retain(|(_, signal)| *signal != Signal::Probe);
        signals
    }

    #[test]
    fn the_identity_scan_picks_the_named_session_leader_holding_the_socket() {
        let host = state_host();
        process(&host, 10, &["other", "-u", SOCK], 10, 'S');
        process(
            &host,
            20,
            &["/usr/bin/process-compose", "-u", SOCK],
            20,
            'S',
        );
        process(&host, 30, &[], 30, 'S');
        let warned = record(&host);
        assert_eq!(warned, "");
        assert_eq!(
            read_state(&alpha(), &host),
            Some(InstanceState {
                sid: 20,
                socket: SOCK.into()
            })
        );
    }

    #[test]
    fn a_first_match_that_is_not_a_leader_records_nothing_and_warns_once() {
        let host = state_host();
        process(&host, 20, &["process-compose", "-u", SOCK], 5, 'S');
        process(&host, 30, &["process-compose", "-u", SOCK], 30, 'S');
        let warned = record(&host);
        assert_eq!(warned.matches("warning:").count(), 1, "{warned}");
        assert!(!host.exists(Path::new(STATE)));
    }

    #[test]
    fn no_match_records_nothing_and_warns_once() {
        let host = state_host();
        process(
            &host,
            20,
            &["process-compose", "-u", "/elsewhere.sock"],
            20,
            'S',
        );
        let warned = record(&host);
        assert_eq!(warned.matches("warning:").count(), 1, "{warned}");
        assert!(!host.exists(Path::new(STATE)));
    }

    #[test]
    fn off_linux_no_identity_is_scanned_or_written() {
        let host = state_host();
        host.state.lock().expect("state").os = "macos";
        process(&host, 20, &["process-compose", "-u", SOCK], 20, 'S');
        let warned = record(&host);
        assert!(
            warned.contains("crash recovery is not supported"),
            "{warned}"
        );
        assert!(!host.exists(Path::new(STATE)));
    }

    #[test]
    fn an_absent_unparsable_or_mistyped_state_reads_as_none() {
        let host = state_host();
        assert_eq!(read_state(&alpha(), &host), None);
        for body in [
            "not json",
            "{\"sid\": \"7\", \"socket\": \"/s\"}",
            "{\"sid\": 7}",
            "[]",
        ] {
            host.replace(Path::new(STATE), body.as_bytes())
                .expect("write");
            assert_eq!(read_state(&alpha(), &host), None, "{body}");
        }
    }

    #[test]
    fn liveness_follows_the_probe_and_the_zombie_state() {
        let host = MemoryHost::default();
        process(&host, 1, &["x"], 1, 'S');
        process(&host, 2, &["x"], 2, 'Z');
        process(&host, 3, &["x"], 3, 'S');
        process(&host, 4, &["x"], 4, 'S');
        {
            let mut state = host.state.lock().expect("state");
            state.signal_results.insert(
                (3, Signal::Probe),
                Box::new(|| Err(SignalError::NoSuchProcess)),
            );
            state.signal_results.insert(
                (4, Signal::Probe),
                Box::new(|| Err(SignalError::NotPermitted)),
            );
        }
        assert!(alive(&host, 1));
        assert!(!alive(&host, 2));
        assert!(!alive(&host, 3));
        assert!(alive(&host, 4));
    }

    #[test]
    fn reaping_ends_only_the_session_and_kills_what_outlasts_the_wait() {
        let host = MemoryHost::default();
        process(&host, 10, &["a"], 7, 'S');
        process(&host, 11, &["b"], 7, 'S');
        process(&host, 12, &["c"], 8, 'S');
        let shared = std::sync::Arc::new(host);
        // 10 goes after one poll; 11 never goes on its own.
        let hook_host = std::sync::Arc::clone(&shared);
        shared.set_on_sleep(move || {
            hook_host
                .state
                .lock()
                .expect("state")
                .signal_results
                .insert(
                    (10, Signal::Probe),
                    Box::new(|| Err(SignalError::NoSuchProcess)),
                );
        });
        assert_eq!(reap(&*shared, 7), 2);
        assert_eq!(
            terms_and_kills(&shared),
            vec![(10, Signal::Term), (11, Signal::Term), (11, Signal::Kill)]
        );
        assert!(shared.monotonic() >= Duration::from_secs(3));
    }

    fn stale(socket: &str) -> Instance {
        Instance::Stale {
            socket: socket.into(),
            cause: ControlFailure::Exit {
                exit: Exit::Code(1),
                stderr: String::new(),
            },
        }
    }

    fn files(host: &MemoryHost) {
        host.replace(Path::new(SOCK), b"").expect("socket");
        host.replace(Path::new(STATE), b"{\"sid\": 7, \"socket\": \"/s\"}")
            .expect("state");
    }

    fn run_recover(host: &MemoryHost, instance: &Instance) -> (Result<(), PcFailure>, String) {
        let mut err = Vec::new();
        let mut diagnostics = Diagnostics {
            err: &mut err,
            log: Log::DEFAULT,
        };
        let answer = recover(&alpha(), instance, host, &mut diagnostics);
        (answer, String::from_utf8(err).expect("utf-8"))
    }

    #[test]
    fn recovering_a_dead_daemon_reaps_its_session_and_removes_both_files() {
        let host = state_host();
        files(&host);
        process(&host, 9, &["orphan"], 7, 'S');
        host.state.lock().expect("state").signal_results.insert(
            (7, Signal::Probe),
            Box::new(|| Err(SignalError::NoSuchProcess)),
        );
        let (answer, warned) = run_recover(&host, &stale(SOCK));
        assert_eq!(answer, Ok(()));
        assert!(warned.contains("ended 1 "), "{warned}");
        assert!(!host.exists(Path::new(SOCK)) && !host.exists(Path::new(STATE)));
        assert!(terms_and_kills(&host).contains(&(9, Signal::Term)));
    }

    #[test]
    fn recovering_a_live_daemon_that_does_not_answer_fails_and_touches_nothing() {
        let host = state_host();
        files(&host);
        process(&host, 7, &["process-compose"], 7, 'S');
        let (answer, _) = run_recover(&host, &stale(SOCK));
        assert_eq!(
            answer,
            Err(PcFailure::AliveNotAnswering {
                scope: "alpha".to_owned(),
                sid: 7,
                socket: SOCK.into()
            })
        );
        assert!(host.exists(Path::new(SOCK)) && host.exists(Path::new(STATE)));
        assert_eq!(terms_and_kills(&host), vec![]);
    }

    #[test]
    fn recovering_with_unreadable_state_signals_nothing_and_removes_both_files() {
        let host = state_host();
        files(&host);
        host.replace(Path::new(STATE), b"garbage").expect("state");
        process(&host, 9, &["bystander"], 7, 'S');
        let (answer, _) = run_recover(&host, &stale(SOCK));
        assert_eq!(answer, Ok(()));
        assert!(!host.exists(Path::new(SOCK)) && !host.exists(Path::new(STATE)));
        assert_eq!(terms_and_kills(&host), vec![]);
    }

    #[test]
    fn off_linux_a_stale_instance_is_refused_and_an_absent_one_is_cleared() {
        let host = state_host();
        host.state.lock().expect("state").os = "macos";
        files(&host);
        let (answer, _) = run_recover(&host, &stale(SOCK));
        assert_eq!(
            answer,
            Err(PcFailure::RecoveryUnsupported {
                scope: "alpha".to_owned(),
                socket: SOCK.into()
            })
        );
        assert!(host.exists(Path::new(SOCK)));
        assert!(host.state.lock().expect("state").signals.is_empty());

        let (answer, _) = run_recover(
            &host,
            &Instance::Absent {
                socket: SOCK.into(),
            },
        );
        assert_eq!(answer, Ok(()));
        assert!(!host.exists(Path::new(SOCK)) && !host.exists(Path::new(STATE)));
    }
}
