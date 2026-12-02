//! The variables of a scope: what a scope is, how its bands resolve, how a command entry's value is looked up,
//! and the computation that joins them for a consumer.

use std::collections::BTreeMap;
use std::path::Path;

use crate::config_load;
use crate::config_model::{Ports, Workspace};
use crate::diagnostics::{self, Diagnostics};
use crate::env_index;
use crate::ports;
use crate::process::Interrupts;
use crate::scope_env::lookup::{LookupError, LookupFailure, run_lookup};
use crate::scope_env::resolve::{Lookups, ResolutionError, ScopeEnv, resolve};
use crate::state_registry;
use crate::termination::{ConfigError, EnvError, repr};

pub(crate) mod lookup;
pub(crate) mod resolve;

/// The name of the scope that is the workspace itself, whatever the registry records for the name.
pub const WORKSPACE_SCOPE: &str = "workspace";

/// What variables are computed for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Scope {
    Workspace,
    /// A feature environment the registry records, by its name.
    Feature(String),
}

/// A scope with what its managed variables are made of, before any band entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    pub scope: Scope,
    /// 0 for the workspace, else the recorded index, whether or not the layout places it in the band.
    pub index: i64,
    /// `None` for the workspace, and for a feature whose port base does not fit in 64 bits.
    pub port_base: Option<i64>,
    /// The port base of index 0.
    pub workspace_port_base: i64,
    pub service_prefix: String,
    pub index_fault: Option<IndexFault>,
}

/// A recorded index outside the index layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum IndexFault {
    /// 0, the workspace scope's.
    #[error("it is reserved for the workspace scope")]
    Reserved,
    /// The slot after the aliases, which is never assigned.
    #[error("it is the buffer slot, which is never assigned")]
    Buffer,
    /// Below 0, or above `envs_per_workspace`; or any index whose port base does not fit in 64 bits.
    #[error("it is outside the index layout")]
    OutsideLayout,
}

/// The identity of the scope named `scope`: [`WORKSPACE_SCOPE`], or a name `registry` records. Reads only its
/// arguments, so nothing is allocated, probed, or recorded.
///
/// Any other name is [`EnvError::UnknownScope`]: no index is derived from a name, so neither a directory of
/// that name nor an alias the registry does not yet record makes it known. A recorded index is answered as it
/// stands, with its [`IndexFault`] when it has one.
///
/// Precondition: `workspace` is loaded and `registry` is the one its state file holds.
pub fn identity(
    workspace: &Workspace,
    registry: &BTreeMap<String, i64>,
    scope: &str,
) -> Result<Identity, EnvError> {
    let ports = &workspace.config.ports;
    let (scope, index, port_base, index_fault) = if scope == WORKSPACE_SCOPE {
        (Scope::Workspace, 0, None, None)
    } else {
        let Some(&index) = registry.get(scope) else {
            return Err(EnvError::UnknownScope {
                scope: scope.to_owned(),
            });
        };
        let port_base = ports.port_base(index);
        // A port base that does not fit puts the index outside the layout, whatever slot it names.
        let fault = match port_base {
            Some(_) => index_fault(ports, index),
            None => Some(IndexFault::OutsideLayout),
        };
        (Scope::Feature(scope.to_owned()), index, port_base, fault)
    };
    Ok(Identity {
        scope,
        index,
        port_base,
        workspace_port_base: workspace_port_base(ports),
        service_prefix: workspace.config.service_prefix.clone(),
        index_fault,
    })
}

/// The refusal of the recorded index of `identity`, that of the scope named `scope`, when it has a fault.
pub(crate) fn index_refusal(scope: &str, identity: &Identity) -> Option<EnvError> {
    identity.index_fault.map(|fault| EnvError::RecordedIndex {
        scope: scope.to_owned(),
        index: identity.index,
        fault,
    })
}

/// The port base of index 0, which is `base_port`.
fn workspace_port_base(ports: &Ports) -> i64 {
    ports.base_port
}

/// How the recorded `index` of a feature falls outside the index layout, if it does.
fn index_fault(ports: &Ports, index: i64) -> Option<IndexFault> {
    if index == 0 {
        Some(IndexFault::Reserved)
    } else if index == env_index::buffer_slot(&ports.env_aliases) {
        Some(IndexFault::Buffer)
    } else if !env_index::within_layout(index, ports.envs_per_workspace) {
        Some(IndexFault::OutsideLayout)
    } else {
        None
    }
}

/// The names of the managed variables, in their order.
pub const MANAGED_NAMES: [&str; 5] = [
    "WINTER_ENV",
    "WINTER_ENV_INDEX",
    "WINTER_PORT_BASE",
    "WINTER_WORKSPACE_PORT_BASE",
    "WINTER_SERVICE_PREFIX",
];

