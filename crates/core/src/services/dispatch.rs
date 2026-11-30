//! Dispatching `up` and `down` to the service providers: which scopes the patterns select, the calls each
//! scope gets, the variables each call is handed, and what each came to.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::host::ProviderHost;
use super::provider::{
    Backend, DeclaredScope, Invocation, ProviderFailure, ServiceProvider, Target,
};
use super::{IndexEntry, ProviderIndex};
use crate::config_model::Workspace;
use crate::diagnostics::{self, Diagnostics};
use crate::env_selection::known_env;
use crate::environments::present;
use crate::files::{Edit, ReadFiles, WriteFiles};
use crate::pattern_match::{fnmatchcase, is_glob};
use crate::ports::Ports;
use crate::process::{Interrupts, ProcessEnv};
use crate::programs::RunPrograms;
use crate::scope_env::{
    Computed, Consumer, LaunchEnvironment, MANAGED_NAMES, WORKSPACE_SCOPE, compute,
    launch_environment, unindexed_variables,
};
use crate::state_registry;
use crate::termination::{ConfigError, EnvError, InternalError, repr};
use crate::trace::NoTrace;

/// The providers a command may dispatch to, and what every call to one of them is built from.
pub struct DispatchPorts<'a> {
    /// At most one per [`Backend`].
    pub providers: &'a [Box<dyn ServiceProvider>],
    pub workspace: &'a Workspace,
    pub snapshot: &'a ProcessEnv,
    pub files: &'a dyn ReadFiles,
    pub host: &'a dyn ProviderHost,
    pub programs: &'a dyn RunPrograms,
    pub interrupts: &'a Interrupts,
}

impl DispatchPorts<'_> {
    /// What one call to a provider is built from, writing its diagnostics through `diagnostics`.
    pub(super) fn invocation<'a, 'd>(
        &'a self,
        diagnostics: &'a mut Diagnostics<'d>,
    ) -> Invocation<'a, 'd> {
        let config = &self.workspace.config;
        Invocation {
            root: &self.workspace.root,
            service_prefix: &config.service_prefix,
            ports_per_env: config.ports.ports_per_env,
            snapshot: self.snapshot,
            files: self.files,
            host: self.host,
            programs: self.programs,
            interrupts: self.interrupts,
            diagnostics,
        }
    }
}

/// A refusal made before any provider acts: a removed configuration layout, a service name two providers
/// declare, or a failed read of what the patterns are matched against, which is the env index registry or the
/// environments present.
#[derive(Debug, thiserror::Error)]
pub enum DispatchError {
    /// A provider's configuration is under the old directory name alone.
    #[error(
        "the {} service provider is configured at {}, a layout that is no longer read; move the directory so that the file is {}",
        .backend.name(),
        .old.display(),
        .new.display()
    )]
    RemovedLayout {
        backend: Backend,
        old: PathBuf,
        new: PathBuf,
    },
    /// Two providers declare one name, so no call can be routed by it.
    #[error(
        "the service {} is declared by both the {} and the {} service provider; declare it in one provider's configuration alone",
        repr(.service),
        .first.name(),
        .second.name()
    )]
    Collision {
        service: String,
        first: Backend,
        second: Backend,
    },
    /// The env index registry cannot be read.
    #[error(transparent)]
    Config(#[from] ConfigError),
    /// An environment directory cannot be listed.
    #[error(transparent)]
    Internal(#[from] InternalError),
}

/// What [`dispatch`] asks of each provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verb {
    /// Starts services, each call within `budget`.
    Up {
        budget: Duration,
    },
    Down,
}

impl Verb {
    /// What the variables of a scope are computed for under this verb.
    fn consumer(self) -> Consumer {
        match self {
            Self::Up { .. } => Consumer::Launch,
            Self::Down => Consumer::Observe,
        }
    }
}

/// A source of computed scope environments.
pub trait ScopeEnvs {
    /// The variables of the scope named `scope` for `consumer`, computed on the first call for that pair and
    /// the kept answer, a failure included, after it.
    fn get(
        &mut self,
        ports: &DispatchPorts<'_>,
        diagnostics: &mut Diagnostics<'_>,
        scope: &str,
        consumer: Consumer,
    ) -> &Result<Computed, EnvError>;
}

/// The [`ScopeEnvs`] of one dispatch, over the recorded indexes it was built with.
#[derive(Debug)]
pub struct PerDispatch {
    registry: BTreeMap<String, i64>,
    computed: Vec<(String, Consumer, Result<Computed, EnvError>)>,
}

impl PerDispatch {
    /// Nothing computed yet, over the recorded indexes of `registry`.
    pub fn new(registry: BTreeMap<String, i64>) -> Self {
        Self {
            registry,
            computed: Vec::new(),
        }
    }
}

impl ScopeEnvs for PerDispatch {
    fn get(
        &mut self,
        ports: &DispatchPorts<'_>,
        diagnostics: &mut Diagnostics<'_>,
        scope: &str,
        consumer: Consumer,
    ) -> &Result<Computed, EnvError> {
        let held = self
            .computed
            .iter()
            .position(|(name, kept, _)| name == scope && *kept == consumer);
        let at = held.unwrap_or_else(|| {
            let computed = compute(
                &Ports {
                    files: ports.files,
                    writer: &NoWrites,
                    programs: ports.programs,
                    tracer: &NoTrace,
                },
                ports.interrupts,
                ports.workspace,
                &self.registry,
                scope,
                consumer,
                diagnostics,
            );
            self.computed.push((scope.to_owned(), consumer, computed));
            self.computed.len() - 1
        });
        &self.computed[at].2
    }
}

/// The writer handed to [`compute`], which writes nothing: dispatch has no authority to write a file.
struct NoWrites;

impl WriteFiles for NoWrites {
    fn create_dir_all(&self, _: &Path) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }

    fn remove(&self, _: &Path) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }

    fn remove_empty_dir(&self, _: &Path) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }

    fn update(&self, _: &Path, _: &mut Edit<'_>) -> io::Result<bool> {
        Err(io::ErrorKind::Unsupported.into())
    }
}

/// What a dispatch came to.
#[derive(Debug)]
pub enum Dispatched {
    /// No provider is active.
    NoProvider,
    /// The patterns select no cell.
    NoCell,
    Ran {
        /// Every call of every cell, in cell order, made or not.
        cells: Vec<CellOutcome>,
        /// Whether an interrupt ended the fan-out.
        interrupted: bool,
    },
}

/// One call of a cell and what it came to.
#[derive(Debug)]
pub struct CellOutcome {
    pub backend: Backend,
    pub target: Target,
    pub result: CellResult,
}

#[derive(Debug)]
pub enum CellResult {
    Ok,
    Failed(ProviderFailure),
    /// The variables of the scope could not be computed; held by the scope's first call, which is not made.
    Scope(EnvError),
    /// Not made: after the failure that ended an `up`, after an interrupt, or after the [`CellResult::Scope`]
    /// of its scope.
    NotMade,
}

