//! The built-in docker provider: its configuration, the services it declares, the compose identity of a scope,
//! `up`, `down`, and `status` with its reading of `compose ps`.
//!
//! `<root>/.winter/config/service-docker/config.toml` is the only file read, once per [`Docker`] value; the compose
//! files it names are left to `docker compose`.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, OnceLock, mpsc};
use std::thread;
use std::time::Duration;

use serde_json::Value as Json;
use time::format_description::well_known::Rfc3339;
use time::{OffsetDateTime, UtcOffset};
use toml::{Table, Value};

use super::host::ProviderHost;
use super::provider::{
    Backend, CheckStatus, Closed, Declared, DeclaredScope, DoctorCheck, EnvStatus, Health,
    Invocation, LogOptions, LogRecord, LogSink, ProviderFailure, ProviderFailureKind,
    ServiceProvider, ServiceStatus, State, StatusDocument, Tail, Target, helper_call,
};
use crate::config_model::is_empty_form;
use crate::diagnostics::{self, Diagnostics};
use crate::pattern_match::fnmatchcase;
use crate::process::Interrupts;
use crate::programs::{Call, Ended, Exit, Finished, Group, Program, RunPrograms, Stdin};
use crate::scope_env::{LaunchEnvironment, WORKSPACE_SCOPE};
use crate::workspace_files::{provider_configs, without_dot_parts};

/// The docker provider of one command; the first action on a value loads its configuration, and every later
/// one, on any thread, reuses that result.
#[derive(Default)]
pub struct Docker {
    config: OnceLock<Result<DockerConfig, ConfigFault>>,
}

/// The loaded `config.toml`.
///
/// A compose file path is absolute and lexically clean: a relative one is joined to the configuration
/// directory, and no link is resolved.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct DockerConfig {
    /// The project-name prefix in place of the service prefix.
    pub project_prefix: Option<String>,
    pub environment_compose_file: Option<PathBuf>,
    pub workspace_compose_file: Option<PathBuf>,
    /// The services of scope `project`, in declaration order.
    pub env_services: Vec<String>,
    /// The services of scope `workspace`, in declaration order.
    pub workspace_services: Vec<String>,
}

/// Which of the two sets of services and compose files a scope takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ScopeKind {
    Env,
    Workspace,
}

impl ScopeKind {
    fn of(scope: &str) -> Self {
        if scope == WORKSPACE_SCOPE {
            Self::Workspace
        } else {
            Self::Env
        }
    }
}

impl DockerConfig {
    /// The declared services of `kind`, in declaration order.
    pub(crate) fn services(&self, kind: ScopeKind) -> &[String] {
        match kind {
            ScopeKind::Env => &self.env_services,
            ScopeKind::Workspace => &self.workspace_services,
        }
    }

    pub(crate) fn compose_file(&self, kind: ScopeKind) -> Option<&Path> {
        match kind {
            ScopeKind::Env => self.environment_compose_file.as_deref(),
            ScopeKind::Workspace => self.workspace_compose_file.as_deref(),
        }
    }
}

/// The compose identity of a scope: the project its containers are in and the file that declares them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ComposeScope {
    pub scope: String,
    pub kind: ScopeKind,
    /// `<prefix>-<scope>`, as written.
    pub project: String,
    pub file: PathBuf,
}

/// Why a scope has no compose identity.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub(crate) enum Precondition {
    #[error("the scope declares no service and has no compose file")]
    Empty,
    #[error("no compose project prefix: `project_prefix` is unset and the service prefix is empty")]
    NoPrefix,
    #[error("the scope declares services and has no compose file")]
    NoComposeFile,
    #[error("the compose file {} is not a regular file", path.display())]
    ComposeFileMissing { path: PathBuf },
}

/// The one derivation of a scope's compose project and file; every action that needs either calls it. Answers
/// the first precondition that holds, in the order of [`Precondition`].
pub(crate) fn compose_scope(
    config: &DockerConfig,
    service_prefix: &str,
    scope: &str,
    host: &dyn ProviderHost,
) -> Result<ComposeScope, Precondition> {
    let kind = ScopeKind::of(scope);
    let file = config.compose_file(kind);
    if config.services(kind).is_empty() && file.is_none() {
        return Err(Precondition::Empty);
    }
    let prefix = config.project_prefix.as_deref().unwrap_or(service_prefix);
    if prefix.is_empty() {
        return Err(Precondition::NoPrefix);
    }
    let Some(file) = file else {
        return Err(Precondition::NoComposeFile);
    };
    if !host.is_file(file) {
        let path = file.to_owned();
        return Err(Precondition::ComposeFileMissing { path });
    }
    Ok(ComposeScope {
        scope: scope.to_owned(),
        kind,
        project: format!("{prefix}-{scope}"),
        file: file.to_owned(),
    })
}

/// The answer of the ownership check: whether every container of a compose project was created from the
/// project's compose file of this workspace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Ownership {
    Owned,
    Foreign {
        project: String,
        config_files: String,
    },
}

/// Check exact spellings first so an exact match needs no filesystem lookup.
fn ownership_of(stdout: &str, compose: &ComposeScope) -> Result<Ownership, ()> {
    ownership_with(stdout, compose, |_| false)
}

fn project_ownership(
    stdout: &str,
    compose: &ComposeScope,
    host: &dyn ProviderHost,
) -> Result<Ownership, ()> {
    let exact = ownership_of(stdout, compose)?;
    if exact == Ownership::Owned || !compose.file.is_absolute() {
        return Ok(exact);
    }
    let Some(expected) = host.file_id(&compose.file) else {
        return Ok(exact);
    };
    ownership_with(stdout, compose, |path| {
        host.file_id(path)
            .is_some_and(|held| (held.dev, held.ino) == (expected.dev, expected.ino))
    })
}

/// Each container's JSON label must include the compose file among its comma-separated paths.
fn ownership_with(
    stdout: &str,
    compose: &ComposeScope,
    alias: impl Fn(&Path) -> bool,
) -> Result<Ownership, ()> {
    for line in stdout.lines().filter(|line| !line.trim().is_empty()) {
        let Ok(label) = serde_json::from_str::<String>(line.trim()) else {
            return Err(());
        };
        if !label.split(',').any(|held| {
            let path = Path::new(held);
            path.is_absolute() && (path.as_os_str() == compose.file.as_os_str() || alias(path))
        }) {
            return Ok(Ownership::Foreign {
                project: compose.project.clone(),
                config_files: label,
            });
        }
    }
    Ok(Ownership::Owned)
}

impl Ownership {
    /// Where an action goes on: `Owned`; otherwise the failure that refuses the project.
    fn require(self, compose: &ComposeScope) -> Result<(), ProviderFailure> {
        let Self::Foreign {
            project,
            config_files,
        } = self
        else {
            return Ok(());
        };
        let file = compose.file.display();
        let message = format!(
            "compose project {project} holds a container created from `{config_files}`, not from `{file}`, \
                 so it is not this workspace's; if the containers are this workspace's after all, remove them by \
                 hand with `docker compose -p {project} down` or `docker rm -f <id>…`; winter runs neither"
        );
        Err(ProviderFailure {
            exit: 1,
            message,
            kind: ProviderFailureKind::ComposeConflict { project },
        })
    }
}

const PORT_BASE: &str = "WINTER_PORT_BASE";
const WORKSPACE_PORT_BASE: &str = "WINTER_WORKSPACE_PORT_BASE";

/// The variable that holds the port band of a scope of `kind` where its status is read.
fn status_port_base(kind: ScopeKind) -> &'static str {
    match kind {
        ScopeKind::Env => PORT_BASE,
        ScopeKind::Workspace => WORKSPACE_PORT_BASE,
    }
}

/// The integer the last entry of `env` named `name` holds.
fn integer_of(env: &LaunchEnvironment, name: &str) -> Option<i64> {
    env.env
        .iter()
        .rfind(|(held, _)| held == name)
        .and_then(|(_, value)| value.parse().ok())
}

/// The environment of a compose call of `compose`: `env`, then the project name, then `WSD_PORT_<NAME>` for each
/// declared service when `env` holds a decimal `WINTER_PORT_BASE`. Each name appears once, with its last value.
fn compose_environment(
    env: &LaunchEnvironment,
    compose: &ComposeScope,
    config: &DockerConfig,
) -> LaunchEnvironment {
    compose_environment_from(env, compose, config, PORT_BASE)
}

/// [`compose_environment`], with the ports counted from the base `base_name` holds.
fn compose_environment_from(
    env: &LaunchEnvironment,
    compose: &ComposeScope,
    config: &DockerConfig,
    base_name: &str,
) -> LaunchEnvironment {
    fn lay(vars: &mut Vec<(String, String)>, name: String, value: String) {
        match vars.iter_mut().find(|(held, _)| *held == name) {
            Some(entry) => entry.1 = value,
            None => vars.push((name, value)),
        }
    }

    let mut vars = Vec::new();
    for (name, value) in &env.env {
        lay(&mut vars, name.clone(), value.clone());
    }
    let project = compose.project.clone();
    lay(&mut vars, "COMPOSE_PROJECT_NAME".to_owned(), project);

    if let Some(base) = integer_of(env, base_name) {
        // Wider than the base, so that no position added to it overflows.
        for (port, service) in (i128::from(base)..).zip(config.services(compose.kind)) {
            let name = format!("WSD_PORT_{}", service.to_uppercase());
            lay(&mut vars, name, port.to_string());
        }
    }
    LaunchEnvironment {
        remove: env.remove.clone(),
        env: vars,
    }
}

/// What a target selects within its scope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Selection {
    /// The whole scope: no service segment, or exactly `*`.
    Whole,
    /// The declared services the segment matches, in declaration order.
    Partial(Vec<String>),
}

impl Selection {
    fn of(segment: Option<&str>, services: &[String]) -> Self {
        match segment {
            None | Some("*") => Self::Whole,
            Some(pattern) => Self::Partial(
                services
                    .iter()
                    .filter(|name| fnmatchcase(name, pattern))
                    .cloned()
                    .collect(),
            ),
        }
    }
}

fn failure(exit: u8, message: String) -> ProviderFailure {
    ProviderFailure::new(exit, message)
}

fn interrupted() -> ProviderFailure {
    failure(1, "interrupted".to_owned())
}

/// The result of a docker call that ended as `ended`; a pending interrupt outweighs how it ended.
fn call_ending(ended: io::Result<Exit>, interrupts: &Interrupts) -> Result<(), ProviderFailure> {
    if interrupts.pending() {
        return Err(interrupted());
    }
    // A code or signal outside the range a process can end with answers 1.
    let status = |number: i32| u8::try_from(number).unwrap_or(1);
    match ended {
        Err(error) => Err(failure(1, format!("docker cannot be started: {error}"))),
        Ok(Exit::Code(0)) => Ok(()),
        Ok(Exit::Code(code)) => Err(failure(
            status(code),
            format!("docker exited with code {code}"),
        )),
        Ok(Exit::Signal(signal)) => Err(failure(
            status(256_i32.saturating_sub(signal)),
            format!("docker was ended by signal {signal}"),
        )),
    }
}

/// Runs a docker call, writing each line of its joined output to stderr as it arrives.
fn stream_to_stderr(
    call: &mut Invocation<'_, '_>,
    docker: &Call<'_>,
) -> Result<(), ProviderFailure> {
    let err = &mut *call.diagnostics.err;
    // `stream` takes neither the shared group nor the interrupt; a stop that never answers true follows the
    // child to its end.
    let ended = call.programs.stream_until(docker, &|| false, &mut |line| {
        diagnostics::notice(err, &String::from_utf8_lossy(line));
    });
    match ended {
        Ok(Ended::Stopped) => Err(interrupted()),
        Ok(Ended::Exit(exit)) => call_ending(Ok(exit), call.interrupts),
        Err(error) => call_ending(Err(error), call.interrupts),
    }
}

/// Hands `run` the call `docker compose -p <project> -f <file> <subcommand…> [services…]`, in the compose
/// environment, with the input, group, and interrupts every compose call of an action has.
fn with_compose_call<'a, 'd, T>(
    call: &mut Invocation<'a, 'd>,
    compose: &ComposeScope,
    environment: &LaunchEnvironment,
    subcommand: &[&str],
    services: &[String],
    run: impl FnOnce(&mut Invocation<'a, 'd>, &Call<'_>) -> T,
) -> T {
    let mut args: Vec<&OsStr> = vec![
        OsStr::new("docker"),
        OsStr::new("compose"),
        OsStr::new("-p"),
        OsStr::new(&compose.project),
        OsStr::new("-f"),
        compose.file.as_os_str(),
    ];
    args.extend(subcommand.iter().map(OsStr::new));
    args.extend(services.iter().map(OsStr::new));
    let env: Vec<(&OsStr, &OsStr)> = environment
        .env
        .iter()
        .map(|(name, value)| (OsStr::new(name), OsStr::new(value)))
        .collect();
    let remove: Vec<&OsStr> = environment.remove.iter().map(OsStr::new).collect();
    let docker = Call {
        program: Program::Argv,
        args: &args,
        cwd: call.root,
        timeout: None,
        env: &env,
        remove: &remove,
        stdin: Stdin::Inherit,
        group: Group::Shared,
        interrupts: Some(call.interrupts),
    };
    run(call, &docker)
}

/// `compose <subcommand…> [services…]`, streamed to stderr.
fn compose_call(
    call: &mut Invocation<'_, '_>,
    compose: &ComposeScope,
    environment: &LaunchEnvironment,
    subcommand: &[&str],
    services: &[String],
) -> Result<(), ProviderFailure> {
    with_compose_call(
        call,
        compose,
        environment,
        subcommand,
        services,
        stream_to_stderr,
    )
}

/// The stdout of a captured docker call that exited 0; the failure of one that exited otherwise carries its
/// stderr, trimmed.
fn captured(
    finished: io::Result<Finished>,
    interrupts: &Interrupts,
) -> Result<Vec<u8>, ProviderFailure> {
    match finished {
        Ok(finished) => match call_ending(Ok(finished.exit), interrupts) {
            Ok(()) => Ok(finished.stdout),
            Err(mut failed) => {
                let stderr = String::from_utf8_lossy(&finished.stderr);
                let stderr = stderr.trim();
                if !interrupts.pending() && !stderr.is_empty() {
                    failed.message = format!("{}: {stderr}", failed.message);
                }
                Err(failed)
            }
        },
        // A call that did not start has no output; its ending is always a failure.
        Err(error) => call_ending(Err(error), interrupts).map(|()| Vec::new()),
    }
}

/// `compose ps --all --no-trunc --format json`: what it wrote to stdout.
fn list_containers(
    call: &mut Invocation<'_, '_>,
    compose: &ComposeScope,
    environment: &LaunchEnvironment,
) -> Result<Vec<u8>, ProviderFailure> {
    let ps = ["ps", "--all", "--no-trunc", "--format", "json"];
    with_compose_call(call, compose, environment, &ps, &[], |call, docker| {
        captured(call.programs.run(docker), call.interrupts)
    })
}

/// The project check: refuses a compose project that holds a container created from another compose file.
/// `docker ps --all --no-trunc --filter label=com.docker.compose.project=P --format <config_files label>`, run
/// on the daemon the compose calls reach.
fn check_ownership(
    call: &mut Invocation<'_, '_>,
    compose: &ComposeScope,
    environment: &LaunchEnvironment,
) -> Result<(), ProviderFailure> {
    let filter = format!("label=com.docker.compose.project={}", compose.project);
    let format = r#"{{json (.Label "com.docker.compose.project.config_files")}}"#;
    let words = [
        "docker",
        "ps",
        "--all",
        "--no-trunc",
        "--filter",
        &filter,
        "--format",
        format,
    ];
    let args: Vec<&OsStr> = words.iter().map(OsStr::new).collect();
    let env: Vec<(&OsStr, &OsStr)> = environment
        .env
        .iter()
        .map(|(name, value)| (OsStr::new(name), OsStr::new(value)))
        .collect();
    let remove: Vec<&OsStr> = environment.remove.iter().map(OsStr::new).collect();
    let docker = Call {
        program: Program::Argv,
        args: &args,
        cwd: call.root,
        timeout: None,
        env: &env,
        remove: &remove,
        stdin: Stdin::Null,
        group: Group::Inherit,
        interrupts: None,
    };
    let stdout = captured(call.programs.run(&docker), call.interrupts)?;
    let Ok(ownership) = project_ownership(&String::from_utf8_lossy(&stdout), compose, call.host)
    else {
        let message = format!(
            "docker ps project check output could not be read for project {}",
            compose.project
        );
        return Err(failure(1, message));
    };
    ownership.require(compose)
}

/// One container of `docker compose ps --all --format json`, as far as this provider reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PsContainer {
    service: Option<String>,
    name: Option<String>,
    id: Option<String>,
    /// Empty when docker names no state.
    state: String,
    health: Option<String>,
    /// The host ports docker reports bound, in first-seen order, each once.
    published: Vec<u16>,
    started_at: Option<String>,
}

impl PsContainer {
    fn read(object: &serde_json::Map<String, Json>) -> Self {
        let text = |value: Option<&Json>| {
            value
                .and_then(Json::as_str)
                .filter(|text| !text.is_empty())
                .map(str::to_owned)
        };
        let health = match object.get("Health") {
            Some(Json::Object(health)) => health.get("Status"),
            health => health,
        };
        let mut published = Vec::new();
        let publishers = object.get("Publishers").and_then(Json::as_array);
        for publisher in publishers.into_iter().flatten() {
            let port = publisher
                .get("PublishedPort")
                .and_then(Json::as_u64)
                .and_then(|port| u16::try_from(port).ok());
            if let Some(port) = port
                && port > 0
                && !published.contains(&port)
            {
                published.push(port);
            }
        }
        Self {
            service: text(object.get("Service")),
            name: text(object.get("Name")),
            id: text(object.get("ID")),
            state: text(object.get("State")).unwrap_or_default(),
            health: text(health),
            published,
            started_at: text(object.get("StartedAt")),
        }
    }

    /// The native startup gate's answer: `running` with health `healthy` or none is ready; `starting`,
    /// `unhealthy`, and any state but `running` are not.
    fn native_ready(&self) -> bool {
        self.state == "running" && matches!(self.health.as_deref(), None | Some("healthy"))
    }

    /// The state and health of the container in a status document.
    fn observed(&self) -> (State, Health) {
        match (self.state.as_str(), self.health.as_deref()) {
            ("running", Some("healthy")) => (State::Running, Health::Healthy),
            ("running", Some("unhealthy")) => (State::Running, Health::Unhealthy),
            // No healthcheck and one still starting alike.
            ("running", _) => (State::Running, Health::Unknown),
            ("exited" | "created" | "dead" | "removing" | "paused", _) => {
                (State::Stopped, Health::Unknown)
            }
            _ => (State::Unknown, Health::Unknown),
        }
    }
}

/// What the stdout of `compose ps` reads as.
#[derive(Debug, Clone, PartialEq, Eq)]
enum PsOutput {
    Containers(Vec<PsContainer>),
    /// There is output and none of it is a container, which says nothing about the project.
    Malformed,
}

/// Reads the stdout of `compose ps`: a JSON array, or one JSON object per line. A line that is no object is
/// skipped, with one warning per call when other lines read as containers.
fn parse_ps(stdout: &str, diagnostics: &mut Diagnostics<'_>) -> PsOutput {
    let stdout = stdout.trim();
    if stdout.is_empty() {
        return PsOutput::Containers(Vec::new());
    }
    // Compose before 2.21 prints one array, `[]` for a project with no container.
    if stdout.starts_with('[')
        && let Ok(Json::Array(items)) = serde_json::from_str(stdout)
    {
        let objects = items.iter().filter_map(Json::as_object);
        return PsOutput::Containers(objects.map(PsContainer::read).collect());
    }
    let mut containers = Vec::new();
    let mut skipped = false;
    for line in stdout
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
    {
        match serde_json::from_str(line) {
            Ok(Json::Object(object)) => containers.push(PsContainer::read(&object)),
            _ => skipped = true,
        }
    }
    if containers.is_empty() {
        return PsOutput::Malformed;
    }
    if skipped {
        let warning = "warning: skipped output of `docker compose ps` that is no container";
        diagnostics::notice(diagnostics.err, warning);
    }
    PsOutput::Containers(containers)
}

/// The native startup gate's settings.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Gate {
    /// `up`'s budget.
    timeout: Duration,
    /// Seconds between polls: any `f64`, NaN and infinity included.
    interval: f64,
}

const POLL_INTERVAL_VARIABLE: &str = "WSD_UP_POLL_INTERVAL";
const DEFAULT_POLL_INTERVAL: f64 = 2.0;
/// The longest the gate sleeps before it looks at the interrupts again.
const INTERRUPT_SLICE: Duration = Duration::from_millis(100);

/// Reads `text` as Python's `float()` does: surrounding whitespace ignored, underscores allowed between
/// digits, NaN and infinity accepted.
fn python_float(text: &str) -> Option<f64> {
    let text = text.trim();
    if text.contains('_') {
        let bytes = text.as_bytes();
        let between_digits = |at: usize| {
            at > 0
                && bytes.get(at + 1).is_some_and(u8::is_ascii_digit)
                && bytes[at - 1].is_ascii_digit()
        };
        if !(0..bytes.len()).all(|at| bytes[at] != b'_' || between_digits(at)) {
            return None;
        }
        return text.replace('_', "").parse().ok();
    }
    text.parse().ok()
}

