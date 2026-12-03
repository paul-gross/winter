//! The process-compose provider's actions and their failures: `down`, the read of a restart operand,
//! `restart`, and `PcFailure` with its conversion to a `ProviderFailure`.

use std::path::{Path, PathBuf};

use super::declarations::{self, PcDeclarationError};
use super::doctor::{INSTALL_URL, min_text};
use super::instance::{
    self, CallEnvironment, ControlFailure, Instance, PcScope, Supervisor, alive, has_state,
    inspect, lock_or_unlocked, presence, read_state, reap, recover, remove_files, socket_path,
};
use crate::diagnostics;
use crate::pattern_match::{fnmatchcase, is_glob};
use crate::programs::Exit;
use crate::scope_env::{LaunchEnvironment, WORKSPACE_SCOPE};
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
    let required = min_text();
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

/// Restarts the declared services the patterns select, scope by scope, in the order the scopes were first
/// given. Every operand is checked before any lock is taken or any process restarted.
pub(crate) fn restart(call: &mut Invocation<'_, '_>, patterns: &[String]) -> Result<(), PcFailure> {
    let mut scopes: Vec<(String, Vec<String>)> = Vec::new();
    for pattern in patterns {
        let (scope, glob) = parse_pattern(pattern, "restart")?;
        match scopes.iter_mut().find(|(held, _)| *held == scope) {
            Some((_, globs)) => globs.push(glob),
            None => scopes.push((scope, vec![glob])),
        }
    }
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
            let declarations = declarations::load(call.files, call.root, supervisor.diagnostics)
                .map_err(|error| PcFailure::Declarations {
                    root: call.root.to_path_buf(),
                    error,
                })?;
            let declared = if scope.is_workspace() {
                &declarations.workspace_services
            } else {
                &declarations.services
            };
            let matched: Vec<&str> = declared
                .iter()
                .map(|service| service.name.as_str())
                .filter(|name| fnmatchcase(name, pattern))
                .collect();
            if matched.is_empty() {
                return Err(PcFailure::NoMatch {
                    scope: scope.name,
                    pattern: pattern.to_owned(),
                });
            }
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
        use std::ffi::OsString;
        use std::path::Path;

        use super::super::PcFailure;
        use crate::diagnostics::Diagnostics;
        use crate::files::MemoryFiles;
        use crate::logging::Log;
        use crate::process::{Interrupts, ProcessEnv};
        use crate::scope_env::LaunchEnvironment;
        use crate::services::host::{MemoryHost, ProcStat, ProviderHost, Signal, SignalError};
        use crate::services::process_compose::ProcessCompose;
        use crate::services::provider::{Invocation, ProviderFailure, ServiceProvider, Target};
        use crate::services::testing::{Scripted, ended};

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
            let snapshot = ProcessEnv::from_vars(
                vars.iter()
                    .map(|(name, value)| (OsString::from(name), OsString::from(value))),
            );
            let interrupts = Interrupts::new();
            let environment = LaunchEnvironment {
                remove: Vec::new(),
                env: vec![("MARK".to_owned(), "1".to_owned())],
            };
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
                    files,
                    host,
                    programs,
                    interrupts: &interrupts,
                    diagnostics: &mut diagnostics,
                };
                ProcessCompose.down(&mut call, target, &environment)
            };
            (answer, String::from_utf8(err).expect("utf-8"))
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
}
