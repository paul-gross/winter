//! The process-compose provider's actions and their failures: `up`, `down`, the read of a restart
//! operand, `restart`, and `PcFailure` with its conversion to a `ProviderFailure`.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::config::{RenderError, RenderInput, render};
use super::declarations::{self, PcDeclarationError, PcService};
use super::doctor::{INSTALL_URL, MIN_VERSION, at_least_min, read_version};
use super::instance::{
    self, CallEnvironment, ControlFailure, Instance, PcScope, Supervisor, alive, create_below_root,
    has_state, inspect, io_failure, launch, lock_or_unlocked, missing_root, presence, read_state,
    reap, record_identity, recover, remove_files, remove_state, socket_path, take_lock,
};
use crate::diagnostics::{self, Diagnostics};
use crate::files::ReadFiles;
use crate::pattern_match::{fnmatchcase, is_glob};
use crate::process::ProcessEnv;
use crate::programs::Exit;
use crate::scope_env::{LaunchEnvironment, WORKSPACE_SCOPE};
use crate::services::host::ProviderHost;
use crate::services::provider::{Invocation, ProviderFailure, Target};

/// Why a process-compose action ended; every failure exits 1.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum PcFailure {
    /// Inspection cannot present a stale daemon as stopped services.
    #[error(
        "scope {scope}: the daemon at {} is unreachable: {}; run `winter service up {scope}` or \
         `winter service down {scope}` to recover the scope",
        socket.display(), control_ending(cause)
    )]
    Unreachable {
        scope: String,
        socket: PathBuf,
        cause: ControlFailure,
    },
    /// The root of the scope is gone, and a removed root is never recreated.
    #[error("scope {scope}: its root {} does not exist", root.display())]
    MissingRoot { scope: String, root: PathBuf },
    /// Neither the primary nor the fallback control socket path fits the socket address limit.
    #[error(
        "scope {scope}: neither control socket path fits {limit} bytes: {} or {}; set a shorter \
         XDG_RUNTIME_DIR",
        primary.display(),
        fallback.display()
    )]
    EndpointTooLong {
        scope: String,
        primary: PathBuf,
        fallback: PathBuf,
        limit: usize,
    },
    /// `process-compose` is not on `PATH`; `left` is the scope and socket of an instance that could not be
    /// stopped for want of it.
    #[error("{}", binary_missing(left.as_ref()))]
    BinaryMissing { left: Option<(String, PathBuf)> },
    /// The daemon was not launched or did not answer; the tail is the end of its own log, when readable.
    #[error("{}", launch_failed(headline, daemon_log_tail))]
    Launch {
        headline: String,
        daemon_log_tail: Vec<String>,
    },
    /// A supervisor call that must succeed did not.
    #[error("process-compose {call} failed: {}", ending(*exit, stderr))]
    Call {
        call: String,
        exit: Exit,
        stderr: String,
    },
    /// The instance is stale on a system where its leftover processes cannot be found.
    #[error(
        "scope {scope}: the daemon at {} did not answer and crash recovery is not supported on this \
         system; stop the daemon's processes by hand, remove the socket file, then run `winter service \
         down {scope}` again",
        socket.display()
    )]
    RecoveryUnsupported { scope: String, socket: PathBuf },
    /// The daemon recorded for the instance is still running but did not answer.
    #[error(
        "scope {scope}: the daemon of session {sid} is running but did not answer at {}",
        socket.display()
    )]
    AliveNotAnswering {
        scope: String,
        sid: u32,
        socket: PathBuf,
    },
    /// The instance answered its list call with something that is not a process list.
    #[error(
        "scope {scope}: the daemon at {} answered with a process list that cannot be read: {cause}",
        socket.display()
    )]
    Malformed {
        scope: String,
        socket: PathBuf,
        cause: String,
    },
    /// The declaration file could not be loaded.
    #[error("{}", error.failure(root).message)]
    Declarations {
        root: PathBuf,
        error: PcDeclarationError,
    },
    /// The project file could not be rendered.
    #[error("{0}")]
    Render(RenderError),
    /// The installed process-compose is older than the oldest the provider drives.
    #[error(
        "process-compose {found} is older than {required}; install process-compose {required} or newer \
         from {INSTALL_URL}"
    )]
    VersionTooOld {
        found: String,
        required: &'static str,
    },
    /// `process-compose version` printed no version line.
    #[error("could not read the version that `process-compose version` printed: {stdout:?}")]
    VersionUnreadable { stdout: String },
    /// No declared service of the scope matches the pattern.
    #[error("scope {scope}: no declared service matches `{pattern}`")]
    NoMatch { scope: String, pattern: String },
    /// Declared services match the pattern, and the live instance lists none of them.
    #[error("scope {scope}: no running service matches `{pattern}`")]
    NoLiveMatch { scope: String, pattern: String },
    /// A restart operand names a scope that is empty or holds a wildcard.
    #[error("{action}: scope '{scope}' must be one concrete scope, not empty or a pattern")]
    ScopeNotConcrete { action: &'static str, scope: String },
    /// The scope has no running instance to restart.
    #[error("scope {scope}: no running instance to restart; run `winter service up {scope}` first")]
    NothingToRestart { scope: String },
    /// No service of the scope matches the restart patterns, or none of the matches is running.
    #[error("scope {scope}: no service to restart matches {}", globs.join(", "))]
    RestartNoMatch { scope: String, globs: Vec<String> },
    /// An awaited service ended before it was ready; `services` are sorted.
    #[error(
        "scope {scope}: {} ended before ready; see {}",
        services.join(", "),
        logs.display()
    )]
    FailedBeforeReady {
        scope: String,
        services: Vec<String>,
        logs: PathBuf,
    },
    /// The budget ended with awaited services not ready; `waiting` are sorted.
    #[error(
        "scope {scope}: not ready after {}s: {}; see {} and {}",
        budget.as_secs_f64(),
        waiting.join(", "),
        logs.display(),
        daemon_log.display()
    )]
    NotReady {
        scope: String,
        budget: Duration,
        waiting: Vec<String>,
        logs: PathBuf,
        daemon_log: PathBuf,
    },
    #[error("process-compose could not be started: {cause}")]
    Start { cause: String },
    #[error("{}: {cause}", path.display())]
    Io { path: PathBuf, cause: String },
}

fn control_ending(cause: &ControlFailure) -> String {
    match cause {
        ControlFailure::Exit { exit, stderr } => ending(*exit, stderr),
    }
}

fn binary_missing(left: Option<&(String, PathBuf)>) -> String {
    let required = MIN_VERSION;
    let mut message = format!(
        "process-compose is not on PATH; install process-compose {required} or newer from \
         {INSTALL_URL} and put it on PATH"
    );
    if let Some((scope, socket)) = left {
        let socket: &Path = socket;
        message.push_str(&format!(
            "; the instance of scope {scope} at {} was left running",
            socket.display()
        ));
    }
    message
}

/// How a call ended, with what it wrote on stderr when it wrote anything.
fn ending(exit: Exit, stderr: &str) -> String {
    let ended = match exit {
        Exit::Code(code) => format!("exit {code}"),
        Exit::Signal(signal) => format!("ended by signal {signal}"),
    };
    match stderr.trim() {
        "" => ended,
        written => format!("{ended}: {written}"),
    }
}

fn launch_failed(headline: &str, tail: &[String]) -> String {
    if tail.is_empty() {
        headline.to_owned()
    } else {
        format!("{headline}; daemon log:\n{}", tail.join("\n"))
    }
}

/// Reads a restart operand as its scope and service glob: a bare `<scope>` and `<scope>/` read as
/// `<scope>/*`. A scope that is empty or holds a wildcard is refused as `action`.
pub(crate) fn parse_pattern(
    pattern: &str,
    action: &'static str,
) -> Result<(String, String), PcFailure> {
    let (scope, glob) = match pattern.split_once('/') {
        Some((scope, glob)) if !glob.is_empty() => (scope, glob),
        Some((scope, _)) => (scope, "*"),
        None => (pattern, "*"),
    };
    let scope = scope.to_owned();
    if scope.is_empty() || is_glob(&scope) {
        return Err(PcFailure::ScopeNotConcrete { action, scope });
    }
    Ok((scope, glob.to_owned()))
}

/// Reads every operand with [`parse_pattern`] and groups the service globs by scope, the scopes in the order
/// first given. The first operand refused is the failure.
pub(crate) fn group_scopes(
    patterns: &[String],
    action: &'static str,
) -> Result<Vec<(String, Vec<String>)>, PcFailure> {
    let mut scopes: Vec<(String, Vec<String>)> = Vec::new();
    for pattern in patterns {
        let (scope, glob) = parse_pattern(pattern, action)?;
        match scopes.iter_mut().find(|(held, _)| *held == scope) {
            Some((_, globs)) => globs.push(glob),
            None => scopes.push((scope, vec![glob])),
        }
    }
    Ok(scopes)
}

/// Restarts the declared services the patterns select, scope by scope, in the order the scopes were first
/// given. Every operand is checked before any lock is taken or any process restarted.
pub(crate) fn restart(call: &mut Invocation<'_, '_>, patterns: &[String]) -> Result<(), PcFailure> {
    let scopes = group_scopes(patterns, "restart")?;
    instance::presence(call.snapshot, call.root, call.host)?;
    let declarations =
        declarations::load(call.files, call.root, call.diagnostics).map_err(|error| {
            PcFailure::Declarations {
                root: call.root.to_path_buf(),
                error,
            }
        })?;
    let mut resolved: Vec<Vec<String>> = Vec::new();
    for (scope, globs) in &scopes {
        let declared = if scope == WORKSPACE_SCOPE {
            &declarations.workspace_services
        } else {
            &declarations.services
        };
        let names: Vec<String> = declared
            .iter()
            .filter(|service| globs.iter().any(|glob| fnmatchcase(&service.name, glob)))
            .map(|service| service.name.clone())
            .collect();
        if names.is_empty() {
            return Err(PcFailure::RestartNoMatch {
                scope: scope.clone(),
                globs: globs.clone(),
            });
        }
        resolved.push(names);
    }
    for ((name, globs), names) in scopes.iter().zip(&resolved) {
        restart_scope(call, name, globs, names)?;
    }
    Ok(())
}