impl Gate {
    /// The gate of `budget`, with the interval from the call's launch environment, else the process
    /// environment.
    fn of(
        budget: Duration,
        env: &LaunchEnvironment,
        snapshot: &crate::process::ProcessEnv,
    ) -> Result<Self, ProviderFailure> {
        let from_call = env
            .env
            .iter()
            .rev()
            .find(|(name, _)| name == POLL_INTERVAL_VARIABLE)
            .map(|(_, value)| value.clone());
        let raw = match from_call {
            Some(value) => Some(value),
            None => match snapshot.get(POLL_INTERVAL_VARIABLE) {
                None => None,
                Some(value) => Some(value.to_str().map(str::to_owned).ok_or_else(|| {
                    failure(
                        1,
                        format!("{POLL_INTERVAL_VARIABLE} is not a number of seconds"),
                    )
                })?),
            },
        };
        let interval = match raw {
            None => DEFAULT_POLL_INTERVAL,
            Some(raw) => python_float(&raw).ok_or_else(|| {
                failure(
                    1,
                    format!("{POLL_INTERVAL_VARIABLE} is not a number of seconds: {raw:?}"),
                )
            })?,
        };
        Ok(Self {
            timeout: budget,
            interval,
        })
    }

    /// How long to wait with `left` of the budget: `min(interval, left)` as Python's `min` answers it.
    fn wait(&self, left: Duration) -> Result<Duration, ProviderFailure> {
        let seconds = if left.as_secs_f64() < self.interval {
            left.as_secs_f64()
        } else {
            self.interval
        };
        Duration::try_from_secs_f64(seconds).map_err(|_| {
            failure(
                1,
                format!("cannot wait {seconds} seconds between readiness polls"),
            )
        })
    }
}

/// One readiness poll: whether it is ready and, when it is not, why.
struct Poll {
    ready: bool,
    cause: String,
}

/// Reads the stdout of a poll against the covered services `covered`.
fn judge(finished: &Finished, covered: &[String], diagnostics: &mut Diagnostics<'_>) -> Poll {
    let stdout = String::from_utf8_lossy(&finished.stdout);
    let (ready, cause) = match parse_ps(&stdout, diagnostics) {
        PsOutput::Malformed => (false, "compose ps output could not be read".to_owned()),
        PsOutput::Containers(containers) => {
            let mut cause = None;
            for service in covered {
                let mut held = containers
                    .iter()
                    .filter(|container| container.service.as_deref() == Some(service));
                let reason = match held.clone().next() {
                    None => Some(format!("{service}: no container")),
                    Some(_) => held
                        .find(|container| !container.native_ready())
                        .map(|container| {
                            let name = container.name.as_deref().or(container.id.as_deref());
                            format!("{service}: {} is not ready", name.unwrap_or("a container"))
                        }),
                };
                if reason.is_some() {
                    cause = reason;
                    break;
                }
            }
            (cause.is_none(), cause.unwrap_or_default())
        }
    };
    if ready || finished.exit == Exit::Code(0) {
        return Poll { ready, cause };
    }
    // A poll that failed says why before what its stdout held.
    let mut message = match finished.exit {
        Exit::Code(code) => format!("docker exited with code {code}"),
        Exit::Signal(signal) => format!("docker was ended by signal {signal}"),
    };
    let stderr = String::from_utf8_lossy(&finished.stderr);
    let stderr = stderr.trim();
    if !stderr.is_empty() {
        message = format!("{message}: {stderr}");
    }
    Poll {
        ready,
        cause: message,
    }
}

/// Sleeps `wait` through the host, looking at the interrupts at most [`INTERRUPT_SLICE`] apart.
fn sleep_until_interrupted(
    host: &dyn ProviderHost,
    interrupts: &Interrupts,
    wait: Duration,
) -> Result<(), ProviderFailure> {
    let mut left = wait;
    while !left.is_zero() {
        if interrupts.pending() {
            break;
        }
        let slice = left.min(INTERRUPT_SLICE);
        host.sleep(slice);
        left -= slice;
    }
    if interrupts.pending() {
        return Err(interrupted());
    }
    Ok(())
}

/// Waits for every covered service of a started project to be ready, polling `compose ps` until the gate's
/// budget is spent; at least one poll always runs.
fn wait_until_ready(
    call: &mut Invocation<'_, '_>,
    compose: &ComposeScope,
    environment: &LaunchEnvironment,
    gate: &Gate,
    covered: &[String],
) -> Result<(), ProviderFailure> {
    let ps = ["ps", "--all", "--format", "json"];
    let deadline = call.host.monotonic().saturating_add(gate.timeout);
    loop {
        let finished = with_compose_call(call, compose, environment, &ps, &[], |call, docker| {
            call.programs.run(docker)
        });
        let finished = match finished {
            Ok(finished) => finished,
            Err(error) => return call_ending(Err(error), call.interrupts),
        };
        if call.interrupts.pending() {
            return Err(interrupted());
        }
        let poll = judge(&finished, covered, call.diagnostics);
        let covering = covered.join(", ");
        if poll.ready {
            let note = format!(
                "{}: {covering} ready; the services compose started as their dependencies were not covered",
                compose.project
            );
            diagnostics::notice(call.diagnostics.err, &note);
            return Ok(());
        }
        let left = deadline.saturating_sub(call.host.monotonic());
        if left.is_zero() {
            return Err(failure(
                1,
                format!(
                    "{}: not ready after {}s: {covering}: {}",
                    compose.project,
                    gate.timeout.as_secs_f64(),
                    poll.cause
                ),
            ));
        }
        let wait = gate.wait(left)?;
        sleep_until_interrupted(call.host, call.interrupts, wait)?;
    }
}

/// The entries of the declared services in declaration order, then of each undeclared service of `containers`
/// in first-seen order, those `segment` selects: one per container, or one stopped entry for a declared service
/// with none. Each selected undeclared service is warned of.
fn service_entries(
    declared: &[String],
    containers: &[PsContainer],
    segment: Option<&str>,
    project: &str,
    diagnostics: &mut Diagnostics<'_>,
) -> Vec<ServiceStatus> {
    let mut names: Vec<&str> = declared.iter().map(String::as_str).collect();
    for name in containers.iter().filter_map(|held| held.service.as_deref()) {
        if !names.contains(&name) {
            names.push(name);
        }
    }
    let mut entries = Vec::new();
    for (position, name) in names.into_iter().enumerate() {
        if segment.is_some_and(|pattern| !fnmatchcase(name, pattern)) {
            continue;
        }
        if position >= declared.len() {
            let warning = format!(
                "warning: service {name:?} of compose project {project} is not declared in config.toml, so no \
                 target selects it and no gate covers it"
            );
            diagnostics::notice(diagnostics.err, &warning);
        }
        let before = entries.len();
        let replicas = containers
            .iter()
            .filter(|held| held.service.as_deref() == Some(name));
        entries.extend(replicas.map(|container| {
            let (state, health) = container.observed();
            ServiceStatus {
                runtime_id: container
                    .id
                    .clone()
                    .filter(|id| id.len() == 64 && id.bytes().all(|byte| byte.is_ascii_hexdigit())),
                name: name.to_owned(),
                state,
                health,
                ports: container.published.clone(),
                handle: container.name.clone().or_else(|| container.id.clone()),
                log_path: None,
                since: container.started_at.clone(),
            }
        }));
        if entries.len() == before {
            entries.push(absent(name));
        }
    }
    entries
}

/// The entry of a declared service with no container.
fn absent(name: &str) -> ServiceStatus {
    ServiceStatus {
        runtime_id: None,
        name: name.to_owned(),
        state: State::Stopped,
        health: Health::Unknown,
        ports: Vec::new(),
        handle: None,
        log_path: None,
        since: None,
    }
}

/// The status document of one scope.
fn status_document(
    scope: &str,
    port_base: Option<i64>,
    services: Vec<ServiceStatus>,
) -> StatusDocument {
    StatusDocument {
        envs: vec![EnvStatus {
            ownership: Default::default(),
            env: scope.to_owned(),
            session: None,
            port_base,
            services,
        }],
    }
}

/// Why `config.toml` cannot be used.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub(crate) enum ConfigFault {
    #[error("cannot be read: {cause}")]
    Read { cause: String },
    #[error("is not valid TOML: {cause}")]
    Toml { cause: String },
    #[error(
        "`compose_file` is no longer read; name the compose files with `environment_compose_file` and \
         `workspace_compose_file`"
    )]
    LegacyComposeFile,
    #[error("`{key}` must be a string")]
    NotString { key: &'static str },
    #[error(
        "`environment_compose_file` and `workspace_compose_file` both name {}; each scope needs its own file",
        path.display()
    )]
    SameComposeFile { path: PathBuf },
    #[error("`service` must be an array of tables, written as `[[service]]`")]
    ServiceNotTableList,
    /// `index` counts from 0.
    #[error("`[[service]]` entry {} needs a `name` that is a non-empty string", index + 1)]
    MissingName { index: usize },
    #[error("service {name:?}: `scope` must be \"project\" or \"workspace\"")]
    InvalidScope { name: String },
    #[error("service {name:?} is declared more than once")]
    DuplicateName { name: String },
    #[error(
        "service {name:?}: in uppercase, the name of a service of scope \"project\" may hold only `A-Z`, \
         `0-9`, and `_`"
    )]
    PortName { name: String },
    #[error("services {first:?} and {second:?} have the same name in uppercase")]
    PortNameCollision { first: String, second: String },
    /// `position` counts from 0 among the services of scope `project`.
    #[error(
        "service {name:?} is at position {position} of the services of scope \"project\", counted from 0, \
         past the port band of `ports_per_env = {ports_per_env}`"
    )]
    BandCapacity {
        name: String,
        position: usize,
        ports_per_env: i64,
    },
}

const PROJECT_PREFIX: &str = "project_prefix";
const ENVIRONMENT_COMPOSE_FILE: &str = "environment_compose_file";
const WORKSPACE_COMPOSE_FILE: &str = "workspace_compose_file";
const LEGACY_COMPOSE_FILE: &str = "compose_file";

/// The keys `config.toml` defines at its top level.
const KEYS: [&str; 4] = [
    PROJECT_PREFIX,
    ENVIRONMENT_COMPOSE_FILE,
    WORKSPACE_COMPOSE_FILE,
    "service",
];

/// The keys a `[[service]]` table defines.
const SERVICE_KEYS: [&str; 2] = ["name", "scope"];

fn config_path(root: &Path) -> PathBuf {
    let [current, _] = provider_configs(root, Backend::Docker.name());
    current
}

/// Reads and checks `config.toml`, warning of each key it does not define once every check has passed.
fn load(call: &mut Invocation<'_, '_>) -> Result<DockerConfig, ConfigFault> {
    let path = config_path(call.root);
    let bytes = match call.files.read(&path) {
        Ok(Some(bytes)) => bytes,
        Ok(None) => {
            let cause = std::io::Error::from(std::io::ErrorKind::NotFound).to_string();
            return Err(ConfigFault::Read { cause });
        }
        Err(error) => {
            let cause = error.to_string();
            return Err(ConfigFault::Read { cause });
        }
    };
    let table: Table = toml::from_slice(&bytes).map_err(|error| ConfigFault::Toml {
        cause: error.to_string(),
    })?;
    if table.contains_key(LEGACY_COMPOSE_FILE) {
        return Err(ConfigFault::LegacyComposeFile);
    }

    let directory = path.parent().unwrap_or(&path);
    let mut config = DockerConfig {
        project_prefix: project_prefix(&table),
        environment_compose_file: compose_file(&table, ENVIRONMENT_COMPOSE_FILE, directory)?,
        workspace_compose_file: compose_file(&table, WORKSPACE_COMPOSE_FILE, directory)?,
        env_services: Vec::new(),
        workspace_services: Vec::new(),
    };
    if let Some(file) = &config.environment_compose_file
        && config.workspace_compose_file.as_ref() == Some(file)
    {
        return Err(ConfigFault::SameComposeFile { path: file.clone() });
    }

    let services = service_tables(&table)?;
    let mut names = BTreeSet::new();
    for (index, service) in services.iter().enumerate() {
        let name = match service.get("name") {
            Some(Value::String(name)) if !name.is_empty() => name,
            _ => return Err(ConfigFault::MissingName { index }),
        };
        let declared = match service.get("scope") {
            None => &mut config.env_services,
            Some(Value::String(scope)) if scope == "project" => &mut config.env_services,
            Some(Value::String(scope)) if scope == "workspace" => &mut config.workspace_services,
            Some(_) => return Err(ConfigFault::InvalidScope { name: name.clone() }),
        };
        if !names.insert(name) {
            return Err(ConfigFault::DuplicateName { name: name.clone() });
        }
        declared.push(name.clone());
    }
    check_ports(&config.env_services, call.ports_per_env)?;

    let top = table.keys().filter(|key| !KEYS.contains(&key.as_str()));
    let nested = services.iter().flat_map(|service| {
        service
            .keys()
            .filter(|key| !SERVICE_KEYS.contains(&key.as_str()))
    });
    let unknown = top
        .map(|key| (key, ""))
        .chain(nested.map(|key| (key, " in `[[service]]`")));
    for (key, place) in unknown {
        let line = format!(
            "warning: {}: unknown key {key:?}{place} is ignored",
            path.display()
        );
        diagnostics::notice(call.diagnostics.err, &line);
    }
    Ok(config)
}

/// The prefix `project_prefix` names: a string as written, any other value as TOML displays it, or `None` when
/// the key is absent or an empty form.
fn project_prefix(table: &Table) -> Option<String> {
    match table.get(PROJECT_PREFIX) {
        None => None,
        Some(value) if is_empty_form(value) => None,
        Some(Value::String(prefix)) => Some(prefix.clone()),
        Some(value) => Some(value.to_string()),
    }
}

/// The compose file `key` names, or `None` when it is absent or an empty form.
fn compose_file(
    table: &Table,
    key: &'static str,
    directory: &Path,
) -> Result<Option<PathBuf>, ConfigFault> {
    match table.get(key) {
        None => Ok(None),
        Some(value) if is_empty_form(value) => Ok(None),
        Some(Value::String(file)) => Ok(Some(without_dot_parts(&directory.join(file)))),
        Some(_) => Err(ConfigFault::NotString { key }),
    }
}

/// The `[[service]]` tables, in declaration order.
fn service_tables(table: &Table) -> Result<Vec<&Table>, ConfigFault> {
    let services = match table.get("service") {
        None => return Ok(Vec::new()),
        Some(Value::Array(services)) => services,
        Some(_) => return Err(ConfigFault::ServiceNotTableList),
    };
    services
        .iter()
        .map(|service| service.as_table().ok_or(ConfigFault::ServiceNotTableList))
        .collect()
}

/// Refuses a feature service whose port could not be named or would fall outside the band of its scope.
fn check_ports(services: &[String], ports_per_env: i64) -> Result<(), ConfigFault> {
    let mut earlier: Vec<(String, &String)> = Vec::new();
    for (position, name) in services.iter().enumerate() {
        let upper = name.to_uppercase();
        let allowed = |c: char| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_';
        if !upper.chars().all(allowed) {
            return Err(ConfigFault::PortName { name: name.clone() });
        }
        if let Some((_, first)) = earlier.iter().find(|(held, _)| *held == upper) {
            return Err(ConfigFault::PortNameCollision {
                first: (*first).clone(),
                second: name.clone(),
            });
        }
        if i64::try_from(position).map_or(true, |position| position >= ports_per_env) {
            return Err(ConfigFault::BandCapacity {
                name: name.clone(),
                position,
                ports_per_env,
            });
        }
        earlier.push((upper, name));
    }
    Ok(())
}

/// The failure every action answers for `fault`.
fn load_failure(root: &Path, fault: &ConfigFault) -> ProviderFailure {
    ProviderFailure {
        kind: crate::services::provider::ProviderFailureKind::Other,
        exit: 1,
        message: format!("{}: {fault}", config_path(root).display()),
    }
}

/// Runs `docker` with `args` for a doctor check: its stdout when it exits 0, else why it did not, which is the
/// first line of its stderr, else of its stdout, or the cause it could not be started with.
fn probe(call: &Invocation<'_, '_>, args: &[&str]) -> Result<String, String> {
    let words: Vec<&OsStr> = std::iter::once("docker")
        .chain(args.iter().copied())
        .map(OsStr::new)
        .collect();
    let finished = call
        .programs
        .run(&helper_call(&words, call.root))
        .map_err(|error| error.to_string())?;
    if finished.exit == Exit::Code(0) {
        return Ok(String::from_utf8_lossy(&finished.stdout).into_owned());
    }
    let output = if finished.stderr.is_empty() {
        finished.stdout
    } else {
        finished.stderr
    };
    let output = String::from_utf8_lossy(&output);
    Err(output.lines().next().unwrap_or_default().to_owned())
}

/// Whether the docker daemon answers the user.
fn daemon_check(call: &Invocation<'_, '_>) -> DoctorCheck {
    let (status, message, remediation) = match probe(call, &["info"]) {
        Ok(_) => (
            CheckStatus::Pass,
            "docker daemon is reachable".to_owned(),
            None,
        ),
        Err(cause) => (
            CheckStatus::Fail,
            format!("docker daemon is not reachable: {cause}"),
            Some(
                "Start the docker daemon, or check permissions on its socket (e.g. your user's \
                 membership of the docker group).",
            ),
        ),
    };
    DoctorCheck {
        name: "docker daemon",
        status,
        message: Some(message),
        remediation: remediation.map(str::to_owned),
    }
}

/// Whether `docker compose` is there.
fn compose_check(call: &Invocation<'_, '_>) -> DoctorCheck {
    let (status, message, remediation) = match probe(call, &["compose", "version"]) {
        Ok(version) => (CheckStatus::Pass, version.trim().to_owned(), None),
        Err(cause) => (
            CheckStatus::Fail,
            format!("docker compose v2 not available: {cause}"),
            Some("Install the Docker Compose v2 plugin, or Docker Desktop."),
        ),
    };
    DoctorCheck {
        name: "docker compose v2",
        status,
        message: Some(message),
        remediation: remediation.map(str::to_owned),
    }
}

/// One container the containers call answered.
#[derive(Debug, PartialEq, Eq)]
struct Collected {
    id: String,
    /// The compose container number, `None` when it is empty or no integer.
    number: Option<i64>,
    /// The JSON string line of the `config_files` label.
    label: String,
}

/// The containers of `<id> <number> <label>` lines, ordered by number ascending with a missing or non-integer
/// number last in output order; `Err` for a line that does not read so.
fn parse_containers(stdout: &str) -> Result<Vec<Collected>, ()> {
    let mut found = Vec::new();
    for line in stdout.lines().filter(|line| !line.trim().is_empty()) {
        let mut parts = line.trim().splitn(3, ' ');
        let (Some(id), Some(number), Some(label)) = (parts.next(), parts.next(), parts.next())
        else {
            return Err(());
        };
        if id.is_empty() || serde_json::from_str::<String>(label).is_err() {
            return Err(());
        }
        found.push(Collected {
            id: id.to_owned(),
            number: number.parse().ok(),
            label: label.to_owned(),
        });
    }
    found.sort_by_key(|container| (container.number.is_none(), container.number));
    Ok(found)
}

/// The containers of `service` in the project of `compose`, the one-off ones left out, by their compose labels.
/// Runs with no scope environment, on the daemon every such call reaches.
fn collect_containers(
    call: &mut Invocation<'_, '_>,
    compose: &ComposeScope,
    service: &str,
) -> Result<Vec<Collected>, ProviderFailure> {
    let project = format!("label=com.docker.compose.project={}", compose.project);
    let service = format!("label=com.docker.compose.service={service}");
    let format = r#"{{.ID}} {{.Label "com.docker.compose.container-number"}} {{json (.Label "com.docker.compose.project.config_files")}}"#;
    let words = [
        "docker",
        "ps",
        "--all",
        "--no-trunc",
        "--filter",
        &project,
        "--filter",
        &service,
        "--filter",
        "label=com.docker.compose.oneoff=False",
        "--format",
        format,
    ];
    let args: Vec<&OsStr> = words.iter().map(OsStr::new).collect();
    let docker = helper_call(&args, call.root);
    let stdout = captured(call.programs.run(&docker), call.interrupts)?;
    parse_containers(&String::from_utf8_lossy(&stdout)).map_err(|()| {
        failure(
            1,
            format!(
                "docker ps containers output could not be read for project {}",
                compose.project
            ),
        )
    })
}

/// `docker restart ID…`, streamed to stderr, with the input, group, and interrupts of an action's call.
fn restart_containers(call: &mut Invocation<'_, '_>, ids: &[&str]) -> Result<(), ProviderFailure> {
    let words: Vec<&OsStr> = ["docker", "restart"]
        .into_iter()
        .chain(ids.iter().copied())
        .map(OsStr::new)
        .collect();
    let docker = Call {
        stdin: Stdin::Inherit,
        group: Group::Shared,
        interrupts: Some(call.interrupts),
        ..helper_call(&words, call.root)
    };
    stream_to_stderr(call, &docker)
}

