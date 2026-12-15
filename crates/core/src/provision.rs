//! Provisioning: the handlers the workspace configuration declares, and what one `provision` or `provision clean`
//! invocation asks of them.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::Path;

use toml::{Table, Value};

use crate::config_load;
use crate::config_model::{ProjectRepository, RawTable, Workspace, config_value, value_type};
use crate::diagnostics::{self, Diagnostics};
use crate::env_name::{self, Reserved};
use crate::environments::present;
use crate::output;
use crate::pattern_match::{bare_name, fnmatchcase, is_glob};
use crate::pins::repin::RunEnd;
use crate::ports::Ports;
use crate::process::{Interrupts, ProcessEnv};
use crate::provision::events::{ProvisionEvent, ProvisionSink, TextStream};
use crate::provision::execute::{Executed, Scopes, Status};
use crate::provision::plan::Shared;
use crate::services::builtin;
use crate::services::dispatch::DispatchPorts;
use crate::services::host::ProviderHost;
use crate::state_registry;
use crate::termination::{
    CommandError, CommandFault, CommandField, ConfigError, EnvNameError, InternalError,
    ProvisionCommandError, ProvisionEntryError, SelectionError, Termination,
};

pub(crate) mod events;
pub(crate) mod execute;
pub(crate) mod plan;
pub(crate) mod preview;
pub(crate) mod services;
pub(crate) mod teardown;

/// One stage of provisioning.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    Dependency,
    Resource,
    Data,
}

impl fmt::Display for Stage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Dependency => "dependency",
            Self::Resource => "resource",
            Self::Data => "data",
        })
    }
}

/// Every stage, in the order a run takes them.
pub const CHAIN: [Stage; 3] = [Stage::Dependency, Stage::Resource, Stage::Data];

/// What a handler runs once for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HandlerScope {
    Workspace,
    Environment,
    Worktree,
}

impl fmt::Display for HandlerScope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Workspace => "workspace",
            Self::Environment => "feature-environment",
            Self::Worktree => "feature-worktree",
        })
    }
}

/// Every scope a handler may declare.
pub(crate) const SCOPES: [HandlerScope; 3] = [
    HandlerScope::Workspace,
    HandlerScope::Environment,
    HandlerScope::Worktree,
];

/// What a run does with each handler it selects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Apply,
    Destroy,
    Reset,
    Clean,
}

impl fmt::Display for Action {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Apply => "apply",
            Self::Destroy => "destroy",
            Self::Reset => "reset",
            Self::Clean => "clean",
        })
    }
}

/// One `[[provision.<stage>]]` entry. No command of it is an empty list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Handler {
    pub stage: Stage,
    /// The position within its stage's list, from 0, in declaration order.
    pub index: usize,
    pub scope: HandlerScope,
    pub name: Option<String>,
    pub apply: Vec<String>,
    pub destroy: Option<Vec<String>>,
    pub reset: Option<Vec<String>>,
    pub clean: Option<Vec<String>>,
    /// The tokens as declared, not yet validated.
    pub required_services: Vec<String>,
    pub project: Option<String>,
}

impl Handler {
    /// What a run calls the handler: `project/<stage>[<scope>]`. Two unnamed handlers of one stage and scope
    /// share it.
    pub fn label(&self) -> String {
        format!("project/{}[{}]", self.stage, self.scope)
    }
}

/// The keys a `[provision]` entry may hold.
pub(crate) const ENTRY_KEYS: [&str; 8] = [
    "name",
    "scope",
    "apply",
    "destroy",
    "reset",
    "clean",
    "required_services",
    "project",
];