/// The managed variables of `identity`, in [`MANAGED_NAMES`] order. `WINTER_PORT_BASE` is left out when the
/// identity has no port base.
pub fn managed_variables(identity: &Identity) -> Vec<(String, String)> {
    let env = match &identity.scope {
        Scope::Workspace => WORKSPACE_SCOPE,
        Scope::Feature(name) => name,
    };
    named([
        Some(env.to_owned()),
        Some(identity.index.to_string()),
        identity.port_base.map(|base| base.to_string()),
        Some(identity.workspace_port_base.to_string()),
        Some(identity.service_prefix.clone()),
    ])
}

/// The managed variables that need no index, for the environment `env` of `workspace`, in [`MANAGED_NAMES`]
/// order: it has no `WINTER_ENV_INDEX` and no `WINTER_PORT_BASE`.
pub(crate) fn unindexed_variables(workspace: &Workspace, env: &str) -> Vec<(String, String)> {
    named([
        Some(env.to_owned()),
        None,
        None,
        Some(workspace_port_base(&workspace.config.ports).to_string()),
        Some(workspace.config.service_prefix.clone()),
    ])
}

/// Each value under its name: one value for each of [`MANAGED_NAMES`], in its order, and no variable for an
/// absent one.
fn named(values: [Option<String>; MANAGED_NAMES.len()]) -> Vec<(String, String)> {
    MANAGED_NAMES
        .into_iter()
        .zip(values)
        .filter_map(|(name, value)| Some((name.to_owned(), value?)))
        .collect()
}

/// What the variables of a scope are computed for, which decides whether its command entries run and what a
/// failure is answered with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Consumer {
    /// Printing the variables. A command entry runs only with `resolve`; without it each is masked, as
    /// [`Lookups::Mask`] does.
    Print { resolve: bool },
    /// Starting a workload with the variables. Each command entry runs, and nothing short of the whole answer
    /// is one.
    Launch,
    /// Stopping or inspecting what was started with the variables. No command entry runs, and the managed
    /// variables are answered even when the bands cannot be.
    Observe,
}

/// The variables [`compute`] answers.
#[derive(Debug)]
pub enum Computed {
    /// Never a partial answer: each entry of the bands of the scope resolved or was masked. That promises no key
    /// for each entry.
    Complete(ScopeEnv),
    /// Answered to [`Consumer::Observe`] alone: the managed variables of the scope, and the failure that stopped
    /// its bands.
    Degraded { managed: ScopeEnv, cause: EnvError },
}

/// The variables of the scope named `scope`, for `consumer`: its [`identity`], then the bands of `workspace`
/// resolved over it. A command entry that runs is looked up by [`run_lookup`] through the program port of
/// `ports`, in the workspace root.
///
/// Nothing is kept between calls: each runs its lookups again.
///
/// An unknown scope is the answer to every consumer. Under [`Consumer::Print`] and [`Consumer::Launch`] so are a
/// recorded index outside the layout and a resolution or lookup failure, and nothing is written to the
/// diagnostics. An interrupted lookup ends the computation at once as [`EnvError::Interrupted`]: no later entry
/// runs.
///
/// Under [`Consumer::Observe`] a recorded index outside the layout is warned and used as recorded, and a
/// resolution failure is warned and answered as [`Computed::Degraded`].
///
/// Precondition: as [`identity`].
pub fn compute(
    ports: &ports::Ports<'_>,
    interrupts: &Interrupts,
    workspace: &Workspace,
    registry: &BTreeMap<String, i64>,
    scope: &str,
    consumer: Consumer,
    diagnostics: &mut Diagnostics<'_>,
) -> Result<Computed, EnvError> {
    let identity = identity(workspace, registry, scope)?;
    if let Some(refusal) = index_refusal(scope, &identity) {
        if consumer != Consumer::Observe {
            return Err(refusal);
        }
        let line = format!("warning: {refusal}; observing with the recorded index");
        diagnostics::notice(diagnostics.err, &line);
    }
    let lookups = match consumer {
        Consumer::Launch | Consumer::Print { resolve: true } => Lookups::Run,
        Consumer::Observe | Consumer::Print { resolve: false } => Lookups::Mask,
    };
    let resolved = resolve(&workspace.config.env, &identity, lookups, &mut |request| {
        run_lookup(ports.programs, interrupts, &workspace.root, request)
    });
    match resolved {
        Ok(env) => Ok(Computed::Complete(env)),
        Err(ResolutionError::Lookup(LookupError {
            failure: LookupFailure::Interrupted,
            ..
        })) => Err(EnvError::Interrupted),
        Err(error) if consumer == Consumer::Observe => {
            let line = format!(
                "warning: scope {}: observing with the managed variables only: {error}",
                repr(scope)
            );
            diagnostics::notice(diagnostics.err, &line);
            Ok(Computed::Degraded {
                managed: ScopeEnv {
                    vars: managed_variables(&identity),
                },
                cause: EnvError::Resolution(error),
            })
        }
        Err(error) => Err(EnvError::Resolution(error)),
    }
}