/// Restarts, in the list order of the live instance of `name`, the `names` it lists.
fn restart_scope(
    call: &mut Invocation<'_, '_>,
    name: &str,
    globs: &[String],
    names: &[String],
) -> Result<(), PcFailure> {
    let scope = PcScope::of(call.root, name);
    let socket = instance::socket_path(&scope, call)?;
    let nothing = || PcFailure::NothingToRestart {
        scope: name.to_owned(),
    };
    if !call.host.is_dir(&scope.root) && !call.host.exists(&socket) {
        return Err(nothing());
    }
    let _lock = instance::lock_or_unlocked(&scope, call)?;
    let host = call.host;
    let mut supervisor = Supervisor {
        programs: call.programs,
        environment: CallEnvironment::Base,
        diagnostics: &mut *call.diagnostics,
        root: call.root,
    };
    match instance::inspect(&socket, &mut supervisor, host)? {
        Instance::Live { socket, processes } => {
            let listed: Vec<&str> = processes
                .iter()
                .map(|process| process.name.as_str())
                .filter(|listed| names.iter().any(|name| name == listed))
                .collect();
            if listed.is_empty() {
                return Err(PcFailure::RestartNoMatch {
                    scope: name.to_owned(),
                    globs: globs.to_vec(),
                });
            }
            listed
                .into_iter()
                .try_for_each(|listed| supervisor.restart(&socket, listed))
        }
        Instance::Malformed { socket, cause } => Err(PcFailure::Malformed {
            scope: name.to_owned(),
            socket,
            cause,
        }),
        Instance::Absent { .. } | Instance::Stale { .. } => Err(nothing()),
    }
}

impl From<PcFailure> for ProviderFailure {
    fn from(failure: PcFailure) -> Self {
        Self {
            exit: 1,
            message: failure.to_string(),
        }
    }
}

/// Starts the services `target` selects, with the dependencies they need: under a daemon of their scope
/// launched for them when none is live, else by updating the live one and starting those of them that have
/// stopped. Takes the scope lock. A failure ends the action at once and nothing done before it is undone.
pub(crate) fn up(
    call: &mut Invocation<'_, '_>,
    target: &Target,
    env: &LaunchEnvironment,
    budget: Duration,
) -> Result<(), PcFailure> {
    let scope = PcScope::of(call.root, &target.scope);
    if !call.host.is_dir(&scope.root) {
        return Err(missing_root(&scope));
    }
    let services = scope_services(call.files, call.root, call.diagnostics, &scope)?;
    if services.is_empty() {
        diagnostics::notice(
            call.diagnostics.err,
            &format!(
                "warning: scope {}: the scope declares no services",
                scope.name
            ),
        );
        return Ok(());
    }
    let environment = launch_environment(call.snapshot, env);
    presence(call.snapshot, call.root, call.host)?;
    version_gate(call)?;
    let pattern = target.service.as_deref().unwrap_or("*");
    let selected = selection(&services, &scope, pattern)?;
    let socket = socket_path(&scope, call)?;
    let _guard = take_lock(&scope, call.host)?;
    let host = call.host;
    let mut supervisor = Supervisor {
        programs: call.programs,
        environment: CallEnvironment::Launch(env),
        diagnostics: &mut *call.diagnostics,
        root: call.root,
    };
    let live = match inspect(&socket, &mut supervisor, host)? {
        Instance::Absent { .. } => None,
        stale @ Instance::Stale { .. } => {
            recover(&scope, &stale, host, supervisor.diagnostics)?;
            None
        }
        Instance::Live { processes, .. } => Some(processes),
        Instance::Malformed { cause, .. } => {
            return Err(PcFailure::Malformed {
                scope: scope.name,
                socket,
                cause,
            });
        }
    };
    create_below_root(&scope, &scope.log_dir(), host)?;
    let project = Project {
        scope: &scope,
        services: &services,
        environment: &environment,
        budget,
        host,
    };
    if let Some(processes) = live {
        let running: BTreeSet<String> = processes
            .iter()
            .filter(|process| !process.is_stopped())
            .map(|process| process.name.clone())
            .collect();
        let to_enable: BTreeSet<String> = selected.difference(&running).cloned().collect();
        project.enable(&mut supervisor, &socket, running, &to_enable)?;
        let processes = match inspect(&socket, &mut supervisor, host)? {
            Instance::Live { processes, .. } => processes,
            Instance::Absent { .. } | Instance::Stale { .. } | Instance::Malformed { .. } => {
                Vec::new()
            }
        };
        for wave in waves(&services, &selected) {
            for name in &wave {
                if processes
                    .iter()
                    .any(|process| process.name == *name && process.is_stopped())
                {
                    supervisor.start(&socket, name)?;
                }
            }
        }
    } else {
        project.write(&BTreeSet::new())?;
        remove_state(&scope, host)?;
        launch(&scope, &socket, &mut supervisor, host)?;
        record_identity(&scope, &socket, host, supervisor.diagnostics)?;
        project.enable(&mut supervisor, &socket, BTreeSet::new(), &selected)?;
    }
    let awaited: BTreeSet<&str> = services
        .iter()
        .filter(|service| service.health.is_some() && selected.contains(&service.name))
        .map(|service| service.name.as_str())
        .collect();
    await_ready(&scope, &socket, &awaited, budget, &mut supervisor, host)?;
    Ok(())
}

/// How often the startup wait lists the instance.
const READY_POLL: Duration = Duration::from_millis(500);

/// Polls the instance at `socket` until every `awaited` process is ready, one has ended before it was, or
/// `budget` has passed. A failed or malformed list counts as no process seen; none awaited is `Ok` at once.
fn await_ready(
    scope: &PcScope,
    socket: &Path,
    awaited: &BTreeSet<&str>,
    budget: Duration,
    supervisor: &mut Supervisor<'_, '_>,
    host: &dyn ProviderHost,
) -> Result<(), PcFailure> {
    if awaited.is_empty() {
        return Ok(());
    }
    let deadline = host.monotonic() + budget;
    loop {
        let processes = match inspect(socket, supervisor, host) {
            Ok(Instance::Live { processes, .. }) => processes,
            _ => Vec::new(),
        };
        let awaited_processes = || {
            processes
                .iter()
                .filter(|process| awaited.contains(process.name.as_str()))
        };
        let ended: BTreeSet<String> = awaited_processes()
            .filter(|process| matches!(process.status.as_str(), "Completed" | "Error" | "Skipped"))
            .map(|process| process.name.clone())
            .collect();
        if !ended.is_empty() {
            return Err(PcFailure::FailedBeforeReady {
                scope: scope.name.clone(),
                services: ended.into_iter().collect(),
                logs: scope.log_dir(),
            });
        }
        let ready: BTreeSet<&str> = awaited_processes()
            .filter(|process| process.is_ready == "Ready")
            .map(|process| process.name.as_str())
            .collect();
        if awaited.iter().all(|name| ready.contains(name)) {
            return Ok(());
        }
        if host.monotonic() >= deadline {
            return Err(PcFailure::NotReady {
                scope: scope.name.clone(),
                budget,
                waiting: awaited
                    .iter()
                    .filter(|name| !ready.contains(*name))
                    .map(|name| (*name).to_owned())
                    .collect(),
                logs: scope.log_dir(),
                daemon_log: scope.daemon_log(),
            });
        }
        host.sleep(READY_POLL);
    }
}

/// The declared services of `scope`, in declaration order: the workspace's for the workspace scope, else a
/// feature environment's.
fn scope_services(
    files: &dyn ReadFiles,
    root: &Path,
    diagnostics: &mut Diagnostics<'_>,
    scope: &PcScope,
) -> Result<Vec<PcService>, PcFailure> {
    let loaded =
        declarations::load(files, root, diagnostics).map_err(|error| PcFailure::Declarations {
            root: root.to_path_buf(),
            error,
        })?;
    Ok(if scope.is_workspace() {
        loaded.workspace_services
    } else {
        loaded.services
    })
}

/// The declared names `pattern` matches, case-sensitively, in declaration order; none is `NoMatch`.
fn matching<'s>(
    services: &'s [PcService],
    scope: &PcScope,
    pattern: &str,
) -> Result<Vec<&'s str>, PcFailure> {
    let matched: Vec<&str> = services
        .iter()
        .map(|service| service.name.as_str())
        .filter(|name| fnmatchcase(name, pattern))
        .collect();
    if matched.is_empty() {
        Err(PcFailure::NoMatch {
            scope: scope.name.clone(),
            pattern: pattern.to_owned(),
        })
    } else {
        Ok(matched)
    }
}

/// The environment the daemon receives: the snapshot with the launch environment's names removed, then its
/// variables laid over.
fn launch_environment(snapshot: &ProcessEnv, env: &LaunchEnvironment) -> Vec<(OsString, OsString)> {
    let mut environment: Vec<(OsString, OsString)> = snapshot
        .pairs()
        .filter(|(name, _)| !env.remove.iter().any(|removed| name == removed))
        .map(|(name, value)| (name.to_owned(), value.to_owned()))
        .collect();
    for (name, value) in &env.env {
        environment.retain(|(present, _)| present != name.as_str());
        environment.push((name.into(), value.into()));
    }
    environment
}

/// Refuses a process-compose whose version cannot be read or is older than the oldest the provider drives.
fn version_gate(call: &mut Invocation<'_, '_>) -> Result<(), PcFailure> {
    let finished = Supervisor {
        programs: call.programs,
        environment: CallEnvironment::Base,
        diagnostics: &mut *call.diagnostics,
        root: call.root,
    }
    .version()?;
    let Some(found) = read_version(&finished.stdout) else {
        return Err(PcFailure::VersionUnreadable {
            stdout: String::from_utf8_lossy(&finished.stdout).into_owned(),
        });
    };
    if at_least_min(&found) {
        Ok(())
    } else {
        Err(PcFailure::VersionTooOld {
            found,
            required: MIN_VERSION,
        })
    }
}

