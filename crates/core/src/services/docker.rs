//! The built-in docker provider: its configuration, the services it declares, the compose identity of a scope,
//! `up`, and `down`.
//!
//! `<root>/.winter/config/service-docker/config.toml` is the only file read, once per [`Docker`] value; the compose
//! files it names are left to `docker compose`.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

use toml::{Table, Value};

use super::host::ProviderHost;
use super::provider::{
    Backend, CheckStatus, Declared, DeclaredScope, DoctorCheck, Invocation, LogOptions, LogSink,
    ProviderFailure, ServiceProvider, StatusDocument, Target, helper_call,
};
use crate::config_model::is_empty_form;
use crate::diagnostics;
use crate::pattern_match::fnmatchcase;
use crate::process::Interrupts;
use crate::programs::{Call, Ended, Exit, Group, Program, Stdin};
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

/// The environment of a compose call of `compose`: `env`, then the project name, then `WSD_PORT_<NAME>` for each
/// declared service when `env` holds a decimal `WINTER_PORT_BASE`. Each name appears once, with its last value.
fn compose_environment(
    env: &LaunchEnvironment,
    compose: &ComposeScope,
    config: &DockerConfig,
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

    let base = env
        .env
        .iter()
        .rfind(|(name, _)| name == "WINTER_PORT_BASE")
        .and_then(|(_, value)| value.parse::<i64>().ok());
    if let Some(base) = base {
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
    ProviderFailure { exit, message }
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

/// `docker compose -p <project> -f <file> <subcommand…> [services…]` in the compose environment, streamed to
/// stderr.
fn compose_call(
    call: &mut Invocation<'_, '_>,
    compose: &ComposeScope,
    environment: &LaunchEnvironment,
    subcommand: &[&str],
    services: &[String],
) -> Result<(), ProviderFailure> {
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
    stream_to_stderr(call, &docker)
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

impl Docker {
    fn config(&self, call: &mut Invocation<'_, '_>) -> Result<&DockerConfig, ProviderFailure> {
        self.config
            .get_or_init(|| load(call))
            .as_ref()
            .map_err(|fault| load_failure(call.root, fault))
    }

    /// The ending of an action that is not built: the load failure if there is one, else a failure naming it.
    fn unbuilt<T>(
        &self,
        call: &mut Invocation<'_, '_>,
        action: &str,
    ) -> Result<T, ProviderFailure> {
        self.config(call)?;
        Err(ProviderFailure {
            exit: 1,
            message: format!("the docker provider does not support `{action}` yet"),
        })
    }
}

impl ServiceProvider for Docker {
    fn backend(&self) -> Backend {
        Backend::Docker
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
        _budget: Duration,
    ) -> Result<(), ProviderFailure> {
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
            Selection::Partial(services) => {
                let note = format!(
                    "starting {} in project {}",
                    services.join(", "),
                    compose.project
                );
                diagnostics::notice(call.diagnostics.err, &note);
                services
            }
        };
        let environment = compose_environment(env, &compose, config);
        compose_call(call, &compose, &environment, &["up", "-d"], &services)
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
        _target: &Target,
        _env: &LaunchEnvironment,
    ) -> Result<StatusDocument, ProviderFailure> {
        self.unbuilt(call, "status")
    }

    fn restart(
        &self,
        call: &mut Invocation<'_, '_>,
        _patterns: &[String],
    ) -> Result<(), ProviderFailure> {
        self.unbuilt(call, "restart")
    }

    fn logs(
        &self,
        call: &mut Invocation<'_, '_>,
        _patterns: &[String],
        _options: &LogOptions,
        _sink: &mut dyn LogSink,
    ) -> Result<(), ProviderFailure> {
        self.unbuilt(call, "logs")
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
    }

    impl Recording {
        fn new(script: Script) -> Self {
            Self {
                first: Mutex::default(),
                script,
                lines: &[],
                calls: Mutex::default(),
            }
        }

        fn exiting(code: i32) -> Self {
            Self::new(Script::Exit(Exit::Code(code)))
        }

        fn calls(self) -> Vec<Recorded> {
            self.calls.into_inner().expect("calls")
        }
    }

    fn text(word: &OsStr) -> String {
        word.to_str().expect("UTF-8").to_owned()
    }

    fn address(interrupts: &Interrupts) -> usize {
        std::ptr::from_ref(interrupts).addr()
    }

    impl RunPrograms for Recording {
        fn run(&self, _: &Call<'_>) -> io::Result<Finished> {
            panic!("every docker call of `up` and `down` is streamed")
        }

        fn stream_until(
            &self,
            call: &Call<'_>,
            stop: &(dyn Fn() -> bool + Sync),
            line: &mut dyn FnMut(&[u8]),
        ) -> io::Result<Ended> {
            assert!(!stop(), "the call is followed to its end");
            self.calls.lock().expect("calls").push(Recorded {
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
            });
            self.lines.iter().for_each(|bytes| line(bytes));
            let first = self.first.lock().expect("endings").pop_front();
            match first.unwrap_or(self.script) {
                Script::Exit(exit) => Ok(Ended::Exit(exit)),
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
    fn an_action_that_is_not_built_fails_naming_itself() {
        let docker = Docker::default();
        let (answers, _) = invoke(&files(""), 20, |call| actions(&docker, call));
        for (answer, action) in answers
            .into_iter()
            .skip(2)
            .zip(["status", "restart", "logs"])
        {
            let failure = answer.expect_err("a failure");
            assert_eq!(failure.exit, 1);
            assert!(
                failure.message.contains(&format!("`{action}`")),
                "{failure}"
            );
        }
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
        Acted {
            answer,
            err,
            calls: programs.calls(),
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
            assert_eq!(upped.err, "");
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
        assert_eq!(upped.err, "starting api in project winter-alpha\n");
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
        assert_eq!(upped.err, "Container api  Started\n\u{fffd}\n");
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
        assert!(answer.is_err());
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
}