/// What a process started with the variables of a scope has done to the environment it would otherwise get.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchEnvironment {
    /// The names to take out first: every managed name, so that none of another scope's survives.
    pub remove: Vec<&'static str>,
    /// The variables to lay over what is left.
    pub env: Vec<(String, String)>,
}

/// The [`LaunchEnvironment`] of `computed`: its variables, or only the managed ones of a degraded answer.
pub fn launch_environment(computed: &Computed) -> LaunchEnvironment {
    let scope_env = match computed {
        Computed::Complete(env) => env,
        Computed::Degraded { managed, .. } => managed,
    };
    LaunchEnvironment {
        remove: MANAGED_NAMES.to_vec(),
        env: scope_env.vars.clone(),
    }
}

/// The failure of the domain entry of `winter env`.
#[derive(Debug, thiserror::Error)]
pub enum EnvCommandError {
    #[error(transparent)]
    Config(Box<ConfigError>),
    #[error(transparent)]
    Env(Box<EnvError>),
}

/// Loads the workspace of `start` and its registry, then computes the variables for printing.
///
/// Configuration and registry failures precede scope validation, even for the workspace scope. No index is
/// allocated and no file is written. Command entries run only when `resolve` is true.
pub fn print(
    ports: &ports::Ports<'_>,
    interrupts: &Interrupts,
    start: &Path,
    scope: &str,
    resolve: bool,
    diagnostics: &mut Diagnostics<'_>,
) -> Result<ScopeEnv, EnvCommandError> {
    let workspace = config_load::load(ports.files, start)
        .map_err(|error| EnvCommandError::Config(Box::new(error)))?;
    let registry = state_registry::read(ports.files, &workspace.root)
        .map_err(|error| EnvCommandError::Config(Box::new(error)))?;
    match compute(
        ports,
        interrupts,
        &workspace,
        &registry,
        scope,
        Consumer::Print { resolve },
        diagnostics,
    )
    .map_err(|error| EnvCommandError::Env(Box::new(error)))?
    {
        Computed::Complete(env) => Ok(env),
        Computed::Degraded { cause, .. } => Err(EnvCommandError::Env(Box::new(cause))),
    }
}