/// The declared names `pattern` matches, with every service they transitively depend on.
fn selection(
    services: &[PcService],
    scope: &PcScope,
    pattern: &str,
) -> Result<BTreeSet<String>, PcFailure> {
    let mut selected = BTreeSet::new();
    let mut pending = matching(services, scope, pattern)?;
    while let Some(name) = pending.pop() {
        if !selected.insert(name.to_owned()) {
            continue;
        }
        if let Some(service) = services.iter().find(|service| service.name == name) {
            pending.extend(service.depends_on.iter().map(String::as_str));
        }
    }
    Ok(selected)
}

/// `names` grouped by dependency depth counted among `names` alone, shallowest first: each wave depends only
/// on earlier ones. No names give one empty wave.
fn waves(services: &[PcService], names: &BTreeSet<String>) -> Vec<BTreeSet<String>> {
    fn depth<'a>(
        name: &'a str,
        services: &'a [PcService],
        names: &BTreeSet<String>,
        known: &mut BTreeMap<&'a str, usize>,
    ) -> usize {
        if let Some(&depth) = known.get(name) {
            return depth;
        }
        let dependencies = services
            .iter()
            .find(|service| service.name == name)
            .map_or(&[][..], |service| service.depends_on.as_slice());
        let depth = dependencies
            .iter()
            .filter(|dependency| names.contains(*dependency))
            .map(|dependency| depth(dependency, services, names, known) + 1)
            .max()
            .unwrap_or(0);
        known.insert(name, depth);
        depth
    }

    let mut known = BTreeMap::new();
    let mut grouped: Vec<BTreeSet<String>> = vec![BTreeSet::new()];
    for name in names {
        let depth = depth(name, services, names, &mut known);
        if grouped.len() <= depth {
            grouped.resize(depth + 1, BTreeSet::new());
        }
        grouped[depth].insert(name.clone());
    }
    grouped
}

/// What every render of one `up` shares; only the enabled names differ between them.
struct Project<'a> {
    scope: &'a PcScope,
    services: &'a [PcService],
    environment: &'a [(OsString, OsString)],
    budget: Duration,
    host: &'a dyn ProviderHost,
}

impl Project<'_> {
    /// Renders the project file with `enabled` started and replaces `config.json` with it.
    fn write(&self, enabled: &BTreeSet<String>) -> Result<(), PcFailure> {
        let file = render(&RenderInput {
            scope: self.scope,
            services: self.services,
            enabled,
            environment: self.environment,
            budget: self.budget,
        })
        .map_err(PcFailure::Render)?;
        let path = self.scope.config_path();
        self.host
            .replace(&path, file.to_string().as_bytes())
            .map_err(|error| io_failure(&path, &error))
    }

    /// Enables `to_enable` beside `enabled` one dependency level at a time, applying the project file after
    /// each level; nothing to enable still applies it once.
    fn enable(
        &self,
        supervisor: &mut Supervisor<'_, '_>,
        socket: &Path,
        mut enabled: BTreeSet<String>,
        to_enable: &BTreeSet<String>,
    ) -> Result<(), PcFailure> {
        for wave in waves(self.services, to_enable) {
            enabled.extend(wave);
            self.write(&enabled)?;
            supervisor.update(socket, &self.scope.config_path())?;
        }
        Ok(())
    }
}

/// Stops the services of `target`: the whole instance of its scope, or those a pattern selects. Takes the
/// scope lock, or warns that it runs without it.
pub fn down(
    call: &mut Invocation<'_, '_>,
    target: &Target,
    env: &LaunchEnvironment,
) -> Result<(), PcFailure> {
    let scope = PcScope::of(call.root, &target.scope);
    let socket = socket_path(&scope, call)?;
    if !call.host.is_dir(&scope.root) && !call.host.exists(&socket) {
        warn_nothing_running(call, &scope);
        return Ok(());
    }
    let _guard = lock_or_unlocked(&scope, call)?;
    let socket_exists = call.host.exists(&socket);
    if !socket_exists && !has_state(&scope, call.host) {
        warn_nothing_running(call, &scope);
        return Ok(());
    }
    let linux = call.host.os() == "linux";
    if socket_exists && presence(call.snapshot, call.root, call.host).is_err() {
        return down_without_binary(call, &scope, &socket, linux);
    }
    let mut supervisor = Supervisor {
        programs: call.programs,
        environment: CallEnvironment::Launch(env),
        diagnostics: &mut *call.diagnostics,
        root: call.root,
    };
    let instance = inspect(&socket, &mut supervisor, call.host)?;
    let processes = match &instance {
        Instance::Live { processes, .. } => processes,
        Instance::Absent { .. } | Instance::Stale { .. } => {
            return recover(&scope, &instance, call.host, call.diagnostics);
        }
        Instance::Malformed { cause, .. } => {
            return Err(PcFailure::Malformed {
                scope: scope.name,
                socket,
                cause: cause.clone(),
            });
        }
    };
    match target.service.as_deref().filter(|&pattern| pattern != "*") {
        None => {
            supervisor.down(&socket)?;
            if linux
                && let Some(state) = read_state(&scope, call.host)
                && !alive(call.host, state.sid)
            {
                reap(call.host, state.sid);
            }
            remove_files(&scope, &socket, call.host)
        }
        Some(pattern) => {
            let declared = scope_services(call.files, call.root, supervisor.diagnostics, &scope)?;
            let matched = matching(&declared, &scope, pattern)?;
            let live: Vec<&str> = processes
                .iter()
                .map(|process| process.name.as_str())
                .filter(|name| matched.contains(name))
                .collect();
            if live.is_empty() {
                return Err(PcFailure::NoLiveMatch {
                    scope: scope.name,
                    pattern: pattern.to_owned(),
                });
            }
            for name in live {
                supervisor.stop(&socket, name)?;
            }
            Ok(())
        }
    }
}

fn warn_nothing_running(call: &mut Invocation<'_, '_>, scope: &PcScope) {
    diagnostics::notice(
        call.diagnostics.err,
        &format!("warning: scope {}: nothing is running", scope.name),
    );
}

