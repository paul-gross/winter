//! The shared contract implemented by every built-in service provider.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::Duration;

use time::OffsetDateTime;

use super::host::ProviderHost;
use crate::diagnostics::Diagnostics;
use crate::files::ReadFiles;
use crate::process::{Interrupts, ProcessEnv};
use crate::programs::{Call, Group, Program, RunPrograms, Stdin};
use crate::scope_env::{LaunchEnvironment, MANAGED_NAMES};
use crate::workspace_files::SERVICE_BACKENDS;

/// Declaration order is provider order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Backend {
    Docker,
    ProcessCompose,
    Tmux,
}

impl Backend {
    /// Every backend, in provider order.
    pub(crate) const ALL: [Self; 3] = [Self::Docker, Self::ProcessCompose, Self::Tmux];

    /// The name the backend's configuration directory and its diagnostics carry.
    pub(crate) fn name(self) -> &'static str {
        // `SERVICE_BACKENDS` is in provider order, which is declaration order.
        SERVICE_BACKENDS[self as usize]
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeclaredScope {
    Workspace,
    Env,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Declared {
    pub name: String,
    pub scope: DeclaredScope,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub scope: String,
    pub service: Option<String>,
}

pub struct Invocation<'a, 'd> {
    pub root: &'a Path,
    pub service_prefix: &'a str,
    pub ports_per_env: i64,
    pub snapshot: &'a ProcessEnv,
    pub files: &'a dyn ReadFiles,
    pub host: &'a dyn ProviderHost,
    pub programs: &'a dyn RunPrograms,
    pub interrupts: &'a Interrupts,
    pub diagnostics: &'a mut Diagnostics<'d>,
}

/// `MANAGED_NAMES` as the names a program call removes.
pub(crate) static MANAGED_REMOVED: LazyLock<[&OsStr; MANAGED_NAMES.len()]> =
    LazyLock::new(|| MANAGED_NAMES.map(OsStr::new));

/// The start of a helper, a program without a scope workload: `args`, the first naming the program, run in
/// `cwd` and captured, without the managed variables, with no input and no timeout, in the group of this process.
pub(crate) fn helper_call<'a>(args: &'a [&'a OsStr], cwd: &'a Path) -> Call<'a> {
    Call {
        program: Program::Argv,
        args,
        cwd,
        timeout: None,
        env: &[],
        remove: MANAGED_REMOVED.as_slice(),
        stdin: Stdin::Null,
        group: Group::Inherit,
        interrupts: None,
    }
}

/// One provider value is shared across concurrent calls.
///
/// Every process carrying a scoped action's workload receives its supplied launch environment.
/// Helpers without a scope workload receive the program port's environment with `MANAGED_NAMES`
/// removed. Scoped workloads request inherited standard input through the program port, which requires
/// the binary's explicit authorization; helpers do not universally inherit stdin.
/// Backend output never reaches the binary's
/// stdout: captured output is parsed or dropped, and streamed output goes line by line to diagnostics.
/// A service process never holds the binary's stdout.
pub trait ServiceProvider: Sync {
    fn backend(&self) -> Backend;
    /// Reads only this provider's configuration and starts no process.
    fn declared(&self, call: &mut Invocation<'_, '_>) -> Result<Vec<Declared>, ProviderFailure>;
    fn up(
        &self,
        call: &mut Invocation<'_, '_>,
        target: &Target,
        env: &LaunchEnvironment,
        budget: Duration,
    ) -> Result<(), ProviderFailure>;
    fn down(
        &self,
        call: &mut Invocation<'_, '_>,
        target: &Target,
        env: &LaunchEnvironment,
    ) -> Result<(), ProviderFailure>;
    fn status(
        &self,
        call: &mut Invocation<'_, '_>,
        target: &Target,
        env: &LaunchEnvironment,
    ) -> Result<StatusDocument, ProviderFailure>;
    /// Observes one literal scope without evaluating its launch environment, running health probes,
    /// starting a server, or writing files. Any child must be bounded and interruptible.
    fn inspect_runtime(
        &self,
        _: &mut Invocation<'_, '_>,
        _: &str,
        _: Option<i64>,
    ) -> Result<Vec<RuntimeService>, RuntimeUnavailable> {
        Err(RuntimeUnavailable(
            "this provider has no read-only runtime query",
        ))
    }
    fn restart(
        &self,
        call: &mut Invocation<'_, '_>,
        patterns: &[String],
    ) -> Result<(), ProviderFailure>;
    /// Stops on interrupt or a closed sink; ends and reaps every child before returning.
    fn logs(
        &self,
        call: &mut Invocation<'_, '_>,
        patterns: &[String],
        options: &LogOptions,
        sink: &mut dyn LogSink,
    ) -> Result<(), ProviderFailure>;
    /// Reads only: starts no server, changes no backend resource, signals nothing, runs no lookup.
    fn doctor(&self, call: &mut Invocation<'_, '_>) -> Vec<DoctorCheck>;
    /// Pure: names runtime directories without requiring them to exist.
    fn env_state(&self, root: &Path, env: &str) -> Vec<PathBuf>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DoctorCheck {
    pub name: &'static str,
    pub status: CheckStatus,
    pub message: Option<String>,
    pub remediation: Option<String>,
}

/// How a provider's check came out: the one status every doctor check shares.
pub use crate::checks::CheckStatus;

/// A provider exit code (1–255) and its diagnostic.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct ProviderFailure {
    pub exit: u8,
    pub message: String,
    pub kind: ProviderFailureKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProviderFailureKind {
    Other,
    ComposeConflict { project: String },
}

impl ProviderFailure {
    pub fn new(exit: u8, message: String) -> Self {
        Self {
            exit,
            message,
            kind: ProviderFailureKind::Other,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusDocument {
    pub envs: Vec<EnvStatus>,
}

/// The subset of runtime facts safe to expose without running a workload or a health probe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeService {
    pub name: String,
    pub state: State,
    pub health: Health,
    pub ports: Vec<u16>,
}

/// A public-safe reason observation could not be made. Never holds raw backend or child output.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct RuntimeUnavailable(pub &'static str);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnvStatus {
    pub env: String,
    pub session: Option<String>,
    pub port_base: Option<i64>,
    pub services: Vec<ServiceStatus>,
    /// Whether a provider recognized a foreign or unmarked workload.
    pub ownership: ObservationOwnership,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ObservationOwnership {
    #[default]
    Normal,
    Foreign,
    Unverified,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceStatus {
    pub name: String,
    pub state: State,
    pub health: Health,
    pub ports: Vec<u16>,
    pub handle: Option<String>,
    /// Immutable backend identity, when the provider can supply one independently of its display handle.
    pub runtime_id: Option<String>,
    pub log_path: Option<String>,
    pub since: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Running,
    Stopped,
    Unknown,
}

impl State {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Stopped => "stopped",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Health {
    Healthy,
    Unhealthy,
    Unknown,
}

impl Health {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Healthy => "healthy",
            Self::Unhealthy => "unhealthy",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogOptions {
    pub tail: Tail,
    pub since: Option<OffsetDateTime>,
    pub until: Option<OffsetDateTime>,
    pub follow: bool,
    pub timestamps: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tail {
    Last(u32),
    All,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogRecord {
    pub ts: Option<OffsetDateTime>,
    pub env: String,
    pub svc: String,
    pub msg: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("log reader closed")]
pub struct Closed;

/// A log sink can be shared across threads while each call writes through an exclusive borrow.
pub trait LogSink: Sync {
    fn record(&mut self, record: LogRecord) -> Result<(), Closed>;
}

#[cfg(test)]
mod tests {
    use super::{Backend, SERVICE_BACKENDS};

    #[test]
    fn backend_names_are_the_service_backends_in_provider_order() {
        assert_eq!(Backend::ALL.map(Backend::name), SERVICE_BACKENDS);
        assert_eq!(
            [Backend::Docker, Backend::ProcessCompose, Backend::Tmux].map(Backend::name),
            ["docker", "process-compose", "tmux"]
        );
        assert!(Backend::ALL.is_sorted());
    }

    #[test]
    fn backend_order_is_provider_order() {
        let mut backends = [Backend::Tmux, Backend::Docker, Backend::ProcessCompose];
        backends.sort();
        assert_eq!(
            backends,
            [Backend::Docker, Backend::ProcessCompose, Backend::Tmux]
        );
    }
}