/// Python's shlex.quote safe alphabet, preserving every other byte inside single quotes.
pub(crate) fn quote(value: &str) -> String {
    if !value.is_empty()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_@%+=:,./-".contains(&byte))
    {
        value.to_owned()
    } else {
        format!("'{}'", value.replace('\'', "'\"'\"'"))
    }
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;

    use super::*;
    use crate::config_load;
    use crate::files::{MemoryFiles, OsFiles, ReadFiles};
    use crate::logging::{Level, Log};
    use crate::programs::{Call, Exit, Finished, RunPrograms};
    use crate::scope_env::resolve::PLACEHOLDER;
    use crate::state_registry;
    use crate::trace::NoTrace;

    /// Two aliases, so index 3 is the buffer slot, and a layout that ends at 8.
    const CONFIG: &str = "service_prefix = \"acme\"\nbase_port = 5000\nports_per_env = 10\n\
        env_aliases = [\"alpha\", \"beta\"]\nenvs_per_workspace = 8\n";

    fn loaded(files: &MemoryFiles) -> (Workspace, BTreeMap<String, i64>) {
        let workspace = config_load::load(files, Path::new("/ws")).expect("a workspace");
        let registry = state_registry::read(files, &workspace.root).expect("a registry");
        (workspace, registry)
    }

    fn files(config: &str, state: &str) -> MemoryFiles {
        MemoryFiles::default()
            .with("/ws/.winter/config.toml", config.as_bytes())
            .with("/ws/.winter/state.toml", state.as_bytes())
    }

    fn identity_in(config: &str, state: &str, scope: &str) -> Result<Identity, EnvError> {
        let (workspace, registry) = loaded(&files(config, state));
        identity(&workspace, &registry, scope)
    }

    fn recorded(index: i64) -> Identity {
        let state = format!("[env_index]\nfeature-x = {index}\n");
        identity_in(CONFIG, &state, "feature-x").expect("an identity")
    }

    fn pairs(variables: &[(&str, &str)]) -> Vec<(String, String)> {
        variables
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect()
    }

    #[test]
    fn the_workspace_scope_is_index_0_with_no_port_base_of_its_own() {
        // A recorded entry of the reserved name does not change the answer.
        for state in ["", "[env_index]\nworkspace = 5\n"] {
            let answer = identity_in(CONFIG, state, WORKSPACE_SCOPE).expect("an identity");

            assert_eq!(
                answer,
                Identity {
                    scope: Scope::Workspace,
                    index: 0,
                    port_base: None,
                    workspace_port_base: 5000,
                    service_prefix: "acme".to_owned(),
                    index_fault: None,
                },
                "{state}"
            );
        }
    }

    #[test]
    fn a_recorded_name_answers_its_index_and_port_base_with_no_fault() {
        let answer = identity_in(CONFIG, "[env_index]\nalpha = 1\n", "alpha").expect("an identity");

        assert_eq!(
            answer,
            Identity {
                scope: Scope::Feature("alpha".to_owned()),
                index: 1,
                port_base: Some(5010),
                workspace_port_base: 5000,
                service_prefix: "acme".to_owned(),
                index_fault: None,
            }
        );
    }

    #[test]
    fn an_alias_recorded_off_its_position_answers_the_recorded_index() {
        // `beta` is the second alias.
        let answer = identity_in(CONFIG, "[env_index]\nbeta = 6\n", "beta").expect("an identity");

        assert_eq!(answer.index, 6);
        assert_eq!(answer.port_base, Some(5060));
        assert_eq!(answer.index_fault, None);
    }

    #[test]
    fn a_recorded_index_outside_the_layout_is_kept_with_its_fault() {
        let cases = [
            (0, Some(IndexFault::Reserved)),
            (2, None),
            (3, Some(IndexFault::Buffer)),
            (4, None),
            (8, None),
            (-1, Some(IndexFault::OutsideLayout)),
            (9, Some(IndexFault::OutsideLayout)),
        ];

        for (index, fault) in cases {
            let answer = recorded(index);

            assert_eq!(answer.index, index);
            assert_eq!(answer.port_base, Some(5000 + index * 10), "{index}");
            assert_eq!(answer.index_fault, fault, "{index}");
        }
    }

    #[test]
    fn a_port_base_that_does_not_fit_is_absent_and_outside_the_layout() {
        // The product overflows, and then the sum alone.
        let cases = [
            (CONFIG.to_owned(), i64::MAX),
            (format!("base_port = {}\n", i64::MAX), 1),
        ];

        for (config, index) in cases {
            let state = format!("[env_index]\nfeature-x = {index}\n");

            let answer = identity_in(&config, &state, "feature-x").expect("an identity");

            assert_eq!(answer.port_base, None, "{index}");
            assert_eq!(
                answer.index_fault,
                Some(IndexFault::OutsideLayout),
                "{index}"
            );
            assert_eq!(answer.scope, Scope::Feature("feature-x".to_owned()));
        }
    }

    #[test]
    fn an_unrecorded_name_is_unknown_whether_a_directory_or_an_alias() {
        let files = files(CONFIG, "[env_index]\nalpha = 1\n").dir("/ws/feature-x");
        let (workspace, registry) = loaded(&files);
        assert!(files.is_dir(Path::new("/ws/feature-x")));

        for name in ["feature-x", "beta"] {
            let error = identity(&workspace, &registry, name).expect_err("a refusal");

            assert!(
                matches!(&error, EnvError::UnknownScope { scope } if scope == name),
                "{error:?}"
            );
        }
    }

    #[test]
    fn a_feature_scope_has_the_five_managed_variables_in_order() {
        let variables = managed_variables(&recorded(4));

        assert_eq!(
            variables,
            pairs(&[
                ("WINTER_ENV", "feature-x"),
                ("WINTER_ENV_INDEX", "4"),
                ("WINTER_PORT_BASE", "5040"),
                ("WINTER_WORKSPACE_PORT_BASE", "5000"),
                ("WINTER_SERVICE_PREFIX", "acme"),
            ])
        );
        let names: Vec<&str> = variables.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(names, MANAGED_NAMES);
    }

    #[test]
    fn the_workspace_scope_has_no_port_base_variable() {
        let workspace = identity_in(CONFIG, "", WORKSPACE_SCOPE).expect("an identity");

        assert_eq!(
            managed_variables(&workspace),
            pairs(&[
                ("WINTER_ENV", "workspace"),
                ("WINTER_ENV_INDEX", "0"),
                ("WINTER_WORKSPACE_PORT_BASE", "5000"),
                ("WINTER_SERVICE_PREFIX", "acme"),
            ])
        );
    }

    #[test]
    fn a_feature_with_no_port_base_still_names_itself() {
        let variables = managed_variables(&recorded(i64::MAX));

        assert_eq!(
            variables,
            pairs(&[
                ("WINTER_ENV", "feature-x"),
                ("WINTER_ENV_INDEX", &i64::MAX.to_string()),
                ("WINTER_WORKSPACE_PORT_BASE", "5000"),
                ("WINTER_SERVICE_PREFIX", "acme"),
            ])
        );
    }

    /// A workspace-band command entry, then a feature-band one.
    const LOOKUPS: &str = "[env.workspace.vars]\nSHARED = { command = \"read-shared\" }\n\n\
        [env.feature.vars]\nTOKEN = { command = \"read-token\" }\n";

    /// A program port that records the program and working directory of each call. Each call exits with `code`,
    /// prints its program's name, and notes an interrupt in `interrupt` when there is one.
    #[derive(Default)]
    struct Recording<'a> {
        calls: Mutex<Vec<(String, PathBuf)>>,
        code: i32,
        interrupt: Option<&'a Interrupts>,
    }

    impl Recording<'_> {
        fn started(&self) -> Vec<String> {
            let calls = self.calls.lock().expect("the record");
            calls.iter().map(|(program, _)| program.clone()).collect()
        }

        fn directories(&self) -> Vec<PathBuf> {
            let calls = self.calls.lock().expect("the record");
            calls.iter().map(|(_, cwd)| cwd.clone()).collect()
        }
    }

    impl RunPrograms for Recording<'_> {
        fn run(&self, call: &Call<'_>) -> io::Result<Finished> {
            let program = call.args[0].to_string_lossy().into_owned();
            self.calls
                .lock()
                .expect("the record")
                .push((program.clone(), call.cwd.to_path_buf()));
            if let Some(interrupts) = self.interrupt {
                interrupts.note();
            }
            Ok(Finished {
                exit: Exit::Code(self.code),
                stdout: program.into_bytes(),
                stderr: Vec::new(),
            })
        }
    }

    /// What `compute` answers for `scope` of the workspace of [`CONFIG`] and `bands`, and what it wrote to its
    /// diagnostics under a log that drops nothing.
    fn computed(
        programs: &Recording<'_>,
        interrupts: &Interrupts,
        bands: &str,
        state: &str,
        scope: &str,
        consumer: Consumer,
    ) -> (Result<Computed, EnvError>, Vec<u8>) {
        let files = files(&format!("{CONFIG}\n{bands}"), state);
        let (workspace, registry) = loaded(&files);
        let ports = ports::Ports {
            files: &files,
            writer: &OsFiles,
            programs,
            tracer: &NoTrace,
        };
        let mut err = Vec::new();
        let mut diagnostics = Diagnostics {
            err: &mut err,
            log: Log {
                threshold: Level::Debug,
                switched: true,
            },
        };
        let answer = compute(
            &ports,
            interrupts,
            &workspace,
            &registry,
            scope,
            consumer,
            &mut diagnostics,
        );
        (answer, err)
    }

    /// The value `answer` holds under `name`.
    fn value<'a>(answer: &'a Computed, name: &str) -> Option<&'a str> {
        let Computed::Complete(env) = answer else {
            panic!("not complete: {answer:?}");
        };
        env.vars
            .iter()
            .find(|(held, _)| held == name)
            .map(|(_, value)| value.as_str())
    }

    #[test]
    fn printing_without_resolve_starts_nothing_and_masks_a_command_entry() {
        let programs = Recording::default();

        let (answer, err) = computed(
            &programs,
            &Interrupts::new(),
            LOOKUPS,
            "[env_index]\nalpha = 1\n",
            "alpha",
            Consumer::Print { resolve: false },
        );

        let answer = answer.expect("the variables");
        assert_eq!(value(&answer, "TOKEN"), Some(PLACEHOLDER));
        assert_eq!(programs.started(), Vec::<String>::new());
        assert_eq!(err, b"");
    }

    #[test]
    fn printing_with_resolve_starts_a_command_entry_once_and_answers_its_value() {
        let programs = Recording::default();

        let (answer, err) = computed(
            &programs,
            &Interrupts::new(),
            "[env.feature.vars]\nTOKEN = { command = \"read-token\" }\n",
            "[env_index]\nalpha = 1\n",
            "alpha",
            Consumer::Print { resolve: true },
        );

        let answer = answer.expect("the variables");
        assert_eq!(value(&answer, "TOKEN"), Some("read-token"));
        assert_eq!(value(&answer, "WINTER_PORT_BASE"), Some("5010"));
        assert_eq!(programs.started(), ["read-token"]);
        assert_eq!(programs.directories(), [Path::new("/ws")]);
        assert_eq!(err, b"");
    }

    #[test]
    fn each_computation_runs_the_lookups_again() {
        let programs = Recording::default();
        let interrupts = Interrupts::new();

        for scope in ["alpha", "beta"] {
            let (answer, err) = computed(
                &programs,
                &interrupts,
                "[env.workspace.vars]\nSHARED = { command = \"read-shared\" }\n",
                "[env_index]\nalpha = 1\nbeta = 2\n",
                scope,
                Consumer::Print { resolve: true },
            );

            answer.expect("the variables");
            assert_eq!(err, b"", "{scope}");
        }

        assert_eq!(programs.started(), ["read-shared", "read-shared"]);
    }

    #[test]
    fn printing_an_unrecorded_name_is_an_unknown_scope() {
        for resolve in [false, true] {
            let programs = Recording::default();

            let (answer, err) = computed(
                &programs,
                &Interrupts::new(),
                LOOKUPS,
                "",
                "feature-x",
                Consumer::Print { resolve },
            );

            assert!(
                matches!(&answer, Err(EnvError::UnknownScope { scope }) if scope == "feature-x"),
                "{answer:?}"
            );
            assert_eq!(programs.started(), Vec::<String>::new());
            assert_eq!(err, b"");
        }
    }

    #[test]
    fn printing_a_name_recorded_at_the_buffer_slot_is_a_recorded_index() {
        for resolve in [false, true] {
            let programs = Recording::default();

            let (answer, err) = computed(
                &programs,
                &Interrupts::new(),
                LOOKUPS,
                "[env_index]\nfeature-x = 3\n",
                "feature-x",
                Consumer::Print { resolve },
            );

            assert!(
                matches!(
                    &answer,
                    Err(EnvError::RecordedIndex {
                        scope,
                        index: 3,
                        fault: IndexFault::Buffer,
                    }) if scope == "feature-x"
                ),
                "{answer:?}"
            );
            assert_eq!(programs.started(), Vec::<String>::new());
            assert_eq!(err, b"");
        }
    }

    #[test]
    fn a_failing_lookup_is_a_resolution_failure_that_names_its_entry() {
        let programs = Recording {
            code: 2,
            ..Recording::default()
        };

        let (answer, err) = computed(
            &programs,
            &Interrupts::new(),
            LOOKUPS,
            "[env_index]\nalpha = 1\n",
            "alpha",
            Consumer::Print { resolve: true },
        );

        assert!(
            matches!(
                &answer,
                Err(EnvError::Resolution(ResolutionError::Lookup(error)))
                    if error.band == "env.workspace.vars" && error.key == "SHARED"
            ),
            "{answer:?}"
        );
        assert_eq!(programs.started(), ["read-shared"]);
        assert_eq!(err, b"");
    }

    #[test]
    fn an_interrupted_lookup_ends_the_computation_before_any_later_entry() {
        let interrupts = Interrupts::new();
        let programs = Recording {
            interrupt: Some(&interrupts),
            ..Recording::default()
        };

        let (answer, err) = computed(
            &programs,
            &interrupts,
            LOOKUPS,
            "[env_index]\nalpha = 1\n",
            "alpha",
            Consumer::Print { resolve: true },
        );

        assert!(matches!(answer, Err(EnvError::Interrupted)), "{answer:?}");
        assert_eq!(programs.started(), ["read-shared"]);
        assert_eq!(err, b"");
    }

    /// What `compute` answers `consumer`, what it wrote to its diagnostics, and the programs it started.
    fn consumed(
        bands: &str,
        state: &str,
        scope: &str,
        consumer: Consumer,
    ) -> (Result<Computed, EnvError>, String, Vec<String>) {
        let programs = Recording::default();
        let (answer, err) = computed(&programs, &Interrupts::new(), bands, state, scope, consumer);
        let err = String::from_utf8(err).expect("UTF-8");
        (answer, err, programs.started())
    }

    /// The managed variables and the cause of a degraded answer.
    fn degraded(answer: Result<Computed, EnvError>) -> (Vec<(String, String)>, EnvError) {
        match answer {
            Ok(Computed::Degraded { managed, cause }) => (managed.vars, cause),
            other => panic!("not degraded: {other:?}"),
        }
    }

    const UNDEFINED: &str = "[env.feature.vars]\nURL = \"${MISSING}\"\n";

    #[test]
    fn launching_starts_a_command_entry_that_observing_only_masks() {
        let bands = "[env.feature.vars]\nTOKEN = { command = \"read-token\" }\n";
        let state = "[env_index]\nalpha = 1\n";

        let (launched, err, started) = consumed(bands, state, "alpha", Consumer::Launch);

        let launched = launched.expect("the variables");
        assert_eq!(value(&launched, "TOKEN"), Some("read-token"));
        assert_eq!(started, ["read-token"]);
        assert_eq!(err, "");

        let (observed, err, started) = consumed(bands, state, "alpha", Consumer::Observe);

        let observed = observed.expect("the variables");
        assert_eq!(value(&observed, "TOKEN"), Some(PLACEHOLDER));
        assert_eq!(started, Vec::<String>::new());
        assert_eq!(err, "");
    }

    #[test]
    fn launching_refuses_every_failure_and_warns_of_none() {
        type Expected = fn(&EnvError) -> bool;
        let recorded = "[env_index]\nfeature-x = 1\n";
        let refusals: [(&str, &str, Expected); 5] = [
            ("[env.feature.vars]\nA = \"${a.b}\"\n", recorded, |error| {
                matches!(error, EnvError::Resolution(ResolutionError::Token { .. }))
            }),
            (
                "[env.feature.vars]\nA = { command = \"read-a\" }\n\
                 B = { command = \"echo ${A}\", shell = true }\n",
                recorded,
                |error| {
                    matches!(
                        error,
                        EnvError::Resolution(ResolutionError::ShellReference { .. })
                    )
                },
            ),
            (UNDEFINED, recorded, |error| {
                matches!(error, EnvError::Resolution(ResolutionError::Unresolved(_)))
            }),
            ("", "[env_index]\nfeature-x = 3\n", |error| {
                matches!(error, EnvError::RecordedIndex { index: 3, .. })
            }),
            ("", "", |error| {
                matches!(error, EnvError::UnknownScope { .. })
            }),
        ];

        for (bands, state, expected) in refusals {
            let (answer, err, _) = consumed(bands, state, "feature-x", Consumer::Launch);

            let error = answer.expect_err("a refusal");
            assert!(expected(&error), "{bands}{state}: {error:?}");
            assert_eq!(err, "", "{bands}{state}");
        }
    }

    #[test]
    fn launching_with_a_failing_lookup_is_a_resolution_failure() {
        let programs = Recording {
            code: 2,
            ..Recording::default()
        };

        let (answer, err) = computed(
            &programs,
            &Interrupts::new(),
            LOOKUPS,
            "[env_index]\nalpha = 1\n",
            "alpha",
            Consumer::Launch,
        );

        assert!(
            matches!(
                answer,
                Err(EnvError::Resolution(ResolutionError::Lookup(_)))
            ),
            "{answer:?}"
        );
        assert_eq!(err, b"");
    }

    #[test]
    fn an_interrupted_launch_is_not_a_resolution_failure() {
        let interrupts = Interrupts::new();
        let programs = Recording {
            interrupt: Some(&interrupts),
            ..Recording::default()
        };

        let (answer, err) = computed(
            &programs,
            &interrupts,
            LOOKUPS,
            "[env_index]\nalpha = 1\n",
            "alpha",
            Consumer::Launch,
        );

        assert!(matches!(answer, Err(EnvError::Interrupted)), "{answer:?}");
        assert_eq!(programs.started(), ["read-shared"]);
        assert_eq!(err, b"");
    }

    #[test]
    fn observing_a_recorded_index_fault_warns_once_and_uses_the_index() {
        let (answer, err, _) = consumed(
            "",
            "[env_index]\nfeature-x = 0\n",
            "feature-x",
            Consumer::Observe,
        );

        let answer = answer.expect("the variables");
        assert_eq!(value(&answer, "WINTER_ENV_INDEX"), Some("0"));
        assert_eq!(
            err,
            "warning: scope 'feature-x' has the recorded index 0: it is reserved for the workspace scope; \
             observing with the recorded index\n"
        );
    }

    #[test]
    fn observing_a_port_base_that_does_not_fit_names_the_feature_without_one() {
        let state = format!("[env_index]\nfeature-x = {}\n", i64::MAX);

        let (answer, err, _) = consumed("", &state, "feature-x", Consumer::Observe);

        let answer = answer.expect("the variables");
        assert_eq!(value(&answer, "WINTER_ENV"), Some("feature-x"));
        assert_eq!(value(&answer, "WINTER_PORT_BASE"), None);
        assert_eq!(err.matches("warning: ").count(), 1, "{err}");
        assert!(err.contains("it is outside the index layout"), "{err}");
    }

    #[test]
    fn observing_an_undefined_reference_degrades_to_the_managed_variables() {
        let (answer, err, _) = consumed(
            UNDEFINED,
            "[env_index]\nfeature-x = 4\n",
            "feature-x",
            Consumer::Observe,
        );

        let (managed, cause) = degraded(answer);
        assert_eq!(managed, managed_variables(&recorded(4)));
        assert!(
            matches!(cause, EnvError::Resolution(ResolutionError::Unresolved(_))),
            "{cause:?}"
        );
        assert_eq!(err.matches("warning: ").count(), 1, "{err}");
        for named in ["scope 'feature-x'", "env.feature.vars key 'URL'"] {
            assert!(err.contains(named), "{named}: {err}");
        }
    }

    #[test]
    fn observing_an_unrecorded_name_is_an_unknown_scope() {
        let (answer, err, _) = consumed(LOOKUPS, "", "feature-x", Consumer::Observe);

        assert!(
            matches!(answer, Err(EnvError::UnknownScope { .. })),
            "{answer:?}"
        );
        assert_eq!(err, "");
    }

    #[test]
    fn no_warning_holds_a_value_of_the_bands() {
        let failures = [
            "BAD = \"secret-token ${a.b}\"",
            "BAD = \"secret-undefined ${MISSING}\"",
            "BAD = \"${SECRET+1}\"",
            "BAD = \"secret-cycle ${BAD}\"",
        ];

        for failure in failures {
            let bands = format!(
                "[env.workspace.vars]\nSECRET = \"secret-literal\"\n\n\
                 [env.feature.vars]\nHIDDEN = {{ command = \"secret-command\" }}\n{failure}\n"
            );

            // Index 3 is the buffer slot, so the index is warned as well.
            let (answer, err, _) = consumed(
                &bands,
                "[env_index]\nfeature-x = 3\n",
                "feature-x",
                Consumer::Observe,
            );

            degraded(answer);
            assert_eq!(err.matches("warning: ").count(), 2, "{failure}: {err}");
            assert!(!err.contains("secret-"), "{failure}: {err}");
        }
    }

    #[test]
    fn a_launch_environment_removes_every_managed_name_and_lays_the_scope_over() {
        let (answer, _, _) = consumed(
            "[env.feature.vars]\nTOKEN = { command = \"read-token\" }\n",
            "",
            WORKSPACE_SCOPE,
            Consumer::Observe,
        );
        let answer = answer.expect("the variables");

        let launch = launch_environment(&answer);

        assert_eq!(
            launch.remove,
            [
                "WINTER_ENV",
                "WINTER_ENV_INDEX",
                "WINTER_PORT_BASE",
                "WINTER_WORKSPACE_PORT_BASE",
                "WINTER_SERVICE_PREFIX",
            ]
        );
        assert_eq!(
            launch.env,
            pairs(&[
                ("WINTER_ENV", "workspace"),
                ("WINTER_ENV_INDEX", "0"),
                ("WINTER_WORKSPACE_PORT_BASE", "5000"),
                ("WINTER_SERVICE_PREFIX", "acme"),
            ])
        );
    }

    #[test]
    fn a_masked_command_entry_is_laid_over_as_the_placeholder() {
        let (answer, _, _) = consumed(
            "[env.feature.vars]\nTOKEN = { command = \"read-token\" }\n",
            "[env_index]\nalpha = 1\n",
            "alpha",
            Consumer::Observe,
        );

        let launch = launch_environment(&answer.expect("the variables"));

        assert!(
            launch
                .env
                .contains(&("TOKEN".to_owned(), PLACEHOLDER.to_owned())),
            "{:?}",
            launch.env
        );
    }

    #[test]
    fn a_degraded_answer_launches_with_the_managed_variables_alone() {
        let (answer, _, _) = consumed(
            "[env.feature.vars]\nKEPT = \"kept\"\nURL = \"${MISSING}\"\n",
            "[env_index]\nfeature-x = 4\n",
            "feature-x",
            Consumer::Observe,
        );

        let launch = launch_environment(&answer.expect("a degraded answer"));

        assert_eq!(launch.remove, MANAGED_NAMES);
        assert_eq!(launch.env, managed_variables(&recorded(4)));
    }

    #[test]
    fn quotes_match_shlex_exactly() {
        for (value, expected) in [
            ("", "''"),
            ("a/b:c", "a/b:c"),
            ("AZaz09_@%+=:,./-", "AZaz09_@%+=:,./-"),
            ("it's", "'it'\"'\"'s'"),
            ("one\ntwo", "'one\ntwo'"),
            ("$HOME with space", "'$HOME with space'"),
            ("é", "'é'"),
            ("\\`\";\t", "'\\`\";\t'"),
        ] {
            assert_eq!(quote(value), expected, "{value:?}");
        }
    }
}