/// The handlers that `provision`, the `[provision]` table as written, declares: those of each stage of
/// [`CHAIN`] in turn, each stage in declaration order. `projects` are the declared project repositories, and a
/// `project` of an entry is the `name` one of them declares.
///
/// The table is read once, and the first fault found is the one answered. The keys are read in the order they
/// first appear in the document, and all the entries of a key before the next key, so where the lists of two
/// stages interleave, the fault answered need not be the first in the file. For each key: a key that names no
/// stage, then a value that is not an array. For each entry of it: an element that is not a
/// table; unknown keys; `scope` absent, then invalid; `apply`, then each of `destroy`, `reset`, and `clean`
/// that is present; `required_services` under `dependency`, then not an array of strings; `project` with
/// another scope than `feature-environment`, then not a non-empty string, then naming no project; `name` not
/// a non-empty string, then already used by an entry of the same scope.
pub fn parse_handlers(
    provision: &RawTable,
    projects: &[ProjectRepository],
) -> Result<Vec<Handler>, ProvisionEntryError> {
    let declared: BTreeSet<&str> = projects
        .iter()
        .filter(|project| project.explicit_name)
        .map(|project| project.common.name.as_str())
        .collect();
    let mut handlers: Vec<Handler> = Vec::new();
    for (key, value) in &provision.0 {
        let Some(stage) = CHAIN.into_iter().find(|stage| stage.to_string() == *key) else {
            return Err(ProvisionEntryError::UnknownSubtarget { key: key.clone() });
        };
        let Value::Array(elements) = value else {
            return Err(ProvisionEntryError::NotTableList {
                key: key.clone(),
                found: value_type(value),
            });
        };
        for (index, element) in elements.iter().enumerate() {
            let Value::Table(entry) = element else {
                return Err(ProvisionEntryError::NotTable {
                    key: key.clone(),
                    index,
                    found: value_type(element),
                });
            };
            let handler = handler(stage, index, entry, &declared)?;
            if let Some(name) = &handler.name
                && handlers.iter().any(|earlier| {
                    earlier.scope == handler.scope && earlier.name.as_ref() == Some(name)
                })
            {
                return Err(ProvisionEntryError::NameDuplicate {
                    key: key.clone(),
                    index,
                    name: name.clone(),
                    scope: handler.scope.to_string(),
                });
            }
            handlers.push(handler);
        }
    }
    // The sort is stable, so a stage keeps its declaration order.
    handlers.sort_by_key(|handler| CHAIN.iter().position(|stage| *stage == handler.stage));
    Ok(handlers)
}

/// The handler that `entry`, at `index` of the list of `stage`, declares. `declared` are the names a `project`
/// may take. Whether its name is already used is for the caller.
fn handler(
    stage: Stage,
    index: usize,
    entry: &Table,
    declared: &BTreeSet<&str>,
) -> Result<Handler, ProvisionEntryError> {
    let key = stage.to_string();

    let mut unknown: Vec<String> = entry
        .keys()
        .filter(|field| !ENTRY_KEYS.contains(&field.as_str()))
        .cloned()
        .collect();
    if !unknown.is_empty() {
        unknown.sort();
        return Err(ProvisionEntryError::UnknownKeys {
            key,
            index,
            keys: unknown,
        });
    }

    let Some(scope) = entry.get("scope") else {
        return Err(ProvisionEntryError::MissingScope { key, index });
    };
    let Some(scope) = SCOPES
        .into_iter()
        .find(|candidate| scope.as_str() == Some(candidate.to_string().as_str()))
    else {
        return Err(ProvisionEntryError::InvalidScope {
            key,
            index,
            value: config_value(scope),
        });
    };

    let optional = |field: CommandField| {
        entry
            .get(&field.to_string())
            .map(commands)
            .transpose()
            .map_err(|fault| ProvisionEntryError::Command {
                key: key.clone(),
                index,
                field,
                fault,
            })
    };
    let Some(apply) = optional(CommandField::Apply)? else {
        return Err(ProvisionEntryError::Command {
            key,
            index,
            field: CommandField::Apply,
            fault: CommandFault::Missing,
        });
    };
    let destroy = optional(CommandField::Destroy)?;
    let reset = optional(CommandField::Reset)?;
    let clean = optional(CommandField::Clean)?;

    let required_services = match entry.get("required_services") {
        None => Vec::new(),
        Some(_) if stage == Stage::Dependency => {
            return Err(ProvisionEntryError::RequiredServicesNotAllowed { key, index });
        }
        Some(value) => value
            .as_array()
            .and_then(|items| {
                items
                    .iter()
                    .map(|item| item.as_str().map(str::to_owned))
                    .collect::<Option<Vec<String>>>()
            })
            .ok_or_else(|| ProvisionEntryError::RequiredServicesType {
                key: key.clone(),
                index,
            })?,
    };

    let project = match entry.get("project") {
        None => None,
        Some(_) if scope != HandlerScope::Environment => {
            return Err(ProvisionEntryError::ProjectNotAllowed {
                key,
                index,
                scope: scope.to_string(),
            });
        }
        Some(value) => {
            let Some(project) = value.as_str().filter(|project| !project.is_empty()) else {
                return Err(ProvisionEntryError::ProjectType { key, index });
            };
            if !declared.contains(project) {
                return Err(ProvisionEntryError::ProjectUnknown {
                    key,
                    index,
                    project: project.to_owned(),
                    declared: declared.iter().map(|&name| name.to_owned()).collect(),
                });
            }
            Some(project.to_owned())
        }
    };

    let name = match entry.get("name") {
        None => None,
        Some(value) => match value.as_str().filter(|name| !name.is_empty()) {
            Some(name) => Some(name.to_owned()),
            None => return Err(ProvisionEntryError::NameType { key, index }),
        },
    };

    Ok(Handler {
        stage,
        index,
        scope,
        name,
        apply,
        destroy,
        reset,
        clean,
        required_services,
        project,
    })
}