/// The `down` of a socket file with no supervisor binary to ask: a daemon recorded as dead is reaped and its
/// files removed; anything else is left alone and named.
fn down_without_binary(
    call: &mut Invocation<'_, '_>,
    scope: &PcScope,
    socket: &Path,
    linux: bool,
) -> Result<(), PcFailure> {
    if !linux {
        return Err(PcFailure::RecoveryUnsupported {
            scope: scope.name.clone(),
            socket: socket.to_path_buf(),
        });
    }
    match read_state(scope, call.host) {
        Some(state) if !alive(call.host, state.sid) => recover(
            scope,
            &Instance::Absent {
                socket: socket.to_path_buf(),
            },
            call.host,
            call.diagnostics,
        ),
        _ => Err(PcFailure::BinaryMissing {
            left: Some((scope.name.clone(), socket.to_path_buf())),
        }),
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::{PcFailure, parse_pattern};
    use crate::programs::Exit;
    use crate::services::provider::ProviderFailure;

    #[test]
    fn a_failure_converts_to_exit_1_with_its_display() {
        let failure = PcFailure::Io {
            path: PathBuf::from("/ws/.winter/lock"),
            cause: "denied".to_owned(),
        };
        let converted = ProviderFailure::from(failure.clone());
        assert_eq!(converted.exit, 1);
        assert_eq!(converted.message, failure.to_string());
        assert_eq!(converted.message, "/ws/.winter/lock: denied");
    }

    #[test]
    fn too_long_names_both_paths_the_limit_and_the_remedy() {
        let message = PcFailure::EndpointTooLong {
            scope: "alpha".to_owned(),
            primary: PathBuf::from("/a/pc.sock"),
            fallback: PathBuf::from("/b/x.sock"),
            limit: 107,
        }
        .to_string();
        for part in ["/a/pc.sock", "/b/x.sock", "107", "XDG_RUNTIME_DIR", "alpha"] {
            assert!(message.contains(part), "{message}");
        }
    }

    #[test]
    fn a_missing_binary_names_the_install_page_the_version_and_what_was_left() {
        let message = PcFailure::BinaryMissing { left: None }.to_string();
        for part in [
            "not on PATH",
            "1.122.0",
            "https://f1bonacc1.github.io/process-compose/installation/",
        ] {
            assert!(message.contains(part), "{message}");
        }
        assert!(!message.contains("left running"), "{message}");

        let message = PcFailure::BinaryMissing {
            left: Some(("alpha".to_owned(), PathBuf::from("/ws/alpha/pc.sock"))),
        }
        .to_string();
        for part in ["1.122.0", "alpha", "/ws/alpha/pc.sock", "left running"] {
            assert!(message.contains(part), "{message}");
        }
    }

    #[test]
    fn a_launch_failure_shows_the_daemon_log_tail_when_there_is_one() {
        let bare = PcFailure::Launch {
            headline: "process-compose up failed".to_owned(),
            daemon_log_tail: Vec::new(),
        };
        assert_eq!(bare.to_string(), "process-compose up failed");
        let tailed = PcFailure::Launch {
            headline: "process-compose daemon did not come up".to_owned(),
            daemon_log_tail: vec!["one".to_owned(), "two".to_owned()],
        };
        assert_eq!(
            tailed.to_string(),
            "process-compose daemon did not come up; daemon log:\none\ntwo"
        );
    }

    #[test]
    fn a_failed_call_names_the_call_its_ending_and_its_stderr() {
        let coded = PcFailure::Call {
            call: "project update".to_owned(),
            exit: Exit::Code(3),
            stderr: "bad project\n".to_owned(),
        };
        assert_eq!(
            coded.to_string(),
            "process-compose project update failed: exit 3: bad project"
        );
        let signalled = PcFailure::Call {
            call: "stop api".to_owned(),
            exit: Exit::Signal(9),
            stderr: String::new(),
        };
        assert_eq!(
            signalled.to_string(),
            "process-compose stop api failed: ended by signal 9"
        );
    }

    #[test]
    fn a_start_failure_carries_the_operating_system_message() {
        let message = PcFailure::Start {
            cause: "No such file or directory".to_owned(),
        }
        .to_string();
        assert_eq!(
            message,
            "process-compose could not be started: No such file or directory"
        );
    }

    #[test]
    fn an_unsupported_recovery_names_the_scope_the_socket_and_what_to_do() {
        let message = PcFailure::RecoveryUnsupported {
            scope: "alpha".to_owned(),
            socket: PathBuf::from("/ws/alpha/pc.sock"),
        }
        .to_string();
        for part in [
            "alpha",
            "/ws/alpha/pc.sock",
            "stop the daemon's processes by hand",
            "remove the socket file",
            "winter service down alpha",
        ] {
            assert!(message.contains(part), "{message}");
        }
    }

    #[test]
    fn a_live_daemon_that_does_not_answer_names_the_scope_the_sid_and_the_socket() {
        let message = PcFailure::AliveNotAnswering {
            scope: "alpha".to_owned(),
            sid: 4242,
            socket: PathBuf::from("/ws/alpha/pc.sock"),
        }
        .to_string();
        for part in ["alpha", "4242", "/ws/alpha/pc.sock"] {
            assert!(message.contains(part), "{message}");
        }
    }

    #[test]
    fn the_restart_refusals_name_their_parts_and_exit_1() {
        let cases = [
            (
                PcFailure::ScopeNotConcrete {
                    action: "restart",
                    scope: "*".to_owned(),
                },
                vec!["restart", "'*'"],
            ),
            (
                PcFailure::NothingToRestart {
                    scope: "alpha".to_owned(),
                },
                vec!["alpha", "winter service up alpha"],
            ),
            (
                PcFailure::RestartNoMatch {
                    scope: "alpha".to_owned(),
                    globs: vec!["a*".to_owned(), "b".to_owned()],
                },
                vec!["alpha", "a*, b"],
            ),
            (
                PcFailure::Malformed {
                    scope: "alpha".to_owned(),
                    socket: PathBuf::from("/ws/alpha/pc.sock"),
                    cause: "not a list".to_owned(),
                },
                vec!["alpha", "/ws/alpha/pc.sock", "not a list"],
            ),
        ];
        for (failure, parts) in cases {
            let converted = ProviderFailure::from(failure);
            assert_eq!(converted.exit, 1);
            for part in parts {
                assert!(converted.message.contains(part), "{}", converted.message);
            }
        }
    }

    #[test]
    fn a_pattern_reads_its_scope_and_glob() {
        let parsed = |pattern| parse_pattern(pattern, "restart");
        assert_eq!(parsed("alpha"), Ok(("alpha".to_owned(), "*".to_owned())));
        assert_eq!(parsed("alpha/"), Ok(("alpha".to_owned(), "*".to_owned())));
        assert_eq!(
            parsed("alpha/a/b"),
            Ok(("alpha".to_owned(), "a/b".to_owned()))
        );
        for refused in ["", "*", "/api", "*/api", "a?/x", "a[b]"] {
            assert!(
                matches!(parsed(refused), Err(PcFailure::ScopeNotConcrete { .. })),
                "{refused}"
            );
        }
    }

    mod down {
        use std::path::Path;

        use super::super::PcFailure;
        use crate::files::MemoryFiles;
        use crate::scope_env::LaunchEnvironment;
        use crate::services::host::{MemoryHost, ProcStat, ProviderHost, Signal, SignalError};
        use crate::services::process_compose::ProcessCompose;
        use crate::services::provider::{ProviderFailure, ServiceProvider, Target};
        use crate::services::testing::{Scripted, ended, invoking};

        const STATE_DIR: &str = "/ws/alpha/.winter/process-compose";
        const SOCK: &str = "/ws/alpha/.winter/process-compose/pc.sock";
        const STATE: &str = "/ws/alpha/.winter/process-compose/state.json";
        const DECLARATIONS: &str = "/ws/.winter/config/service-process-compose/config.toml";

        fn services(names: &[&str]) -> String {
            names
                .iter()
                .map(|name| format!("[[service]]\nname = \"{name}\"\ncmd = \"run\"\n"))
                .collect()
        }

        fn list(names: &[&str]) -> String {
            let items: Vec<String> = names
                .iter()
                .map(|name| format!("{{\"name\":\"{name}\",\"status\":\"Running\"}}"))
                .collect();
            format!("[{}]", items.join(","))
        }

        /// A host with the state directory of `alpha`, the supervisor on `PATH`, and a daemon recorded as
        /// session 7 that is gone.
        fn host(socket: bool, state: bool) -> MemoryHost {
            let host = MemoryHost::default();
            host.create_dir_all(Path::new(STATE_DIR), 0o700)
                .expect("dir");
            host.state
                .lock()
                .expect("state")
                .executable
                .insert("/bin/process-compose".into());
            if socket {
                host.replace(Path::new(SOCK), b"").expect("socket");
            }
            if state {
                host.replace(Path::new(STATE), b"{\"sid\": 7, \"socket\": \"/s\"}")
                    .expect("state");
            }
            host.state.lock().expect("state").signal_results.insert(
                (7, Signal::Probe),
                Box::new(|| Err(SignalError::NoSuchProcess)),
            );
            host
        }

        fn leader(host: &MemoryHost, pid: u32) {
            let mut inner = host.state.lock().expect("state");
            inner.pids.push(pid);
            inner
                .cmdlines
                .insert(pid, vec![b"process-compose".to_vec()]);
            inner.stats.insert(
                pid,
                ProcStat {
                    state: 'S',
                    ppid: 1,
                    pgrp: pid,
                    session: pid,
                    start_ticks: 0,
                },
            );
            inner.signal_results.remove(&(pid, Signal::Probe));
        }

        fn run(
            host: &MemoryHost,
            files: &MemoryFiles,
            programs: &Scripted,
            vars: &[(&str, &str)],
            target: &Target,
        ) -> (Result<(), ProviderFailure>, String) {
            let environment = LaunchEnvironment {
                remove: Vec::new(),
                env: vec![("MARK".to_owned(), "1".to_owned())],
            };
            invoking(files, host, programs, vars, |call| {
                ProcessCompose.down(call, target, &environment)
            })
        }

        fn target(scope: &str, service: Option<&str>) -> Target {
            Target {
                scope: scope.to_owned(),
                service: service.map(str::to_owned),
            }
        }

        fn declared(names: &[&str]) -> MemoryFiles {
            MemoryFiles::default().with(DECLARATIONS, services(names).as_bytes())
        }

        fn args(programs: &Scripted) -> Vec<String> {
            programs
                .made()
                .iter()
                .map(|made| {
                    made.args
                        .iter()
                        .skip(4)
                        .map(|word| word.to_string_lossy().into_owned())
                        .collect::<Vec<_>>()
                        .join(" ")
                })
                .collect()
        }

        fn gone(host: &MemoryHost) -> bool {
            !host.exists(Path::new(SOCK)) && !host.exists(Path::new(STATE))
        }

        #[test]
        fn a_whole_scope_down_of_a_live_instance_stops_it_with_the_launch_environment_and_clears_its_files()
         {
            let host = host(true, true);
            let broken = MemoryFiles::default().with(DECLARATIONS, b"not [toml");
            let programs = Scripted::answering([ended(0, &list(&["api"]), ""), ended(0, "", "")]);
            let (answer, _) = run(
                &host,
                &broken,
                &programs,
                &[("PATH", "/bin")],
                &target("alpha", None),
            );
            assert_eq!(answer, Ok(()));
            assert_eq!(args(&programs), ["process list -o json", "down"]);
            for made in programs.made() {
                assert_eq!(made.env, [("MARK".into(), "1".into())]);
            }
            assert!(gone(&host));
        }

        #[test]
        fn a_failing_supervisor_down_keeps_the_files() {
            let host = host(true, true);
            let programs =
                Scripted::answering([ended(0, &list(&["api"]), ""), ended(2, "", "boom")]);
            let (answer, _) = run(
                &host,
                &MemoryFiles::default(),
                &programs,
                &[("PATH", "/bin")],
                &target("alpha", Some("*")),
            );
            let failure = answer.expect_err("fails");
            assert!(
                failure.message.contains("down failed"),
                "{}",
                failure.message
            );
            assert!(host.exists(Path::new(SOCK)) && host.exists(Path::new(STATE)));
        }

        fn pattern_run(
            pattern: &str,
            listed: &[&str],
            declared_names: &[&str],
            extra: Vec<std::io::Result<crate::programs::Finished>>,
        ) -> (Result<(), ProviderFailure>, Vec<String>) {
            let host = host(true, true);
            let mut answers = vec![ended(0, &list(listed), "")];
            answers.extend(extra);
            let programs = Scripted::answering(answers);
            let (answer, _) = run(
                &host,
                &declared(declared_names),
                &programs,
                &[("PATH", "/bin")],
                &target("alpha", Some(pattern)),
            );
            (answer, args(&programs))
        }

        #[test]
        fn a_pattern_down_stops_the_declared_matches_the_instance_lists_and_no_others() {
            let (answer, calls) = pattern_run(
                "api*",
                &["web", "api", "api-worker", "api-old"],
                &["api", "api-worker", "web"],
                vec![ended(0, "", ""), ended(0, "", "")],
            );
            assert_eq!(answer, Ok(()));
            assert_eq!(
                calls,
                [
                    "process list -o json",
                    "process stop api",
                    "process stop api-worker"
                ]
            );
        }

        #[test]
        fn a_pattern_no_declared_name_matches_is_no_match() {
            let (answer, calls) = pattern_run("zzz*", &["api"], &["api"], vec![]);
            assert_eq!(
                answer.expect_err("no match").message,
                PcFailure::NoMatch {
                    scope: "alpha".into(),
                    pattern: "zzz*".into()
                }
                .to_string()
            );
            assert_eq!(calls.len(), 1);
        }

        #[test]
        fn a_declared_name_the_instance_does_not_list_is_no_live_match() {
            let (answer, calls) = pattern_run("api", &["web"], &["api", "web"], vec![]);
            assert_eq!(
                answer.expect_err("no live").message,
                PcFailure::NoLiveMatch {
                    scope: "alpha".into(),
                    pattern: "api".into()
                }
                .to_string()
            );
            assert_eq!(calls.len(), 1);
        }

        #[test]
        fn a_failing_stop_ends_the_action_before_the_next_name() {
            let (answer, calls) = pattern_run(
                "api*",
                &["api", "api-worker"],
                &["api", "api-worker"],
                vec![ended(1, "", "no")],
            );
            assert!(answer.is_err());
            assert_eq!(calls, ["process list -o json", "process stop api"]);
        }

        #[test]
        fn without_the_binary_a_dead_leader_is_reaped_and_both_files_removed() {
            let host = host(true, true);
            let programs = Scripted::default();
            let (answer, _) = run(
                &host,
                &MemoryFiles::default(),
                &programs,
                &[("PATH", "/nowhere")],
                &target("alpha", None),
            );
            assert_eq!(answer, Ok(()));
            assert!(gone(&host));
            assert!(programs.made().is_empty());
        }

        #[test]
        fn without_the_binary_a_live_leader_or_no_state_is_binary_missing_and_signals_nothing() {
            for state in [true, false] {
                let host = host(true, state);
                if state {
                    leader(&host, 7);
                }
                let programs = Scripted::default();
                let (answer, _) = run(
                    &host,
                    &MemoryFiles::default(),
                    &programs,
                    &[("PATH", "/nowhere")],
                    &target("alpha", None),
                );
                let message = answer.expect_err("missing").message;
                assert!(
                    message.contains("not on PATH") && message.contains("alpha"),
                    "{message}"
                );
                assert!(message.contains(SOCK), "{message}");
                assert!(host.exists(Path::new(SOCK)));
                let signals = host.state.lock().expect("state").signals.clone();
                assert!(signals.iter().all(|(_, signal)| *signal == Signal::Probe));
            }
        }

        #[test]
        fn no_root_and_no_socket_is_ok_with_one_warning() {
            let host = MemoryHost::default();
            host.state
                .lock()
                .expect("state")
                .executable
                .insert("/bin/process-compose".into());
            let programs = Scripted::default();
            let (answer, warned) = run(
                &host,
                &MemoryFiles::default(),
                &programs,
                &[("PATH", "/bin")],
                &target("alpha", None),
            );
            assert_eq!(answer, Ok(()));
            assert_eq!(warned.matches("warning:").count(), 1, "{warned}");
            assert!(programs.made().is_empty());
        }

        #[test]
        fn no_socket_and_no_state_is_ok_with_one_warning() {
            let host = host(false, false);
            let programs = Scripted::default();
            let (answer, warned) = run(
                &host,
                &MemoryFiles::default(),
                &programs,
                &[("PATH", "/bin")],
                &target("alpha", None),
            );
            assert_eq!(answer, Ok(()));
            assert_eq!(warned.matches("warning:").count(), 1, "{warned}");
            assert!(programs.made().is_empty());
        }

        #[test]
        fn no_root_with_a_fallback_socket_runs_unlocked_and_signals_nothing_for_missing_state() {
            let scope = "x".repeat(90);
            let host = MemoryHost::default();
            host.state
                .lock()
                .expect("state")
                .executable
                .insert("/bin/process-compose".into());
            let socket = {
                use sha2::{Digest, Sha256};
                let digest = Sha256::digest(format!("/ws/{scope}").as_bytes());
                let name: String = digest[..8]
                    .iter()
                    .map(|byte| format!("{byte:02x}"))
                    .collect();
                format!("/run/u/winter-pc-1000/{name}.sock")
            };
            host.create_dir_all(Path::new(&socket).parent().expect("dir"), 0o700)
                .expect("dir");
            host.replace(Path::new(&socket), b"").expect("socket");
            let programs = Scripted::answering([ended(1, "", "no daemon")]);
            let (answer, warned) = run(
                &host,
                &MemoryFiles::default(),
                &programs,
                &[("PATH", "/bin"), ("XDG_RUNTIME_DIR", "/run/u")],
                &target(&scope, None),
            );
            assert_eq!(answer, Ok(()));
            assert!(warned.contains("not a directory"), "{warned}");
            assert!(!host.exists(Path::new(&socket)));
            let signals = host.state.lock().expect("state").signals.clone();
            assert!(signals.iter().all(|(_, signal)| *signal == Signal::Probe));
        }
    }

    mod up {
        use std::io;
        use std::path::Path;
        use std::sync::Mutex;
        use std::time::Duration;

        use serde_json::{Value, json};

        use super::super::PcFailure;
        use crate::files::MemoryFiles;
        use crate::programs::{Call, Finished, RunPrograms};
        use crate::scope_env::LaunchEnvironment;
        use crate::services::host::{MemoryHost, ProcStat, ProviderHost, Signal, SignalError};
        use crate::services::process_compose::ProcessCompose;
        use crate::services::provider::{ProviderFailure, ServiceProvider, Target};
        use crate::services::testing::{Scripted, ended, invoking};

        const SOCK: &str = "/ws/alpha/.winter/process-compose/pc.sock";
        const CONFIG: &str = "/ws/alpha/.winter/process-compose/config.json";
        const STATE: &str = "/ws/alpha/.winter/process-compose/state.json";
        const DECLARATIONS: &str = "/ws/.winter/config/service-process-compose/config.toml";
        const VERSION: &str = "Version: v1.122.0\n";

        /// A program port over `Scripted` that notes, at each call, what `config.json` held and which signals
        /// had been sent, and that makes the socket file appear when the daemon is launched.
        struct Watching<'a> {
            programs: Scripted,
            host: &'a MemoryHost,
            seen: Mutex<Vec<Seen>>,
        }

        #[derive(Debug, Clone)]
        struct Seen {
            words: String,
            config: Option<Value>,
            signals: usize,
        }

        impl<'a> Watching<'a> {
            fn new(host: &'a MemoryHost, answers: Vec<io::Result<Finished>>) -> Self {
                Self {
                    programs: Scripted::answering(answers),
                    host,
                    seen: Mutex::default(),
                }
            }

            fn seen(&self) -> Vec<Seen> {
                self.seen.lock().expect("seen").clone()
            }

            fn words(&self) -> Vec<String> {
                self.seen().into_iter().map(|seen| seen.words).collect()
            }

            /// The names enabled in `config.json` at each `project update`.
            fn updates(&self) -> Vec<Vec<String>> {
                self.seen()
                    .into_iter()
                    .filter(|seen| seen.words.contains("project update"))
                    .map(|seen| enabled(&seen.config.expect("a config at update")))
                    .collect()
            }
        }

        impl RunPrograms for Watching<'_> {
            fn run(&self, call: &Call<'_>) -> io::Result<Finished> {
                let words: Vec<String> = call
                    .args
                    .iter()
                    .skip(1)
                    .map(|word| word.to_string_lossy().into_owned())
                    .filter(|word| !matches!(word.as_str(), "-U" | "-u") && word != SOCK)
                    .collect();
                let config = self
                    .host
                    .read(Path::new(CONFIG))
                    .ok()
                    .map(|bytes| serde_json::from_slice(&bytes).expect("json"));
                let signals = self.host.state.lock().expect("state").signals.len();
                self.seen.lock().expect("seen").push(Seen {
                    words: words.join(" "),
                    config,
                    signals,
                });
                let answer = self.programs.run(call);
                if words.first().map(String::as_str) == Some("up") {
                    self.host.replace(Path::new(SOCK), b"").expect("socket");
                }
                answer
            }
        }

        /// The names a project file starts.
        fn enabled(config: &Value) -> Vec<String> {
            config["processes"]
                .as_object()
                .expect("processes")
                .iter()
                .filter(|(_, process)| process.get("disabled").is_none())
                .map(|(name, _)| name.clone())
                .collect()
        }

        /// A host with the root of `alpha`, the supervisor on `PATH`, and a daemon of session 900 that serves
        /// the socket once launched.
        fn host() -> MemoryHost {
            let host = MemoryHost::default();
            host.create_dir_all(Path::new("/ws/alpha"), 0o755)
                .expect("root");
            let mut state = host.state.lock().expect("state");
            state.executable.insert("/bin/process-compose".into());
            state.pids.push(900);
            state.cmdlines.insert(
                900,
                vec![
                    b"/bin/process-compose".to_vec(),
                    b"-u".to_vec(),
                    SOCK.into(),
                ],
            );
            state.stats.insert(
                900,
                ProcStat {
                    state: 'S',
                    ppid: 1,
                    pgrp: 900,
                    session: 900,
                    start_ticks: 0,
                },
            );
            drop(state);
            host
        }

        fn declared(text: &str) -> MemoryFiles {
            MemoryFiles::default().with(DECLARATIONS, text.as_bytes())
        }

        const API_ON_DB: &str = "[[service]]\nname = \"api\"\ncmd = \"api\"\ndepends_on = [\"db\"]\n\
             [[service]]\nname = \"db\"\ncmd = \"db\"\nhealth = { type = \"cmd\", target = \"ready ${PORT}\" }\n";
        const DB_THEN_API: &str = "[[service]]\nname = \"db\"\ncmd = \"db\"\nhealth = { type = \"cmd\", target = \"ready ${PORT}\" }\n\
             [[service]]\nname = \"api\"\ncmd = \"api\"\ndepends_on = [\"db\"]\n";

        fn launch_env() -> LaunchEnvironment {
            LaunchEnvironment {
                remove: vec!["WINTER_ENV"],
                env: vec![("PORT".to_owned(), "5432".to_owned())],
            }
        }

        fn up(
            host: &MemoryHost,
            files: &MemoryFiles,
            programs: &Watching<'_>,
            service: Option<&str>,
        ) -> (Result<(), ProviderFailure>, String) {
            up_within(host, files, programs, service, Duration::from_secs(30))
        }

        fn up_within(
            host: &MemoryHost,
            files: &MemoryFiles,
            programs: &Watching<'_>,
            service: Option<&str>,
            budget: Duration,
        ) -> (Result<(), ProviderFailure>, String) {
            let target = Target {
                scope: "alpha".to_owned(),
                service: service.map(str::to_owned),
            };
            let environment = launch_env();
            invoking(
                files,
                host,
                programs,
                &[("PATH", "/bin"), ("PORT", "1"), ("WINTER_ENV", "old")],
                |call| ProcessCompose.up(call, &target, &environment, budget),
            )
        }

        fn fresh_answers(updates: usize) -> Vec<io::Result<Finished>> {
            let mut answers = vec![ended(0, VERSION, ""), ended(0, "", ""), ended(0, "[]", "")];
            answers.extend((0..updates).map(|_| ended(0, "", "")));
            answers
        }

        /// A process list of `(name, status, is_ready)`.
        fn listing(processes: &[(&str, &str, &str)]) -> io::Result<Finished> {
            let processes: Vec<Value> = processes
                .iter()
                .map(|(name, status, ready)| json!({"name": name, "status": status, "is_ready": ready}))
                .collect();
            ended(0, &Value::Array(processes).to_string(), "")
        }

        /// The answers of a fresh start with `updates` waves whose first startup poll finds `db` ready.
        fn started_answers(updates: usize) -> Vec<io::Result<Finished>> {
            let mut answers = fresh_answers(updates);
            answers.push(listing(&[("db", "Running", "Ready")]));
            answers
        }

        const LIST: &str = "process list -o json";

        const FRESH: [&str; 6] = [
            "version",
            "up -D -t=false -f /ws/alpha/.winter/process-compose/config.json -L /ws/alpha/.winter/process-compose/daemon.log",
            LIST,
            "project update -f /ws/alpha/.winter/process-compose/config.json",
            "project update -f /ws/alpha/.winter/process-compose/config.json",
            LIST,
        ];

        #[test]
        fn an_absent_instance_launches_disabled_then_enables_one_dependency_level_per_update() {
            let host = host();
            let programs = Watching::new(&host, started_answers(2));
            let (answer, _) = up(&host, &declared(API_ON_DB), &programs, Some("api"));
            assert_eq!(answer, Ok(()));
            assert_eq!(programs.words(), FRESH);
            let seen = programs.seen();
            assert_eq!(
                enabled(seen[1].config.as_ref().expect("launch config")),
                Vec::<String>::new()
            );
            assert_eq!(programs.updates(), [vec!["db"], vec!["api", "db"]]);
            let state: Value =
                serde_json::from_slice(&host.read(Path::new(STATE)).expect("state")).expect("json");
            assert_eq!(state, json!({"sid": 900, "socket": SOCK}));
            assert!(host.is_dir(Path::new("/ws/alpha/.winter/process-compose/logs")));
        }

        #[test]
        fn the_selection_closes_over_transitive_dependencies_one_wave_per_depth() {
            let host = host();
            let text = format!(
                "{API_ON_DB}[[service]]\nname = \"web\"\ncmd = \"web\"\ndepends_on = [\"api\"]\n\
                 [[service]]\nname = \"other\"\ncmd = \"other\"\n"
            );
            let programs = Watching::new(&host, started_answers(3));
            let (answer, _) = up(&host, &declared(&text), &programs, Some("web"));
            assert_eq!(answer, Ok(()));
            assert_eq!(
                programs.updates(),
                [vec!["db"], vec!["api", "db"], vec!["api", "db", "web"]]
            );
        }

        #[test]
        fn the_startup_wait_polls_every_half_second_until_every_awaited_process_is_ready() {
            let host = host();
            let mut answers = fresh_answers(2);
            answers.push(listing(&[("db", "Pending", "-")]));
            answers.push(listing(&[("db", "Running", "Not Ready")]));
            answers.push(listing(&[("db", "Running", "Ready")]));
            let programs = Watching::new(&host, answers);
            let (answer, _) = up(&host, &declared(API_ON_DB), &programs, None);
            assert_eq!(answer, Ok(()));
            assert_eq!(programs.words()[5..], [LIST; 3]);
            assert_eq!(host.monotonic(), Duration::from_secs(1));
        }

        #[test]
        fn an_awaited_process_that_ended_fails_before_ready_even_beside_a_ready_one() {
            let host = host();
            let text = "[[service]]\nname = \"db\"\ncmd = \"db\"\nhealth = { type = \"cmd\", target = \"d\" }\n\
                 [[service]]\nname = \"zeta\"\ncmd = \"z\"\nhealth = { type = \"cmd\", target = \"z\" }\n\
                 [[service]]\nname = \"cache\"\ncmd = \"c\"\nhealth = { type = \"cmd\", target = \"c\" }\n";
            let mut answers = fresh_answers(1);
            answers.push(listing(&[
                ("zeta", "Error", "-"),
                ("db", "Running", "Ready"),
                ("cache", "Completed", "Ready"),
            ]));
            let programs = Watching::new(&host, answers);
            let (answer, _) = up(&host, &declared(text), &programs, None);
            assert_eq!(
                answer.expect_err("failed").message,
                PcFailure::FailedBeforeReady {
                    scope: "alpha".to_owned(),
                    services: vec!["cache".to_owned(), "zeta".to_owned()],
                    logs: "/ws/alpha/.winter/process-compose/logs".into(),
                }
                .to_string()
            );
            assert_eq!(host.monotonic(), Duration::ZERO);
        }

        #[test]
        fn without_readiness_the_budget_ends_in_not_ready_after_the_poll_at_or_past_it() {
            let host = host();
            let mut answers = fresh_answers(2);
            answers.extend((0..5).map(|_| listing(&[("db", "Running", "Not Ready")])));
            let programs = Watching::new(&host, answers);
            let (answer, _) = up_within(
                &host,
                &declared(API_ON_DB),
                &programs,
                None,
                Duration::from_secs(2),
            );
            let message = answer.expect_err("not ready").message;
            assert_eq!(
                message,
                PcFailure::NotReady {
                    scope: "alpha".to_owned(),
                    budget: Duration::from_secs(2),
                    waiting: vec!["db".to_owned()],
                    logs: "/ws/alpha/.winter/process-compose/logs".into(),
                    daemon_log: "/ws/alpha/.winter/process-compose/daemon.log".into(),
                }
                .to_string()
            );
            for part in [
                "2s",
                "db",
                "/ws/alpha/.winter/process-compose/logs",
                "/ws/alpha/.winter/process-compose/daemon.log",
            ] {
                assert!(message.contains(part), "{message}");
            }
            assert_eq!(programs.words()[5..], [LIST; 5]);
            assert_eq!(host.monotonic(), Duration::from_secs(2));
        }

        #[test]
        fn an_unprobed_selected_service_is_not_awaited() {
            let probed = host();
            let programs = Watching::new(&probed, started_answers(2));
            let (answer, _) = up(&probed, &declared(API_ON_DB), &programs, Some("api"));
            assert_eq!(answer, Ok(()), "api is not listed and not awaited");

            let unprobed = host();
            let text = "[[service]]\nname = \"tool\"\ncmd = \"t\"\n";
            let programs = Watching::new(&unprobed, fresh_answers(1));
            let (answer, _) = up(&unprobed, &declared(text), &programs, None);
            assert_eq!(answer, Ok(()));
            assert_eq!(programs.words(), FRESH[..4]);
            assert_eq!(unprobed.monotonic(), Duration::ZERO);
        }

        #[test]
        fn a_failed_or_malformed_startup_list_counts_as_no_process_and_polling_goes_on() {
            let host = host();
            let mut answers = fresh_answers(2);
            answers.push(ended(1, "", "refused"));
            answers.push(ended(0, "{\"no\": 1}", ""));
            answers.push(listing(&[("db", "Running", "Ready")]));
            let programs = Watching::new(&host, answers);
            let (answer, _) = up(&host, &declared(API_ON_DB), &programs, None);
            assert_eq!(answer, Ok(()));
            assert_eq!(programs.words()[5..], [LIST; 3]);
            assert_eq!(host.monotonic(), Duration::from_secs(1));
        }

        #[test]
        fn a_fresh_start_removes_a_leftover_state_and_a_failed_launch_ends_the_action() {
            let host = host();
            host.create_dir_all(Path::new("/ws/alpha/.winter/process-compose"), 0o755)
                .expect("state");
            host.replace(Path::new(STATE), b"{\"sid\": 7, \"socket\": \"/old\"}")
                .expect("state");
            let programs = Watching::new(&host, vec![ended(0, VERSION, ""), ended(1, "", "bad")]);
            let (answer, _) = up(&host, &declared(API_ON_DB), &programs, None);
            assert!(
                answer
                    .expect_err("launch")
                    .message
                    .contains("process-compose up failed")
            );
            assert!(!host.exists(Path::new(STATE)));
            assert_eq!(programs.words(), FRESH[..2]);
            let config: Value =
                serde_json::from_slice(&host.read(Path::new(CONFIG)).expect("config"))
                    .expect("json");
            assert_eq!(enabled(&config), Vec::<String>::new());
        }

        #[test]
        fn a_failed_update_ends_the_action_before_the_next_wave() {
            let host = host();
            let mut answers = fresh_answers(0);
            answers.push(ended(1, "", "rejected"));
            let programs = Watching::new(&host, answers);
            let (answer, _) = up(&host, &declared(API_ON_DB), &programs, None);
            assert!(
                answer
                    .expect_err("update")
                    .message
                    .contains("project update failed")
            );
            assert_eq!(programs.words(), FRESH[..4]);
            assert_eq!(programs.updates(), [vec!["db"]]);
        }

        #[test]
        fn declaration_order_does_not_change_the_waves() {
            for text in [API_ON_DB, DB_THEN_API] {
                let host = host();
                let programs = Watching::new(&host, started_answers(2));
                let (answer, _) = up(&host, &declared(text), &programs, None);
                assert_eq!(answer, Ok(()));
                assert_eq!(programs.updates(), [vec!["db"], vec!["api", "db"]]);
            }
        }

        #[test]
        fn every_call_but_version_carries_the_launch_environment_and_probes_read_it() {
            let host = host();
            let programs = Watching::new(&host, started_answers(2));
            let (answer, _) = up(&host, &declared(API_ON_DB), &programs, Some("api"));
            assert_eq!(answer, Ok(()));
            let made = programs.programs.made();
            assert!(made[0].env.is_empty());
            assert!(made[0].remove.contains(&"WINTER_ENV".into()));
            for call in &made[1..] {
                assert_eq!(call.env, [("PORT".into(), "5432".into())]);
                assert_eq!(call.remove, ["WINTER_ENV"]);
            }
            let config: Value =
                serde_json::from_slice(&host.read(Path::new(CONFIG)).expect("config"))
                    .expect("json");
            assert_eq!(
                config["processes"]["db"]["readiness_probe"]["exec"]["command"],
                "ready 5432"
            );
            assert_eq!(
                config["processes"]["db"]["readiness_probe"]["failure_threshold"],
                30
            );
        }

        #[test]
        fn an_unselected_service_stays_defined_and_disabled() {
            let host = host();
            let text = format!("{API_ON_DB}[[service]]\nname = \"web\"\ncmd = \"web\"\n");
            let programs = Watching::new(&host, started_answers(1));
            let (answer, _) = up(&host, &declared(&text), &programs, Some("db"));
            assert_eq!(answer, Ok(()));
            assert_eq!(programs.updates(), [vec!["db"]]);
            let config: Value =
                serde_json::from_slice(&host.read(Path::new(CONFIG)).expect("config"))
                    .expect("json");
            assert_eq!(config["processes"]["web"]["disabled"], true);
            assert_eq!(config["processes"]["api"]["disabled"], true);
        }

        #[test]
        fn a_missing_root_creates_nothing_and_makes_no_call() {
            let host = MemoryHost::default();
            let programs = Watching::new(&host, Vec::new());
            let (answer, _) = up(&host, &declared(API_ON_DB), &programs, None);
            assert_eq!(
                answer.expect_err("no root").message,
                PcFailure::MissingRoot {
                    scope: "alpha".to_owned(),
                    root: "/ws/alpha".into(),
                }
                .to_string()
            );
            assert!(programs.words().is_empty());
            assert!(!host.exists(Path::new("/ws/alpha")));
        }

        #[test]
        fn an_old_or_unreadable_version_is_refused_with_only_the_version_call() {
            for (printed, expected) in [
                (
                    "Version: v1.121.0\n",
                    PcFailure::VersionTooOld {
                        found: "1.121.0".to_owned(),
                        required: "1.122.0",
                    },
                ),
                (
                    "Version: 1.122\n",
                    PcFailure::VersionTooOld {
                        found: "1.122".to_owned(),
                        required: "1.122.0",
                    },
                ),
                (
                    "nothing\n",
                    PcFailure::VersionUnreadable {
                        stdout: "nothing\n".to_owned(),
                    },
                ),
            ] {
                let host = host();
                let programs = Watching::new(&host, vec![ended(0, printed, "")]);
                let (answer, _) = up(&host, &declared(API_ON_DB), &programs, None);
                assert_eq!(answer.expect_err(printed).message, expected.to_string());
                assert_eq!(programs.words(), ["version"]);
                assert!(!host.exists(Path::new(CONFIG)));
            }
        }

        #[test]
        fn a_too_old_version_names_both_versions_and_where_to_install() {
            let message = PcFailure::VersionTooOld {
                found: "1.121.0".to_owned(),
                required: "1.122.0",
            }
            .to_string();
            for part in [
                "1.121.0",
                "1.122.0",
                "https://f1bonacc1.github.io/process-compose/installation/",
            ] {
                assert!(message.contains(part), "{message}");
            }
        }

        #[test]
        fn a_malformed_list_is_malformed_with_no_file_replaced() {
            let host = host();
            host.create_dir_all(Path::new("/ws/alpha/.winter/process-compose"), 0o755)
                .expect("state");
            host.replace(Path::new(SOCK), b"").expect("socket");
            host.replace(Path::new(CONFIG), b"{\"old\": 1}")
                .expect("config");
            host.replace(Path::new(STATE), b"old state").expect("state");
            let programs = Watching::new(
                &host,
                vec![ended(0, VERSION, ""), ended(0, "{\"no\": 1}", "")],
            );
            let (answer, _) = up(&host, &declared(API_ON_DB), &programs, None);
            let message = answer.expect_err("malformed").message;
            assert!(message.contains("cannot be read"), "{message}");
            assert_eq!(programs.words(), ["version", "process list -o json"]);
            assert_eq!(
                host.read(Path::new(CONFIG)).expect("config"),
                b"{\"old\": 1}"
            );
            assert_eq!(host.read(Path::new(STATE)).expect("state"), b"old state");
            assert!(host.exists(Path::new(SOCK)));
            assert!(!host.exists(Path::new("/ws/alpha/.winter/process-compose/logs")));
        }

        #[test]
        fn a_stale_instance_with_a_dead_session_is_reaped_before_the_launch() {
            let host = host();
            host.create_dir_all(Path::new("/ws/alpha/.winter/process-compose"), 0o755)
                .expect("state");
            host.replace(Path::new(SOCK), b"").expect("socket");
            host.replace(Path::new(STATE), b"{\"sid\": 7, \"socket\": \"/old\"}")
                .expect("state");
            {
                let mut state = host.state.lock().expect("state");
                state.signal_results.insert(
                    (7, Signal::Probe),
                    Box::new(|| Err(SignalError::NoSuchProcess)),
                );
                state.pids.push(8);
                state.stats.insert(
                    8,
                    ProcStat {
                        state: 'S',
                        ppid: 1,
                        pgrp: 8,
                        session: 7,
                        start_ticks: 0,
                    },
                );
            }
            let mut answers = vec![ended(0, VERSION, ""), ended(1, "", "refused")];
            answers.extend(started_answers(2).into_iter().skip(1));
            let programs = Watching::new(&host, answers);
            let (answer, warned) = up(&host, &declared(API_ON_DB), &programs, None);
            assert_eq!(answer, Ok(()));
            let words = programs.words();
            assert_eq!(words[..2], ["version", "process list -o json"]);
            assert_eq!(words[2..], FRESH[1..]);
            let terms = host
                .state
                .lock()
                .expect("state")
                .signals
                .iter()
                .position(|&signal| signal == (8, Signal::Term))
                .expect("the orphan was signalled");
            assert!(
                terms < programs.seen()[2].signals,
                "signalled before the launch"
            );
            assert!(warned.contains("leftover"), "{warned}");
            let state: Value =
                serde_json::from_slice(&host.read(Path::new(STATE)).expect("state")).expect("json");
            assert_eq!(state["sid"], 900);
        }

        #[test]
        fn an_unset_probe_variable_of_an_unselected_service_fails_before_config_json_is_replaced_or_any_launch()
         {
            let host = host();
            host.create_dir_all(Path::new("/ws/alpha/.winter/process-compose"), 0o755)
                .expect("state");
            host.replace(Path::new(CONFIG), b"{\"old\": 1}")
                .expect("config");
            let text = "[[service]]\nname = \"api\"\ncmd = \"api\"\n\
                 [[service]]\nname = \"db\"\ncmd = \"db\"\nhealth = { type = \"cmd\", target = \"ready ${UNSET}\" }\n";
            let programs = Watching::new(&host, vec![ended(0, VERSION, "")]);
            let (answer, _) = up(&host, &declared(text), &programs, Some("api"));
            let message = answer.expect_err("unset").message;
            assert!(
                message.contains("UNSET") && message.contains("'db'"),
                "{message}"
            );
            assert_eq!(programs.words(), ["version"]);
            assert_eq!(
                host.read(Path::new(CONFIG)).expect("config"),
                b"{\"old\": 1}"
            );
        }

        /// A process list with each name at its status.
        fn listed(processes: &[(&str, &str)]) -> String {
            let items: Vec<String> = processes
                .iter()
                .map(|(name, status)| format!("{{\"name\":\"{name}\",\"status\":\"{status}\"}}"))
                .collect();
            format!("[{}]", items.join(","))
        }

        /// A host whose `alpha` instance is live at the socket.
        fn live_host() -> MemoryHost {
            let host = host();
            host.create_dir_all(Path::new("/ws/alpha/.winter/process-compose"), 0o755)
                .expect("state");
            host.replace(Path::new(SOCK), b"").expect("socket");
            host
        }

        const UPDATE: &str = "project update -f /ws/alpha/.winter/process-compose/config.json";

        /// Declares `db`, `api` on `db`, and `web`.
        fn three() -> String {
            format!("{API_ON_DB}[[service]]\nname = \"web\"\ncmd = \"web\"\n")
        }

        #[test]
        fn a_live_update_keeps_an_unselected_running_service_enabled_and_an_unselected_stopped_one_disabled()
         {
            let host = live_host();
            let processes = listed(&[("api", "Running"), ("db", "Running"), ("web", "Disabled")]);
            let programs = Watching::new(
                &host,
                vec![
                    ended(0, VERSION, ""),
                    ended(0, &processes, ""),
                    ended(0, "", ""),
                    ended(0, &processes, ""),
                    listing(&[("db", "Running", "Ready")]),
                ],
            );
            let (answer, _) = up(&host, &declared(&three()), &programs, Some("db"));
            assert_eq!(answer, Ok(()));
            assert_eq!(programs.words(), ["version", LIST, UPDATE, LIST, LIST]);
            assert_eq!(programs.updates(), [vec!["api", "db"]]);
            let config: Value =
                serde_json::from_slice(&host.read(Path::new(CONFIG)).expect("config"))
                    .expect("json");
            assert_eq!(config["processes"]["web"]["disabled"], true);
            assert!(!host.exists(Path::new(STATE)));
        }

        #[test]
        fn a_listed_status_other_than_the_stopped_four_counts_as_running_and_is_neither_reenabled_nor_started()
         {
            let host = live_host();
            let processes = listed(&[("api", "Running"), ("db", "Running"), ("web", "Pending")]);
            let programs = Watching::new(
                &host,
                vec![
                    ended(0, VERSION, ""),
                    ended(0, &processes, ""),
                    ended(0, "", ""),
                    ended(0, &processes, ""),
                    listing(&[("db", "Running", "Ready")]),
                ],
            );
            let (answer, _) = up(&host, &declared(&three()), &programs, None);
            assert_eq!(answer, Ok(()));
            assert_eq!(programs.words(), ["version", LIST, UPDATE, LIST, LIST]);
            assert_eq!(programs.updates(), [vec!["api", "db", "web"]]);
        }

        #[test]
        fn a_live_update_enables_the_rest_of_the_selection_one_level_per_update_then_starts_a_completed_one()
         {
            let host = live_host();
            let programs = Watching::new(
                &host,
                vec![
                    ended(0, VERSION, ""),
                    ended(0, &listed(&[("db", "Disabled"), ("web", "Running")]), ""),
                    ended(0, "", ""),
                    ended(0, "", ""),
                    ended(
                        0,
                        &listed(&[("api", "Completed"), ("db", "Running"), ("web", "Running")]),
                        "",
                    ),
                    ended(0, "", ""),
                    listing(&[("db", "Running", "Ready")]),
                ],
            );
            let (answer, _) = up(&host, &declared(&three()), &programs, Some("api"));
            assert_eq!(answer, Ok(()));
            assert_eq!(
                programs.words(),
                [
                    "version",
                    LIST,
                    UPDATE,
                    UPDATE,
                    LIST,
                    "process start api",
                    LIST
                ]
            );
            assert_eq!(
                programs.updates(),
                [vec!["db", "web"], vec!["api", "db", "web"]]
            );
        }

        #[test]
        fn stopped_selected_services_are_started_in_wave_order_with_names_sorted_within_a_wave() {
            let host = live_host();
            let text = format!(
                "{API_ON_DB}[[service]]\nname = \"worker\"\ncmd = \"w\"\ndepends_on = [\"db\"]\n\
                 [[service]]\nname = \"cron\"\ncmd = \"c\"\n"
            );
            let processes = listed(&[
                ("worker", "Error"),
                ("api", "Completed"),
                ("db", "Skipped"),
                ("cron", "Running"),
            ]);
            let mut answers = vec![
                ended(0, VERSION, ""),
                ended(0, &processes, ""),
                ended(0, "", ""),
                ended(0, "", ""),
                ended(0, &processes, ""),
            ];
            answers.extend((0..3).map(|_| ended(0, "", "")));
            answers.push(listing(&[("db", "Running", "Ready")]));
            let programs = Watching::new(&host, answers);
            let (answer, _) = up(&host, &declared(&text), &programs, Some("[aw]*"));
            assert_eq!(answer, Ok(()));
            assert_eq!(
                programs.words()[5..],
                [
                    "process start db",
                    "process start api",
                    "process start worker",
                    LIST
                ]
            );
            assert_eq!(
                programs.updates(),
                [vec!["cron", "db"], vec!["api", "cron", "db", "worker"]]
            );
        }

        #[test]
        fn a_malformed_or_failed_second_list_starts_nothing() {
            for second in [ended(0, "{\"no\": 1}", ""), ended(1, "", "gone")] {
                let host = live_host();
                let programs = Watching::new(
                    &host,
                    vec![
                        ended(0, VERSION, ""),
                        ended(0, &listed(&[("api", "Completed"), ("db", "Running")]), ""),
                        ended(0, "", ""),
                        second,
                        listing(&[("db", "Running", "Ready")]),
                    ],
                );
                let (answer, _) = up(&host, &declared(API_ON_DB), &programs, Some("api"));
                assert_eq!(answer, Ok(()));
                assert_eq!(programs.words(), ["version", LIST, UPDATE, LIST, LIST]);
            }
        }

        #[test]
        fn a_failed_start_fails_the_up_before_the_next_name() {
            let host = live_host();
            let processes = listed(&[("api", "Error"), ("db", "Error")]);
            let programs = Watching::new(
                &host,
                vec![
                    ended(0, VERSION, ""),
                    ended(0, &processes, ""),
                    ended(0, "", ""),
                    ended(0, "", ""),
                    ended(0, &processes, ""),
                    ended(1, "", "no"),
                ],
            );
            let (answer, _) = up(&host, &declared(API_ON_DB), &programs, None);
            let message = answer.expect_err("start").message;
            assert!(message.contains("start db failed"), "{message}");
            assert_eq!(
                programs.words().last().map(String::as_str),
                Some("process start db")
            );
        }

        #[test]
        fn a_live_update_awaits_a_started_probed_service_and_fails_when_it_ends_before_ready() {
            let host = live_host();
            let processes = listed(&[("api", "Running"), ("db", "Error")]);
            let programs = Watching::new(
                &host,
                vec![
                    ended(0, VERSION, ""),
                    ended(0, &processes, ""),
                    ended(0, "", ""),
                    ended(0, &processes, ""),
                    ended(0, "", ""),
                    listing(&[("api", "Running", "-"), ("db", "Running", "Not Ready")]),
                    listing(&[("api", "Running", "-"), ("db", "Error", "-")]),
                ],
            );
            let (answer, _) = up(&host, &declared(API_ON_DB), &programs, None);
            assert_eq!(
                answer.expect_err("ended").message,
                PcFailure::FailedBeforeReady {
                    scope: "alpha".to_owned(),
                    services: vec!["db".to_owned()],
                    logs: "/ws/alpha/.winter/process-compose/logs".into(),
                }
                .to_string()
            );
            assert_eq!(
                programs.words(),
                [
                    "version",
                    LIST,
                    UPDATE,
                    LIST,
                    "process start db",
                    LIST,
                    LIST
                ]
            );
            assert_eq!(host.monotonic(), Duration::from_millis(500));
        }

        #[test]
        fn a_live_update_whose_probed_service_never_becomes_ready_is_not_ready_at_the_budget() {
            let host = live_host();
            let processes = listed(&[("api", "Running"), ("db", "Running")]);
            let mut answers = vec![
                ended(0, VERSION, ""),
                ended(0, &processes, ""),
                ended(0, "", ""),
                ended(0, &processes, ""),
            ];
            answers.extend((0..3).map(|_| listing(&[("db", "Running", "Not Ready")])));
            let programs = Watching::new(&host, answers);
            let (answer, _) = up_within(
                &host,
                &declared(API_ON_DB),
                &programs,
                None,
                Duration::from_secs(1),
            );
            assert_eq!(
                answer.expect_err("not ready").message,
                PcFailure::NotReady {
                    scope: "alpha".to_owned(),
                    budget: Duration::from_secs(1),
                    waiting: vec!["db".to_owned()],
                    logs: "/ws/alpha/.winter/process-compose/logs".into(),
                    daemon_log: "/ws/alpha/.winter/process-compose/daemon.log".into(),
                }
                .to_string()
            );
            assert_eq!(programs.words()[4..], [LIST; 3]);
            assert_eq!(host.monotonic(), Duration::from_secs(1));
        }

        #[test]
        fn a_second_up_takes_the_lock_again_finds_the_first_instance_live_and_launches_nothing() {
            let host = host();
            let mut answers = started_answers(2);
            answers.extend([
                ended(0, VERSION, ""),
                ended(0, &listed(&[("api", "Running"), ("db", "Running")]), ""),
                ended(0, "", ""),
                ended(0, &listed(&[("api", "Running"), ("db", "Running")]), ""),
                listing(&[("db", "Running", "Ready")]),
            ]);
            let programs = Watching::new(&host, answers);
            let lock = Path::new("/ws/alpha/.winter/process-compose/lock");
            let locks = || {
                host.state
                    .lock()
                    .expect("state")
                    .mutations
                    .iter()
                    .filter(|(kind, path)| *kind == "lock" && path == lock)
                    .count()
            };
            let (first, _) = up(&host, &declared(API_ON_DB), &programs, None);
            assert_eq!(first, Ok(()));
            assert_eq!(locks(), 1);
            let state = host.read(Path::new(STATE)).expect("state");
            let (second, _) = up(&host, &declared(API_ON_DB), &programs, None);
            assert_eq!(second, Ok(()));
            assert_eq!(locks(), 2);
            assert_eq!(
                programs.words()[FRESH.len()..],
                ["version", LIST, UPDATE, LIST, LIST]
            );
            assert_eq!(
                programs
                    .words()
                    .iter()
                    .filter(|words| words.starts_with("up "))
                    .count(),
                1
            );
            assert_eq!(host.read(Path::new(STATE)).expect("state"), state);
        }

        #[test]
        fn a_scope_without_services_warns_once_and_makes_no_call() {
            let host = host();
            let text = "[[service]]\nname = \"tool\"\ncmd = \"t\"\nscope = \"workspace\"\n";
            let programs = Watching::new(&host, Vec::new());
            let (answer, warned) = up(&host, &declared(text), &programs, None);
            assert_eq!(answer, Ok(()));
            assert_eq!(warned.matches("warning:").count(), 1, "{warned}");
            assert!(warned.contains("declares no services"), "{warned}");
            assert!(programs.words().is_empty());
            assert!(!host.exists(Path::new("/ws/alpha/.winter")));
        }

        #[test]
        fn no_matching_service_is_no_match_after_the_version_call() {
            let host = host();
            let programs = Watching::new(&host, vec![ended(0, VERSION, "")]);
            let (answer, _) = up(&host, &declared(API_ON_DB), &programs, Some("Api"));
            assert_eq!(
                answer.expect_err("no match").message,
                PcFailure::NoMatch {
                    scope: "alpha".to_owned(),
                    pattern: "Api".to_owned(),
                }
                .to_string()
            );
            assert_eq!(programs.words(), ["version"]);
        }

        #[test]
        fn a_declaration_failure_reads_as_declared_reads_it() {
            let host = host();
            let files = declared("[[service]]\nname = \"api\"\ncmd = \"run\"\nport = 0\n");
            let programs = Watching::new(&host, Vec::new());
            let (answer, _) = up(&host, &files, &programs, None);
            let declared_failure = invoking(&files, &host, &programs, &[], |call| {
                ProcessCompose.declared(call)
            })
            .0
            .expect_err("invalid");
            assert_eq!(answer, Err(declared_failure));
            assert!(programs.words().is_empty());
        }

        #[test]
        fn without_the_binary_up_is_binary_missing_with_no_call() {
            let host = host();
            host.state.lock().expect("state").executable.clear();
            let programs = Watching::new(&host, Vec::new());
            let (answer, _) = up(&host, &declared(API_ON_DB), &programs, None);
            assert!(answer.expect_err("missing").message.contains("not on PATH"));
            assert!(programs.words().is_empty());
        }
    }
}