/// The `(scope, service)` pairs `patterns` select, each scope in its first appearance, its services in
/// declaration order; `Err` names the patterns whose scope segment holds a wildcard.
fn restart_pairs(
    config: &DockerConfig,
    patterns: &[String],
) -> Result<Vec<(String, String)>, Vec<String>> {
    let split = |pattern: &'_ String| match pattern.split_once('/') {
        Some((scope, service)) => (scope.to_owned(), service.to_owned()),
        None => (pattern.clone(), "*".to_owned()),
    };
    let wild: Vec<String> = patterns
        .iter()
        .filter(|pattern| split(pattern).0.contains(['*', '?', '[']))
        .cloned()
        .collect();
    if !wild.is_empty() {
        return Err(wild);
    }
    let split: Vec<(String, String)> = patterns.iter().map(split).collect();
    let mut scopes: Vec<&String> = Vec::new();
    for (scope, _) in &split {
        if !scopes.contains(&scope) {
            scopes.push(scope);
        }
    }
    let mut pairs = Vec::new();
    for scope in scopes {
        for name in config.services(ScopeKind::of(scope)) {
            let selected = split
                .iter()
                .any(|(held, glob)| held == scope && fnmatchcase(name, glob));
            if selected {
                pairs.push((scope.clone(), name.clone()));
            }
        }
    }
    Ok(pairs)
}

/// The pairs `patterns` select for `action`, or the refusal: no prefix, a wildcard scope, or no match.
fn selected_pairs(
    call: &Invocation<'_, '_>,
    config: &DockerConfig,
    patterns: &[String],
    action: &str,
) -> Result<Vec<(String, String)>, ProviderFailure> {
    let prefix = config
        .project_prefix
        .as_deref()
        .unwrap_or(call.service_prefix);
    if prefix.is_empty() {
        return Err(failure(1, Precondition::NoPrefix.to_string()));
    }
    match restart_pairs(config, patterns) {
        Ok(pairs) if pairs.is_empty() => {
            let message = format!("no service matched {}", patterns.join(" "));
            Err(failure(1, message))
        }
        Ok(pairs) => Ok(pairs),
        Err(wild) => {
            let message = format!(
                "the scope of a {action} pattern is no glob: {}",
                wild.join(" ")
            );
            Err(failure(1, message))
        }
    }
}

/// A pair with its compose scope and the containers collected for it.
type CollectedPair = (String, String, ComposeScope, Vec<Collected>);

/// The containers of every pair, each pair's failure noted on stderr, with the largest failure code and the
/// failures named by pair; `Err` for an interrupt, or when a collected container belongs to another workspace's
/// compose file, in which case `nothing` is what the call then does not do.
fn collect_pairs(
    call: &mut Invocation<'_, '_>,
    config: &DockerConfig,
    pairs: Vec<(String, String)>,
    nothing: &str,
) -> Result<(Vec<CollectedPair>, u8, Vec<String>), ProviderFailure> {
    let mut code = 0_u8;
    let mut failures = Vec::new();
    let mut collected = Vec::new();
    for (scope, service) in pairs {
        let compose = compose_scope(config, call.service_prefix, &scope, call.host)
            .map_err(|precondition| failure(1, precondition.to_string()));
        let found = compose.and_then(|compose| {
            collect_containers(call, &compose, &service).map(|found| (compose, found))
        });
        match found {
            Ok((compose, found)) => collected.push((scope, service, compose, found)),
            Err(_) if call.interrupts.pending() => return Err(interrupted()),
            Err(failed) => {
                let note = format!("{scope}/{service}: {}", failed.message);
                diagnostics::notice(call.diagnostics.err, &note);
                failures.push(note);
                code = code.max(failed.exit);
            }
        }
    }

    let mut foreign = Vec::new();
    for (_, _, compose, found) in &collected {
        let labels: Vec<&str> = found.iter().map(|c| c.label.as_str()).collect();
        // Every label was read as a JSON string when the line was.
        if let Ok(Ownership::Foreign { project, .. }) =
            project_ownership(&labels.join("\n"), compose, call.host)
            && !foreign.contains(&project)
        {
            foreign.push(project);
        }
    }
    if !foreign.is_empty() {
        let message = format!(
            "compose project {} holds a container created from another compose file, so it is not \
             this workspace's; {nothing}",
            foreign.join(", ")
        );
        return Err(failure(1, message));
    }
    Ok((collected, code, failures))
}

/// How one `docker logs` reader ended.
#[derive(Debug, PartialEq, Eq)]
enum Reading {
    /// An interrupt or the closed sink ended it, or ended the call: no code, and no later reader.
    Stopped,
    /// It ended with this code, 0 for success, and the cause of a failure.
    Done(u8, String),
}

/// `timestamp` as RFC 3339 in UTC with nanoseconds, the form `docker logs --since` and `--until` take.
fn docker_time(timestamp: OffsetDateTime) -> String {
    let utc = timestamp.to_offset(UtcOffset::UTC);
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:09}Z",
        utc.year(),
        u8::from(utc.month()),
        utc.day(),
        utc.hour(),
        utc.minute(),
        utc.second(),
        utc.nanosecond()
    )
}

/// The record of one output line of a reader of `scope`/`service`: lossy UTF-8, a leading RFC 3339 UTC
/// timestamp read as `ts` and the rest as `msg`, any other line whole with no `ts`.
fn log_record(line: &[u8], scope: &str, service: &str) -> LogRecord {
    static STAMPED: LazyLock<fancy_regex::Regex> = LazyLock::new(|| {
        fancy_regex::Regex::new(r"^(\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(\.\d+)?Z)\s+(.*)$")
            .expect("the timestamp pattern is valid")
    });
    let text = String::from_utf8_lossy(line);
    let stamped = STAMPED.captures(&text).ok().flatten().and_then(|found| {
        let ts = OffsetDateTime::parse(found.get(1)?.as_str(), &Rfc3339).ok()?;
        Some((ts, found.get(3)?.as_str().to_owned()))
    });
    let (ts, msg) = match stamped {
        Some((ts, msg)) => (Some(ts), msg),
        None => (None, text.into_owned()),
    };
    LogRecord {
        ts,
        env: scope.to_owned(),
        svc: service.to_owned(),
        msg,
    }
}

/// What a log reader runs through, shared by the readers of a follow.
#[derive(Clone, Copy)]
struct Ports<'a> {
    programs: &'a dyn RunPrograms,
    interrupts: &'a Interrupts,
    root: &'a Path,
}

/// Reads container `id` of `pair`: `docker logs --timestamps --tail <N|all> [--since T] [--until T] [--follow] ID`,
/// handing each record to `emit` until it answers `Closed`, which sets `closed`; the reader stops, like on an
/// interrupt, once `closed` is set, whoever sets it.
fn read_logs(
    ports: Ports<'_>,
    options: &LogOptions,
    id: &str,
    pair: (&str, &str),
    closed: &AtomicBool,
    emit: &mut dyn FnMut(LogRecord) -> Result<(), Closed>,
) -> Reading {
    let tail = match options.tail {
        Tail::Last(count) => count.to_string(),
        Tail::All => "all".to_owned(),
    };
    let mut words: Vec<String> = ["docker", "logs", "--timestamps", "--tail"]
        .map(str::to_owned)
        .into();
    words.push(tail);
    for (flag, bound) in [("--since", options.since), ("--until", options.until)] {
        if let Some(bound) = bound {
            words.push(flag.to_owned());
            words.push(docker_time(bound));
        }
    }
    if options.follow {
        words.push("--follow".to_owned());
    }
    words.push(id.to_owned());
    let args: Vec<&OsStr> = words.iter().map(OsStr::new).collect();
    let Ports {
        programs,
        interrupts,
        root,
    } = ports;
    let docker = Call {
        group: Group::Own,
        ..helper_call(&args, root)
    };
    let stop = || closed.load(Ordering::Relaxed) || interrupts.pending();
    let ended = programs.stream_until(&docker, &stop, &mut |line| {
        if closed.load(Ordering::Relaxed) {
            return;
        }
        if emit(log_record(line, pair.0, pair.1)).is_err() {
            closed.store(true, Ordering::Relaxed);
        }
    });
    match ended {
        Ok(Ended::Stopped) => Reading::Stopped,
        _ if interrupts.pending() => Reading::Stopped,
        Err(error) => Reading::Done(1, format!("docker cannot be started: {error}")),
        Ok(Ended::Exit(Exit::Code(0))) => Reading::Done(0, String::new()),
        Ok(Ended::Exit(Exit::Code(code))) => Reading::Done(
            u8::try_from(code).unwrap_or(1),
            format!("docker exited with code {code}"),
        ),
        Ok(Ended::Exit(Exit::Signal(signal))) => Reading::Done(
            u8::try_from(256_i32.saturating_sub(signal)).unwrap_or(1),
            format!("docker was ended by signal {signal}"),
        ),
    }
}

/// How many records the follow channel holds before a reader waits for the calling thread.
const FOLLOW_CHANNEL_BOUND: usize = 256;

/// Follows every container of `readers` at once: each reader runs on its own scoped thread and sends its records
/// into one bounded channel, which this thread alone drains into `sink`, in arrival order. A closed sink or an
/// interrupt ends every reader: the receiver is dropped first, so a reader blocked on a full channel fails its
/// send and is stopped like the rest, and every thread is joined before this returns. A reader that ends by
/// itself ends only its own stream. The answer holds each reader's non-zero ending, in reader order.
fn follow_logs(
    call: &Invocation<'_, '_>,
    options: &LogOptions,
    readers: &[(&str, &str, &str)],
    sink: &mut dyn LogSink,
) -> Vec<(usize, Reading)> {
    let ports = Ports {
        programs: call.programs,
        interrupts: call.interrupts,
        root: call.root,
    };
    let (sender, receiver) = mpsc::sync_channel::<LogRecord>(FOLLOW_CHANNEL_BOUND);
    let closed = AtomicBool::new(false);
    let closed = &closed;
    thread::scope(|scope| {
        let handles: Vec<_> = readers
            .iter()
            .map(|&(env, service, id)| {
                let sender = sender.clone();
                scope.spawn(move || {
                    read_logs(ports, options, id, (env, service), closed, &mut |record| {
                        sender.send(record).map_err(|_| Closed)
                    })
                })
            })
            .collect();
        drop(sender);
        for record in &receiver {
            if sink.record(record).is_err() {
                break;
            }
        }
        closed.store(true, Ordering::Relaxed);
        drop(receiver);
        handles
            .into_iter()
            .enumerate()
            .map(|(index, handle)| (index, handle.join().expect("a log reader does not panic")))
            .collect()
    })
}

impl Docker {
    fn config(&self, call: &mut Invocation<'_, '_>) -> Result<&DockerConfig, ProviderFailure> {
        self.config
            .get_or_init(|| load(call))
            .as_ref()
            .map_err(|fault| load_failure(call.root, fault))
    }
}

impl ServiceProvider for Docker {
    fn backend(&self) -> Backend {
        Backend::Docker
    }

    fn inspect_runtime(
        &self,
        _: &mut Invocation<'_, '_>,
        _: &str,
        _: Option<i64>,
    ) -> Result<Vec<super::provider::RuntimeService>, super::provider::RuntimeUnavailable> {
        Err(super::provider::RuntimeUnavailable(
            "Docker status requires loading the Compose project",
        ))
    }

    fn declared(&self, call: &mut Invocation<'_, '_>) -> Result<Vec<Declared>, ProviderFailure> {
        let config = self.config(call)?;
        let of = |names: &[String], scope: DeclaredScope| {
            let declare = move |name: &String| Declared {
                name: name.clone(),
                scope,
            };
            names.iter().map(declare).collect::<Vec<_>>()
        };
        let mut declared = of(&config.workspace_services, DeclaredScope::Workspace);
        declared.extend(of(&config.env_services, DeclaredScope::Env));
        Ok(declared)
    }

    fn up(
        &self,
        call: &mut Invocation<'_, '_>,
        target: &Target,
        env: &LaunchEnvironment,
        budget: Duration,
    ) -> Result<(), ProviderFailure> {
        let gate = Gate::of(budget, env, call.snapshot)?;
        let config = self.config(call)?;
        let scope = target.scope.as_str();
        let declared = config.services(ScopeKind::of(scope));
        // Ahead of the prefix and the file: a scope with nothing declared starts nothing whatever they are.
        if declared.is_empty() {
            let note = format!("no {scope} services declared, nothing started");
            diagnostics::notice(call.diagnostics.err, &note);
            return Ok(());
        }
        let compose = compose_scope(config, call.service_prefix, scope, call.host)
            .map_err(|precondition| failure(1, precondition.to_string()))?;
        let segment = target.service.as_deref();
        let services = match Selection::of(segment, declared) {
            Selection::Whole => Vec::new(),
            Selection::Partial(services) if services.is_empty() => {
                let pattern = segment.unwrap_or_default();
                let note = format!("no service matched {scope}/{pattern}, nothing started");
                diagnostics::notice(call.diagnostics.err, &note);
                return Ok(());
            }
            Selection::Partial(services) => services,
        };
        // Only a call that starts something checks the project, and it does so before it reports.
        let environment = compose_environment(env, &compose, config);
        check_ownership(call, &compose, &environment)?;
        if !services.is_empty() {
            let note = format!(
                "starting {} in project {}",
                services.join(", "),
                compose.project
            );
            diagnostics::notice(call.diagnostics.err, &note);
        }
        compose_call(call, &compose, &environment, &["up", "-d"], &services)?;
        let covered = if services.is_empty() {
            declared
        } else {
            &services[..]
        };
        wait_until_ready(call, &compose, &environment, &gate, covered)
    }

    fn down(
        &self,
        call: &mut Invocation<'_, '_>,
        target: &Target,
        env: &LaunchEnvironment,
    ) -> Result<(), ProviderFailure> {
        let config = self.config(call)?;
        let scope = target.scope.as_str();
        // A scope with a file and no declared service has an identity: an earlier `up` may have started the
        // file's services.
        let compose = match compose_scope(config, call.service_prefix, scope, call.host) {
            Err(Precondition::Empty) => {
                let note = format!("no {scope} services declared, nothing stopped");
                diagnostics::notice(call.diagnostics.err, &note);
                return Ok(());
            }
            compose => compose.map_err(|precondition| failure(1, precondition.to_string()))?,
        };
        let environment = compose_environment(env, &compose, config);
        check_ownership(call, &compose, &environment)?;
        let segment = target.service.as_deref();
        match Selection::of(segment, config.services(compose.kind)) {
            // No flag, so every volume stays.
            Selection::Whole => compose_call(call, &compose, &environment, &["down"], &[]),
            Selection::Partial(services) if services.is_empty() => {
                let pattern = segment.unwrap_or_default();
                let note = format!("no service matched {scope}/{pattern}, nothing stopped");
                diagnostics::notice(call.diagnostics.err, &note);
                Ok(())
            }
            // Not `compose down`, which would also remove the project's network.
            Selection::Partial(services) => {
                compose_call(call, &compose, &environment, &["stop"], &services)?;
                compose_call(call, &compose, &environment, &["rm", "-f"], &services)
            }
        }
    }

    fn status(
        &self,
        call: &mut Invocation<'_, '_>,
        target: &Target,
        env: &LaunchEnvironment,
    ) -> Result<StatusDocument, ProviderFailure> {
        let config = self.config(call)?;
        let scope = target.scope.as_str();
        let compose = match compose_scope(config, call.service_prefix, scope, call.host) {
            Err(Precondition::Empty) => return Ok(status_document(scope, None, Vec::new())),
            compose => compose.map_err(|precondition| failure(1, precondition.to_string()))?,
        };
        let base_name = status_port_base(compose.kind);
        let environment = compose_environment_from(env, &compose, config, base_name);
        check_ownership(call, &compose, &environment)?;
        let stdout = list_containers(call, &compose, &environment)?;
        let stdout = String::from_utf8_lossy(&stdout);
        let PsOutput::Containers(containers) = parse_ps(&stdout, call.diagnostics) else {
            let message = format!(
                "compose ps output could not be read for project {}",
                compose.project
            );
            return Err(failure(1, message));
        };
        let services = service_entries(
            config.services(compose.kind),
            &containers,
            target.service.as_deref(),
            &compose.project,
            call.diagnostics,
        );
        Ok(status_document(scope, integer_of(env, base_name), services))
    }

    fn restart(
        &self,
        call: &mut Invocation<'_, '_>,
        patterns: &[String],
    ) -> Result<(), ProviderFailure> {
        let config = self.config(call)?;
        let pairs = selected_pairs(call, config, patterns, "restart")?;
        let (collected, mut code, _) = collect_pairs(call, config, pairs, "nothing is restarted")?;

        for (scope, service, _, found) in &collected {
            if found.is_empty() {
                let note = format!("no container of {scope}/{service}, nothing restarted");
                diagnostics::notice(call.diagnostics.err, &note);
                continue;
            }
            let ids: Vec<&str> = found.iter().map(|c| c.id.as_str()).collect();
            if let Err(failed) = restart_containers(call, &ids) {
                if call.interrupts.pending() {
                    return Err(interrupted());
                }
                code = code.max(failed.exit);
            }
        }
        if code == 0 {
            Ok(())
        } else {
            Err(failure(code, "a restart did not succeed".to_owned()))
        }
    }