/// [`dispatch_with`] over a new [`PerDispatch`] of the recorded indexes.
///
/// Precondition: as [`dispatch_with`].
pub fn dispatch(
    ports: &DispatchPorts<'_>,
    diagnostics: &mut Diagnostics<'_>,
    index: &ProviderIndex<'_>,
    verb: Verb,
    patterns: &[String],
) -> Result<Dispatched, DispatchError> {
    if index.entries.is_empty() {
        return Ok(Dispatched::NoProvider);
    }
    let registry = state_registry::read_in_order(ports.files, &ports.workspace.root)?;
    let mut scopes = PerDispatch::new(registry.iter().cloned().collect());
    fan_out(
        ports,
        diagnostics,
        index,
        verb,
        patterns,
        &registry,
        &mut scopes,
    )
}

/// Calls `verb` on the providers of `index` for each scope `patterns` select, taking the variables of each
/// scope from `scopes`.
///
/// A pattern is `<scope>/<service>`, or a bare `<scope>` for every service of the scope. The environment
/// scopes are called in name order and the workspace scope last, each scope's providers in the order of
/// `index`, and each provider once for each service pattern of the scope, or once for the whole scope. Calls
/// are made one at a time.
///
/// A sole provider gets every selected scope. Of two or more, a provider gets an environment only when it
/// declares env services and the workspace only when it declares workspace services, and, when every pattern
/// names a service, only when one of those services matches; one whose declarations failed gets no scope of an
/// `up` and every scope of a `down`. A name two of them declare is [`DispatchError::Collision`], answered before
/// any call. An `up` makes no call after the first that fails; a `down` makes every call. No
/// call is made after one that returns with an interrupt pending.
///
/// With no provider in `index`, nothing is read. Nothing is written to stdout, and dispatch itself writes to
/// stderr only the warnings of the variables of a scope; the failure of a call is the caller's to report.
///
/// Precondition: `index` is the one of the active providers of `ports`.
pub fn dispatch_with(
    ports: &DispatchPorts<'_>,
    diagnostics: &mut Diagnostics<'_>,
    index: &ProviderIndex<'_>,
    verb: Verb,
    patterns: &[String],
    scopes: &mut dyn ScopeEnvs,
) -> Result<Dispatched, DispatchError> {
    if index.entries.is_empty() {
        return Ok(Dispatched::NoProvider);
    }
    let registry = state_registry::read_in_order(ports.files, &ports.workspace.root)?;
    fan_out(ports, diagnostics, index, verb, patterns, &registry, scopes)
}

/// One pattern, split at its first `/`.
struct PatternParts<'a> {
    scope: &'a str,
    service: Option<&'a str>,
}

impl<'a> PatternParts<'a> {
    fn of(pattern: &'a str) -> Self {
        match pattern.split_once('/') {
            Some((scope, service)) => Self {
                scope,
                service: Some(service),
            },
            None => Self {
                scope: pattern,
                service: None,
            },
        }
    }

    /// Whether the scope half selects the scope named `scope`. Only the literal name selects the workspace.
    fn matches(&self, scope: &str) -> bool {
        if scope == WORKSPACE_SCOPE {
            self.scope == WORKSPACE_SCOPE
        } else {
            fnmatchcase(scope, self.scope)
        }
    }
}