/// The commands `value` holds: a non-empty string is one command, and a non-empty array of non-empty strings
/// is its items. No list it answers is empty.
pub(crate) fn commands(value: &Value) -> Result<Vec<String>, CommandFault> {
    match value {
        Value::String(command) if command.is_empty() => Err(CommandFault::EmptyString),
        Value::String(command) => Ok(vec![command.clone()]),
        Value::Array(items) if items.is_empty() => Err(CommandFault::EmptyList),
        Value::Array(items) => items
            .iter()
            .enumerate()
            .map(|(item, value)| match value {
                Value::String(command) if command.is_empty() => {
                    Err(CommandFault::EmptyItem { item })
                }
                Value::String(command) => Ok(command.clone()),
                _ => Err(CommandFault::ItemNotString {
                    item,
                    found: value_type(value),
                }),
            })
            .collect(),
        _ => Err(CommandFault::WrongType {
            found: value_type(value),
        }),
    }
}

/// What one invocation of `provision` or `provision clean` asks for. Preview and execution select from the same value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    /// The environment patterns, as given.
    pub patterns: Vec<String>,
    /// The one stage to run in place of [`CHAIN`].
    pub stage: Option<Stage>,
    pub action: Action,
    pub seed: bool,
    /// The selector of one named handler, as given and not yet parsed.
    pub name: Option<String>,
    pub service_check: CheckMode,
    pub dry_run: bool,
}

/// Whether the services a stage requires are checked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckMode {
    Run,
    /// Not run, and named as bypassed in the result.
    Bypass,
    /// No stage requires a service.
    Off,
}

/// What a text preview ends with, on stdout.
const PREVIEW_DISCLAIMER: &str = "Commands run through sh -c with the caller's permissions; \
    a working directory is where a command starts, not a limit on what it can reach.";

/// What one invocation came to.
#[derive(Debug)]
pub(crate) enum Provisioned {
    /// The patterns, all of them globs, select no environment; `line` says so.
    NoMatch { line: String },
    /// `Completed` once every phase has closed, with `success` when each ended [`Status::Ok`] and no selected
    /// environment is missing; `Stopped` with the ending of a sink that could not write.
    Ran(RunEnd),
    /// An interrupt was noted while the run deferred it. The invocation ends as an interrupted one, whatever the
    /// run came to.
    Interrupted,
}