    fn logs(
        &self,
        call: &mut Invocation<'_, '_>,
        patterns: &[String],
        options: &LogOptions,
        sink: &mut dyn LogSink,
    ) -> Result<(), ProviderFailure> {
        let config = self.config(call)?;
        let pairs = selected_pairs(call, config, patterns, "logs")?;
        let (collected, mut code, mut failures) =
            collect_pairs(call, config, pairs, "no logs are read")?;

        let mut readers: Vec<(&str, &str, &str)> = Vec::new();
        let mut labels: Vec<String> = Vec::new();
        'pairs: for (scope, service, _, found) in &collected {
            if found.is_empty() {
                let note = format!("no container of {scope}/{service}, no logs read");
                diagnostics::notice(call.diagnostics.err, &note);
                continue;
            }
            for container in found {
                if call.interrupts.pending() {
                    break 'pairs;
                }
                if options.follow {
                    readers.push((scope, service, container.id.as_str()));
                    labels.push(format!("{scope}/{service}"));
                    continue;
                }
                let ports = Ports {
                    programs: call.programs,
                    interrupts: call.interrupts,
                    root: call.root,
                };
                let read = read_logs(
                    ports,
                    options,
                    &container.id,
                    (scope, service),
                    &AtomicBool::new(false),
                    &mut |record| sink.record(record),
                );
                match read {
                    Reading::Stopped => break 'pairs,
                    Reading::Done(0, _) => {}
                    Reading::Done(exit, cause) => {
                        failures.push(format!("{scope}/{service}: {cause}"));
                        code = code.max(exit);
                    }
                }
            }
        }
        for (index, read) in follow_logs(call, options, &readers, sink) {
            if let Reading::Done(exit @ 1.., cause) = read {
                failures.push(format!("{}: {cause}", labels[index]));
                code = code.max(exit);
            }
        }
        if code == 0 {
            Ok(())
        } else {
            let message = if failures.is_empty() {
                "logs did not succeed".to_owned()
            } else {
                format!("logs did not succeed: {}", failures.join("; "))
            };
            Err(failure(code, message))
        }
    }

    /// The daemon check, then the compose check, whatever the first answers; the configuration is not read.
    fn doctor(&self, call: &mut Invocation<'_, '_>) -> Vec<DoctorCheck> {
        vec![daemon_check(call), compose_check(call)]
    }

    fn env_state(&self, _root: &Path, _env: &str) -> Vec<PathBuf> {
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::ffi::OsString;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::diagnostics::Diagnostics;
    use crate::files::{MemoryFiles, ReadFiles};
    use crate::logging::Log;
    use crate::process::{Interrupts, ProcessEnv};
    use crate::programs::{Call, Finished, Group, Program, RunPrograms, Stdin};
    use crate::scope_env::MANAGED_NAMES;
    use crate::services::host::MemoryHost;
    use crate::services::provider::{Closed, LogRecord, Tail};

    const PATH: &str = "/ws/.winter/config/service-docker/config.toml";
    const DIRECTORY: &str = "/ws/.winter/config/service-docker";

    struct NoPrograms;
    impl RunPrograms for NoPrograms {
        fn run(&self, _: &Call<'_>) -> io::Result<Finished> {
            panic!("no docker call is made")
        }

        fn stream_until(
            &self,
            _: &Call<'_>,
            _: &(dyn Fn() -> bool + Sync),
            _: &mut dyn FnMut(&[u8]),
        ) -> io::Result<Ended> {
            panic!("no docker call is made")
        }
    }

    /// How a [`Recording`] ends each call.
    #[derive(Debug, Clone, Copy)]
    enum Script {
        Exit(Exit),
        Unstartable,
        /// An interrupt arrives while the call runs, and the port kills the child.
        Interrupted,
        /// The call prints these lines, stopping when asked to, then ends as the exit.
        Prints(&'static [&'static [u8]], Exit),
        /// The call notes an interrupt after the first line it prints and is then killed.
        PrintsThenInterrupted(&'static [u8]),
    }

    /// What one call asked of the port.
    #[derive(Debug, PartialEq, Eq)]
    struct Recorded {
        program: Program,
        args: Vec<String>,
        cwd: PathBuf,
        timeout: Option<Duration>,
        env: Vec<(String, String)>,
        remove: Vec<String>,
        stdin: Stdin,
        group: Group,
        /// The address of the interrupts the call defers to.
        interrupts: Option<usize>,
    }

    /// A program port that records each streamed call; no other method of it starts anything.
    struct Recording {
        /// The endings of the first calls, in order.
        first: Mutex<VecDeque<Script>>,
        /// The ending of every call after those.
        script: Script,
        lines: &'static [&'static [u8]],
        calls: Mutex<Vec<Recorded>>,
        /// The answers of the first readiness polls, `None` for a docker that cannot be started; the last
        /// one repeats, and none answers every service of `up`'s tests ready.
        polls: Mutex<VecDeque<Option<Finished>>>,
        polled: Mutex<Vec<Recorded>>,
        /// What the project check prints: one JSON string per container.
        labels: &'static str,
        /// The project checks, which are run, not streamed.
        checks: Mutex<Vec<Recorded>>,
    }

    impl Recording {
        fn new(script: Script) -> Self {
            Self {
                first: Mutex::default(),
                script,
                lines: &[],
                calls: Mutex::default(),
                polls: Mutex::default(),
                polled: Mutex::default(),
                labels: "",
                checks: Mutex::default(),
            }
        }

        fn polling(self, answers: impl IntoIterator<Item = Option<Finished>>) -> Self {
            *self.polls.lock().expect("polls") = answers.into_iter().collect();
            self
        }

        fn exiting(code: i32) -> Self {
            Self::new(Script::Exit(Exit::Code(code)))
        }

        fn calls(self) -> Vec<Recorded> {
            self.calls.into_inner().expect("calls")
        }
    }

    /// The compose file of the scope `alpha` as the label of a container made from it.
    fn own_label() -> String {
        format!("{ENV_FILE:?}")
    }

    fn text(word: &OsStr) -> String {
        word.to_str().expect("UTF-8").to_owned()
    }

    fn address(interrupts: &Interrupts) -> usize {
        std::ptr::from_ref(interrupts).addr()
    }

    fn recorded(call: &Call<'_>) -> Recorded {
        Recorded {
            program: call.program,
            args: call.args.iter().map(|word| text(word)).collect(),
            cwd: call.cwd.to_owned(),
            timeout: call.timeout,
            env: call
                .env
                .iter()
                .map(|(name, value)| (text(name), text(value)))
                .collect(),
            remove: call.remove.iter().map(|name| text(name)).collect(),
            stdin: call.stdin,
            group: call.group,
            interrupts: call.interrupts.map(address),
        }
    }

    impl RunPrograms for Recording {
        fn run(&self, call: &Call<'_>) -> io::Result<Finished> {
            if call.args.iter().any(|word| *word == "--no-trunc") {
                self.checks.lock().expect("checks").push(recorded(call));
                return finished(Exit::Code(0), self.labels, "");
            }
            self.polled.lock().expect("polled").push(recorded(call));
            let mut polls = self.polls.lock().expect("polls");
            let answer = if polls.len() > 1 {
                polls.pop_front().expect("an answer")
            } else {
                polls.front().cloned().unwrap_or_else(|| {
                    Some(Finished {
                        exit: Exit::Code(0),
                        stdout: ps(&[("api", "running", ""), ("db", "running", "healthy")]).into(),
                        stderr: Vec::new(),
                    })
                })
            };
            answer.ok_or_else(|| io::Error::other("no such program"))
        }

        fn stream_until(
            &self,
            call: &Call<'_>,
            stop: &(dyn Fn() -> bool + Sync),
            line: &mut dyn FnMut(&[u8]),
        ) -> io::Result<Ended> {
            assert!(!stop(), "the call is followed to its end");
            self.calls.lock().expect("calls").push(recorded(call));
            self.lines.iter().for_each(|bytes| line(bytes));
            let first = self.first.lock().expect("endings").pop_front();
            match first.unwrap_or(self.script) {
                Script::Exit(exit) => Ok(Ended::Exit(exit)),
                Script::Prints(..) | Script::PrintsThenInterrupted(_) => {
                    unreachable!("only the restarts port prints")
                }
                Script::Unstartable => Err(io::Error::other("no such program")),
                Script::Interrupted => {
                    call.interrupts.expect("interrupts").note();
                    Ok(Ended::Exit(Exit::Signal(9)))
                }
            }
        }
    }

    struct NoSink;
    impl LogSink for NoSink {
        fn record(&mut self, _: LogRecord) -> Result<(), Closed> {
            panic!("no record is written")
        }
    }

    /// Runs `act` with an invocation over `files` that makes no program call, and answers what it answered and
    /// what it wrote to stderr.
    fn invoke<T>(
        files: &dyn ReadFiles,
        ports_per_env: i64,
        act: impl FnOnce(&mut Invocation<'_, '_>) -> T,
    ) -> (T, String) {
        let host = MemoryHost::default();
        invoke_with(files, ports_per_env, "acme", &host, &NoPrograms, act)
    }

    /// As [`invoke`], with the service prefix and the ports a docker call is made through.
    fn invoke_with<T>(
        files: &dyn ReadFiles,
        ports_per_env: i64,
        service_prefix: &str,
        host: &MemoryHost,
        programs: &dyn RunPrograms,
        act: impl FnOnce(&mut Invocation<'_, '_>) -> T,
    ) -> (T, String) {
        let snapshot = ProcessEnv::from_vars([]);
        let interrupts = Interrupts::new();
        let mut err = Vec::new();
        let mut diagnostics = Diagnostics {
            err: &mut err,
            log: Log::DEFAULT,
        };
        let answer = act(&mut Invocation {
            root: Path::new("/ws"),
            service_prefix,
            ports_per_env,
            snapshot: &snapshot,
            files,
            host,
            programs,
            interrupts: &interrupts,
            diagnostics: &mut diagnostics,
        });
        (answer, String::from_utf8(err).expect("UTF-8"))
    }

    fn files(config: &str) -> MemoryFiles {
        MemoryFiles::default().with(PATH, config.as_bytes())
    }

    fn load_files(files: &MemoryFiles) -> Result<DockerConfig, ConfigFault> {
        invoke(files, 20, load).0
    }

    fn loaded(config: &str) -> DockerConfig {
        load_files(&files(config)).expect("a configuration")
    }

    fn fault(config: &str) -> ConfigFault {
        let fault = load_files(&files(config)).expect_err("a fault");
        assert_names_the_file(&fault);
        fault
    }

    fn assert_names_the_file(fault: &ConfigFault) {
        let failure = load_failure(Path::new("/ws"), fault);
        assert_eq!(failure.exit, 1);
        assert_eq!(failure.message, format!("{PATH}: {fault}"));
    }

    fn services(entries: &[(&str, &str)]) -> String {
        entries
            .iter()
            .map(|(name, scope)| format!("[[service]]\nname = \"{name}\"\nscope = \"{scope}\"\n"))
            .collect()
    }

    fn target() -> Target {
        Target {
            scope: "alpha".to_owned(),
            service: None,
        }
    }

    fn environment() -> LaunchEnvironment {
        LaunchEnvironment {
            remove: Vec::new(),
            env: Vec::new(),
        }
    }

    /// The answer of each action but `declared`, in the order up, down, status, restart, logs.
    fn actions(docker: &Docker, call: &mut Invocation<'_, '_>) -> [Result<(), ProviderFailure>; 5] {
        let options = LogOptions {
            tail: Tail::All,
            since: None,
            until: None,
            follow: false,
            timestamps: false,
        };
        [
            docker.up(call, &target(), &environment(), Duration::ZERO),
            docker.down(call, &target(), &environment()),
            docker.status(call, &target(), &environment()).map(drop),
            docker.restart(call, &[]),
            docker.logs(call, &[], &options, &mut NoSink),
        ]
    }

    #[test]
    fn a_file_that_cannot_be_read_is_a_read_fault() {
        let files = MemoryFiles::default().failing(PATH, io::ErrorKind::PermissionDenied);
        let fault = load_files(&files).expect_err("a fault");
        assert!(matches!(fault, ConfigFault::Read { .. }), "{fault:?}");
        assert_names_the_file(&fault);

        let fault = load_files(&MemoryFiles::default()).expect_err("a fault");
        assert!(matches!(fault, ConfigFault::Read { .. }), "{fault:?}");
    }

    #[test]
    fn a_file_that_is_no_toml_is_a_toml_fault() {
        let fault = fault("service = [");
        assert!(matches!(fault, ConfigFault::Toml { .. }), "{fault:?}");
    }

    #[test]
    fn the_old_compose_file_key_is_refused_naming_its_replacements() {
        let fault = fault("compose_file = \"compose.yml\"\n");
        assert_eq!(fault, ConfigFault::LegacyComposeFile);
        let message = fault.to_string();
        assert!(message.contains(ENVIRONMENT_COMPOSE_FILE), "{message}");
        assert!(message.contains(WORKSPACE_COMPOSE_FILE), "{message}");
    }

    #[test]
    fn a_compose_file_that_is_no_string_is_refused() {
        for key in [ENVIRONMENT_COMPOSE_FILE, WORKSPACE_COMPOSE_FILE] {
            assert_eq!(
                fault(&format!("{key} = 7\n")),
                ConfigFault::NotString { key }
            );
        }
    }

    #[test]
    fn both_compose_files_resolving_to_one_path_are_refused() {
        let config = format!(
            "environment_compose_file = \"./a.yml\"\nworkspace_compose_file = \"{DIRECTORY}/b/../a.yml\"\n"
        );
        let path = PathBuf::from(format!("{DIRECTORY}/a.yml"));
        assert_eq!(fault(&config), ConfigFault::SameComposeFile { path });
    }

    #[test]
    fn a_service_that_is_no_table_list_is_refused() {
        for config in [
            "service = \"api\"\n",
            "service = [\"api\"]\n",
            "[service]\nname = \"api\"\n",
        ] {
            assert_eq!(fault(config), ConfigFault::ServiceNotTableList, "{config}");
        }
    }

    #[test]
    fn a_service_with_no_name_is_refused_at_its_index() {
        for second in ["", "name = \"\"\n", "name = 3\n"] {
            let config = format!("[[service]]\nname = \"api\"\n[[service]]\n{second}");
            assert_eq!(fault(&config), ConfigFault::MissingName { index: 1 });
        }
    }

    #[test]
    fn a_scope_that_is_neither_project_nor_workspace_is_refused() {
        for scope in ["\"env\"", "\"\"", "1"] {
            let config = format!("[[service]]\nname = \"api\"\nscope = {scope}\n");
            let name = "api".to_owned();
            assert_eq!(fault(&config), ConfigFault::InvalidScope { name });
        }
    }

    #[test]
    fn a_name_declared_in_both_scopes_is_refused() {
        let config = services(&[("api", "project"), ("api", "workspace")]);
        let name = "api".to_owned();
        assert_eq!(fault(&config), ConfigFault::DuplicateName { name });
    }

    #[test]
    fn a_feature_service_whose_uppercase_name_is_no_variable_name_is_refused() {
        let config = services(&[("api", "project"), ("my-db", "project")]);
        let name = "my-db".to_owned();
        assert_eq!(fault(&config), ConfigFault::PortName { name });
    }

    #[test]
    fn two_feature_services_with_one_uppercase_name_are_refused_naming_both() {
        let config = services(&[("api", "project"), ("API", "project")]);
        let fault = fault(&config);
        assert_eq!(
            fault,
            ConfigFault::PortNameCollision {
                first: "api".to_owned(),
                second: "API".to_owned(),
            }
        );
        let message = fault.to_string();
        assert!(message.contains("\"api\"") && message.contains("\"API\""));
    }

    #[test]
    fn a_feature_service_past_the_port_band_is_refused() {
        let config = services(&[
            ("db", "workspace"),
            ("a", "project"),
            ("b", "project"),
            ("c", "project"),
        ]);
        let fault = invoke(&files(&config), 2, load).0.expect_err("a fault");
        assert_eq!(
            fault,
            ConfigFault::BandCapacity {
                name: "c".to_owned(),
                position: 2,
                ports_per_env: 2,
            }
        );
        assert_names_the_file(&fault);
    }

    #[test]
    fn a_workspace_service_takes_any_name_and_no_port_position() {
        let config = services(&[
            ("my-db", "workspace"),
            ("MY-DB", "workspace"),
            ("a", "project"),
        ]);
        let config = invoke(&files(&config), 1, load).0.expect("a configuration");
        assert_eq!(config.workspace_services, ["my-db", "MY-DB"]);
        assert_eq!(config.env_services, ["a"]);
    }

    #[test]
    fn a_relative_compose_file_is_joined_to_the_configuration_directory_and_cleaned() {
        let config = loaded(
            "environment_compose_file = \"compose/../env.yml\"\nworkspace_compose_file = \"./a//b/\"\n",
        );
        assert_eq!(
            config.environment_compose_file.expect("a file").as_os_str(),
            format!("{DIRECTORY}/env.yml").as_str()
        );
        assert_eq!(
            config.workspace_compose_file.expect("a file").as_os_str(),
            format!("{DIRECTORY}/a/b").as_str()
        );
    }

    #[test]
    fn an_absolute_compose_file_is_kept_and_cleaned() {
        let config = loaded("environment_compose_file = \"//srv/./x/../compose.yml/\"\n");
        assert_eq!(
            config.environment_compose_file.expect("a file").as_os_str(),
            "/srv/compose.yml"
        );
    }

    #[test]
    fn an_empty_form_is_an_absent_compose_file() {
        for value in ["false", "0", "0.0", "\"\"", "[]", "{}"] {
            let config = loaded(&format!(
                "environment_compose_file = {value}\nworkspace_compose_file = {value}\n"
            ));
            assert_eq!(config.environment_compose_file, None, "{value}");
            assert_eq!(config.workspace_compose_file, None, "{value}");
        }
    }

    #[test]
    fn the_project_prefix_is_a_known_key() {
        let (config, err) = invoke(&files("project_prefix = \"app\"\n"), 20, load);
        config.expect("a configuration");
        assert_eq!(err, "");
    }

    #[test]
    fn each_unknown_key_is_warned_of_and_ignored() {
        let config = "colour = \"red\"\n[[service]]\nname = \"api\"\nports = [80]\n";
        let (config, err) = invoke(&files(config), 20, load);
        assert_eq!(config.expect("a configuration").env_services, ["api"]);
        assert_eq!(
            err,
            format!(
                "warning: {PATH}: unknown key \"colour\" is ignored\n\
                 warning: {PATH}: unknown key \"ports\" in `[[service]]` is ignored\n"
            )
        );
    }

    #[test]
    fn declared_lists_workspace_services_then_env_services_each_in_declaration_order() {
        let config = services(&[
            ("web", "project"),
            ("db", "workspace"),
            ("api", "project"),
            ("cache", "workspace"),
        ]);
        let (declared, _) = invoke(&files(&config), 20, |call| Docker::default().declared(call));
        let declared: Vec<_> = declared
            .expect("declarations")
            .into_iter()
            .map(|service| (service.name, service.scope))
            .collect();
        let expected = [
            ("db", DeclaredScope::Workspace),
            ("cache", DeclaredScope::Workspace),
            ("web", DeclaredScope::Env),
            ("api", DeclaredScope::Env),
        ];
        assert_eq!(
            declared,
            expected.map(|(name, scope)| (name.to_owned(), scope))
        );
    }

    #[test]
    fn every_action_answers_the_load_failure_of_a_bad_configuration() {
        let docker = Docker::default();
        let ((declared, others), _) = invoke(&files("compose_file = 1\n"), 20, |call| {
            (docker.declared(call), actions(&docker, call))
        });
        let failure = load_failure(Path::new("/ws"), &ConfigFault::LegacyComposeFile);
        assert_eq!(declared, Err(failure.clone()));
        assert_eq!(others, [(); 5].map(|()| Err(failure.clone())));
    }

    #[test]
    fn the_docker_provider_has_its_backend_and_no_env_state() {
        let docker = Docker::default();
        assert_eq!(
            docker.env_state(Path::new("/ws"), "alpha"),
            Vec::<PathBuf>::new()
        );
        assert_eq!(docker.backend(), Backend::Docker);
    }

    #[test]
    fn a_project_prefix_that_is_an_empty_form_is_absent() {
        for value in ["false", "0", "0.0", "\"\"", "[]", "{}"] {
            let config = loaded(&format!("project_prefix = {value}\n"));
            assert_eq!(config.project_prefix, None, "{value}");
        }
        assert_eq!(loaded("").project_prefix, None);
    }

    #[test]
    fn a_project_prefix_is_a_string_as_written_or_any_other_value_as_displayed() {
        for (value, prefix) in [("\" My App \"", " My App "), ("7", "7"), ("true", "true")] {
            let config = loaded(&format!("project_prefix = {value}\n"));
            assert_eq!(config.project_prefix.as_deref(), Some(prefix), "{value}");
        }
    }

    const ENV_FILE: &str = "/ws/.winter/config/service-docker/env.yml";
    const WORKSPACE_FILE: &str = "/ws/.winter/config/service-docker/workspace.yml";
    const BOTH_FILES: &str =
        "environment_compose_file = \"env.yml\"\nworkspace_compose_file = \"workspace.yml\"\n";

    /// A host that holds `files` as regular files.
    fn host(files: &[&str]) -> MemoryHost {
        let host = MemoryHost::default();
        host.create_dir_all(Path::new(DIRECTORY), 0o755)
            .expect("a directory");
        for file in files {
            host.replace(Path::new(file), b"").expect("a file");
        }
        host
    }

    /// Both compose files, and the feature services `api` and `db`.
    fn two_services() -> String {
        format!(
            "{BOTH_FILES}{}",
            services(&[("api", "project"), ("db", "project")])
        )
    }

    #[test]
    fn a_compose_scope_takes_its_prefix_kind_and_file() {
        let host = host(&[ENV_FILE, WORKSPACE_FILE]);
        let config = loaded(&format!("project_prefix = \"app\"\n{BOTH_FILES}"));
        assert_eq!(
            compose_scope(&config, "winter", "alpha", &host),
            Ok(ComposeScope {
                scope: "alpha".to_owned(),
                kind: ScopeKind::Env,
                project: "app-alpha".to_owned(),
                file: PathBuf::from(ENV_FILE),
            })
        );
        let compose = compose_scope(&config, "", "alpha", &host).expect("a compose scope");
        assert_eq!(compose.project, "app-alpha");

        let config = loaded(BOTH_FILES);
        assert_eq!(
            compose_scope(&config, "winter", "workspace", &host),
            Ok(ComposeScope {
                scope: "workspace".to_owned(),
                kind: ScopeKind::Workspace,
                project: "winter-workspace".to_owned(),
                file: PathBuf::from(WORKSPACE_FILE),
            })
        );
    }

    #[test]
    fn each_kind_of_scope_has_its_own_services() {
        let config = loaded(&services(&[("web", "project"), ("db", "workspace")]));
        assert_eq!(config.services(ScopeKind::Env), ["web"]);
        assert_eq!(config.services(ScopeKind::Workspace), ["db"]);
    }

    #[test]
    fn a_compose_scope_answers_the_first_precondition_that_holds() {
        let host = host(&[]);
        let answer = |config: &str, prefix: &str| {
            compose_scope(&loaded(config), prefix, "alpha", &host).expect_err("a precondition")
        };
        let declared = services(&[("api", "project")]);
        let missing = "environment_compose_file = \"a/../gone.yml\"\n";

        assert_eq!(answer("", ""), Precondition::Empty);
        assert_eq!(answer(&declared, ""), Precondition::NoPrefix);
        assert_eq!(answer(missing, ""), Precondition::NoPrefix);
        assert_eq!(answer(&declared, "winter"), Precondition::NoComposeFile);
        let path = PathBuf::from(format!("{DIRECTORY}/gone.yml"));
        let precondition = answer(missing, "winter");
        assert!(
            precondition
                .to_string()
                .contains(&path.display().to_string()),
            "{precondition}"
        );
        assert_eq!(precondition, Precondition::ComposeFileMissing { path });
    }

    fn launch(env: &[(&str, &str)]) -> LaunchEnvironment {
        LaunchEnvironment {
            remove: vec!["WINTER_ENV"],
            env: pairs(env),
        }
    }

    fn pairs(env: &[(&str, &str)]) -> Vec<(String, String)> {
        env.iter()
            .map(|&(name, value)| (name.to_owned(), value.to_owned()))
            .collect()
    }

    fn environment_of(config: &str, scope: &str, env: &[(&str, &str)]) -> LaunchEnvironment {
        let config = loaded(config);
        let host = host(&[ENV_FILE, WORKSPACE_FILE]);
        let compose = compose_scope(&config, "winter", scope, &host).expect("a compose scope");
        compose_environment(&launch(env), &compose, &config)
    }

    #[test]
    fn each_declared_service_gets_the_port_of_its_position() {
        let answer = environment_of(&two_services(), "alpha", &[("WINTER_PORT_BASE", "4020")]);
        assert_eq!(answer.remove, ["WINTER_ENV"]);
        assert_eq!(
            answer.env,
            pairs(&[
                ("WINTER_PORT_BASE", "4020"),
                ("COMPOSE_PROJECT_NAME", "winter-alpha"),
                ("WSD_PORT_API", "4020"),
                ("WSD_PORT_DB", "4021"),
            ])
        );

        let reordered = format!(
            "{BOTH_FILES}{}",
            services(&[("db", "project"), ("api", "project")])
        );
        let answer = environment_of(&reordered, "alpha", &[("WINTER_PORT_BASE", "4020")]);
        assert_eq!(
            answer.env[2..],
            pairs(&[("WSD_PORT_DB", "4020"), ("WSD_PORT_API", "4021")])
        );
    }

    #[test]
    fn the_port_of_a_later_position_does_not_overflow_the_largest_base() {
        let base = i64::MAX.to_string();
        let answer = environment_of(&two_services(), "alpha", &[("WINTER_PORT_BASE", &base)]);
        assert_eq!(
            answer.env[2..],
            pairs(&[
                ("WSD_PORT_API", "9223372036854775807"),
                ("WSD_PORT_DB", "9223372036854775808"),
            ])
        );
    }

    #[test]
    fn a_later_entry_replaces_an_earlier_one_of_the_same_name() {
        let env = [
            ("WSD_PORT_API", "9"),
            ("COMPOSE_PROJECT_NAME", "other"),
            ("WINTER_PORT_BASE", "4020"),
        ];
        let answer = environment_of(&two_services(), "alpha", &env);
        assert_eq!(
            answer.env,
            pairs(&[
                ("WSD_PORT_API", "4020"),
                ("COMPOSE_PROJECT_NAME", "winter-alpha"),
                ("WINTER_PORT_BASE", "4020"),
                ("WSD_PORT_DB", "4021"),
            ])
        );
    }

    #[test]
    fn no_decimal_port_base_gives_no_substitution() {
        let answer = environment_of(&two_services(), "alpha", &[("WINTER_PORT_BASE", "x")]);
        assert_eq!(
            answer.env,
            pairs(&[
                ("WINTER_PORT_BASE", "x"),
                ("COMPOSE_PROJECT_NAME", "winter-alpha"),
            ])
        );

        let config = format!("{BOTH_FILES}{}", services(&[("db", "workspace")]));
        let env = [("WINTER_WORKSPACE_PORT_BASE", "4000")];
        let answer = environment_of(&config, "workspace", &env);
        assert_eq!(
            answer.env,
            pairs(&[
                ("WINTER_WORKSPACE_PORT_BASE", "4000"),
                ("COMPOSE_PROJECT_NAME", "winter-workspace"),
            ])
        );
    }

    /// What an action on one target did: its answer, stderr, the calls it made, and the address of its
    /// interrupts.
    struct Acted {
        answer: Result<(), ProviderFailure>,
        err: String,
        calls: Vec<Recorded>,
        checks: Vec<Recorded>,
        interrupts: usize,
    }

    /// Runs `action` on one target, with both compose files on the host.
    fn act(
        config: &str,
        scope: &str,
        service: Option<&str>,
        programs: Recording,
        action: impl FnOnce(&mut Invocation<'_, '_>, &Target) -> Result<(), ProviderFailure>,
    ) -> Acted {
        let target = Target {
            scope: scope.to_owned(),
            service: service.map(str::to_owned),
        };
        let host = host(&[ENV_FILE, WORKSPACE_FILE]);
        let ((answer, interrupts), err) =
            invoke_with(&files(config), 20, "winter", &host, &programs, |call| {
                let answer = action(call, &target);
                (answer, address(call.interrupts))
            });
        let checks = std::mem::take(&mut *programs.checks.lock().expect("checks"));
        Acted {
            answer,
            err,
            calls: programs.calls(),
            checks,
            interrupts,
        }
    }

    fn up(config: &str, scope: &str, service: Option<&str>, programs: Recording) -> Acted {
        act(config, scope, service, programs, |call, target| {
            let env = launch(&[("WINTER_PORT_BASE", "4020")]);
            Docker::default().up(call, target, &env, Duration::ZERO)
        })
    }

    fn down(config: &str, scope: &str, service: Option<&str>, programs: Recording) -> Acted {
        act(config, scope, service, programs, |call, target| {
            let env = launch(&[("WINTER_PORT_BASE", "4020")]);
            Docker::default().down(call, target, &env)
        })
    }

    fn args_of(calls: &[Recorded]) -> Vec<Vec<String>> {
        calls.iter().map(|call| call.args.clone()).collect()
    }

    fn argv(tail: &[&str]) -> Vec<String> {
        let head = ["docker", "compose", "-p", "winter-alpha", "-f", ENV_FILE];
        head.iter()
            .chain(tail)
            .map(|&word| word.to_owned())
            .collect()
    }

    #[test]
    fn a_whole_up_starts_the_compose_file_of_the_scope() {
        for service in [None, Some("*")] {
            let upped = up(&two_services(), "alpha", service, Recording::exiting(0));
            assert_eq!(upped.answer, Ok(()));
            assert_eq!(
                upped.err,
                "winter-alpha: api, db ready; the services compose started as their dependencies were not covered\n"
            );
            let expected = Recorded {
                program: Program::Argv,
                args: argv(&["up", "-d"]),
                cwd: PathBuf::from("/ws"),
                timeout: None,
                env: pairs(&[
                    ("WINTER_PORT_BASE", "4020"),
                    ("COMPOSE_PROJECT_NAME", "winter-alpha"),
                    ("WSD_PORT_API", "4020"),
                    ("WSD_PORT_DB", "4021"),
                ]),
                remove: vec!["WINTER_ENV".to_owned()],
                stdin: Stdin::Inherit,
                group: Group::Shared,
                interrupts: Some(upped.interrupts),
            };
            assert_eq!(upped.calls, [expected], "{service:?}");
        }
    }

    #[test]
    fn a_partial_up_starts_the_matched_services_and_notes_them() {
        let upped = up(&two_services(), "alpha", Some("a*"), Recording::exiting(0));
        assert_eq!(upped.answer, Ok(()));
        assert_eq!(
            upped.err,
            "starting api in project winter-alpha\nwinter-alpha: api ready; the services compose started as their dependencies were not covered\n"
        );
        let [call] = &upped.calls[..] else {
            panic!("one call: {:?}", upped.calls);
        };
        assert_eq!(call.args, argv(&["up", "-d", "api"]));
    }

    #[test]
    fn matched_services_are_started_in_declaration_order() {
        let config = format!(
            "{BOTH_FILES}{}",
            services(&[("db", "project"), ("api", "project")])
        );
        let upped = up(&config, "alpha", Some("[ad]*"), Recording::exiting(0));
        let [call] = &upped.calls[..] else {
            panic!("one call: {:?}", upped.calls);
        };
        assert_eq!(call.args, argv(&["up", "-d", "db", "api"]));
    }

    #[test]
    fn a_pattern_that_matches_no_service_starts_nothing() {
        let upped = up(&two_services(), "alpha", Some("zz"), Recording::exiting(0));
        assert_eq!(upped.answer, Ok(()));
        assert_eq!(upped.err, "no service matched alpha/zz, nothing started\n");
        assert_eq!(upped.calls, []);
    }

    #[test]
    fn a_scope_with_a_compose_file_and_no_declared_service_starts_nothing() {
        let upped = up(BOTH_FILES, "alpha", None, Recording::exiting(0));
        assert_eq!(upped.answer, Ok(()));
        assert_eq!(upped.err, "no alpha services declared, nothing started\n");
        assert_eq!(upped.calls, []);
    }

    #[test]
    fn no_declared_service_is_answered_before_the_compose_file_is_checked() {
        let config = "environment_compose_file = \"gone.yml\"\n";
        let upped = up(config, "alpha", None, Recording::exiting(0));
        assert_eq!(upped.answer, Ok(()));
        assert_eq!(upped.err, "no alpha services declared, nothing started\n");
        assert_eq!(upped.calls, []);
    }

    #[test]
    fn a_precondition_fails_up_with_no_call() {
        let config = services(&[("api", "project")]);
        let upped = up(&config, "alpha", Some("zz"), Recording::exiting(0));
        let expected = failure(1, Precondition::NoComposeFile.to_string());
        assert_eq!(upped.answer, Err(expected));
        assert_eq!(upped.calls, []);
    }

    #[test]
    fn the_output_of_the_start_goes_line_by_line_to_stderr() {
        let mut programs = Recording::exiting(0);
        programs.lines = &[b"Container api  Started", b"\xff"];
        let upped = up(&two_services(), "alpha", None, programs);
        assert_eq!(
            upped.err,
            "Container api  Started\n\u{fffd}\nwinter-alpha: api, db ready; the services compose started as their dependencies were not covered\n"
        );
    }

    #[test]
    fn a_failed_start_answers_the_code_of_its_ending() {
        for (exit, code) in [(Exit::Code(17), 17), (Exit::Signal(15), 241)] {
            let programs = Recording::new(Script::Exit(exit));
            let upped = up(&two_services(), "alpha", None, programs);
            assert_eq!(upped.answer.expect_err("a failure").exit, code, "{exit:?}");
            assert_eq!(upped.calls.len(), 1);
        }
    }

    #[test]
    fn an_unstartable_docker_fails_naming_the_cause() {
        let programs = Recording::new(Script::Unstartable);
        let upped = up(&two_services(), "alpha", None, programs);
        let expected = failure(1, "docker cannot be started: no such program".to_owned());
        assert_eq!(upped.answer, Err(expected));
    }

    #[test]
    fn an_interrupt_during_the_start_answers_interrupted() {
        let programs = Recording::new(Script::Interrupted);
        let upped = up(&two_services(), "alpha", None, programs);
        assert_eq!(upped.answer, Err(interrupted()));
        assert_eq!(upped.calls.len(), 1);
    }

    /// The stdout of `compose ps` for `(service, state, health)` containers.
    fn ps(containers: &[(&str, &str, &str)]) -> String {
        let line = |(index, (service, state, health)): (usize, &(&str, &str, &str))| {
            let health = if health.is_empty() {
                String::new()
            } else {
                format!(r#","Health":"{health}""#)
            };
            format!(
                r#"{{"Service":"{service}","Name":"winter-alpha-{service}-{index}","State":"{state}"{health}}}"#
            )
        };
        let lines: Vec<String> = containers.iter().enumerate().map(line).collect();
        lines.join("\n")
    }

    fn answered(stdout: &str) -> Option<Finished> {
        answered_with(Exit::Code(0), stdout, "")
    }

    fn answered_with(exit: Exit, stdout: &str, stderr: &str) -> Option<Finished> {
        finished(exit, stdout, stderr).ok()
    }

    /// What `up` did for the gate: its answer, stderr, the calls it made, and the time it took.
    struct Gated {
        answer: Result<(), ProviderFailure>,
        err: String,
        started: usize,
        polls: usize,
        elapsed: Duration,
    }

    fn gated_with(
        config: &str,
        service: Option<&str>,
        budget: Duration,
        launched: &[(&str, &str)],
        snapshot: &[(&str, &str)],
        programs: Recording,
    ) -> Gated {
        gated_on(
            config,
            service,
            budget,
            launched,
            snapshot,
            programs,
            &Interrupts::new(),
            &host(&[ENV_FILE, WORKSPACE_FILE]),
        )
    }

    #[expect(clippy::too_many_arguments, reason = "one scenario of the gate")]
    fn gated_on(
        config: &str,
        service: Option<&str>,
        budget: Duration,
        launched: &[(&str, &str)],
        snapshot: &[(&str, &str)],
        programs: Recording,
        interrupts: &Interrupts,
        host: &MemoryHost,
    ) -> Gated {
        let target = Target {
            scope: "alpha".to_owned(),
            service: service.map(str::to_owned),
        };
        let snapshot = ProcessEnv::from_vars(
            snapshot
                .iter()
                .map(|&(name, value)| (OsString::from(name), OsString::from(value))),
        );
        let files = files(config);
        let mut err = Vec::new();
        let mut diagnostics = Diagnostics {
            err: &mut err,
            log: Log::DEFAULT,
        };
        let before = host.monotonic();
        let answer = Docker::default().up(
            &mut Invocation {
                root: Path::new("/ws"),
                service_prefix: "winter",
                ports_per_env: 20,
                snapshot: &snapshot,
                files: &files,
                host,
                programs: &programs,
                interrupts,
                diagnostics: &mut diagnostics,
            },
            &target,
            &launch(launched),
            budget,
        );
        Gated {
            answer,
            err: String::from_utf8(err).expect("UTF-8"),
            started: programs.calls.lock().expect("calls").len(),
            polls: programs.polled.lock().expect("polled").len(),
            elapsed: host.monotonic() - before,
        }
    }

    fn gated(budget: Duration, programs: Recording) -> Gated {
        gated_with(&two_services(), None, budget, &[], &[], programs)
    }

    const SECONDS: fn(u64) -> Duration = Duration::from_secs;

    #[test]
    fn a_poll_is_the_ps_listing_of_the_compose_environment_and_covers_every_replica() {
        let programs = Recording::exiting(0);
        let gated = gated(SECONDS(10), programs);
        assert_eq!(gated.answer, Ok(()));
        assert_eq!(gated.polls, 1);
        assert_eq!(gated.elapsed, Duration::ZERO);
        assert_eq!(
            gated.err,
            "winter-alpha: api, db ready; the services compose started as their dependencies were not covered\n"
        );
    }

    #[test]
    fn the_poll_call_has_the_shape_of_the_readiness_poll_row() {
        let programs = Recording::exiting(0);
        let host = host(&[ENV_FILE, WORKSPACE_FILE]);
        let interrupts = Interrupts::new();
        let target = Target {
            scope: "alpha".to_owned(),
            service: None,
        };
        let files = files(&two_services());
        let snapshot = ProcessEnv::from_vars([]);
        let mut err = Vec::new();
        let mut diagnostics = Diagnostics {
            err: &mut err,
            log: Log::DEFAULT,
        };
        Docker::default()
            .up(
                &mut Invocation {
                    root: Path::new("/ws"),
                    service_prefix: "winter",
                    ports_per_env: 20,
                    snapshot: &snapshot,
                    files: &files,
                    host: &host,
                    programs: &programs,
                    interrupts: &interrupts,
                    diagnostics: &mut diagnostics,
                },
                &target,
                &launch(&[("WINTER_PORT_BASE", "4020")]),
                SECONDS(1),
            )
            .expect("ready");
        let calls = programs.calls.lock().expect("calls");
        let polled = programs.polled.lock().expect("polled");
        let [poll] = &polled[..] else {
            panic!("one poll");
        };
        assert_eq!(poll.args, argv(&["ps", "--all", "--format", "json"]));
        assert_eq!(poll.program, Program::Argv);
        assert_eq!(poll.stdin, Stdin::Inherit);
        assert_eq!(poll.group, Group::Shared);
        assert_eq!(poll.interrupts, Some(address(&interrupts)));
        assert_eq!(poll.env, calls[0].env);
        assert_eq!(poll.remove, calls[0].remove);
    }

    #[test]
    fn starting_then_healthy_is_ready_after_two_polls() {
        let programs = Recording::exiting(0).polling([
            answered(&ps(&[
                ("api", "running", "starting"),
                ("db", "running", ""),
            ])),
            answered(&ps(&[("api", "running", "healthy"), ("db", "running", "")])),
        ]);
        let gated = gated(SECONDS(10), programs);
        assert_eq!(gated.answer, Ok(()));
        assert_eq!(gated.polls, 2);
        assert_eq!(gated.elapsed, SECONDS(2));
    }

    #[test]
    fn a_container_that_stays_exited_fails_up_naming_it_at_the_deadline() {
        let programs = Recording::exiting(0).polling([answered(&ps(&[
            ("api", "running", ""),
            ("db", "exited", ""),
        ]))]);
        let gated = gated(SECONDS(5), programs);
        let message = gated.answer.expect_err("a failure").message;
        assert!(message.contains("winter-alpha"), "{message}");
        assert!(message.contains("5s"), "{message}");
        assert!(message.contains("api, db"), "{message}");
        assert!(message.contains("winter-alpha-db-1"), "{message}");
        assert_eq!(gated.elapsed, SECONDS(5));
        assert_eq!(gated.polls, 4);
    }

    #[test]
    fn a_budget_of_zero_polls_once() {
        let programs =
            Recording::exiting(0).polling([answered(&ps(&[("api", "running", "starting")]))]);
        let gated = gated(Duration::ZERO, programs);
        assert_eq!(gated.answer.expect_err("a failure").exit, 1);
        assert_eq!(gated.polls, 1);
        assert_eq!(gated.elapsed, Duration::ZERO);
    }

    #[test]
    fn the_native_gate_answers_each_row_of_the_state_table() {
        let row = |state: &str, health: &str| {
            let output = ps(&[("api", state, health)]);
            let PsOutput::Containers(containers) = parse_ps(
                &output,
                &mut Diagnostics {
                    err: &mut Vec::new(),
                    log: Log::DEFAULT,
                },
            ) else {
                panic!("ps output");
            };
            containers[0].native_ready()
        };
        assert!(row("running", ""));
        assert!(row("running", "healthy"));
        assert!(!row("running", "starting"));
        assert!(!row("running", "unhealthy"));
        for state in [
            "exited",
            "created",
            "dead",
            "removing",
            "paused",
            "restarting",
            "",
        ] {
            assert!(!row(state, ""), "{state}");
            assert!(!row(state, "healthy"), "{state}");
        }
    }

    #[test]
    fn a_service_with_no_container_is_not_ready() {
        let programs = Recording::exiting(0).polling([answered(&ps(&[("api", "running", "")]))]);
        let gated = gated(SECONDS(1), programs);
        let message = gated.answer.expect_err("a failure").message;
        assert!(message.ends_with("db: no container"), "{message}");
    }

    #[test]
    fn an_undeclared_service_does_not_hold_a_whole_gate() {
        let output = ps(&[
            ("api", "running", ""),
            ("db", "running", ""),
            ("cache", "exited", ""),
        ]);
        let programs = Recording::exiting(0).polling([answered(&output)]);
        let gated = gated(SECONDS(1), programs);
        assert_eq!(gated.answer, Ok(()));
        assert_eq!(gated.polls, 1);
    }

    #[test]
    fn a_partial_gate_covers_the_selected_services_and_not_their_dependencies() {
        let output = ps(&[("api", "running", ""), ("db", "running", "unhealthy")]);
        let programs = Recording::exiting(0).polling([answered(&output)]);
        let gated = gated_with(&two_services(), Some("api"), SECONDS(1), &[], &[], programs);
        assert_eq!(gated.answer, Ok(()));
        assert!(
            gated.err.contains("winter-alpha: api ready"),
            "{}",
            gated.err
        );
    }

    #[test]
    fn every_replica_of_a_covered_service_must_be_ready() {
        let output = ps(&[
            ("api", "running", ""),
            ("api", "running", "starting"),
            ("db", "running", ""),
        ]);
        let programs = Recording::exiting(0).polling([answered(&output)]);
        let gated = gated(SECONDS(1), programs);
        let message = gated.answer.expect_err("a failure").message;
        assert!(message.contains("winter-alpha-api-1"), "{message}");
    }

    #[test]
    fn a_poll_that_exits_non_zero_names_its_code_and_stderr_when_it_never_succeeds() {
        let programs =
            Recording::exiting(0).polling([answered_with(Exit::Code(1), "", "daemon is down\n")]);
        let gated = gated(SECONDS(3), programs);
        let message = gated.answer.expect_err("a failure").message;
        assert!(
            message.contains("docker exited with code 1: daemon is down"),
            "{message}"
        );
    }

    #[test]
    fn output_that_is_no_ps_output_is_named_as_unreadable() {
        let programs = Recording::exiting(0).polling([answered("not json")]);
        let gated = gated(SECONDS(1), programs);
        let message = gated.answer.expect_err("a failure").message;
        assert!(
            message.ends_with("compose ps output could not be read"),
            "{message}"
        );
    }

    #[test]
    fn the_poll_interval_is_read_from_the_call_then_the_process_environment() {
        let not_ready = || answered(&ps(&[("api", "running", "starting")]));
        let from_call = gated_with(
            &two_services(),
            None,
            SECONDS(2),
            &[("WSD_UP_POLL_INTERVAL", " 0.5 ")],
            &[("WSD_UP_POLL_INTERVAL", "1")],
            Recording::exiting(0).polling([not_ready()]),
        );
        assert_eq!(from_call.polls, 5);
        let from_process = gated_with(
            &two_services(),
            None,
            SECONDS(2),
            &[],
            &[("WSD_UP_POLL_INTERVAL", "1")],
            Recording::exiting(0).polling([not_ready()]),
        );
        assert_eq!(from_process.polls, 3);
    }

    #[test]
    fn a_poll_interval_that_is_no_number_fails_before_any_call() {
        for value in ["abc", "", "1_", "_1", "1__0", "0x10"] {
            let gated = gated_with(
                &two_services(),
                None,
                SECONDS(1),
                &[("WSD_UP_POLL_INTERVAL", value)],
                &[],
                Recording::exiting(0),
            );
            assert_eq!(gated.answer.expect_err("a failure").exit, 1, "{value:?}");
            assert_eq!((gated.started, gated.polls), (0, 0), "{value:?}");
        }
        assert_eq!(python_float("1_0.5"), Some(10.5));
        assert!(python_float("nan").is_some_and(f64::is_nan));
        assert_eq!(python_float("inf"), Some(f64::INFINITY));
    }

    #[test]
    fn a_negative_or_nan_wait_fails_after_the_first_poll() {
        for value in ["-1", "nan"] {
            let programs =
                Recording::exiting(0).polling([answered(&ps(&[("api", "running", "starting")]))]);
            let gated = gated_with(
                &two_services(),
                None,
                SECONDS(5),
                &[("WSD_UP_POLL_INTERVAL", value)],
                &[],
                programs,
            );
            assert_eq!(gated.answer.expect_err("a failure").exit, 1, "{value}");
            assert_eq!((gated.started, gated.polls), (1, 1), "{value}");
            assert_eq!(gated.elapsed, Duration::ZERO, "{value}");
        }
    }

    #[test]
    fn an_infinite_interval_waits_the_time_left() {
        let programs =
            Recording::exiting(0).polling([answered(&ps(&[("api", "running", "starting")]))]);
        let gated = gated_with(
            &two_services(),
            None,
            SECONDS(3),
            &[("WSD_UP_POLL_INTERVAL", "inf")],
            &[],
            programs,
        );
        assert_eq!(gated.polls, 2);
        assert_eq!(gated.elapsed, SECONDS(3));
    }

    #[test]
    fn the_up_timeout_variable_is_not_read() {
        let programs =
            Recording::exiting(0).polling([answered(&ps(&[("api", "running", "starting")]))]);
        let gated = gated_with(
            &two_services(),
            None,
            SECONDS(4),
            &[("WSD_UP_TIMEOUT", "1")],
            &[("WSD_UP_TIMEOUT", "1")],
            programs,
        );
        assert_eq!(gated.elapsed, SECONDS(4));
    }

    #[test]
    fn a_docker_that_cannot_be_started_for_a_poll_fails_at_once() {
        let programs = Recording::exiting(0).polling([None]);
        let gated = gated(SECONDS(10), programs);
        let expected = failure(1, "docker cannot be started: no such program".to_owned());
        assert_eq!(gated.answer, Err(expected));
        assert_eq!((gated.polls, gated.elapsed), (1, Duration::ZERO));
    }

    #[test]
    fn a_failed_start_runs_no_poll() {
        let gated = gated(SECONDS(10), Recording::exiting(3));
        assert_eq!(gated.answer.expect_err("a failure").exit, 3);
        assert_eq!(gated.polls, 0);
    }

    #[test]
    fn an_interrupt_noted_during_a_sleep_ends_up_within_a_slice() {
        let interrupts = std::sync::Arc::new(Interrupts::new());
        let host = host(&[ENV_FILE, WORKSPACE_FILE]);
        let noted = std::sync::Arc::clone(&interrupts);
        let sleeps = std::sync::Arc::new(AtomicUsize::new(0));
        let counted = std::sync::Arc::clone(&sleeps);
        host.set_on_sleep(move || {
            if counted.fetch_add(1, Ordering::SeqCst) == 2 {
                noted.note();
            }
        });
        let programs =
            Recording::exiting(0).polling([answered(&ps(&[("api", "running", "starting")]))]);
        let gated = gated_on(
            &two_services(),
            None,
            SECONDS(30),
            &[],
            &[],
            programs,
            &interrupts,
            &host,
        );
        assert_eq!(gated.answer, Err(interrupted()));
        assert_eq!(gated.elapsed, Duration::from_millis(300));
        assert_eq!(gated.polls, 1);
    }

    #[test]
    fn a_whole_down_takes_the_compose_project_down() {
        for service in [None, Some("*")] {
            let downed = down(&two_services(), "alpha", service, Recording::exiting(0));
            assert_eq!(downed.answer, Ok(()));
            assert_eq!(downed.err, "");
            assert_eq!(args_of(&downed.calls), [argv(&["down"])], "{service:?}");
        }
    }

    #[test]
    fn a_partial_down_stops_then_removes_the_matched_services() {
        let downed = down(&two_services(), "alpha", Some("api"), Recording::exiting(0));
        assert_eq!(downed.answer, Ok(()));
        assert_eq!(
            args_of(&downed.calls),
            [argv(&["stop", "api"]), argv(&["rm", "-f", "api"])]
        );
    }

    #[test]
    fn a_down_call_carries_the_compose_environment_and_streams_to_stderr_alone() {
        let mut programs = Recording::exiting(0);
        programs.lines = &[b"Container api  Removed"];
        let downed = down(&two_services(), "alpha", None, programs);
        assert_eq!(downed.err, "Container api  Removed\n");
        let expected = Recorded {
            program: Program::Argv,
            args: argv(&["down"]),
            cwd: PathBuf::from("/ws"),
            timeout: None,
            env: pairs(&[
                ("WINTER_PORT_BASE", "4020"),
                ("COMPOSE_PROJECT_NAME", "winter-alpha"),
                ("WSD_PORT_API", "4020"),
                ("WSD_PORT_DB", "4021"),
            ]),
            remove: vec!["WINTER_ENV".to_owned()],
            stdin: Stdin::Inherit,
            group: Group::Shared,
            interrupts: Some(downed.interrupts),
        };
        assert_eq!(downed.calls, [expected]);
    }

    #[test]
    fn a_failed_stop_answers_its_code_and_removes_nothing() {
        let downed = down(&two_services(), "alpha", Some("api"), Recording::exiting(1));
        assert_eq!(downed.answer.expect_err("a failure").exit, 1);
        assert_eq!(args_of(&downed.calls), [argv(&["stop", "api"])]);
    }

    #[test]
    fn a_failed_removal_after_a_stop_answers_its_code() {
        let mut programs = Recording::exiting(3);
        programs.first = Mutex::new([Script::Exit(Exit::Code(0))].into());
        let downed = down(&two_services(), "alpha", Some("api"), programs);
        assert_eq!(downed.answer.expect_err("a failure").exit, 3);
        assert_eq!(
            args_of(&downed.calls),
            [argv(&["stop", "api"]), argv(&["rm", "-f", "api"])]
        );
    }

    #[test]
    fn an_interrupt_during_the_stop_answers_interrupted_and_removes_nothing() {
        let programs = Recording::new(Script::Interrupted);
        let downed = down(&two_services(), "alpha", Some("api"), programs);
        assert_eq!(downed.answer, Err(interrupted()));
        assert_eq!(args_of(&downed.calls), [argv(&["stop", "api"])]);
    }

    #[test]
    fn a_scope_with_a_compose_file_and_no_declared_service_is_taken_down() {
        let downed = down(BOTH_FILES, "alpha", None, Recording::exiting(0));
        assert_eq!(downed.answer, Ok(()));
        assert_eq!(args_of(&downed.calls), [argv(&["down"])]);
    }

    #[test]
    fn an_empty_scope_stops_nothing() {
        let downed = down("", "alpha", None, Recording::exiting(0));
        assert_eq!(downed.answer, Ok(()));
        assert_eq!(downed.err, "no alpha services declared, nothing stopped\n");
        assert_eq!(downed.calls, []);
    }

    #[test]
    fn a_pattern_that_matches_no_service_stops_nothing() {
        let downed = down(&two_services(), "alpha", Some("zz"), Recording::exiting(0));
        assert_eq!(downed.answer, Ok(()));
        assert_eq!(downed.err, "no service matched alpha/zz, nothing stopped\n");
        assert_eq!(downed.calls, []);
    }

    #[test]
    fn a_precondition_fails_down_with_no_call() {
        let unfiled = services(&[("api", "project")]);
        let gone = "environment_compose_file = \"gone.yml\"\n";
        let path = PathBuf::from(format!("{DIRECTORY}/gone.yml"));
        for (config, precondition) in [
            (unfiled.as_str(), Precondition::NoComposeFile),
            (gone, Precondition::ComposeFileMissing { path }),
        ] {
            let downed = down(config, "alpha", None, Recording::exiting(0));
            assert_eq!(downed.answer, Err(failure(1, precondition.to_string())));
            assert_eq!(downed.calls, []);
        }

        let (answer, _) = invoke_with(
            &files(&two_services()),
            20,
            "",
            &host(&[ENV_FILE]),
            &NoPrograms,
            |call| Docker::default().down(call, &target(), &environment()),
        );
        let expected = failure(1, Precondition::NoPrefix.to_string());
        assert_eq!(answer, Err(expected));
    }

    #[test]
    fn a_down_without_a_port_base_sets_no_port_and_retries_nothing() {
        let env = [
            ("WINTER_ENV", "alpha"),
            ("WINTER_WORKSPACE_PORT_BASE", "4000"),
            ("WINTER_SERVICE_PREFIX", "winter"),
        ];
        // A scripted compose failure.
        let programs = Recording::exiting(1);
        let downed = act(&two_services(), "alpha", None, programs, |call, target| {
            Docker::default().down(call, target, &launch(&env))
        });
        assert_eq!(downed.answer.expect_err("a failure").exit, 1);
        let [call] = &downed.calls[..] else {
            panic!("one call: {:?}", downed.calls);
        };
        assert_eq!(call.args, argv(&["down"]));
        let mut expected = pairs(&env);
        expected.extend(pairs(&[("COMPOSE_PROJECT_NAME", "winter-alpha")]));
        assert_eq!(call.env, expected);
    }

    #[test]
    fn no_down_call_removes_a_volume_or_an_image() {
        for service in [None, Some("*"), Some("api"), Some("*b*")] {
            let downed = down(&two_services(), "alpha", service, Recording::exiting(0));
            assert!(!downed.calls.is_empty(), "{service:?}");
            for word in downed.calls.iter().flat_map(|call| &call.args) {
                let removing = ["-v", "--volumes", "--rmi"];
                assert!(
                    !removing.iter().any(|flag| word.starts_with(flag)),
                    "{service:?}: {word}"
                );
            }
        }
    }

    /// Files that count their reads.
    struct Counted {
        files: MemoryFiles,
        reads: AtomicUsize,
    }

    impl ReadFiles for Counted {
        fn read(&self, path: &Path) -> io::Result<Option<Vec<u8>>> {
            self.reads.fetch_add(1, Ordering::SeqCst);
            self.files.read(path)
        }

        fn is_file(&self, path: &Path) -> bool {
            self.files.is_file(path)
        }

        fn exists(&self, path: &Path) -> bool {
            self.files.exists(path)
        }

        fn missing(&self, path: &Path) -> bool {
            self.files.missing(path)
        }

        fn is_dir(&self, path: &Path) -> bool {
            self.files.is_dir(path)
        }

        fn is_executable(&self, path: &Path) -> bool {
            self.files.is_executable(path)
        }

        fn entries(&self, path: &Path) -> io::Result<Vec<OsString>> {
            self.files.entries(path)
        }

        fn read_link(&self, path: &Path) -> io::Result<Option<PathBuf>> {
            self.files.read_link(path)
        }
    }

    #[test]
    fn one_value_reads_the_file_once_across_threads_and_a_fresh_value_reads_it_again() {
        let counted = Counted {
            files: files(""),
            reads: AtomicUsize::new(0),
        };
        let docker = Docker::default();
        let status = |docker: &Docker| {
            invoke(&counted, 20, |call| {
                docker.status(call, &target(), &environment())
            })
        };

        std::thread::scope(|scope| {
            scope.spawn(|| status(&docker));
            scope.spawn(|| status(&docker));
        });
        assert_eq!(counted.reads.load(Ordering::SeqCst), 1);

        let (answer, _) = status(&Docker::default());
        answer.expect("the document of an empty scope");
        assert_eq!(counted.reads.load(Ordering::SeqCst), 2);
    }

    /// One program call as the port was given it.
    #[derive(Debug, PartialEq, Eq)]
    struct Made {
        program: Program,
        args: Vec<OsString>,
        cwd: PathBuf,
        timeout: Option<Duration>,
        env: usize,
        remove: Vec<OsString>,
        stdin: Stdin,
        group: Group,
        interruptible: bool,
    }

    /// The call a doctor check makes with `args`.
    fn doctor_call(args: &[&str]) -> Made {
        Made {
            program: Program::Argv,
            args: args.iter().map(OsString::from).collect(),
            cwd: PathBuf::from("/ws"),
            timeout: None,
            env: 0,
            remove: MANAGED_NAMES.map(OsString::from).to_vec(),
            stdin: Stdin::Null,
            group: Group::Inherit,
            interruptible: false,
        }
    }

    /// A program port that records each call and answers the next scripted result.
    struct Scripted {
        answers: Mutex<VecDeque<io::Result<Finished>>>,
        made: Mutex<Vec<Made>>,
    }

    impl RunPrograms for Scripted {
        fn run(&self, call: &Call<'_>) -> io::Result<Finished> {
            let owned = |words: &[&OsStr]| words.iter().map(|&word| word.to_owned()).collect();
            self.made.lock().expect("the calls").push(Made {
                program: call.program,
                args: owned(call.args),
                cwd: call.cwd.to_owned(),
                timeout: call.timeout,
                env: call.env.len(),
                remove: owned(call.remove),
                stdin: call.stdin,
                group: call.group,
                interruptible: call.interrupts.is_some(),
            });
            let mut answers = self.answers.lock().expect("the answers");
            answers.pop_front().expect("a scripted answer")
        }
    }

    fn finished(exit: Exit, stdout: &str, stderr: &str) -> io::Result<Finished> {
        Ok(Finished {
            exit,
            stdout: stdout.into(),
            stderr: stderr.into(),
        })
    }

    /// The checks of a doctor whose two calls answer `answers`, after asserting that it made exactly those
    /// calls, read no file, and wrote nothing.
    fn doctor(answers: [io::Result<Finished>; 2]) -> Vec<DoctorCheck> {
        let programs = Scripted {
            answers: Mutex::new(answers.into()),
            made: Mutex::default(),
        };
        let counted = Counted {
            files: files(""),
            reads: AtomicUsize::new(0),
        };
        let host = MemoryHost::default();
        let (checks, err) = invoke_with(&counted, 20, "acme", &host, &programs, |call| {
            Docker::default().doctor(call)
        });
        assert_eq!(
            *programs.made.lock().expect("the calls"),
            [
                doctor_call(&["docker", "info"]),
                doctor_call(&["docker", "compose", "version"]),
            ]
        );
        assert_eq!(counted.reads.load(Ordering::SeqCst), 0);
        assert_eq!(err, "");
        checks
    }

    fn passed(name: &'static str, message: &str) -> DoctorCheck {
        DoctorCheck {
            name,
            status: CheckStatus::Pass,
            message: Some(message.to_owned()),
            remediation: None,
        }
    }

    const DAEMON_REMEDIATION: &str = "Start the docker daemon, or check permissions on its socket \
                                      (e.g. your user's membership of the docker group).";
    const COMPOSE_REMEDIATION: &str = "Install the Docker Compose v2 plugin, or Docker Desktop.";

    fn failed(name: &'static str, message: &str, remediation: &str) -> DoctorCheck {
        DoctorCheck {
            name,
            status: CheckStatus::Fail,
            message: Some(message.to_owned()),
            remediation: Some(remediation.to_owned()),
        }
    }

    const VERSION: &str = "Docker Compose version v2.29.0";

    fn composed() -> io::Result<Finished> {
        finished(Exit::Code(0), &format!("{VERSION}\n"), "")
    }

    #[test]
    fn doctor_passes_the_daemon_then_compose_with_its_trimmed_version() {
        let checks = doctor([finished(Exit::Code(0), "Client:\n", ""), composed()]);
        assert_eq!(
            checks,
            [
                passed("docker daemon", "docker daemon is reachable"),
                passed("docker compose v2", VERSION),
            ]
        );
    }

    #[test]
    fn a_failed_daemon_check_names_the_first_line_of_stderr_and_compose_is_still_checked() {
        let stderr = "permission denied\nsecond line\n";
        let checks = doctor([finished(Exit::Code(1), "Client:\n", stderr), composed()]);
        assert_eq!(
            checks,
            [
                failed(
                    "docker daemon",
                    "docker daemon is not reachable: permission denied",
                    DAEMON_REMEDIATION,
                ),
                passed("docker compose v2", VERSION),
            ]
        );
    }

    #[test]
    fn a_failed_check_with_an_empty_stderr_names_the_first_line_of_stdout() {
        let checks = doctor([
            finished(Exit::Signal(9), "cut short\nmore\n", ""),
            finished(Exit::Code(125), "", ""),
        ]);
        assert_eq!(
            checks,
            [
                failed(
                    "docker daemon",
                    "docker daemon is not reachable: cut short",
                    DAEMON_REMEDIATION,
                ),
                failed(
                    "docker compose v2",
                    "docker compose v2 not available: ",
                    COMPOSE_REMEDIATION,
                ),
            ]
        );
    }

    #[test]
    fn a_docker_that_cannot_be_started_fails_both_checks_naming_the_cause() {
        let unstartable = || Err(io::Error::other("no such program"));
        let checks = doctor([unstartable(), unstartable()]);
        assert_eq!(
            checks,
            [
                failed(
                    "docker daemon",
                    "docker daemon is not reachable: no such program",
                    DAEMON_REMEDIATION,
                ),
                failed(
                    "docker compose v2",
                    "docker compose v2 not available: no such program",
                    COMPOSE_REMEDIATION,
                ),
            ]
        );
    }

    fn parse(stdout: &str) -> (PsOutput, String) {
        let mut err = Vec::new();
        let mut diagnostics = Diagnostics {
            err: &mut err,
            log: Log::DEFAULT,
        };
        let output = parse_ps(stdout, &mut diagnostics);
        (output, String::from_utf8(err).expect("UTF-8"))
    }

    fn containers(stdout: &str) -> Vec<PsContainer> {
        match parse(stdout).0 {
            PsOutput::Containers(containers) => containers,
            PsOutput::Malformed => panic!("malformed: {stdout}"),
        }
    }

    const SKIPPED: &str = "warning: skipped output of `docker compose ps` that is no container\n";
    const API: &str = r#"{"Service":"api","Name":"p-api-1","ID":"a1","State":"running"}"#;
    const DB: &str = r#"{"Service":"db","Name":"p-db-1","ID":"d1","State":"exited"}"#;

    #[test]
    fn no_output_and_an_empty_array_are_no_container() {
        for stdout in ["", " \n\t\n", "[]", "[]\n", "[1, \"a\"]"] {
            let none = (PsOutput::Containers(Vec::new()), String::new());
            assert_eq!(parse(stdout), none, "{stdout:?}");
        }
    }

    #[test]
    fn an_array_and_the_same_objects_on_lines_read_alike() {
        let array = containers(&format!("[{API},\n 7, {DB}]"));
        assert_eq!(array.len(), 2);
        assert_eq!(containers(&format!("{API}\n\n{DB}\n")), array);
        assert_eq!(array[0].service.as_deref(), Some("api"));
        assert_eq!(array[1].state, "exited");
    }

    #[test]
    fn a_line_that_is_no_object_is_skipped_with_one_warning_per_call() {
        let stdout = format!("warning: a\n{API}\n[1]\n");
        let (output, err) = parse(&stdout);
        assert_eq!(output, PsOutput::Containers(containers(API)));
        assert_eq!(err, SKIPPED);
    }

    #[test]
    fn output_with_no_container_is_malformed() {
        for stdout in ["not json", "[", "7\n\"a\""] {
            assert_eq!(parse(stdout).0, PsOutput::Malformed, "{stdout:?}");
        }
    }

    #[test]
    fn a_container_reads_each_field_docker_names() {
        let stdout = r#"{"Service":"api","Name":"p-api-1","ID":"a1","State":"running","Health":"healthy",
            "StartedAt":"2026-01-02T03:04:05Z","Publishers":[{"PublishedPort":0},{"PublishedPort":8080},
            {"PublishedPort":8080},{"PublishedPort":5432},{"PublishedPort":-1},{"TargetPort":9}]}"#;
        let expected = PsContainer {
            service: Some("api".to_owned()),
            name: Some("p-api-1".to_owned()),
            id: Some("a1".to_owned()),
            state: "running".to_owned(),
            health: Some("healthy".to_owned()),
            published: vec![8080, 5432],
            started_at: Some("2026-01-02T03:04:05Z".to_owned()),
        };
        assert_eq!(containers(&format!("[{stdout}]")), [expected]);

        let bare = PsContainer {
            service: None,
            name: None,
            id: None,
            state: String::new(),
            health: None,
            published: Vec::new(),
            started_at: None,
        };
        let empty = r#"{"Health":"","StartedAt":"","Publishers":null}"#;
        for stdout in ["{}", empty] {
            assert_eq!(containers(stdout), std::slice::from_ref(&bare), "{stdout}");
        }
        let nested = containers(r#"{"Health":{"Status":"unhealthy"}}"#);
        assert_eq!(nested[0].health.as_deref(), Some("unhealthy"));
    }

    /// The state and health of a container docker names `state` and `health`.
    fn observed(state: &str, health: &str) -> (State, Health) {
        let stdout = format!(r#"{{"State":"{state}","Health":"{health}"}}"#);
        containers(&stdout)[0].observed()
    }

    #[test]
    fn a_running_container_takes_the_health_of_its_healthcheck() {
        for (health, expected) in [
            ("healthy", Health::Healthy),
            ("", Health::Unknown),
            ("starting", Health::Unknown),
            ("unhealthy", Health::Unhealthy),
        ] {
            let expected = (State::Running, expected);
            assert_eq!(observed("running", health), expected, "{health:?}");
        }
    }

    #[test]
    fn a_container_that_is_not_running_has_unknown_health() {
        for state in ["exited", "created", "dead", "removing", "paused"] {
            let expected = (State::Stopped, Health::Unknown);
            assert_eq!(observed(state, "healthy"), expected, "{state}");
        }
        for state in ["restarting", "other", ""] {
            let expected = (State::Unknown, Health::Unknown);
            assert_eq!(observed(state, "healthy"), expected, "{state:?}");
        }
    }

    #[test]
    fn a_declared_service_with_no_container_is_stopped() {
        let status = status_of(&two_services(), "alpha", None, &[], listed(""));
        assert_eq!(status.document().services, [absent("api"), absent("db")]);
        let expected = ServiceStatus {
            runtime_id: None,
            name: "api".to_owned(),
            state: State::Stopped,
            health: Health::Unknown,
            ports: Vec::new(),
            handle: None,
            log_path: None,
            since: None,
        };
        assert_eq!(absent("api"), expected);
    }

    /// What `status` of one target did: its answer, stderr, the calls it made, and the address of its
    /// interrupts.
    struct Observed {
        answer: Result<StatusDocument, ProviderFailure>,
        err: String,
        calls: Vec<Recorded>,
        checks: Vec<Recorded>,
        interrupts: usize,
    }

    impl Observed {
        fn document(&self) -> &EnvStatus {
            let document = self.answer.as_ref().expect("a document");
            let [env] = &document.envs[..] else {
                panic!("one env: {document:?}");
            };
            env
        }

        fn names(&self) -> Vec<&str> {
            let services = &self.document().services;
            services.iter().map(|held| held.name.as_str()).collect()
        }
    }

    /// A program port that records each captured call and answers all of them alike.
    struct Listing {
        /// `None` for a docker that cannot be started.
        finished: Option<Finished>,
        /// Whether an interrupt arrives while the call runs.
        interrupted: bool,
        calls: Mutex<Vec<Recorded>>,
        /// What the project check prints.
        labels: &'static str,
        checks: Mutex<Vec<Recorded>>,
    }

    impl RunPrograms for Listing {
        fn run(&self, call: &Call<'_>) -> io::Result<Finished> {
            if matches!(call.args, [docker, ps, ..] if *docker == "docker" && *ps == "ps") {
                self.checks.lock().expect("checks").push(recorded(call));
                return finished(Exit::Code(0), self.labels, "");
            }
            self.calls.lock().expect("calls").push(recorded(call));
            if self.interrupted {
                call.interrupts.expect("interrupts").note();
            }
            let finished = self.finished.clone();
            finished.ok_or_else(|| io::Error::other("no such program"))
        }

        fn stream_until(
            &self,
            _: &Call<'_>,
            _: &(dyn Fn() -> bool + Sync),
            _: &mut dyn FnMut(&[u8]),
        ) -> io::Result<Ended> {
            panic!("the call of `status` is captured")
        }
    }

    fn ending(exit: Exit, stdout: &str, stderr: &str) -> Listing {
        Listing {
            finished: finished(exit, stdout, stderr).ok(),
            interrupted: false,
            calls: Mutex::default(),
            labels: "",
            checks: Mutex::default(),
        }
    }

    fn listed(stdout: &str) -> Listing {
        ending(Exit::Code(0), stdout, "")
    }

    fn status_of(
        config: &str,
        scope: &str,
        service: Option<&str>,
        env: &[(&str, &str)],
        programs: Listing,
    ) -> Observed {
        status_with("winter", config, scope, service, env, programs)
    }

    fn status_with(
        prefix: &str,
        config: &str,
        scope: &str,
        service: Option<&str>,
        env: &[(&str, &str)],
        programs: Listing,
    ) -> Observed {
        let target = Target {
            scope: scope.to_owned(),
            service: service.map(str::to_owned),
        };
        let host = host(&[ENV_FILE, WORKSPACE_FILE]);
        let ((answer, interrupts), err) =
            invoke_with(&files(config), 20, prefix, &host, &programs, |call| {
                let answer = Docker::default().status(call, &target, &launch(env));
                (answer, address(call.interrupts))
            });
        Observed {
            answer,
            err,
            calls: programs.calls.into_inner().expect("calls"),
            checks: programs.checks.into_inner().expect("checks"),
            interrupts,
        }
    }

    /// Two replicas of `api`, one `db`, and `cache`, which nothing declares, out of declaration order.
    const PROJECT: &str = concat!(
        r#"{"Service":"cache","Name":"winter-alpha-cache-1","State":"running"}"#,
        "\n",
        r#"{"Service":"api","Name":"winter-alpha-api-1","State":"running","Health":"healthy","#,
        r#""Publishers":[{"PublishedPort":4020}],"StartedAt":"2026-01-02T03:04:05Z"}"#,
        "\n",
        r#"{"Service":"db","ID":"d1","State":"exited"}"#,
        "\n",
        r#"{"Service":"api","Name":"winter-alpha-api-2","State":"restarting"}"#,
        "\n",
    );

    fn undeclared(service: &str) -> String {
        format!(
            "warning: service \"{service}\" of compose project winter-alpha is not declared in config.toml, \
             so no target selects it and no gate covers it\n"
        )
    }

    #[test]
    fn status_answers_each_replica_in_declaration_order_then_each_undeclared_service() {
        let status = status_of(&two_services(), "alpha", None, &[], listed(PROJECT));
        assert_eq!(status.names(), ["api", "api", "db", "cache"]);
        assert_eq!(status.err, undeclared("cache"));
        let document = status.document();
        assert_eq!(document.env, "alpha");
        assert_eq!(document.session, None);
        let first = ServiceStatus {
            runtime_id: None,
            name: "api".to_owned(),
            state: State::Running,
            health: Health::Healthy,
            ports: vec![4020],
            handle: Some("winter-alpha-api-1".to_owned()),
            log_path: None,
            since: Some("2026-01-02T03:04:05Z".to_owned()),
        };
        assert_eq!(document.services[0], first);
        let second = &document.services[1];
        assert_eq!(second.handle.as_deref(), Some("winter-alpha-api-2"));
        assert_eq!(second.state, State::Unknown);
        assert_eq!(document.services[2].handle.as_deref(), Some("d1"));
    }

    #[test]
    fn status_keeps_the_services_the_target_matches() {
        let status = status_of(&two_services(), "alpha", Some("a*"), &[], listed(PROJECT));
        assert_eq!(status.names(), ["api", "api"]);
        assert_eq!(status.err, "");

        let status = status_of(
            &two_services(),
            "alpha",
            Some("cache"),
            &[],
            listed(PROJECT),
        );
        assert_eq!(status.names(), ["cache"]);
        assert_eq!(status.err, undeclared("cache"));
    }

    #[test]
    fn a_compose_file_with_no_declared_service_reports_what_docker_holds() {
        let status = status_of(BOTH_FILES, "alpha", None, &[], listed(API));
        assert_eq!(status.names(), ["api"]);
        assert_eq!(status.err, undeclared("api"));
    }

    #[test]
    fn a_container_with_neither_name_nor_id_has_no_handle() {
        let stdout = r#"{"Service":"api","State":"running"}"#;
        let status = status_of(&two_services(), "alpha", Some("api"), &[], listed(stdout));
        assert_eq!(status.document().services[0].handle, None);
    }

    #[test]
    fn status_retains_the_full_id_separately_from_the_reusable_container_name() {
        let id = "a".repeat(64);
        let stdout = format!(
            r#"{{"Service":"api","Name":"winter-alpha-api-1","ID":"{id}","State":"running"}}"#
        );
        let status = status_of(&two_services(), "alpha", Some("api"), &[], listed(&stdout));
        let service = &status.document().services[0];
        assert_eq!(service.handle.as_deref(), Some("winter-alpha-api-1"));
        assert_eq!(service.runtime_id.as_deref(), Some(id.as_str()));
    }

    #[test]
    fn the_port_base_is_the_integer_the_scope_holds() {
        for (value, expected) in [("4020", Some(4020)), ("x", None)] {
            let env = [("WINTER_PORT_BASE", value)];
            let status = status_of(&two_services(), "alpha", None, &env, listed(""));
            assert_eq!(status.document().port_base, expected, "{value}");
        }

        let config = format!("{BOTH_FILES}{}", services(&[("db", "workspace")]));
        let env = [
            ("WINTER_PORT_BASE", "4020"),
            ("WINTER_WORKSPACE_PORT_BASE", "4000"),
        ];
        let status = status_of(&config, "workspace", None, &env, listed(""));
        assert_eq!(status.document().port_base, Some(4000));
        let [call] = &status.calls[..] else {
            panic!("one call: {:?}", status.calls);
        };
        assert!(
            call.env
                .contains(&("WSD_PORT_DB".to_owned(), "4000".to_owned())),
            "{:?}",
            call.env
        );
    }

    #[test]
    fn status_lists_the_containers_of_the_compose_project() {
        let env = [("WINTER_PORT_BASE", "4020")];
        let status = status_of(&two_services(), "alpha", None, &env, listed(""));
        let expected = Recorded {
            program: Program::Argv,
            args: argv(&["ps", "--all", "--no-trunc", "--format", "json"]),
            cwd: PathBuf::from("/ws"),
            timeout: None,
            env: pairs(&[
                ("WINTER_PORT_BASE", "4020"),
                ("COMPOSE_PROJECT_NAME", "winter-alpha"),
                ("WSD_PORT_API", "4020"),
                ("WSD_PORT_DB", "4021"),
            ]),
            remove: vec!["WINTER_ENV".to_owned()],
            stdin: Stdin::Inherit,
            group: Group::Shared,
            interrupts: Some(status.interrupts),
        };
        assert_eq!(status.calls, [expected]);
    }

    #[test]
    fn an_empty_scope_is_a_document_with_no_service_and_no_call() {
        let env = [("WINTER_PORT_BASE", "4020")];
        let status = status_of("", "alpha", None, &env, listed(PROJECT));
        let expected = status_document("alpha", None, Vec::new());
        assert_eq!(status.answer, Ok(expected));
        assert_eq!(status.calls, []);
    }

    #[test]
    fn a_precondition_fails_status_with_no_call() {
        let unfiled = services(&[("api", "project")]);
        let gone = "environment_compose_file = \"gone.yml\"\n";
        let path = PathBuf::from(format!("{DIRECTORY}/gone.yml"));
        for (prefix, config, precondition) in [
            ("winter", unfiled.as_str(), Precondition::NoComposeFile),
            ("", unfiled.as_str(), Precondition::NoPrefix),
            ("winter", gone, Precondition::ComposeFileMissing { path }),
        ] {
            let status = status_with(prefix, config, "alpha", None, &[], listed(""));
            assert_eq!(status.answer, Err(failure(1, precondition.to_string())));
            assert_eq!(status.calls, []);
        }
    }

    #[test]
    fn a_failed_listing_answers_its_code_and_stderr() {
        let stderr = "Cannot connect to the Docker daemon\n";
        for (exit, code) in [(Exit::Code(1), 1), (Exit::Signal(15), 241)] {
            let programs = ending(exit, "", stderr);
            let status = status_of(&two_services(), "alpha", None, &[], programs);
            let failed = status.answer.expect_err("a failure");
            assert_eq!(failed.exit, code);
            assert!(
                failed
                    .message
                    .ends_with(": Cannot connect to the Docker daemon"),
                "{failed}"
            );
        }
    }

    #[test]
    fn a_listing_that_cannot_be_started_fails_naming_the_cause() {
        let mut programs = listed("");
        programs.finished = None;
        let status = status_of(&two_services(), "alpha", None, &[], programs);
        let expected = failure(1, "docker cannot be started: no such program".to_owned());
        assert_eq!(status.answer, Err(expected));
    }

    #[test]
    fn an_interrupt_during_the_listing_answers_interrupted() {
        let mut programs = ending(Exit::Signal(9), "", "cut short");
        programs.interrupted = true;
        let status = status_of(&two_services(), "alpha", None, &[], programs);
        assert_eq!(status.answer, Err(interrupted()));
    }

    #[test]
    fn output_that_cannot_be_read_is_a_failed_observation() {
        let status = status_of(&two_services(), "alpha", None, &[], listed("not json"));
        let message = "compose ps output could not be read for project winter-alpha";
        assert_eq!(status.answer, Err(failure(1, message.to_owned())));
    }

    fn scope_of(file: &str) -> ComposeScope {
        ComposeScope {
            scope: "alpha".to_owned(),
            kind: ScopeKind::Env,
            project: "winter-alpha".to_owned(),
            file: PathBuf::from(file),
        }
    }

    #[test]
    fn a_project_is_owned_when_no_container_is_foreign() {
        let scope = scope_of("/ws/a.yml");
        for stdout in [
            "",
            "\n",
            "\"/ws/a.yml\"\n",
            "\"/ws/b.yml,/ws/a.yml\"\n\"/ws/a.yml\"\n",
        ] {
            assert_eq!(
                ownership_of(stdout, &scope),
                Ok(Ownership::Owned),
                "{stdout:?}"
            );
        }
    }

    #[test]
    fn a_container_whose_label_lacks_the_file_as_an_identical_string_is_foreign() {
        let scope = scope_of("/ws/a.yml");
        let old = "/ws/.winter/config/winter-service-docker/a.yml";
        for label in ["", old, "/ws/a.yml/", "/ws/a.yml.bak,/ws/b.yml"] {
            let stdout = format!("\"/ws/a.yml\"\n{label:?}\n");
            let expected = Ownership::Foreign {
                project: "winter-alpha".to_owned(),
                config_files: label.to_owned(),
            };
            assert_eq!(ownership_of(&stdout, &scope), Ok(expected), "{label:?}");
        }
    }

    #[test]
    fn a_line_that_is_no_json_string_is_no_answer() {
        let scope = scope_of("/ws/a.yml");
        for stdout in ["not json\n", "42\n", "\"/ws/a.yml\"\nnot json\n"] {
            assert_eq!(ownership_of(stdout, &scope), Err(()), "{stdout:?}");
        }
    }

    #[test]
    fn a_failed_check_names_the_call_and_the_project() {
        let mut programs = Recording::exiting(0);
        programs.labels = "not json\n";
        let upped = up(&two_services(), "alpha", None, programs);
        let message = "docker ps project check output could not be read for project winter-alpha";
        assert_eq!(upped.answer, Err(failure(1, message.to_owned())));
        assert_eq!(upped.calls, []);
    }

    #[test]
    fn the_foreign_message_names_the_project_the_label_the_file_and_both_removals() {
        let mut programs = Recording::exiting(0);
        programs.labels = "\"/elsewhere/a.yml\"\n";
        let upped = up(&two_services(), "alpha", None, programs);
        let message = upped.answer.expect_err("refused").message;
        for part in [
            "winter-alpha",
            "/elsewhere/a.yml",
            ENV_FILE,
            "`docker compose -p winter-alpha down`",
            "`docker rm -f <id>…`",
        ] {
            assert!(message.contains(part), "{part}: {message}");
        }
    }

    #[test]
    fn the_project_check_is_one_captured_call_in_the_compose_environment() {
        let upped = up(&two_services(), "alpha", None, Recording::exiting(0));
        let expected = Recorded {
            program: Program::Argv,
            args: [
                "docker",
                "ps",
                "--all",
                "--no-trunc",
                "--filter",
                "label=com.docker.compose.project=winter-alpha",
                "--format",
                r#"{{json (.Label "com.docker.compose.project.config_files")}}"#,
            ]
            .map(str::to_owned)
            .to_vec(),
            cwd: PathBuf::from("/ws"),
            timeout: None,
            env: pairs(&[
                ("WINTER_PORT_BASE", "4020"),
                ("COMPOSE_PROJECT_NAME", "winter-alpha"),
                ("WSD_PORT_API", "4020"),
                ("WSD_PORT_DB", "4021"),
            ]),
            remove: vec!["WINTER_ENV".to_owned()],
            stdin: Stdin::Null,
            group: Group::Inherit,
            interrupts: None,
        };
        assert_eq!(upped.checks, [expected]);
        assert_eq!(upped.calls.len(), 1);
    }

    #[test]
    fn a_foreign_project_is_refused_by_up_and_down_after_the_check_and_before_any_effect() {
        let own = own_label();
        let foreign = format!("{own}\n\"/elsewhere/a.yml\"\n");
        let foreign: &'static str = Box::leak(foreign.into_boxed_str());
        for action in [up, down] {
            let mut programs = Recording::exiting(0);
            programs.labels = foreign;
            let acted = action(&two_services(), "alpha", None, programs);
            assert_eq!(acted.answer.expect_err("refused").exit, 1);
            assert_eq!(acted.checks.len(), 1);
            assert_eq!(acted.calls, []);
            assert_eq!(acted.err, "");
        }
    }

    #[test]
    fn an_owned_project_goes_on_after_one_check() {
        let own: &'static str = Box::leak(format!("{}\n", own_label()).into_boxed_str());
        for action in [up, down] {
            let mut programs = Recording::exiting(0);
            programs.labels = own;
            let acted = action(&two_services(), "alpha", None, programs);
            assert_eq!(acted.answer, Ok(()));
            assert_eq!(acted.checks.len(), 1);
            assert_eq!(acted.calls.len(), 1);
        }
    }

    #[test]
    fn a_selection_that_matches_no_service_records_no_project_check_even_of_a_foreign_project() {
        let mut programs = Recording::exiting(0);
        programs.labels = "\"/elsewhere/a.yml\"\n";
        let upped = up(&two_services(), "alpha", Some("zz"), programs);
        assert_eq!(upped.answer, Ok(()));
        assert_eq!(upped.checks, []);
        assert_eq!(upped.calls, []);
    }

    #[test]
    fn a_scope_without_a_compose_file_records_no_project_check() {
        let config = services(&[("api", "project")]);
        for action in [up, down] {
            let acted = action(&config, "alpha", None, Recording::exiting(0));
            assert!(acted.answer.is_err());
            assert_eq!(acted.checks, []);
            assert_eq!(acted.calls, []);
        }
        let status = status_of(&config, "alpha", None, &[], listed(""));
        assert!(status.answer.is_err());
        assert_eq!(status.checks, []);
    }

    #[test]
    fn a_foreign_project_reports_no_status_and_lists_nothing() {
        let mut programs = listed(PROJECT);
        programs.labels = "\"/elsewhere/a.yml\"\n";
        let status = status_of(&two_services(), "alpha", None, &[], programs);
        assert_eq!(status.answer.expect_err("refused").exit, 1);
        assert_eq!(status.checks.len(), 1);
        assert_eq!(status.calls, []);
    }

    #[test]
    fn a_failed_check_of_status_is_the_failure_of_the_call() {
        let mut programs = listed(PROJECT);
        programs.labels = "not json";
        let status = status_of(&two_services(), "alpha", None, &[], programs);
        assert!(status.answer.is_err());
        assert_eq!(status.calls, []);
    }

    /// A port for restarts: containers calls answer from `containers` by project and service, restarts end as
    /// `endings` in turn (then 0), and every call is recorded.
    struct Restarts {
        containers: Vec<(&'static str, &'static str, String)>,
        endings: Mutex<VecDeque<Script>>,
        runs: Mutex<Vec<Recorded>>,
        restarts: Mutex<Vec<Recorded>>,
        /// The interrupts of the calls of `logged`, which a script notes.
        interrupts: Interrupts,
    }

    impl Restarts {
        fn new(containers: Vec<(&'static str, &'static str, String)>) -> Self {
            Self {
                containers,
                endings: Mutex::default(),
                runs: Mutex::default(),
                restarts: Mutex::default(),
                interrupts: Interrupts::new(),
            }
        }

        fn ending(self, endings: &[Script]) -> Self {
            *self.endings.lock().expect("endings") = endings.iter().copied().collect();
            self
        }
    }

    impl RunPrograms for Restarts {
        fn run(&self, call: &Call<'_>) -> io::Result<Finished> {
            self.runs.lock().expect("runs").push(recorded(call));
            let args: Vec<String> = call.args.iter().map(|word| text(word)).collect();
            let has = |wanted: String| args.contains(&wanted);
            let out = self
                .containers
                .iter()
                .find(|(project, service, _)| {
                    has(format!("label=com.docker.compose.project={project}"))
                        && has(format!("label=com.docker.compose.service={service}"))
                })
                .map(|(.., out)| out.clone())
                .unwrap_or_default();
            finished(Exit::Code(0), &out, "")
        }

        fn stream_until(
            &self,
            call: &Call<'_>,
            stop: &(dyn Fn() -> bool + Sync),
            line: &mut dyn FnMut(&[u8]),
        ) -> io::Result<Ended> {
            self.restarts.lock().expect("restarts").push(recorded(call));
            let ending = self.endings.lock().expect("endings").pop_front();
            match ending.unwrap_or(Script::Exit(Exit::Code(0))) {
                Script::Exit(exit) => Ok(Ended::Exit(exit)),
                Script::Prints(lines, exit) => {
                    for printed in lines {
                        line(printed);
                        if stop() {
                            return Ok(Ended::Stopped);
                        }
                    }
                    Ok(Ended::Exit(exit))
                }
                Script::PrintsThenInterrupted(printed) => {
                    line(printed);
                    self.interrupts.note();
                    Ok(if stop() {
                        Ended::Stopped
                    } else {
                        Ended::Exit(Exit::Signal(9))
                    })
                }
                Script::Unstartable => Err(io::Error::other("no such program")),
                Script::Interrupted => {
                    call.interrupts.expect("interrupts").note();
                    Ok(Ended::Exit(Exit::Signal(9)))
                }
            }
        }
    }

    fn lines(entries: &[(&str, &str)]) -> String {
        let label = own_label();
        entries
            .iter()
            .map(|(id, number)| format!("{id} {number} {label}\n"))
            .collect()
    }

    fn restarted(
        config: &str,
        patterns: &[&str],
        programs: &Restarts,
    ) -> (Result<(), ProviderFailure>, String) {
        let host = host(&[ENV_FILE, WORKSPACE_FILE]);
        let patterns: Vec<String> = patterns.iter().map(|p| (*p).to_owned()).collect();
        invoke_with(&files(config), 20, "winter", &host, programs, |call| {
            Docker::default().restart(call, &patterns)
        })
    }

    fn restart_args(programs: &Restarts) -> Vec<Vec<String>> {
        let restarts = programs.restarts.lock().expect("restarts");
        args_of(&restarts)
    }

    fn id_args(ids: &[&str]) -> Vec<String> {
        ["docker", "restart"]
            .iter()
            .chain(ids)
            .map(|word| (*word).to_owned())
            .collect()
    }

    fn all_containers() -> Vec<(&'static str, &'static str, String)> {
        ["alpha", "beta"]
            .into_iter()
            .flat_map(|scope| ["api", "db"].map(|service| (scope, service)))
            .map(|(scope, service)| {
                let project = match scope {
                    "alpha" => "winter-alpha",
                    _ => "winter-beta",
                };
                let id = format!("{scope}-{service}");
                (project, service, lines(&[(&id, "1")]))
            })
            .collect()
    }

    #[test]
    fn restart_resolves_patterns_to_pairs_in_order() {
        let programs = Restarts::new(all_containers());
        let (answer, _) = restarted(&two_services(), &["alpha/api", "beta"], &programs);
        assert_eq!(answer, Ok(()));
        assert_eq!(
            restart_args(&programs),
            [
                id_args(&["alpha-api"]),
                id_args(&["beta-api"]),
                id_args(&["beta-db"])
            ]
        );

        let programs = Restarts::new(all_containers());
        let (answer, _) = restarted(&two_services(), &["alpha/api", "alpha/a*"], &programs);
        assert_eq!(answer, Ok(()));
        assert_eq!(restart_args(&programs), [id_args(&["alpha-api"])]);
    }

    #[test]
    fn restart_refuses_wildcard_scopes_and_unmatched_patterns_with_no_call() {
        for patterns in [&["*/api"][..], &["alpha/api", "a?pha/db"], &["alpha/zz"]] {
            let programs = Restarts::new(all_containers());
            let (answer, _) = restarted(&two_services(), patterns, &programs);
            assert_eq!(answer.expect_err("refused").exit, 1, "{patterns:?}");
            assert_eq!(programs.runs.lock().expect("runs").len(), 0);
            assert_eq!(restart_args(&programs), Vec::<Vec<String>>::new());
        }
        let programs = Restarts::new(all_containers());
        let (answer, _) = restarted(&two_services(), &["a?pha/db"], &programs);
        let message = answer.expect_err("refused").message;
        assert!(message.contains("a?pha/db"), "{message}");
    }

    #[test]
    fn restart_orders_containers_by_number_with_unnumbered_last() {
        let out = lines(&[("c", "x"), ("b", "2"), ("a", "1")]);
        let programs = Restarts::new(vec![("winter-alpha", "api", out)]);
        let (answer, _) = restarted(&two_services(), &["alpha/api"], &programs);
        assert_eq!(answer, Ok(()));
        assert_eq!(restart_args(&programs), [id_args(&["a", "b", "c"])]);
    }

    #[test]
    fn restart_attempts_each_pair_and_answers_the_largest_code() {
        let programs = Restarts::new(all_containers())
            .ending(&[Script::Exit(Exit::Code(1)), Script::Exit(Exit::Code(0))]);
        let (answer, _) = restarted(&two_services(), &["alpha"], &programs);
        assert_eq!(answer.expect_err("failed").exit, 1);
        assert_eq!(restart_args(&programs).len(), 2);

        let programs = Restarts::new(all_containers()).ending(&[Script::Exit(Exit::Signal(9))]);
        let (answer, _) = restarted(&two_services(), &["alpha/api"], &programs);
        assert_eq!(answer.expect_err("failed").exit, 247);
    }

    #[test]
    fn restart_carries_stdin_group_and_interrupts_and_stops_on_an_interrupt() {
        let programs = Restarts::new(all_containers()).ending(&[Script::Interrupted]);
        let host = host(&[ENV_FILE, WORKSPACE_FILE]);
        let patterns = ["alpha".to_owned()];
        let ((answer, interrupts), _) = invoke_with(
            &files(&two_services()),
            20,
            "winter",
            &host,
            &programs,
            |call| {
                let answer = Docker::default().restart(call, &patterns);
                (answer, address(call.interrupts))
            },
        );
        assert_eq!(answer, Err(interrupted()));
        let restarts = programs.restarts.lock().expect("restarts");
        assert_eq!(restarts.len(), 1);
        assert_eq!(restarts[0].stdin, Stdin::Inherit);
        assert_eq!(restarts[0].group, Group::Shared);
        assert_eq!(restarts[0].interrupts, Some(interrupts));
        let runs = programs.runs.lock().expect("runs");
        assert!(runs.iter().all(|run| {
            run.stdin == Stdin::Null && run.group == Group::Inherit && run.env.is_empty()
        }));
    }

    #[test]
    fn restart_continues_past_a_pair_without_a_compose_file_and_refuses_foreign_containers() {
        let config = format!(
            "environment_compose_file = \"env.yml\"\n{}",
            services(&[("api", "project")])
        );
        // The workspace scope has no compose file: its pair is code 1 and the next still restarts.
        let config = format!("{config}{}", services(&[("w", "workspace")]));
        let programs = Restarts::new(all_containers());
        let (answer, _) = restarted(&config, &["workspace", "alpha"], &programs);
        assert_eq!(answer.expect_err("failed").exit, 1);
        assert_eq!(restart_args(&programs), [id_args(&["alpha-api"])]);

        let foreign = "x 1 \"/elsewhere/a.yml\"\n".to_owned();
        let mut containers = all_containers();
        containers[2].2 = foreign;
        let programs = Restarts::new(containers);
        let (answer, _) = restarted(&two_services(), &["alpha/api", "beta/api"], &programs);
        let failed = answer.expect_err("refused");
        assert_eq!(failed.exit, 1);
        assert!(failed.message.contains("winter-beta"), "{}", failed.message);
        assert_eq!(restart_args(&programs), Vec::<Vec<String>>::new());
    }

    /// A sink that keeps what it is given and answers `Closed` from its `limit`-th record on.
    #[derive(Default)]
    struct Collect {
        records: Vec<LogRecord>,
        limit: Option<usize>,
    }

    impl LogSink for Collect {
        fn record(&mut self, record: LogRecord) -> Result<(), Closed> {
            self.records.push(record);
            match self.limit {
                Some(limit) if self.records.len() >= limit => Err(Closed),
                _ => Ok(()),
            }
        }
    }

    fn backlog(tail: Tail) -> LogOptions {
        LogOptions {
            tail,
            since: None,
            until: None,
            follow: false,
            timestamps: false,
        }
    }

    fn logged(
        config: &str,
        patterns: &[&str],
        options: &LogOptions,
        programs: &Restarts,
        sink: &mut Collect,
    ) -> Result<(), ProviderFailure> {
        let host = host(&[ENV_FILE, WORKSPACE_FILE]);
        let patterns: Vec<String> = patterns.iter().map(|p| (*p).to_owned()).collect();
        let snapshot = ProcessEnv::from_vars([]);
        let files = files(config);
        let mut err = Vec::new();
        let mut diagnostics = Diagnostics {
            err: &mut err,
            log: Log::DEFAULT,
        };
        Docker::default().logs(
            &mut Invocation {
                root: Path::new("/ws"),
                service_prefix: "winter",
                ports_per_env: 20,
                snapshot: &snapshot,
                files: &files,
                host: &host,
                programs,
                interrupts: &programs.interrupts,
                diagnostics: &mut diagnostics,
            },
            &patterns,
            options,
            sink,
        )
    }

    fn log_args(ids: &[&str], middle: &[&str]) -> Vec<String> {
        ["docker", "logs", "--timestamps", "--tail"]
            .into_iter()
            .chain(middle.iter().copied())
            .chain(ids.iter().copied())
            .map(str::to_owned)
            .collect()
    }

    #[test]
    fn logs_read_each_container_with_the_tail_and_time_bounds() {
        let since =
            OffsetDateTime::from_unix_timestamp_nanos(1_767_225_600_123_456_789).expect("time");
        let until = since + time::Duration::seconds(60);
        let options = LogOptions {
            since: Some(since),
            until: Some(until),
            timestamps: true,
            ..backlog(Tail::Last(50))
        };
        let programs = Restarts::new(all_containers());
        let answer = logged(
            &two_services(),
            &["alpha/api"],
            &options,
            &programs,
            &mut Collect::default(),
        );
        assert_eq!(answer, Ok(()));
        assert_eq!(
            restart_args(&programs),
            [log_args(
                &["alpha-api"],
                &[
                    "50",
                    "--since",
                    "2026-01-01T00:00:00.123456789Z",
                    "--until",
                    "2026-01-01T00:01:00.123456789Z"
                ]
            )]
        );

        let programs = Restarts::new(all_containers());
        let answer = logged(
            &two_services(),
            &["alpha/api"],
            &backlog(Tail::All),
            &programs,
            &mut Collect::default(),
        );
        assert_eq!(answer, Ok(()));
        let calls = restart_args(&programs);
        assert_eq!(calls, [log_args(&["alpha-api"], &["all"])]);
        assert!(
            calls
                .iter()
                .flatten()
                .all(|word| word != "--follow" && word != "compose")
        );
        let restarts = programs.restarts.lock().expect("restarts");
        assert_eq!(restarts[0].stdin, Stdin::Null);
        assert_eq!(restarts[0].group, Group::Own);
        assert_eq!(restarts[0].interrupts, None);
        assert!(restarts[0].env.is_empty());
    }

    #[test]
    fn logs_read_lines_as_records_of_the_reader() {
        let programs = Restarts::new(all_containers()).ending(&[Script::Prints(
            &[
                b"2026-01-01T00:00:00.123456789Z hello",
                b"hello",
                b"bad \xff byte",
            ],
            Exit::Code(0),
        )]);
        let mut sink = Collect::default();
        let answer = logged(
            &two_services(),
            &["alpha/api"],
            &backlog(Tail::All),
            &programs,
            &mut sink,
        );
        assert_eq!(answer, Ok(()));
        let stamped =
            OffsetDateTime::from_unix_timestamp_nanos(1_767_225_600_123_456_789).expect("time");
        let messages: Vec<(Option<OffsetDateTime>, &str)> = sink
            .records
            .iter()
            .map(|record| (record.ts, record.msg.as_str()))
            .collect();
        assert_eq!(
            messages,
            [
                (Some(stamped), "hello"),
                (None, "hello"),
                (None, "bad \u{fffd} byte")
            ]
        );
        assert!(
            sink.records
                .iter()
                .all(|r| r.env == "alpha" && r.svc == "api")
        );
    }

    #[test]
    fn logs_read_containers_in_number_order_and_stop_on_a_closed_sink() {
        let out = lines(&[("b", "2"), ("a", "1")]);
        let programs = Restarts::new(vec![("winter-alpha", "api", out.clone())]);
        let answer = logged(
            &two_services(),
            &["alpha/api"],
            &backlog(Tail::All),
            &programs,
            &mut Collect::default(),
        );
        assert_eq!(answer, Ok(()));
        assert_eq!(
            restart_args(&programs),
            [log_args(&["a"], &["all"]), log_args(&["b"], &["all"])]
        );

        let programs = Restarts::new(vec![("winter-alpha", "api", out)])
            .ending(&[Script::Prints(&[b"one", b"two"], Exit::Code(0))]);
        let mut sink = Collect {
            limit: Some(1),
            ..Collect::default()
        };
        let answer = logged(
            &two_services(),
            &["alpha/api"],
            &backlog(Tail::All),
            &programs,
            &mut sink,
        );
        assert_eq!(answer, Ok(()));
        assert_eq!(restart_args(&programs).len(), 1);
        assert_eq!(sink.records.len(), 1);
    }

    #[test]
    fn logs_answer_the_failure_of_a_reader_naming_its_pair() {
        let cases = [
            (Script::Exit(Exit::Code(1)), 1, "alpha/api"),
            (Script::Exit(Exit::Signal(15)), 241, "alpha/api"),
            (Script::Unstartable, 1, "docker cannot be started"),
        ];
        for (script, code, named) in cases {
            let programs = Restarts::new(all_containers()).ending(&[script]);
            let answer = logged(
                &two_services(),
                &["alpha/api"],
                &backlog(Tail::All),
                &programs,
                &mut Collect::default(),
            );
            let failed = answer.expect_err("failed");
            assert_eq!(failed.exit, code, "{script:?}");
            assert!(failed.message.contains(named), "{}", failed.message);
            assert!(failed.message.contains("alpha/api"), "{}", failed.message);
        }
    }

    #[test]
    fn logs_refuse_a_foreign_project_with_no_read() {
        let mut containers = all_containers();
        containers[0].2 = "x 1 \"/elsewhere/a.yml\"\n".to_owned();
        let programs = Restarts::new(containers);
        let mut sink = Collect::default();
        let answer = logged(
            &two_services(),
            &["alpha/api"],
            &backlog(Tail::All),
            &programs,
            &mut sink,
        );
        let failed = answer.expect_err("refused");
        assert_eq!(failed.exit, 1);
        assert!(
            failed.message.contains("winter-alpha"),
            "{}",
            failed.message
        );
        assert_eq!(restart_args(&programs), Vec::<Vec<String>>::new());
        assert!(sink.records.is_empty());
    }

    #[test]
    fn logs_stop_and_reap_the_reader_on_an_interrupt_and_start_no_second() {
        let out = lines(&[("a", "1"), ("b", "2")]);
        let programs = Restarts::new(vec![("winter-alpha", "api", out)])
            .ending(&[Script::PrintsThenInterrupted(b"one")]);
        let mut sink = Collect::default();
        let answer = logged(
            &two_services(),
            &["alpha/api"],
            &backlog(Tail::All),
            &programs,
            &mut sink,
        );
        assert_eq!(answer, Ok(()));
        assert_eq!(restart_args(&programs).len(), 1);
        assert_eq!(sink.records.len(), 1);
    }

    /// A port whose readers of `docker logs --follow` behave by the name of their container: `busy` writes lines
    /// without end, `quiet` writes one line and ends, `fail` writes one line and ends with code 3, and `hang` writes
    /// one line and waits to be stopped; `hang-note` also notes an interrupt. Container listings answer as `inner`.
    struct Follow {
        inner: Restarts,
        started: AtomicUsize,
        reaped: AtomicUsize,
    }

    impl Follow {
        fn new(ids: &[&str]) -> Self {
            let numbered: Vec<(&str, String)> = ids
                .iter()
                .enumerate()
                .map(|(number, id)| (*id, (number + 1).to_string()))
                .collect();
            let listing: Vec<(&str, &str)> = numbered
                .iter()
                .map(|(id, number)| (*id, number.as_str()))
                .collect();
            Self {
                inner: Restarts::new(vec![("winter-alpha", "api", lines(&listing))]),
                started: AtomicUsize::new(0),
                reaped: AtomicUsize::new(0),
            }
        }
    }

    impl RunPrograms for Follow {
        fn run(&self, call: &Call<'_>) -> io::Result<Finished> {
            self.inner.run(call)
        }

        fn stream_until(
            &self,
            call: &Call<'_>,
            stop: &(dyn Fn() -> bool + Sync),
            line: &mut dyn FnMut(&[u8]),
        ) -> io::Result<Ended> {
            assert!(call.args.iter().any(|word| *word == "--follow"));
            let id = text(call.args.last().expect("a container"));
            self.started.fetch_add(1, Ordering::SeqCst);
            let ended = if id.starts_with("busy") {
                loop {
                    line(b"busy");
                    if stop() {
                        break Ended::Stopped;
                    }
                }
            } else if id.starts_with("quiet") {
                line(b"quiet");
                Ended::Exit(Exit::Code(0))
            } else if id.starts_with("fail") {
                line(b"fail");
                Ended::Exit(Exit::Code(3))
            } else {
                line(b"hang");
                if id == "hang-note" {
                    self.inner.interrupts.note();
                }
                while !stop() {
                    std::thread::yield_now();
                }
                Ended::Stopped
            };
            self.reaped.fetch_add(1, Ordering::SeqCst);
            Ok(ended)
        }
    }

    fn followed(ids: &[&str], sink: &mut dyn LogSink) -> (Follow, Result<(), ProviderFailure>) {
        let programs = Follow::new(ids);
        let host = host(&[ENV_FILE, WORKSPACE_FILE]);
        let snapshot = ProcessEnv::from_vars([]);
        let files = files(&two_services());
        let mut err = Vec::new();
        let mut diagnostics = Diagnostics {
            err: &mut err,
            log: Log::DEFAULT,
        };
        let options = LogOptions {
            follow: true,
            ..backlog(Tail::All)
        };
        let answer = Docker::default().logs(
            &mut Invocation {
                root: Path::new("/ws"),
                service_prefix: "winter",
                ports_per_env: 20,
                snapshot: &snapshot,
                files: &files,
                host: &host,
                programs: &programs,
                interrupts: &programs.inner.interrupts,
                diagnostics: &mut diagnostics,
            },
            &["alpha/api".to_owned()],
            &options,
            sink,
        );
        (programs, answer)
    }

    /// A sink that closes at the first record of the `until` message.
    struct CloseAt {
        until: &'static str,
        seen: bool,
    }

    impl LogSink for CloseAt {
        fn record(&mut self, record: LogRecord) -> Result<(), Closed> {
            if record.msg == self.until {
                self.seen = true;
                return Err(Closed);
            }
            Ok(())
        }
    }

    #[test]
    fn follow_delivers_a_quiet_reader_while_a_busy_one_runs() {
        let mut sink = CloseAt {
            until: "quiet",
            seen: false,
        };
        let (programs, answer) = followed(&["busy", "quiet"], &mut sink);
        assert_eq!(answer, Ok(()));
        assert!(sink.seen);
        // The busy reader never ends by itself, so the quiet line arriving at all is the delivery; the std channel
        // does not promise the order in which blocked senders wake, so no count of busy records is asserted.
        assert_eq!(programs.started.load(Ordering::SeqCst), 2);
        assert_eq!(programs.reaped.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn follow_stops_and_reaps_every_reader_on_an_interrupt() {
        let (programs, answer) = followed(&["busy", "hang", "hang-note"], &mut Collect::default());
        assert_eq!(answer, Ok(()));
        assert_eq!(programs.started.load(Ordering::SeqCst), 3);
        assert_eq!(programs.reaped.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn follow_stops_every_reader_on_a_closed_sink_a_blocked_one_included() {
        let mut sink = Collect {
            limit: Some(1),
            ..Collect::default()
        };
        let (programs, answer) = followed(&["busy", "busy-two", "hang"], &mut sink);
        assert_eq!(answer, Ok(()));
        assert_eq!(programs.started.load(Ordering::SeqCst), 3);
        assert_eq!(programs.reaped.load(Ordering::SeqCst), 3);
    }

    /// A sink that closes once every message of `wanted` has arrived, whatever else arrived before.
    struct CloseWhenAll {
        wanted: Vec<&'static str>,
        records: Vec<LogRecord>,
    }

    impl LogSink for CloseWhenAll {
        fn record(&mut self, record: LogRecord) -> Result<(), Closed> {
            self.records.push(record);
            let arrived = |message: &str| self.records.iter().any(|record| record.msg == message);
            if self.wanted.iter().all(|message| arrived(message)) {
                Err(Closed)
            } else {
                Ok(())
            }
        }
    }

    #[test]
    fn follow_ends_one_reader_alone_and_carries_only_non_zero_codes() {
        // The sink waits for the two readers that end by themselves instead of counting records: the busy
        // reader never ends, and which blocked sender the channel wakes first is not promised, so a count
        // can be reached before either of the others is heard.
        let mut sink = CloseWhenAll {
            wanted: vec!["quiet", "fail"],
            records: Vec::new(),
        };
        let (programs, answer) = followed(&["busy", "quiet", "fail"], &mut sink);
        let failed = answer.expect_err("a reader failed");
        assert_eq!(failed.exit, 3);
        assert!(failed.message.contains("alpha/api"), "{}", failed.message);
        assert!(!failed.message.contains("code 0"), "{}", failed.message);
        let messages: Vec<&str> = sink.records.iter().map(|r| r.msg.as_str()).collect();
        assert!(messages.contains(&"quiet") && messages.contains(&"fail"));
        assert_eq!(programs.reaped.load(Ordering::SeqCst), 3);
    }
}