/// The scopes `patterns` select, each once: the environments in name order, then the workspace.
fn selected_scopes(
    ports: &DispatchPorts<'_>,
    registry: &[(String, i64)],
    patterns: &[PatternParts<'_>],
) -> Result<Vec<String>, DispatchError> {
    let root = &ports.workspace.root;
    let mut envs = BTreeSet::new();
    let mut globs = Vec::new();
    let mut workspace = false;
    for pattern in patterns {
        if pattern.scope == WORKSPACE_SCOPE {
            workspace = true;
        } else if is_glob(pattern.scope) {
            globs.push(pattern.scope);
        } else if known_env(ports.files, root, registry, pattern.scope) {
            envs.insert(pattern.scope.to_owned());
        }
    }
    if !globs.is_empty() {
        let present = present(ports.files, root, &ports.workspace.config, registry)?;
        let recorded = registry.iter().map(|(name, _)| name);
        envs.extend(
            recorded
                .chain(&present)
                .filter(|name| name.as_str() != WORKSPACE_SCOPE)
                .filter(|name| globs.iter().any(|glob| fnmatchcase(name, glob)))
                .cloned(),
        );
    }
    let mut selected: Vec<String> = envs.into_iter().collect();
    if workspace {
        selected.push(WORKSPACE_SCOPE.to_owned());
    }
    Ok(selected)
}

/// The targets of the calls one provider gets for the scope named `scope`: the whole scope when a bare
/// pattern matches it, else each service pattern of a matching scope half once, in the order first given.
fn targets(scope: &str, patterns: &[PatternParts<'_>]) -> Vec<Target> {
    let target = |service: Option<&str>| Target {
        scope: scope.to_owned(),
        service: service.map(str::to_owned),
    };
    let mut services = Vec::new();
    for pattern in patterns.iter().filter(|pattern| pattern.matches(scope)) {
        let Some(service) = pattern.service else {
            return vec![target(None)];
        };
        if !services.contains(&service) {
            services.push(service);
        }
    }
    services
        .into_iter()
        .map(|service| target(Some(service)))
        .collect()
}

/// Whether the provider of `entry`, one of several, gets calls for the scope named `scope`.
fn takes_part(
    entry: &IndexEntry<'_>,
    scope: &str,
    patterns: &[PatternParts<'_>],
    verb: Verb,
) -> bool {
    let Some(Ok(declared)) = &entry.declared else {
        // What it owns is unknown. A `down` still reaches it, so that its own failure to load is that call's
        // failure and its services never pass for stopped.
        return verb == Verb::Down;
    };
    let kind = if scope == WORKSPACE_SCOPE {
        DeclaredScope::Workspace
    } else {
        DeclaredScope::Env
    };
    let mut owned = declared.iter().filter(|service| service.scope == kind);
    if patterns.iter().any(|pattern| pattern.service.is_none()) {
        return owned.next().is_some();
    }
    owned.any(|service| {
        patterns
            .iter()
            .filter(|pattern| pattern.matches(scope))
            .filter_map(|pattern| pattern.service)
            .any(|glob| fnmatchcase(&service.name, glob))
    })
}

/// The variables the calls of the scope named `scope` are handed, or why they cannot be made.
///
/// An environment the registry does not record still gets its calls under [`Consumer::Observe`], with the
/// variables that need no index, and one warning.
fn scope_launch(
    ports: &DispatchPorts<'_>,
    diagnostics: &mut Diagnostics<'_>,
    scopes: &mut dyn ScopeEnvs,
    scope: &str,
    consumer: Consumer,
) -> Result<LaunchEnvironment, EnvError> {
    match scopes.get(ports, diagnostics, scope, consumer) {
        Ok(computed) => Ok(launch_environment(computed)),
        Err(error @ EnvError::UnknownScope { .. })
            if consumer == Consumer::Observe && scope != WORKSPACE_SCOPE =>
        {
            let line = format!(
                "warning: {error}; the index and port base of {} are unknown",
                repr(scope)
            );
            diagnostics::notice(diagnostics.err, &line);
            Ok(unrecorded_environment(ports.workspace, scope))
        }
        Err(error) => Err(error.clone()),
    }
}

/// The launch environment of an environment with no recorded index: no index is derived from its name, so it
/// has no index and no port base of its own.
fn unrecorded_environment(workspace: &Workspace, env: &str) -> LaunchEnvironment {
    LaunchEnvironment {
        remove: MANAGED_NAMES.to_vec(),
        env: unindexed_variables(workspace, env),
    }
}

fn fan_out(
    ports: &DispatchPorts<'_>,
    diagnostics: &mut Diagnostics<'_>,
    index: &ProviderIndex<'_>,
    verb: Verb,
    patterns: &[String],
    registry: &[(String, i64)],
    scopes: &mut dyn ScopeEnvs,
) -> Result<Dispatched, DispatchError> {
    if let Some(refusal) = index.collision() {
        return Err(refusal);
    }
    let sole = index.entries.len() == 1;
    let patterns: Vec<PatternParts<'_>> = patterns.iter().map(|p| PatternParts::of(p)).collect();
    let mut cells = Vec::new();
    let mut interrupted = false;
    // Set by the failure that ends an `up` and by an interrupt: no later call is made.
    let mut ended = false;
    for scope in selected_scopes(ports, registry, &patterns)? {
        // Computed before the scope's first call, and not at all once the fan-out has ended.
        let mut launch = None;
        let mut refused = false;
        for entry in &index.entries {
            if !sole && !takes_part(entry, &scope, &patterns, verb) {
                continue;
            }
            let backend = entry.provider.backend();
            for target in targets(&scope, &patterns) {
                let result = if ended || refused {
                    CellResult::NotMade
                } else {
                    let launch = launch.get_or_insert_with(|| {
                        scope_launch(ports, diagnostics, scopes, &scope, verb.consumer())
                    });
                    match launch {
                        Err(error) => {
                            refused = true;
                            if matches!(error, EnvError::Interrupted) {
                                interrupted = true;
                            }
                            ended = interrupted || matches!(verb, Verb::Up { .. });
                            CellResult::Scope(error.clone())
                        }
                        Ok(env) => {
                            let call = &mut ports.invocation(diagnostics);
                            let made = match verb {
                                Verb::Up { budget } => {
                                    entry.provider.up(call, &target, env, budget)
                                }
                                Verb::Down => entry.provider.down(call, &target, env),
                            };
                            interrupted = ports.interrupts.pending();
                            ended =
                                interrupted || (made.is_err() && matches!(verb, Verb::Up { .. }));
                            made.map_or_else(CellResult::Failed, |()| CellResult::Ok)
                        }
                    }
                };
                cells.push(CellOutcome {
                    backend,
                    target,
                    result,
                });
            }
        }
    }
    Ok(if cells.is_empty() {
        Dispatched::NoCell
    } else {
        Dispatched::Ran { cells, interrupted }
    })
}

#[cfg(test)]
mod tests {
    use std::io::ErrorKind;
    use std::sync::{Arc, Mutex};

    use super::super::host::MemoryHost;
    use super::super::provider::Declared;
    use super::super::testing::{Recorded, RecordingProvider, Script};
    use super::super::{ReadDeclared, declared_index};
    use super::*;
    use crate::config_load;
    use crate::files::MemoryFiles;
    use crate::logging::Log;
    use crate::programs::{Call, Exit, Finished};
    use crate::scope_env::IndexFault;

    const CONFIG: &str = "service_prefix = \"acme\"\nbase_port = 5000\nports_per_env = 10\n\
        env_aliases = [\"alpha\", \"beta\"]\nenvs_per_workspace = 8\n\n\
        [[project_repository]]\nname = \"api\"\n";
    /// One command entry, so each computation for a launch runs one program.
    const LOOKUP: &str = "[env.workspace.vars]\nSHARED = { command = \"read-shared\" }\n";
    /// An entry that cannot be resolved.
    const UNRESOLVABLE: &str = "[env.workspace.vars]\nURL = \"${MISSING}\"\n";
    const STATE: &str = "[env_index]\nalpha = 1\nbeta = 2\n";
    const BUDGET: Duration = Duration::from_secs(30);
    const UP: Verb = Verb::Up { budget: BUDGET };

    #[test]
    fn a_removed_layout_names_the_backend_and_both_paths_and_says_to_move_the_directory() {
        let error = DispatchError::RemovedLayout {
            backend: Backend::ProcessCompose,
            old: "/ws/.winter/config/winter-service-process-compose/config.toml".into(),
            new: "/ws/.winter/config/service-process-compose/config.toml".into(),
        };

        assert_eq!(
            error.to_string(),
            "the process-compose service provider is configured at \
             /ws/.winter/config/winter-service-process-compose/config.toml, a layout that is no longer read; \
             move the directory so that the file is /ws/.winter/config/service-process-compose/config.toml"
        );
    }

    /// A program port that counts its calls. Each exits with `code`, and notes an interrupt in `interrupt`
    /// when there is one.
    #[derive(Default)]
    struct Lookup<'a> {
        calls: Mutex<usize>,
        code: i32,
        interrupt: Option<&'a Interrupts>,
    }

    impl Lookup<'_> {
        fn count(&self) -> usize {
            *self.calls.lock().unwrap()
        }
    }

    impl RunPrograms for Lookup<'_> {
        fn run(&self, _: &Call<'_>) -> io::Result<Finished> {
            *self.calls.lock().unwrap() += 1;
            if let Some(interrupts) = self.interrupt {
                interrupts.note();
            }
            Ok(Finished {
                exit: Exit::Code(self.code),
                stdout: b"value".to_vec(),
                stderr: Vec::new(),
            })
        }
    }

    /// The environments `alpha` and `beta`, recorded and present, and a directory `gamma` that is neither.
    fn files(bands: &str, state: &str) -> MemoryFiles {
        MemoryFiles::default()
            .with(
                "/ws/.winter/config.toml",
                format!("{CONFIG}\n{bands}").as_bytes(),
            )
            .with("/ws/.winter/state.toml", state.as_bytes())
            .dir("/ws/alpha/api")
            .dir("/ws/beta/api")
            .dir("/ws/gamma")
    }

    /// One dispatch's ports over an in-memory workspace and one recording provider.
    struct Fixture {
        files: MemoryFiles,
        workspace: Workspace,
        snapshot: ProcessEnv,
        host: MemoryHost,
        interrupts: Interrupts,
        provider: RecordingProvider,
        script: Arc<Mutex<Script>>,
    }

    impl Fixture {
        fn new(bands: &str, state: &str, script: Script) -> Self {
            Self::over(files(bands, state), script)
        }

        fn over(files: MemoryFiles, script: Script) -> Self {
            let workspace = config_load::load(&files, Path::new("/ws")).expect("a workspace");
            let provider = RecordingProvider::new(Backend::Tmux, script);
            let script = Arc::clone(&provider.script);
            Self {
                files,
                workspace,
                snapshot: ProcessEnv::from_vars([("WINTER_ENV".into(), "beta".into())]),
                host: MemoryHost::default(),
                interrupts: Interrupts::new(),
                provider,
                script,
            }
        }

        /// A fixture of one command entry whose `up` and `down` calls all succeed.
        fn succeeding() -> Self {
            Self::new(LOOKUP, STATE, succeeding())
        }

        fn ports<'a>(&'a self, programs: &'a dyn RunPrograms) -> DispatchPorts<'a> {
            DispatchPorts {
                providers: &[],
                workspace: &self.workspace,
                snapshot: &self.snapshot,
                files: &self.files,
                host: &self.host,
                programs,
                interrupts: &self.interrupts,
            }
        }

        fn index(&self) -> ProviderIndex<'_> {
            ProviderIndex {
                entries: vec![IndexEntry {
                    provider: &self.provider,
                    declared: None,
                }],
            }
        }

        /// The answer of [`dispatch`], and what it wrote to stderr.
        fn run_with(
            &self,
            programs: &dyn RunPrograms,
            verb: Verb,
            patterns: &[&str],
        ) -> (Result<Dispatched, DispatchError>, String) {
            let mut err = Vec::new();
            let mut diagnostics = Diagnostics {
                err: &mut err,
                log: Log::DEFAULT,
            };
            let answer = dispatch(
                &self.ports(programs),
                &mut diagnostics,
                &self.index(),
                verb,
                &owned(patterns),
            );
            (answer, String::from_utf8(err).expect("UTF-8"))
        }

        fn run(&self, verb: Verb, patterns: &[&str]) -> Dispatched {
            self.run_with(&Lookup::default(), verb, patterns)
                .0
                .expect("a dispatch")
        }

        /// The target and launch environment of each `up` and `down` call, in call order.
        fn made(&self) -> Vec<(String, LaunchEnvironment)> {
            let script = self.script.lock().unwrap();
            script
                .calls
                .iter()
                .filter_map(|call| match call {
                    Recorded::Up(_, target, env, _) | Recorded::Down(_, target, env) => {
                        Some((shown(target), env.clone()))
                    }
                    _ => None,
                })
                .collect()
        }

        fn called(&self) -> Vec<String> {
            self.made().into_iter().map(|(target, _)| target).collect()
        }
    }

    fn succeeding() -> Script {
        Script {
            up: std::iter::repeat_n(Ok(()), 8).collect(),
            down: std::iter::repeat_n(Ok(()), 8).collect(),
            ..Script::default()
        }
    }

    fn failure() -> ProviderFailure {
        ProviderFailure {
            exit: 3,
            message: "it failed".to_owned(),
        }
    }

    fn owned(patterns: &[&str]) -> Vec<String> {
        patterns.iter().map(|&p| p.to_owned()).collect()
    }

    fn shown(target: &Target) -> String {
        match &target.service {
            Some(service) => format!("{}/{service}", target.scope),
            None => target.scope.clone(),
        }
    }

    /// Each cell call with the kind of its result, and whether the fan-out was interrupted.
    fn outcomes(answer: &Dispatched) -> (Vec<(String, &'static str)>, bool) {
        let Dispatched::Ran { cells, interrupted } = answer else {
            panic!("no cell ran: {answer:?}");
        };
        let cells = cells
            .iter()
            .map(|cell| {
                assert_eq!(cell.backend, Backend::Tmux);
                let result = match &cell.result {
                    CellResult::Ok => "ok",
                    CellResult::Failed(failed) => {
                        assert_eq!(*failed, failure());
                        "failed"
                    }
                    CellResult::Scope(_) => "scope",
                    CellResult::NotMade => "not made",
                };
                (shown(&cell.target), result)
            })
            .collect();
        (cells, *interrupted)
    }

    fn cells(expected: &[(&str, &'static str)]) -> Vec<(String, &'static str)> {
        expected
            .iter()
            .map(|&(target, result)| (target.to_owned(), result))
            .collect()
    }

    fn variable<'a>(env: &'a LaunchEnvironment, name: &str) -> Option<&'a str> {
        env.env
            .iter()
            .find(|(held, _)| held == name)
            .map(|(_, value)| value.as_str())
    }

    #[test]
    fn the_patterns_select_the_cells_in_scope_order_with_the_workspace_last() {
        let cases: [(&[&str], &[&str]); 6] = [
            (&["alpha"], &["alpha"]),
            (&["a*"], &["alpha"]),
            (&["*"], &["alpha", "beta"]),
            (&["workspace", "*"], &["alpha", "beta", "workspace"]),
            (&["beta", "alpha", "beta"], &["alpha", "beta"]),
            (&["work*", "alpha"], &["alpha"]),
        ];

        for (patterns, expected) in cases {
            let fixture = Fixture::succeeding();

            fixture.run(UP, patterns);

            assert_eq!(fixture.called(), expected, "{patterns:?}");
        }
    }

    #[test]
    fn a_glob_selects_the_recorded_envs_and_the_envs_present() {
        // `delta` is recorded with no directory; `beta` is present and not recorded.
        let fixture = Fixture::new(LOOKUP, "[env_index]\nalpha = 1\ndelta = 2\n", succeeding());

        fixture.run(Verb::Down, &["*"]);

        assert_eq!(fixture.called(), ["alpha", "beta", "delta"]);
    }

    #[test]
    fn the_service_filters_of_a_scope_are_one_call_each_and_a_bare_pattern_clears_them() {
        let cases: [(&[&str], &[&str]); 4] = [
            (&["alpha/db", "alpha/api"], &["alpha/db", "alpha/api"]),
            (&["alpha/db", "alpha"], &["alpha"]),
            (
                &["alpha/db", "a*/api", "alpha/db"],
                &["alpha/db", "alpha/api"],
            ),
            (&["*/db", "beta/api"], &["alpha/db", "beta/db", "beta/api"]),
        ];

        for (patterns, expected) in cases {
            let fixture = Fixture::succeeding();

            fixture.run(Verb::Down, patterns);

            assert_eq!(fixture.called(), expected, "{patterns:?}");
        }
    }

    #[test]
    fn only_the_literal_name_selects_the_workspace_and_gives_it_filters() {
        let state = format!("{STATE}workspace = 5\n");
        let fixture = Fixture::over(files(LOOKUP, &state).dir("/ws/workspace/api"), succeeding());

        fixture.run(UP, &["*"]);

        assert_eq!(fixture.called(), ["alpha", "beta"]);

        let fixture = Fixture::over(files(LOOKUP, &state).dir("/ws/workspace/api"), succeeding());

        fixture.run(UP, &["*/db", "workspace"]);

        assert_eq!(fixture.called(), ["alpha/db", "beta/db", "workspace"]);

        let fixture = Fixture::succeeding();

        fixture.run(UP, &["*/db", "workspace/api"]);

        assert_eq!(fixture.called(), ["alpha/db", "beta/db", "workspace/api"]);
    }

    #[test]
    fn a_pattern_that_names_no_scope_selects_no_cell() {
        for verb in [UP, Verb::Down] {
            let fixture = Fixture::succeeding();

            let answer = fixture.run(verb, &["ghost"]);

            assert!(matches!(answer, Dispatched::NoCell), "{answer:?}");
            assert_eq!(fixture.called(), [""; 0]);
        }
    }

    #[test]
    fn a_call_carries_the_budget_of_up() {
        let fixture = Fixture::succeeding();

        fixture.run(UP, &["alpha"]);

        let script = fixture.script.lock().unwrap();
        assert!(
            script
                .calls
                .iter()
                .any(|call| matches!(call, Recorded::Up(_, _, _, budget) if *budget == BUDGET))
        );
    }

    #[test]
    fn each_scope_is_computed_once_and_each_call_gets_its_own_scope() {
        let fixture = Fixture::succeeding();
        let lookup = Lookup::default();

        fixture
            .run_with(&lookup, UP, &["*/db", "*/api", "workspace"])
            .0
            .expect("a dispatch");

        assert_eq!(lookup.count(), 3);
        let made = fixture.made();
        assert_eq!(made.len(), 5);
        for (target, env) in made {
            let scope = target.split('/').next().expect("a scope");
            assert_eq!(variable(&env, "WINTER_ENV"), Some(scope), "{target}");
            assert_eq!(env.remove, MANAGED_NAMES, "{target}");
        }
    }

    #[test]
    fn a_scope_already_held_is_not_computed_again() {
        let fixture = Fixture::succeeding();
        let lookup = Lookup::default();
        let ports = fixture.ports(&lookup);
        let mut err = Vec::new();
        let mut diagnostics = Diagnostics {
            err: &mut err,
            log: Log::DEFAULT,
        };
        let mut scopes = PerDispatch::new([("alpha".to_owned(), 1)].into());
        assert!(
            scopes
                .get(&ports, &mut diagnostics, "alpha", Consumer::Launch)
                .is_ok()
        );
        assert_eq!(lookup.count(), 1);

        let answer = dispatch_with(
            &ports,
            &mut diagnostics,
            &fixture.index(),
            UP,
            &owned(&["alpha"]),
            &mut scopes,
        )
        .expect("a dispatch");

        assert_eq!(outcomes(&answer), (cells(&[("alpha", "ok")]), false));
        assert_eq!(lookup.count(), 1);
    }

    #[test]
    fn a_scope_is_kept_apart_for_each_consumer() {
        let fixture = Fixture::succeeding();
        let lookup = Lookup::default();
        let ports = fixture.ports(&lookup);
        let mut err = Vec::new();
        let mut diagnostics = Diagnostics {
            err: &mut err,
            log: Log::DEFAULT,
        };
        let mut scopes = PerDispatch::new([("alpha".to_owned(), 1)].into());
        let mut shared = |consumer| {
            let computed = scopes.get(&ports, &mut diagnostics, "alpha", consumer);
            let env = launch_environment(computed.as_ref().expect("computed"));
            variable(&env, "SHARED").map(str::to_owned)
        };

        let observed = shared(Consumer::Observe);
        let launched = shared(Consumer::Launch);

        assert_ne!(observed, launched);
        assert_eq!(launched.as_deref(), Some("value"));
        assert_eq!(lookup.count(), 1);
    }

    #[test]
    fn a_failed_computation_is_kept_and_not_run_again() {
        let fixture = Fixture::succeeding();
        let lookup = Lookup {
            code: 1,
            ..Lookup::default()
        };
        let ports = fixture.ports(&lookup);
        let mut err = Vec::new();
        let mut diagnostics = Diagnostics {
            err: &mut err,
            log: Log::DEFAULT,
        };
        let mut scopes = PerDispatch::new([("alpha".to_owned(), 1)].into());

        for _ in 0..2 {
            let computed = scopes.get(&ports, &mut diagnostics, "alpha", Consumer::Launch);

            assert!(computed.is_err(), "{computed:?}");
        }
        assert_eq!(lookup.count(), 1);
    }

    /// Refuses the scope `alpha`, and answers every other from `others`.
    struct RefusesAlpha {
        refusal: Result<Computed, EnvError>,
        others: PerDispatch,
    }

    impl ScopeEnvs for RefusesAlpha {
        fn get(
            &mut self,
            ports: &DispatchPorts<'_>,
            diagnostics: &mut Diagnostics<'_>,
            scope: &str,
            consumer: Consumer,
        ) -> &Result<Computed, EnvError> {
            if scope == "alpha" {
                &self.refusal
            } else {
                self.others.get(ports, diagnostics, scope, consumer)
            }
        }
    }

    #[test]
    fn a_scope_that_cannot_be_computed_under_down_gets_no_call_and_later_scopes_do() {
        let fixture = Fixture::succeeding();
        let lookup = Lookup::default();
        let mut err = Vec::new();
        let mut diagnostics = Diagnostics {
            err: &mut err,
            log: Log::DEFAULT,
        };
        let mut scopes = RefusesAlpha {
            refusal: Err(EnvError::RecordedIndex {
                scope: "alpha".to_owned(),
                index: 0,
                fault: IndexFault::Reserved,
            }),
            others: PerDispatch::new([("beta".to_owned(), 2)].into()),
        };

        let answer = dispatch_with(
            &fixture.ports(&lookup),
            &mut diagnostics,
            &fixture.index(),
            Verb::Down,
            &owned(&["alpha/db", "alpha/api", "beta"]),
            &mut scopes,
        )
        .expect("a dispatch");

        assert_eq!(
            outcomes(&answer),
            (
                cells(&[
                    ("alpha/db", "scope"),
                    ("alpha/api", "not made"),
                    ("beta", "ok"),
                ]),
                false
            )
        );
        assert_eq!(fixture.called(), ["beta"]);
    }

    #[test]
    fn an_up_makes_no_call_after_the_first_that_fails() {
        let script = Script {
            up: [Err(failure())].into(),
            ..Script::default()
        };
        let fixture = Fixture::new(LOOKUP, STATE, script);

        let answer = fixture.run(UP, &["alpha/db", "alpha/api", "beta"]);

        assert_eq!(
            outcomes(&answer),
            (
                cells(&[
                    ("alpha/db", "failed"),
                    ("alpha/api", "not made"),
                    ("beta", "not made"),
                ]),
                false
            )
        );
        assert_eq!(fixture.called(), ["alpha/db"]);
    }

    #[test]
    fn a_down_makes_every_call_whatever_the_earlier_ones_returned() {
        let script = Script {
            down: [Err(failure()), Ok(()), Ok(())].into(),
            ..Script::default()
        };
        let fixture = Fixture::new(LOOKUP, STATE, script);

        let answer = fixture.run(Verb::Down, &["alpha/db", "alpha/api", "beta"]);

        assert_eq!(
            outcomes(&answer),
            (
                cells(&[("alpha/db", "failed"), ("alpha/api", "ok"), ("beta", "ok")]),
                false
            )
        );
        assert_eq!(fixture.called(), ["alpha/db", "alpha/api", "beta"]);
    }

    #[test]
    fn a_scope_that_cannot_be_computed_for_a_launch_gets_no_call_and_ends_an_up() {
        let fixture = Fixture::succeeding();
        let lookup = Lookup {
            code: 1,
            ..Lookup::default()
        };

        let answer = fixture
            .run_with(&lookup, UP, &["alpha/db", "alpha/api", "beta"])
            .0
            .expect("a dispatch");

        assert_eq!(
            outcomes(&answer),
            (
                cells(&[
                    ("alpha/db", "scope"),
                    ("alpha/api", "not made"),
                    ("beta", "not made"),
                ]),
                false
            )
        );
        assert_eq!(fixture.called(), [""; 0]);
        assert_eq!(lookup.count(), 1);
    }

    #[test]
    fn a_degraded_scope_is_called_with_the_managed_variables_and_computes_warning() {
        let fixture = Fixture::new(UNRESOLVABLE, STATE, succeeding());

        let (answer, err) = fixture.run_with(&Lookup::default(), Verb::Down, &["alpha"]);

        assert_eq!(
            outcomes(&answer.expect("a dispatch")),
            (cells(&[("alpha", "ok")]), false)
        );
        let made = fixture.made();
        let names: Vec<&str> = made[0]
            .1
            .env
            .iter()
            .map(|(name, _)| name.as_str())
            .collect();
        assert_eq!(names, MANAGED_NAMES);
        assert!(
            err.starts_with("warning: scope 'alpha': observing with the managed variables only"),
            "{err}"
        );
        assert_eq!(err.matches("warning:").count(), 1, "{err}");
    }

    #[test]
    fn an_interrupt_during_a_call_leaves_every_later_call_unmade() {
        for verb in [UP, Verb::Down] {
            let script = Script {
                interrupting: true,
                ..succeeding()
            };
            let fixture = Fixture::new(LOOKUP, STATE, script);

            let answer = fixture.run(verb, &["alpha/db", "alpha/api", "beta"]);

            assert_eq!(
                outcomes(&answer),
                (
                    cells(&[
                        ("alpha/db", "ok"),
                        ("alpha/api", "not made"),
                        ("beta", "not made"),
                    ]),
                    true
                )
            );
            assert_eq!(fixture.called(), ["alpha/db"]);
        }
    }

    #[test]
    fn an_interrupted_lookup_is_the_scopes_failure_and_ends_the_fan_out() {
        let fixture = Fixture::succeeding();
        let lookup = Lookup {
            interrupt: Some(&fixture.interrupts),
            ..Lookup::default()
        };

        let answer = fixture
            .run_with(&lookup, UP, &["alpha/db", "alpha/api", "beta"])
            .0
            .expect("a dispatch");

        assert_eq!(
            outcomes(&answer),
            (
                cells(&[
                    ("alpha/db", "scope"),
                    ("alpha/api", "not made"),
                    ("beta", "not made"),
                ]),
                true
            )
        );
        let Dispatched::Ran { cells, .. } = answer else {
            unreachable!("the outcomes were read");
        };
        assert!(matches!(
            cells[0].result,
            CellResult::Scope(EnvError::Interrupted)
        ));
        assert_eq!(fixture.called(), [""; 0]);
    }

    #[test]
    fn a_down_of_an_unrecorded_env_is_called_with_what_needs_no_index_and_warns_once() {
        let fixture = Fixture::succeeding();

        let (answer, err) =
            fixture.run_with(&Lookup::default(), Verb::Down, &["gamma/db", "gamma/api"]);

        assert_eq!(
            outcomes(&answer.expect("a dispatch")),
            (cells(&[("gamma/db", "ok"), ("gamma/api", "ok")]), false)
        );
        let expected = LaunchEnvironment {
            remove: MANAGED_NAMES.to_vec(),
            env: [
                ("WINTER_ENV", "gamma"),
                ("WINTER_WORKSPACE_PORT_BASE", "5000"),
                ("WINTER_SERVICE_PREFIX", "acme"),
            ]
            .map(|(name, value)| (name.to_owned(), value.to_owned()))
            .into(),
        };
        for (target, env) in fixture.made() {
            assert_eq!(env, expected, "{target}");
        }
        assert_eq!(
            err,
            "warning: unknown scope 'gamma': no env by that name is registered; \
             the index and port base of 'gamma' are unknown\n"
        );
    }

    #[test]
    fn an_up_of_an_unrecorded_env_is_refused_as_an_unknown_scope() {
        let fixture = Fixture::succeeding();

        let answer = fixture.run(UP, &["gamma"]);

        let Dispatched::Ran { cells, .. } = answer else {
            panic!("no cell ran: {answer:?}");
        };
        assert!(
            matches!(
                &cells[..],
                [CellOutcome { result: CellResult::Scope(EnvError::UnknownScope { scope }), .. }]
                    if scope == "gamma"
            ),
            "{cells:?}"
        );
        assert_eq!(fixture.called(), [""; 0]);
    }

    #[test]
    fn an_empty_index_is_no_provider() {
        let fixture = Fixture::succeeding();
        let mut err = Vec::new();
        let mut diagnostics = Diagnostics {
            err: &mut err,
            log: Log::DEFAULT,
        };

        let answer = dispatch(
            &fixture.ports(&Lookup::default()),
            &mut diagnostics,
            &ProviderIndex {
                entries: Vec::new(),
            },
            UP,
            &owned(&["alpha"]),
        );

        assert!(matches!(answer, Ok(Dispatched::NoProvider)), "{answer:?}");
        assert_eq!(fixture.called(), [""; 0]);
    }

    #[test]
    fn a_state_file_that_cannot_be_parsed_is_refused_before_any_call() {
        let fixture = Fixture::new(LOOKUP, "[env_index\n", Script::default());

        let (answer, _) = fixture.run_with(&Lookup::default(), UP, &["alpha"]);

        assert!(
            matches!(answer, Err(DispatchError::Config(_))),
            "{answer:?}"
        );
        assert_eq!(fixture.called(), [""; 0]);
    }

    #[test]
    fn an_env_directory_that_cannot_be_listed_under_a_glob_is_refused_before_any_call() {
        let fixture = Fixture::over(
            files(LOOKUP, STATE).failing_dir("/ws/beta", ErrorKind::PermissionDenied),
            Script::default(),
        );

        let (answer, _) = fixture.run_with(&Lookup::default(), UP, &["*"]);

        assert!(
            matches!(answer, Err(DispatchError::Internal(_))),
            "{answer:?}"
        );
        assert_eq!(fixture.called(), [""; 0]);
    }

    fn service(name: &str, scope: DeclaredScope) -> Declared {
        Declared {
            name: name.to_owned(),
            scope,
        }
    }

    fn env_service(name: &str) -> Declared {
        service(name, DeclaredScope::Env)
    }

    fn workspace_service(name: &str) -> Declared {
        service(name, DeclaredScope::Workspace)
    }

    /// A script whose one `declared` answers `declared` and whose `up` and `down` calls all succeed.
    fn declaring(declared: Result<Vec<Declared>, ProviderFailure>) -> Script {
        Script {
            declared: [declared].into(),
            ..succeeding()
        }
    }

    /// The ports of one dispatch over two active providers, docker and tmux.
    struct Pair {
        tmux: Fixture,
        docker: RecordingProvider,
    }

    impl Pair {
        fn new(docker: Script, tmux: Script) -> Self {
            Self {
                tmux: Fixture::new(LOOKUP, STATE, tmux),
                docker: RecordingProvider::new(Backend::Docker, docker),
            }
        }

        /// Docker declaring the workspace service `db`, and tmux the env service `api`.
        fn split() -> Self {
            Self::new(
                declaring(Ok(vec![workspace_service("db")])),
                declaring(Ok(vec![env_service("api")])),
            )
        }

        /// Docker declaring the env service `db`, and tmux the env service `api`.
        fn both_env() -> Self {
            Self::new(
                declaring(Ok(vec![env_service("db")])),
                declaring(Ok(vec![env_service("api")])),
            )
        }

        /// The index of the two providers, and what reading it wrote to stderr.
        fn index(&self) -> (ProviderIndex<'_>, String) {
            let mut err = Vec::new();
            let index = declared_index(
                &self.tmux.ports(&NoLookup),
                &mut Diagnostics {
                    err: &mut err,
                    log: Log::DEFAULT,
                },
                &[&self.docker, &self.tmux.provider],
                ReadDeclared::WhenSeveral,
            );
            (index, String::from_utf8(err).expect("UTF-8"))
        }

        /// The answer of a dispatch over a new index, and what the dispatch wrote to stderr.
        fn run(
            &self,
            verb: Verb,
            patterns: &[&str],
        ) -> (Result<Dispatched, DispatchError>, String) {
            dispatched(&self.tmux, &self.index().0, verb, patterns)
        }

        /// The target of each `up` and `down` call of docker, then of tmux.
        fn called(&self) -> [Vec<String>; 2] {
            [
                targets_called(&self.docker.script),
                targets_called(&self.tmux.script),
            ]
        }
    }

    /// A program port for the reading of an index, which starts no program.
    struct NoLookup;

    impl RunPrograms for NoLookup {
        fn run(&self, _: &Call<'_>) -> io::Result<Finished> {
            panic!("an index starts no program")
        }
    }

    fn dispatched(
        fixture: &Fixture,
        index: &ProviderIndex<'_>,
        verb: Verb,
        patterns: &[&str],
    ) -> (Result<Dispatched, DispatchError>, String) {
        let mut err = Vec::new();
        let answer = dispatch(
            &fixture.ports(&Lookup::default()),
            &mut Diagnostics {
                err: &mut err,
                log: Log::DEFAULT,
            },
            index,
            verb,
            &owned(patterns),
        );
        (answer, String::from_utf8(err).expect("UTF-8"))
    }

    fn targets_called(script: &Mutex<Script>) -> Vec<String> {
        let script = script.lock().unwrap();
        script
            .calls
            .iter()
            .filter_map(|call| match call {
                Recorded::Up(_, target, _, _) | Recorded::Down(_, target, _) => Some(shown(target)),
                _ => None,
            })
            .collect()
    }

    /// The provider and target of each cell call of `answer`.
    fn routed(answer: &Dispatched) -> Vec<(Backend, String)> {
        let Dispatched::Ran { cells, .. } = answer else {
            panic!("no cell ran: {answer:?}");
        };
        cells
            .iter()
            .map(|cell| (cell.backend, shown(&cell.target)))
            .collect()
    }

    #[test]
    fn several_providers_each_get_the_scopes_of_the_kinds_and_names_they_declare() {
        let cases: [(&[&str], [&[&str]; 2]); 7] = [
            (&["alpha"], [&[], &["alpha"]]),
            (&["workspace"], [&["workspace"], &[]]),
            (&["alpha/api"], [&[], &["alpha/api"]]),
            (
                &["alpha/a*", "workspace/d?"],
                [&["workspace/d?"], &["alpha/a*"]],
            ),
            // A name is matched only in a scope its own pattern selects.
            (&["alpha/db", "workspace/api"], [&[], &[]]),
            // One pattern that names no service leaves the kinds alone to decide.
            (&["alpha/db", "workspace"], [&["workspace"], &["alpha/db"]]),
            (&["*", "workspace"], [&["workspace"], &["alpha", "beta"]]),
        ];

        for verb in [UP, Verb::Down] {
            for (patterns, expected) in cases {
                let pair = Pair::split();

                pair.run(verb, patterns).0.expect("a dispatch");

                assert_eq!(pair.called(), expected.map(owned), "{verb:?} {patterns:?}");
            }
        }
    }

    #[test]
    fn a_service_no_provider_declares_for_the_scopes_kind_selects_no_cell() {
        for verb in [UP, Verb::Down] {
            let pair = Pair::split();

            let (answer, err) = pair.run(verb, &["alpha/db"]);

            assert!(matches!(answer, Ok(Dispatched::NoCell)), "{answer:?}");
            assert_eq!(err, "");
            assert_eq!(pair.called(), [[""; 0], [""; 0]]);
        }
    }

    #[test]
    fn the_filters_of_a_scope_reach_every_provider_that_takes_part_in_it() {
        let pair = Pair::both_env();

        pair.run(Verb::Down, &["alpha/api", "alpha/db"])
            .0
            .expect("a dispatch");

        let both = owned(&["alpha/api", "alpha/db"]);
        assert_eq!(pair.called(), [both.clone(), both]);
    }

    #[test]
    fn a_name_two_providers_declare_is_refused_before_any_action() {
        for verb in [UP, Verb::Down] {
            let pair = Pair::new(
                declaring(Ok(vec![env_service("api")])),
                declaring(Ok(vec![env_service("api")])),
            );

            let (answer, err) = pair.run(verb, &["alpha"]);

            let error = answer.expect_err("a collision");
            assert!(
                matches!(
                    &error,
                    DispatchError::Collision {
                        service,
                        first: Backend::Docker,
                        second: Backend::Tmux,
                    } if service == "api"
                ),
                "{error:?}"
            );
            assert_eq!(
                error.to_string(),
                "the service 'api' is declared by both the docker and the tmux service provider; \
                 declare it in one provider's configuration alone"
            );
            assert_eq!(err, "");
            assert_eq!(pair.called(), [[""; 0], [""; 0]]);
        }
    }

    fn collided(docker: &[Declared], tmux: &[Declared]) -> Option<(String, Backend, Backend)> {
        let pair = Pair::new(declaring(Ok(docker.to_vec())), declaring(Ok(tmux.to_vec())));
        pair.index().0.collision().map(|error| match error {
            DispatchError::Collision {
                service,
                first,
                second,
            } => (service, first, second),
            other => panic!("not a collision: {other:?}"),
        })
    }

    #[test]
    fn a_collision_names_the_first_shared_name_in_provider_then_declaration_order() {
        let names = |names: &[&str]| names.iter().map(|&n| env_service(n)).collect::<Vec<_>>();
        let shared = |name: &str| Some((name.to_owned(), Backend::Docker, Backend::Tmux));

        assert_eq!(
            collided(&names(&["a", "b", "c"]), &names(&["d", "c", "b"])),
            shared("c")
        );
        assert_eq!(
            collided(&[workspace_service("a")], &names(&["a"])),
            shared("a")
        );
    }

    #[test]
    fn distinct_names_and_a_name_one_provider_repeats_are_no_collision() {
        assert_eq!(
            collided(
                &[env_service("a"), workspace_service("a")],
                &[env_service("b")]
            ),
            None
        );
    }

    #[test]
    fn an_unread_entry_is_no_collision() {
        let pair = Pair::new(
            declaring(Ok(vec![env_service("api")])),
            declaring(Ok(vec![env_service("api")])),
        );
        let (mut index, _) = pair.index();
        index.entries[1].declared = None;

        assert!(index.collision().is_none());
    }

    /// A pair whose tmux cannot answer what it declares, and whose tmux `down` fails.
    fn unloadable_tmux() -> Pair {
        Pair::new(
            declaring(Ok(vec![env_service("db")])),
            Script {
                down: [Err(failure()), Ok(())].into(),
                ..declaring(Err(failure()))
            },
        )
    }

    #[test]
    fn a_provider_whose_declared_failed_gets_no_call_of_an_up() {
        let pair = unloadable_tmux();
        let (index, warned) = pair.index();

        let (answer, err) = dispatched(&pair.tmux, &index, UP, &["alpha"]);

        assert_eq!(
            warned,
            "warning: tmux service provider \u{2014} it failed\n"
        );
        assert_eq!(err, "");
        assert_eq!(
            routed(&answer.expect("a dispatch")),
            [(Backend::Docker, "alpha".to_owned())]
        );
        assert_eq!(pair.called(), [owned(&["alpha"]), owned(&[])]);
    }

    #[test]
    fn a_provider_whose_declared_failed_gets_every_cell_of_a_down() {
        let pair = unloadable_tmux();

        let (answer, _) = pair.run(Verb::Down, &["alpha/nope", "workspace/nope"]);

        let Ok(Dispatched::Ran { cells, .. }) = answer else {
            panic!("no cell ran: {answer:?}");
        };
        // Docker declares nothing either pattern names, so both cells are tmux's alone.
        assert!(
            matches!(
                &cells[..],
                [
                    CellOutcome { backend: Backend::Tmux, result: CellResult::Failed(first), .. },
                    CellOutcome { backend: Backend::Tmux, target: second, .. },
                ] if *first == failure() && second.scope == WORKSPACE_SCOPE
            ),
            "{cells:?}"
        );
    }

    #[test]
    fn a_down_of_an_env_makes_the_call_of_a_failed_provider_and_answers_its_failure() {
        let pair = unloadable_tmux();

        let (answer, _) = pair.run(Verb::Down, &["alpha"]);

        let Ok(Dispatched::Ran { cells, .. }) = answer else {
            panic!("no cell ran: {answer:?}");
        };
        assert!(
            matches!(
                &cells[..],
                [
                    CellOutcome { backend: Backend::Docker, result: CellResult::Ok, .. },
                    CellOutcome { backend: Backend::Tmux, result: CellResult::Failed(failed), .. },
                ] if *failed == failure()
            ),
            "{cells:?}"
        );
        assert_eq!(pair.called(), [["alpha"], ["alpha"]]);
    }

    #[test]
    fn one_index_dispatched_twice_is_not_read_or_warned_about_again() {
        let pair = unloadable_tmux();
        let (index, warned) = pair.index();

        let first = dispatched(&pair.tmux, &index, UP, &["alpha"]).1;
        let second = dispatched(&pair.tmux, &index, UP, &["alpha"]).1;

        assert_eq!(warned.matches("warning:").count(), 1, "{warned}");
        assert_eq!([first, second], ["", ""]);
        for script in [&pair.docker.script, &pair.tmux.script] {
            let script = script.lock().unwrap();
            let reads = script
                .calls
                .iter()
                .filter(|call| matches!(call, Recorded::Declared(_)))
                .count();
            assert_eq!(reads, 1);
        }
    }

    /// Notes each scope asked for, and answers it from `held`.
    struct Noting {
        asked: Vec<String>,
        held: PerDispatch,
    }

    impl ScopeEnvs for Noting {
        fn get(
            &mut self,
            ports: &DispatchPorts<'_>,
            diagnostics: &mut Diagnostics<'_>,
            scope: &str,
            consumer: Consumer,
        ) -> &Result<Computed, EnvError> {
            self.asked.push(scope.to_owned());
            self.held.get(ports, diagnostics, scope, consumer)
        }
    }

    #[test]
    fn the_providers_of_a_scope_are_called_in_order_over_one_computation() {
        let pair = Pair::both_env();
        let (index, _) = pair.index();
        let mut err = Vec::new();
        let mut scopes = Noting {
            asked: Vec::new(),
            held: PerDispatch::new([("alpha".to_owned(), 1)].into()),
        };

        let answer = dispatch_with(
            &pair.tmux.ports(&Lookup::default()),
            &mut Diagnostics {
                err: &mut err,
                log: Log::DEFAULT,
            },
            &index,
            Verb::Down,
            &owned(&["alpha"]),
            &mut scopes,
        )
        .expect("a dispatch");

        assert_eq!(
            routed(&answer),
            [Backend::Docker, Backend::Tmux].map(|backend| (backend, "alpha".to_owned()))
        );
        assert_eq!(scopes.asked, ["alpha"]);
    }

    #[test]
    fn a_sole_provider_is_not_read_and_owns_every_service() {
        let fixture = Fixture::succeeding();
        let mut err = Vec::new();
        let index = declared_index(
            &fixture.ports(&NoLookup),
            &mut Diagnostics {
                err: &mut err,
                log: Log::DEFAULT,
            },
            &[&fixture.provider],
            ReadDeclared::WhenSeveral,
        );

        for verb in [UP, Verb::Down] {
            dispatched(&fixture, &index, verb, &["alpha/db", "workspace"])
                .0
                .expect("a dispatch");
        }

        assert_eq!(
            fixture.called(),
            ["alpha/db", "workspace", "alpha/db", "workspace"]
        );
        let script = fixture.script.lock().unwrap();
        assert!(
            !script
                .calls
                .iter()
                .any(|call| matches!(call, Recorded::Declared(_)))
        );
    }

    #[test]
    fn a_sole_provider_is_routed_to_whatever_its_entry_holds() {
        for declared in [Ok(Vec::new()), Err(failure())] {
            let fixture = Fixture::succeeding();
            let index = ProviderIndex {
                entries: vec![IndexEntry {
                    provider: &fixture.provider,
                    declared: Some(declared),
                }],
            };

            dispatched(&fixture, &index, UP, &["alpha/db"])
                .0
                .expect("a dispatch");

            assert_eq!(fixture.called(), ["alpha/db"]);
        }
    }
}