/// Why a run ended before any phase started: nothing ran, and no event was sent.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ProvisionError {
    #[error("{0}")]
    Config(#[source] Box<ConfigError>),
    #[error("{0}")]
    Command(#[source] ProvisionCommandError),
    #[error("{0}")]
    EnvName(#[source] EnvNameError),
    #[error("{0}")]
    Selection(#[source] SelectionError),
    #[error("{0}")]
    Internal(#[source] Box<InternalError>),
}

impl From<ProvisionError> for Termination {
    fn from(error: ProvisionError) -> Self {
        match error {
            ProvisionError::Config(error) => Self::Config(error),
            ProvisionError::Command(error) => {
                Self::Command(Box::new(CommandError::Provision(error)))
            }
            ProvisionError::EnvName(error) => Self::Command(Box::new(CommandError::EnvName(error))),
            ProvisionError::Selection(error) => {
                Self::Command(Box::new(CommandError::Selection(error)))
            }
            ProvisionError::Internal(error) => Self::Internal(error),
        }
    }
}

/// Writes one event of a run of `action` as `provision` and `provision clean` show it: under `json` its line through
/// `results`, and otherwise its row, through `results` or, for a row of stderr, as a notice.
pub(crate) fn write_event(
    results: &mut output::Results<'_>,
    diagnostics: &mut Diagnostics<'_>,
    json: bool,
    action: Action,
    event: &ProvisionEvent,
) -> Result<(), Termination> {
    if json {
        return results.event(&events::json(event));
    }
    match events::text(event, action) {
        Some((TextStream::Stdout, line)) => results.line(&line),
        Some((TextStream::Stderr, line)) => {
            diagnostics::notice(diagnostics.err, &line);
            Ok(())
        }
        None => Ok(()),
    }
}

/// The line a completed run of `request` ends with on stdout, after its events: that of a text preview.
pub(crate) fn closing_line(request: &Request, json: bool) -> Option<&'static str> {
    (request.dry_run && !json).then_some(PREVIEW_DISCLAIMER)
}

/// How a completed run ends, given `success`, once the write of its closing line came to `written`: a failed
/// write is the ending, and otherwise a run that did not succeed is reported.
pub(crate) fn completed(success: bool, written: Termination) -> Termination {
    match written {
        Termination::Success if !success => Termination::Reported,
        written => written,
    }
}

fn config_error(error: ConfigError) -> ProvisionError {
    ProvisionError::Config(Box::new(error))
}

/// Runs, or under [`Request::dry_run`] previews, what `request` asks of the workspace found from `start`, and
/// sends each event to `sink`.
///
/// Each pattern is checked for its shape before anything is read. The configuration is then loaded, the env
/// index registry read, and the environments selected. A selection with no existing environment is refused
/// before the `[provision]` table is parsed; otherwise each selected environment that is no directory is
/// reported after the last phase. Every refusal comes before the first event and the first command.
///
/// `interrupts` is deferred from the first phase until the last closing event of a run, not of a preview, and is
/// released before this returns.
#[allow(
    clippy::too_many_arguments,
    reason = "the one call of a command: its ports, inputs, and the sink it owns"
)]
pub(crate) fn run(
    ports: &Ports<'_>,
    host: &dyn ProviderHost,
    interrupts: &Interrupts,
    env: &ProcessEnv,
    diagnostics: &mut Diagnostics<'_>,
    start: &Path,
    request: &Request,
    sink: &mut ProvisionSink<'_>,
) -> Result<Provisioned, ProvisionError> {
    for pattern in &request.patterns {
        bare_name(pattern).map_err(ProvisionError::Selection)?;
    }
    let workspace = config_load::load(ports.files, start).map_err(config_error)?;
    let registry =
        state_registry::read_in_order(ports.files, &workspace.root).map_err(config_error)?;
    let names = select(ports, &workspace, &registry, &request.patterns)?;
    if names.is_empty() {
        let line = format!("No environments matched: {}", request.patterns.join(" "));
        return Ok(Provisioned::NoMatch { line });
    }

    let (envs, missing): (Vec<String>, Vec<String>) = names
        .into_iter()
        .partition(|name| ports.files.is_dir(&workspace.root.join(name)));
    if envs.is_empty()
        && let Some(first) = missing.first()
    {
        return Err(ProvisionError::Command(ProvisionCommandError::EnvMissing {
            env: first.clone(),
            path: workspace.root.join(first),
        }));
    }

    let handlers = parse_handlers(
        &workspace.config.provision,
        &workspace.config.project_repositories,
    )
    .map_err(|error| config_error(ConfigError::ProvisionEntry(error)))?;
    let selector = request
        .name
        .as_deref()
        .map(plan::selector)
        .transpose()
        .map_err(ProvisionError::Command)?;
    let plan = plan::build(
        &handlers,
        request,
        Shared::Run,
        selector.as_ref(),
        &envs,
        &missing,
    )
    .map_err(ProvisionError::Command)?;

    let providers = builtin();
    let dispatch = DispatchPorts {
        providers: &providers,
        workspace: &workspace,
        snapshot: env,
        files: ports.files,
        host,
        programs: ports.programs,
        interrupts,
    };
    let registry: BTreeMap<String, i64> = registry.into_iter().collect();
    if request.dry_run {
        let previewed = preview::run(
            ports,
            diagnostics,
            &workspace,
            &registry,
            &plan,
            &dispatch,
            sink,
        );
        return Ok(Provisioned::Ran(ended(previewed, &plan)));
    }

    interrupts.defer();
    let executed = execute::run(
        ports,
        diagnostics,
        &workspace,
        &plan,
        &dispatch,
        &mut Scopes::new(registry),
        sink,
    );
    interrupts.release();
    let ran = ended(executed, &plan);
    Ok(if interrupts.pending() {
        Provisioned::Interrupted
    } else {
        Provisioned::Ran(ran)
    })
}

/// How a run of `plan` that ended as `executed` is answered. An interrupted run is never a success.
fn ended(executed: Executed, plan: &plan::Plan) -> RunEnd {
    match executed {
        Executed::Completed(outcomes) => RunEnd::Completed {
            success: plan.missing.is_empty()
                && outcomes.iter().all(|outcome| outcome.status == Status::Ok),
        },
        Executed::Interrupted(_) => RunEnd::Completed { success: false },
        Executed::Stopped(ending) => RunEnd::Stopped(ending),
    }
}

/// The environments `patterns` select, given the env index `registry`: the literal names, without repeats and
/// sorted by code point, whether or not each names an environment; then the environments present that a glob
/// matches and no literal names, sorted. Each name selected passes [`env_name::check`], the literals first, in
/// the order given.
///
/// A literal that names no environment is kept, for [`run`] to report; so this is not
/// [`env_selection::reach`](crate::reach), which refuses one.
fn select(
    ports: &Ports<'_>,
    workspace: &Workspace,
    registry: &[(String, i64)],
    patterns: &[String],
) -> Result<Vec<String>, ProvisionError> {
    let (globs, literals): (Vec<&str>, Vec<&str>) = patterns
        .iter()
        .map(String::as_str)
        .partition(|pattern| is_glob(pattern));
    let reserved = Reserved::of(&workspace.config);
    for literal in &literals {
        env_name::check(literal, &reserved).map_err(ProvisionError::EnvName)?;
    }
    let literals: BTreeSet<&str> = literals.into_iter().collect();
    let mut names: Vec<String> = literals.iter().map(|&name| name.to_owned()).collect();
    if globs.is_empty() {
        return Ok(names);
    }
    let mut globbed = present(ports.files, &workspace.root, &workspace.config, registry)
        .map_err(|error| ProvisionError::Internal(Box::new(error)))?;
    globbed.retain(|name| {
        !literals.contains(name.as_str()) && globs.iter().any(|glob| fnmatchcase(name, glob))
    });
    globbed.sort();
    for name in &globbed {
        env_name::check(name, &reserved).map_err(ProvisionError::EnvName)?;
    }
    names.append(&mut globbed);
    Ok(names)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config_model::{build_unsourced, table};
    use crate::termination::{ConfigValue, ValueType};

    /// Two projects with an explicit name, declared out of the order of their names, and one declared by its
    /// URL alone.
    const PROJECTS: &str = "[[project_repository]]\nname = \"web\"\n\
        [[project_repository]]\nname = \"api\"\nurl = \"https://fixture.invalid/api.git\"\n\
        [[project_repository]]\nurl = \"https://fixture.invalid/tools.git\"\n";

    /// The parse of the `[provision]` table of the configuration that holds [`PROJECTS`] and `text`.
    fn parsed(text: &str) -> Result<Vec<Handler>, ProvisionEntryError> {
        let config = build_unsourced(&table(&format!("{text}\n{PROJECTS}")))
            .expect("a configuration that loads");
        parse_handlers(&config.provision, &config.project_repositories)
    }

    fn fault_of(text: &str) -> ProvisionEntryError {
        parsed(text).expect_err("a fault")
    }

    /// The fault of a `[[provision.data]]` entry that holds the lines `lines`.
    fn data_fault(lines: &str) -> ProvisionEntryError {
        fault_of(&format!("[[provision.data]]\n{lines}"))
    }

    fn command_fault(field: CommandField, fault: CommandFault) -> ProvisionEntryError {
        ProvisionEntryError::Command {
            key: "data".to_owned(),
            index: 0,
            field,
            fault,
        }
    }

    fn owned(items: &[&str]) -> Vec<String> {
        items.iter().map(|&item| item.to_owned()).collect()
    }

    #[test]
    fn an_unknown_sub_target_is_refused() {
        assert_eq!(
            fault_of("[[provision.database]]\nscope = \"workspace\"\n"),
            ProvisionEntryError::UnknownSubtarget {
                key: "database".to_owned()
            }
        );
    }

    #[test]
    fn a_sub_target_that_is_not_an_array_is_refused() {
        assert_eq!(
            fault_of("[provision.data]\nscope = \"workspace\"\n"),
            ProvisionEntryError::NotTableList {
                key: "data".to_owned(),
                found: ValueType::Table,
            }
        );
    }

    #[test]
    fn an_entry_that_is_not_a_table_is_refused() {
        assert_eq!(
            fault_of("[provision]\ndata = [{ scope = \"workspace\", apply = \"a\" }, \"make\"]\n"),
            ProvisionEntryError::NotTable {
                key: "data".to_owned(),
                index: 1,
                found: ValueType::String,
            }
        );
    }

    #[test]
    fn unknown_keys_are_refused_sorted() {
        assert_eq!(
            data_fault("scope = \"workspace\"\napply = \"a\"\nzeta = 1\nrun = \"b\"\n"),
            ProvisionEntryError::UnknownKeys {
                key: "data".to_owned(),
                index: 0,
                keys: owned(&["run", "zeta"]),
            }
        );
    }

    #[test]
    fn unknown_keys_are_reported_before_a_missing_apply() {
        assert_eq!(
            data_fault("scope = \"workspace\"\nrun = \"b\"\n"),
            ProvisionEntryError::UnknownKeys {
                key: "data".to_owned(),
                index: 0,
                keys: owned(&["run"]),
            }
        );
    }

    #[test]
    fn a_missing_scope_is_refused() {
        assert_eq!(
            data_fault("apply = \"a\"\n"),
            ProvisionEntryError::MissingScope {
                key: "data".to_owned(),
                index: 0,
            }
        );
    }

    #[test]
    fn a_scope_outside_the_set_is_refused() {
        for (written, text, found) in [
            ("\"env\"", "\"env\"", ValueType::String),
            ("1", "1", ValueType::Integer),
        ] {
            assert_eq!(
                data_fault(&format!("scope = {written}\napply = \"a\"\n")),
                ProvisionEntryError::InvalidScope {
                    key: "data".to_owned(),
                    index: 0,
                    value: ConfigValue {
                        text: text.to_owned(),
                        found,
                    },
                }
            );
        }
    }

    #[test]
    fn a_missing_apply_is_refused() {
        assert_eq!(
            data_fault("scope = \"workspace\"\n"),
            command_fault(CommandField::Apply, CommandFault::Missing)
        );
    }

    #[test]
    fn each_fault_of_each_command_field_is_refused() {
        let faults = [
            ("\"\"", CommandFault::EmptyString),
            ("[]", CommandFault::EmptyList),
            (
                "[\"a\", 2]",
                CommandFault::ItemNotString {
                    item: 1,
                    found: ValueType::Integer,
                },
            ),
            ("[\"a\", \"\"]", CommandFault::EmptyItem { item: 1 }),
            (
                "true",
                CommandFault::WrongType {
                    found: ValueType::Boolean,
                },
            ),
        ];
        for field in [
            CommandField::Apply,
            CommandField::Destroy,
            CommandField::Reset,
            CommandField::Clean,
        ] {
            let apply = if field == CommandField::Apply {
                ""
            } else {
                "apply = \"a\"\n"
            };
            for (written, fault) in &faults {
                assert_eq!(
                    data_fault(&format!(
                        "scope = \"workspace\"\n{apply}{field} = {written}\n"
                    )),
                    command_fault(field, fault.clone()),
                    "{field} = {written}"
                );
            }
        }
    }

    #[test]
    fn required_services_under_dependency_are_refused() {
        assert_eq!(
            fault_of(
                "[[provision.dependency]]\nscope = \"workspace\"\napply = \"a\"\n\
                 required_services = []\n"
            ),
            ProvisionEntryError::RequiredServicesNotAllowed {
                key: "dependency".to_owned(),
                index: 0,
            }
        );
    }

    #[test]
    fn required_services_that_are_no_array_of_strings_are_refused() {
        for written in ["\"workspace/db\"", "[\"workspace/db\", 1]"] {
            assert_eq!(
                data_fault(&format!(
                    "scope = \"workspace\"\napply = \"a\"\nrequired_services = {written}\n"
                )),
                ProvisionEntryError::RequiredServicesType {
                    key: "data".to_owned(),
                    index: 0,
                }
            );
        }
    }

    #[test]
    fn a_project_with_another_scope_is_refused() {
        for scope in ["workspace", "feature-worktree"] {
            assert_eq!(
                data_fault(&format!(
                    "scope = \"{scope}\"\napply = \"a\"\nproject = \"api\"\n"
                )),
                ProvisionEntryError::ProjectNotAllowed {
                    key: "data".to_owned(),
                    index: 0,
                    scope: scope.to_owned(),
                }
            );
        }
    }

    #[test]
    fn a_project_that_is_no_non_empty_string_is_refused() {
        for written in ["1", "\"\""] {
            assert_eq!(
                data_fault(&format!(
                    "scope = \"feature-environment\"\napply = \"a\"\nproject = {written}\n"
                )),
                ProvisionEntryError::ProjectType {
                    key: "data".to_owned(),
                    index: 0,
                }
            );
        }
    }

    #[test]
    fn a_project_that_no_repository_names_is_refused_with_the_explicit_names() {
        // `tools` is the name the URL of the third repository gives, and no `name` declares it.
        for project in ["db", "tools"] {
            assert_eq!(
                data_fault(&format!(
                    "scope = \"feature-environment\"\napply = \"a\"\nproject = \"{project}\"\n"
                )),
                ProvisionEntryError::ProjectUnknown {
                    key: "data".to_owned(),
                    index: 0,
                    project: project.to_owned(),
                    declared: owned(&["api", "web"]),
                }
            );
        }
    }

    #[test]
    fn a_name_that_is_no_non_empty_string_is_refused() {
        for written in ["1", "\"\""] {
            assert_eq!(
                data_fault(&format!(
                    "scope = \"workspace\"\napply = \"a\"\nname = {written}\n"
                )),
                ProvisionEntryError::NameType {
                    key: "data".to_owned(),
                    index: 0,
                }
            );
        }
    }

    #[test]
    fn a_name_used_twice_in_one_scope_is_refused_across_the_sub_targets() {
        let entry = "scope = \"workspace\"\napply = \"a\"\nname = \"db\"\n";

        assert_eq!(
            fault_of(&format!(
                "[[provision.resource]]\n{entry}[[provision.data]]\n{entry}"
            )),
            ProvisionEntryError::NameDuplicate {
                key: "data".to_owned(),
                index: 0,
                name: "db".to_owned(),
                scope: "workspace".to_owned(),
            }
        );
    }

    #[test]
    fn one_name_serves_a_handler_of_each_scope() {
        let handlers = parsed(
            "[[provision.data]]\nscope = \"workspace\"\napply = \"a\"\nname = \"db\"\n\
             [[provision.data]]\nscope = \"feature-environment\"\napply = \"a\"\nname = \"db\"\n",
        )
        .expect("two handlers");

        assert_eq!(
            handlers
                .iter()
                .map(|handler| (handler.scope, handler.name.as_deref()))
                .collect::<Vec<_>>(),
            [
                (HandlerScope::Workspace, Some("db")),
                (HandlerScope::Environment, Some("db")),
            ]
        );
    }

    #[test]
    fn an_unknown_sub_target_is_reported_before_its_value() {
        assert_eq!(
            fault_of("[provision]\nother = 1\n"),
            ProvisionEntryError::UnknownSubtarget {
                key: "other".to_owned()
            }
        );
    }

    #[test]
    fn of_two_faults_of_an_entry_the_one_checked_first_is_answered() {
        let key = || "data".to_owned();
        let unknown_keys = ProvisionEntryError::UnknownKeys {
            key: key(),
            index: 0,
            keys: owned(&["run"]),
        };
        let missing_scope = ProvisionEntryError::MissingScope {
            key: key(),
            index: 0,
        };
        let invalid_scope = ProvisionEntryError::InvalidScope {
            key: key(),
            index: 0,
            value: ConfigValue {
                text: "1".to_owned(),
                found: ValueType::Integer,
            },
        };
        let empty = |field| command_fault(field, CommandFault::EmptyString);
        let services_type = ProvisionEntryError::RequiredServicesType {
            key: key(),
            index: 0,
        };
        let project_not_allowed = ProvisionEntryError::ProjectNotAllowed {
            key: key(),
            index: 0,
            scope: "workspace".to_owned(),
        };
        let project_unknown = ProvisionEntryError::ProjectUnknown {
            key: key(),
            index: 0,
            project: "db".to_owned(),
            declared: owned(&["api", "web"]),
        };
        let workspace = "scope = \"workspace\"\napply = \"a\"\n";
        let environment = "scope = \"feature-environment\"\napply = \"a\"\n";

        for (lines, fault) in [
            ("run = 1\n".to_owned(), unknown_keys),
            ("apply = \"\"\n".to_owned(), missing_scope),
            ("scope = 1\n".to_owned(), invalid_scope),
            (
                "scope = \"workspace\"\ndestroy = \"\"\n".to_owned(),
                command_fault(CommandField::Apply, CommandFault::Missing),
            ),
            (
                format!("{workspace}destroy = \"\"\nreset = \"\"\n"),
                empty(CommandField::Destroy),
            ),
            (
                format!("{workspace}reset = \"\"\nclean = \"\"\n"),
                empty(CommandField::Reset),
            ),
            (
                format!("{workspace}clean = \"\"\nrequired_services = 1\n"),
                empty(CommandField::Clean),
            ),
            (
                format!("{workspace}required_services = 1\nproject = \"api\"\n"),
                services_type,
            ),
            (format!("{workspace}project = 1\n"), project_not_allowed),
            (
                format!("{environment}project = \"db\"\nname = 1\n"),
                project_unknown,
            ),
        ] {
            assert_eq!(data_fault(&lines), fault, "{lines}");
        }
    }

    #[test]
    fn required_services_under_dependency_are_refused_before_their_type() {
        assert_eq!(
            fault_of(
                "[[provision.dependency]]\nscope = \"workspace\"\napply = \"a\"\n\
                 required_services = 1\n"
            ),
            ProvisionEntryError::RequiredServicesNotAllowed {
                key: "dependency".to_owned(),
                index: 0,
            }
        );
    }

    #[test]
    fn the_stages_are_checked_in_the_order_they_first_appear() {
        assert_eq!(
            fault_of("[[provision.data]]\napply = \"a\"\n[[provision.dependency]]\nrun = 1\n"),
            ProvisionEntryError::MissingScope {
                key: "data".to_owned(),
                index: 0,
            }
        );
    }

    #[test]
    fn every_entry_of_a_stage_is_checked_before_the_next_stage() {
        let valid = "[[provision.data]]\nscope = \"workspace\"\napply = \"a\"\n";

        assert_eq!(
            fault_of(&format!(
                "{valid}[[provision.resource]]\nrun = 1\n[[provision.data]]\napply = \"a\"\n"
            )),
            ProvisionEntryError::MissingScope {
                key: "data".to_owned(),
                index: 1,
            }
        );
    }

    #[test]
    fn a_string_is_one_command_and_an_array_is_its_items() {
        let handlers = parsed(
            "[[provision.data]]\nscope = \"workspace\"\napply = \"make\"\n\
             destroy = [\"a\", \"b\"]\n",
        )
        .expect("one handler");

        assert_eq!(handlers[0].apply, owned(&["make"]));
        assert_eq!(handlers[0].destroy, Some(owned(&["a", "b"])));
    }

    #[test]
    fn every_key_of_an_entry_is_read() {
        assert_eq!(
            parsed(
                "[[provision.resource]]\nname = \"db\"\nscope = \"feature-environment\"\n\
                 apply = [\"a\", \"b\"]\ndestroy = \"c\"\nreset = \"d\"\nclean = \"e\"\n\
                 required_services = [\"workspace/db\", \"anything\"]\nproject = \"api\"\n"
            ),
            Ok(vec![Handler {
                stage: Stage::Resource,
                index: 0,
                scope: HandlerScope::Environment,
                name: Some("db".to_owned()),
                apply: owned(&["a", "b"]),
                destroy: Some(owned(&["c"])),
                reset: Some(owned(&["d"])),
                clean: Some(owned(&["e"])),
                required_services: owned(&["workspace/db", "anything"]),
                project: Some("api".to_owned()),
            }])
        );
    }

    #[test]
    fn handlers_come_out_by_stage_and_then_in_declaration_order() {
        let entry = |stage: &str, command: &str| {
            format!("[[provision.{stage}]]\nscope = \"feature-worktree\"\napply = \"{command}\"\n")
        };
        let text = [
            entry("data", "a"),
            entry("resource", "b"),
            entry("dependency", "c"),
            entry("data", "d"),
            entry("dependency", "e"),
        ]
        .concat();

        let handlers = parsed(&text).expect("five handlers");

        assert_eq!(
            handlers
                .iter()
                .map(|handler| (handler.stage, handler.index, handler.apply[0].as_str()))
                .collect::<Vec<_>>(),
            [
                (Stage::Dependency, 0, "c"),
                (Stage::Dependency, 1, "e"),
                (Stage::Resource, 0, "b"),
                (Stage::Data, 0, "a"),
                (Stage::Data, 1, "d"),
            ]
        );
    }

    #[test]
    fn an_absent_provision_table_declares_no_handler() {
        assert_eq!(parsed(""), Ok(Vec::new()));
    }

    fn handler(index: usize, stage: Stage, scope: HandlerScope) -> Handler {
        Handler {
            stage,
            index,
            scope,
            name: None,
            apply: vec!["true".to_owned()],
            destroy: None,
            reset: None,
            clean: None,
            required_services: Vec::new(),
            project: None,
        }
    }

    #[test]
    fn a_label_is_the_project_source_the_stage_and_the_scope() {
        for (stage, scope, label) in [
            (
                Stage::Dependency,
                HandlerScope::Workspace,
                "project/dependency[workspace]",
            ),
            (
                Stage::Resource,
                HandlerScope::Environment,
                "project/resource[feature-environment]",
            ),
            (
                Stage::Data,
                HandlerScope::Worktree,
                "project/data[feature-worktree]",
            ),
        ] {
            assert_eq!(handler(0, stage, scope).label(), label);
        }
    }

    #[test]
    fn two_unnamed_handlers_of_one_stage_and_scope_share_a_label() {
        let first = handler(0, Stage::Data, HandlerScope::Worktree);
        let second = handler(1, Stage::Data, HandlerScope::Worktree);

        assert_eq!(first.label(), second.label());
    }

    #[test]
    fn the_chain_is_dependency_resource_data() {
        assert_eq!(CHAIN, [Stage::Dependency, Stage::Resource, Stage::Data]);
        assert_eq!(
            CHAIN.map(|stage| stage.to_string()),
            ["dependency", "resource", "data"]
        );
    }

    #[test]
    fn an_action_renders_as_its_name() {
        assert_eq!(
            [Action::Apply, Action::Destroy, Action::Reset, Action::Clean]
                .map(|action| action.to_string()),
            ["apply", "destroy", "reset", "clean"]
        );
    }
}
