//! The teardown of the environments a command's patterns select, one at a time.
//!
//! Every pattern, name, and state refusal comes before the question, any git call, and any write.
//!
//! One environment is torn down in a fixed order: the directory and its confinement, the inventory of what
//! it holds, the audit of the nested workspaces among it, the refusal of work that would be lost, the destroy
//! of each environment of those workspaces and then the stop of their workspace services, the stop of the
//! environment's own services, its `on_env_destroy` hooks, the removal of the worktrees and of an emptied
//! directory, the exclude block, and the index. A dry run meets the same refusals, then reports what would
//! become of the nested workspaces, the worktrees, the directory, and the exclude block, runs nothing more in a
//! nested workspace, stops no service, runs no hook, and writes nothing.
//!
//! A nested workspace that cannot be read, whose environment cannot be destroyed, or whose services cannot be
//! stopped keeps its environment, `force` or not. A service of the environment that cannot be stopped is only a
//! warning, and keeps the state its provider holds for it. An interrupt that a provider's call leaves pending ends
//! the run before any state or worktree is removed.
//!
//! Only git removes a worktree. Beyond that, an empty directory is removed here, and the state of a provider
//! whose every stop succeeded, whole, where no link leads to it from the environment directory; whatever else that
//! directory holds beside its worktrees stays. What a worktree holds goes with it, its ignored files always and
//! its uncommitted work under `force`. Every git call runs through [`Ports::in_own_repository`], because its
//! answer permits a removal.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fmt::Display;
use std::path::{Component, Path, PathBuf};

use crate::bootstrap::{Action, InitEvent, InitSink, git_text};
use crate::config_load;
use crate::config_model::{ProjectRepository, Workspace};
use crate::diagnostics::{self, Diagnostics};
use crate::env_index;
use crate::env_name::{self, Reserved};
use crate::env_selection::{self, EnvRule, ReachError};
use crate::git::{self, GitFailure};
use crate::hooks::{self, Phase, Scope};
use crate::nested::Nesting;
use crate::nested::teardown::{self, Audit, Child, Forwarded};
use crate::pattern_match::{bare_name, is_glob};
use crate::pins::repin::RunEnd;
use crate::ports::Ports;
use crate::process::{Interrupts, ProcessEnv};
use crate::provision::Stage;
use crate::provision::events::{ProvisionEvent, SOURCE, status_name, warning};
use crate::provision::teardown::{self as provision_teardown, StageEnd};
use crate::services::dispatch::{
    self, CellOutcome, CellResult, DispatchError, DispatchPorts, Dispatched, Verb,
};
use crate::services::host::ProviderHost;
use crate::services::{self, ProviderIndex, ReadDeclared};
use crate::state_registry;
use crate::termination::{
    ConfigError, EnvNameError, InternalError, ProvisionCause, RepoMessage, SelectionError,
    StrictPhase, Termination, UnsafeReason,
};
use crate::workspace_exclude::{self, BlockError};
use crate::workspace_files::PROJECTS_DIR;

/// What the caller of [`destroy`] approved.
#[derive(Clone, Copy)]
pub struct Options {
    /// Dirty worktrees and the work of nested workspaces do not refuse the target, git is given its own
    /// `--force`, and so is the destroy of each nested environment. A nested workspace that cannot be read, or
    /// that cannot be retired, keeps it all the same.
    pub force: bool,
    /// What the teardown would do is reported instead of done: nothing is removed, stripped, or released.
    pub dry_run: bool,
    /// A failure of the provision teardown ends the destroy with the environment kept, instead of being
    /// remembered while the teardown goes on. Nested environments are destroyed with the same flag.
    pub strict: bool,
    /// The data and then the resource handlers' `destroy` run before the services stop. Nested environments are
    /// destroyed with the same choice.
    pub provision_teardown: bool,
}

/// What the environment directory holds that teardown may remove, read once before any effect.
pub struct Inventory {
    /// The projects whose `<root>/<env>/<name>` is a worktree of their source checkout, in merged order.
    pub declared: Vec<(ProjectRepository, PathBuf)>,
}

/// What a run over patterns came to.
#[derive(Debug)]
pub(crate) enum Destroyed {
    /// The patterns, all of them globs, select no environment; `line` says so.
    NoMatch { line: String },
    /// `Completed` when every selected environment was attempted, with `success` false when one failed;
    /// `Stopped` with the ending of a declined question, of a sink that could not write, or of an interrupt.
    Ran(RunEnd),
}

/// Why a run ended before its question, with nothing done.
#[derive(Debug, thiserror::Error)]
pub(crate) enum DestroyError {
    #[error("{0}")]
    Config(#[source] Box<ConfigError>),
    #[error("{0}")]
    EnvName(#[source] EnvNameError),
    #[error("{0}")]
    Selection(#[source] SelectionError),
    #[error("{0}")]
    Internal(#[source] Box<InternalError>),
}

fn config_error(error: ConfigError) -> DestroyError {
    DestroyError::Config(Box::new(error))
}

/// Tears down each environment `patterns` select in the workspace found from `start`, one at a time, every one
/// attempted whatever an earlier one reported.
///
/// The configuration is loaded, each pattern and literal name checked, the env index registry read, and the
/// names selected before anything else happens. `confirm` is then handed the names, in the order they are torn
/// down, when more than one pattern was given or one is a glob, unless [`Options::force`] or
/// [`Options::dry_run`]; its `Err` ends the run with nothing attempted.
///
/// The providers are those of one [`services::builtin`] call, indexed once, after any question and before the
/// first target, and every target is stopped through that index.
#[allow(
    clippy::too_many_arguments,
    reason = "the one call of a command: its ports, inputs, and the two callbacks it owns"
)]
pub(crate) fn run(
    ports: &Ports<'_>,
    host: &dyn ProviderHost,
    interrupts: &Interrupts,
    env: &ProcessEnv,
    diagnostics: &mut Diagnostics<'_>,
    start: &Path,
    patterns: &[String],
    options: Options,
    confirm: &mut dyn FnMut(&[String]) -> Result<(), Termination>,
    sink: &mut InitSink<'_>,
) -> Result<Destroyed, DestroyError> {
    let workspace = config_load::load(ports.files, start).map_err(config_error)?;
    // A refused pattern is reported as itself, also where the registry could not be read.
    check_patterns(&workspace, patterns)?;
    let registry =
        state_registry::read_in_order(ports.files, &workspace.root).map_err(config_error)?;
    let names = select(ports, &workspace, &registry, patterns)?;
    if names.is_empty() {
        let line = format!("No environments matched: {}", patterns.join(" "));
        return Ok(Destroyed::NoMatch { line });
    }
    let several = patterns.len() > 1 || patterns.iter().any(|pattern| is_glob(pattern));
    if several
        && !options.force
        && !options.dry_run
        && let Err(ending) = confirm(&names)
    {
        return Ok(Destroyed::Ran(RunEnd::Stopped(ending)));
    }
    let providers = services::builtin();
    let dispatch = DispatchPorts {
        providers: &providers,
        workspace: &workspace,
        snapshot: env,
        files: ports.files,
        host,
        programs: ports.programs,
        interrupts,
    };
    let index = services::active(&dispatch).map(|active| {
        services::declared_index(&dispatch, diagnostics, &active, ReadDeclared::WhenSeveral)
    });
    let recorded: BTreeMap<String, i64> = registry.into_iter().collect();
    let aliases = &workspace.config.ports.env_aliases;
    let slots = env_index::saturating_u32(workspace.config.ports.envs_per_workspace);
    let mut success = true;
    for name in &names {
        let env_index = env_index::lookup(name, aliases, slots, &recorded).index;
        let ended = destroy(
            ports,
            env,
            diagnostics,
            &workspace,
            name,
            env_index,
            options,
            &dispatch,
            &index,
            sink,
        );
        match ended {
            RunEnd::Completed { success: target } => success &= target,
            stopped @ RunEnd::Stopped(_) => return Ok(Destroyed::Ran(stopped)),
        }
    }
    Ok(Destroyed::Ran(RunEnd::Completed { success }))
}

/// The environments `patterns` select, given the env index `registry`: the literal names sorted, then the
/// environments present that a glob matches and no literal names, sorted. Each name selected passes
/// [`env_name::check`].
pub(crate) fn select(
    ports: &Ports<'_>,
    workspace: &Workspace,
    registry: &[(String, i64)],
    patterns: &[String],
) -> Result<Vec<String>, DestroyError> {
    check_patterns(workspace, patterns)?;
    let names = env_selection::reach(
        ports.files,
        &workspace.root,
        &workspace.config,
        registry,
        patterns,
        EnvRule::Named,
    )
    .map_err(|error| match error {
        ReachError::Selection(error) => DestroyError::Selection(error),
        ReachError::Internal(error) => DestroyError::Internal(Box::new(error)),
    })?;
    // The literal names have passed already; what a glob matched has not.
    let reserved = Reserved::of(&workspace.config);
    for name in &names {
        env_name::check(name, &reserved).map_err(DestroyError::EnvName)?;
    }
    Ok(names)
}

/// Refuses the first pattern that is no bare name, and then the first literal name that can address no
/// environment.
fn check_patterns(workspace: &Workspace, patterns: &[String]) -> Result<(), DestroyError> {
    for pattern in patterns {
        bare_name(pattern).map_err(DestroyError::Selection)?;
    }
    let reserved = Reserved::of(&workspace.config);
    for literal in patterns.iter().filter(|pattern| !is_glob(pattern)) {
        env_name::check(literal, &reserved).map_err(DestroyError::EnvName)?;
    }
    Ok(())
}

/// Tears down the environment `name` of `workspace`, or under [`Options::dry_run`] only reports what that would
/// do. The name is one the caller has already checked. `env_index` is the index the environment's
/// `on_env_destroy` hooks are handed: the one the env index registry records, or else the one a lookup suggests.
///
/// The environment's services are stopped through the providers of `index`, each called with what `dispatch`
/// holds; an `Err` index calls none.
///
/// Precondition: `index` is the one of the active providers of `dispatch`.
///
/// What happens is handed to `sink` between the start and the completion of the target `name`; every fault is
/// an event of the target, and a location that is skipped or kept is also warned of on stderr. Answers whether
/// the target succeeded, or the ending of a sink that could not write or of an interrupt left pending by a
/// provider's call.
#[allow(
    clippy::too_many_arguments,
    reason = "one target's ports and inputs, the providers built once for the run, and the sink"
)]
pub fn destroy(
    ports: &Ports<'_>,
    env: &ProcessEnv,
    diagnostics: &mut Diagnostics<'_>,
    workspace: &Workspace,
    name: &str,
    env_index: i64,
    options: Options,
    dispatch: &DispatchPorts<'_>,
    index: &Result<ProviderIndex<'_>, DispatchError>,
    sink: &mut InitSink<'_>,
) -> RunEnd {
    ports.in_own_repository(|ports| {
        let nesting = Nesting::new(ports, env, &workspace.root);
        let mut target = Target {
            ports,
            env,
            nesting: &nesting,
            workspace,
            name,
            env_index,
            directory: workspace.root.join(name),
            dispatch,
            index,
            diagnostics,
            sink,
            success: true,
        };
        match target.run(options) {
            Ok(()) => RunEnd::Completed {
                success: target.success,
            },
            Err(ending) => RunEnd::Stopped(ending),
        }
    })
}

/// One environment under teardown. An `Err` of a method is the ending of the run: that of a sink that could not
/// write, or of an interrupt.
struct Target<'t, 'd, 's> {
    ports: &'t Ports<'t>,
    env: &'t ProcessEnv,
    nesting: &'t Nesting<'t>,
    workspace: &'t Workspace,
    name: &'t str,
    /// The index the environment's hooks are handed.
    env_index: i64,
    /// `<root>/<name>`.
    directory: PathBuf,
    dispatch: &'t DispatchPorts<'t>,
    index: &'t Result<ProviderIndex<'t>, DispatchError>,
    diagnostics: &'t mut Diagnostics<'d>,
    sink: &'t mut InitSink<'s>,
    /// Whether no error was reported.
    success: bool,
}

impl Target<'_, '_, '_> {
    fn run(&mut self, options: Options) -> Result<(), Termination> {
        let target = self.name.to_owned();
        self.emit(InitEvent::TargetStarted { target })?;
        self.tear_down(options)?;
        let target = self.name.to_owned();
        let success = self.success;
        self.emit(InitEvent::TargetCompleted { target, success })
    }

    fn tear_down(&mut self, options: Options) -> Result<(), Termination> {
        if !self.ports.files.is_dir(&self.directory) {
            return self.release_missing(options.dry_run);
        }
        let files = self.ports.files;
        let confined = files.resolve(&self.workspace.root).join(self.name);
        if files.resolve(&self.directory) != confined {
            let message = RepoMessage::UnsafeLocation {
                name: self.name.to_owned(),
                path: self.directory.clone(),
                reason: UnsafeReason::OutsideWorkspace,
            };
            return self.env_error(message.to_string());
        }
        let Some(inventory) = self.inventory()? else {
            return Ok(());
        };
        let Some(children) = self.audit(&inventory)? else {
            return Ok(());
        };
        if !options.force && !self.nothing_lost(&inventory, &children)? {
            return Ok(());
        }
        if options.dry_run {
            self.preview_nested(&children)?;
            if options.provision_teardown {
                self.preview_provision()?;
            }
            return self.preview(&inventory);
        }
        if !self.retire(&children, options)? {
            return Ok(());
        }
        if options.provision_teardown && !self.provision_teardown(options.strict)? {
            return Ok(());
        }
        self.stop_services()?;
        if !self.run_hooks(options.strict)? {
            return Ok(());
        }
        if !self.remove_worktrees(&inventory, options.force)? {
            return Ok(());
        }
        self.remove_directory()?;
        self.strip_exclude()?;
        self.release().map(drop)
    }

    /// The target whose directory is already gone: what the workspace records of it is dropped, or on a dry run
    /// the release of its index is reported and every record stays.
    fn release_missing(&mut self, dry_run: bool) -> Result<(), Termination> {
        let registry = state_registry::read(self.ports.files, &self.workspace.root);
        let index = match registry {
            Ok(registry) => registry.get(self.name).copied(),
            Err(cause) => return self.env_error(cause.to_string()),
        };
        let Some(index) = index else {
            let message = RepoMessage::EnvDirectoryMissing {
                name: self.name.to_owned(),
                path: self.directory.clone(),
            };
            return self.env_error(message.to_string());
        };
        if dry_run {
            let detail = format!("index {index} would be released");
            return self.env_action(Action::EnvMissing, detail);
        }
        self.strip_exclude()?;
        if self.release()? {
            let detail = format!("index {index} released");
            self.env_action(Action::EnvMissing, detail)?;
        }
        Ok(())
    }

    /// Reports what the removal of `inventory`, of the directory, and of the exclude block would do.
    fn preview(&mut self, inventory: &Inventory) -> Result<(), Termination> {
        for (project, location) in &inventory.declared {
            let name = &project.common.name;
            self.action(name, location, Action::WouldRemoveWorktree, String::new())?;
        }
        self.preview_directory(inventory)?;
        self.preview_exclude()
    }

    /// Reports what the teardown would do in the nested workspaces of `children`.
    fn preview_nested(&mut self, children: &[Child<'_>]) -> Result<(), Termination> {
        let mut events = Vec::new();
        let read = teardown::preview(self.nesting, children, &mut |event| events.push(event));
        self.success &= read;
        for event in events {
            self.emit(event)?;
        }
        Ok(())
    }

    /// Whether the directory would be empty once the worktrees of `inventory` are gone, or what would keep it.
    fn preview_directory(&mut self, inventory: &Inventory) -> Result<(), Termination> {
        let mut names = match self.ports.files.entries(&self.directory) {
            Ok(names) => names,
            Err(cause) => {
                let message = RepoMessage::InventoryUnreadable {
                    env: self.name.to_owned(),
                    path: self.directory.clone(),
                    cause: cause.to_string(),
                };
                return self.env_error(message.to_string());
            }
        };
        names.retain(|entry| {
            !inventory
                .declared
                .iter()
                .any(|(project, _)| entry.as_os_str() == project.common.name.as_str())
        });
        if names.is_empty() {
            return self.env_action(Action::WouldRemoveEnv, String::new());
        }
        self.env_action(Action::WouldKeepEnv, listed(names))
    }

    fn preview_exclude(&mut self) -> Result<(), Termination> {
        let name = self.name;
        match workspace_exclude::find_block(self.ports, &self.workspace.root, &self.block()) {
            Ok(None) => Ok(()),
            Ok(Some(file)) => {
                let detail = format!("/{name}/");
                self.action(name, &file, Action::WouldRemoveWorkspaceExclude, detail)
            }
            Err(error) => self.exclude_error(error),
        }
    }

    /// What the environment directory holds; `None` when it, or a source checkout, cannot be read.
    fn inventory(&mut self) -> Result<Option<Inventory>, Termination> {
        if let Err(cause) = self.ports.files.entries(&self.directory) {
            let message = RepoMessage::InventoryUnreadable {
                env: self.name.to_owned(),
                path: self.directory.clone(),
                cause: cause.to_string(),
            };
            self.env_error(message.to_string())?;
            return Ok(None);
        }
        let workspace = self.workspace;
        let mut declared = Vec::new();
        for project in &workspace.config.project_repositories {
            let name = &project.common.name;
            let location = self.directory.join(name);
            let files = self.ports.files;
            if files.missing(&location) && matches!(files.read_link(&location), Ok(None)) {
                self.warn(&format!(
                    "warning: {} — missing on disk",
                    location.display()
                ));
                continue;
            }
            match self.owned(name, &location) {
                Ok(true) => declared.push((project.clone(), location)),
                Ok(false) => {
                    let source = self.source(name);
                    self.warn(&format!(
                        "warning: {} is not a worktree of {}: kept",
                        location.display(),
                        source.display()
                    ));
                }
                Err(cause) => {
                    self.error(name, git_text(cause))?;
                    return Ok(None);
                }
            }
        }
        Ok(Some(Inventory { declared }))
    }

    /// `<root>/projects/<project>`.
    fn source(&self, project: &str) -> PathBuf {
        self.workspace.root.join(PROJECTS_DIR).join(project)
    }

    /// Whether `location` is a worktree of the source checkout of `project`, where it stands in the
    /// environment directory: no link is followed to it. An error is that of a source checkout that cannot be
    /// asked; a location that cannot be asked is not owned.
    fn owned(&self, project: &str, location: &Path) -> Result<bool, GitFailure> {
        let Ports {
            files,
            programs,
            tracer,
            ..
        } = *self.ports;
        if !matches!(files.read_link(location), Ok(None)) {
            return Ok(false);
        }
        // A directory above the location that became a link would put a removal elsewhere.
        let resolved = files.resolve(location);
        let root = files.resolve(&self.workspace.root);
        if resolved != root.join(self.name).join(project) {
            return Ok(false);
        }
        let source = self.source(project);
        if !files.is_dir(&source) {
            return Ok(false);
        }
        let common = git::common_dir(files, programs, tracer, project, location).ok();
        git::registers_worktree(
            files,
            programs,
            tracer,
            project,
            &source,
            common.as_deref(),
            &resolved,
        )
    }

    /// Reads every nested workspace the worktrees of `inventory` hold; `None` when one cannot be read.
    fn audit<'i>(
        &mut self,
        inventory: &'i Inventory,
    ) -> Result<Option<Vec<Child<'i>>>, Termination> {
        let nested: Vec<_> = inventory
            .declared
            .iter()
            .filter(|(project, _)| project.nested.is_some())
            .map(|(project, location)| (project, location.clone()))
            .collect();
        let mut events = Vec::new();
        let audit = teardown::audit(self.nesting, &nested, &mut |event| events.push(event));
        for event in events {
            self.emit(event)?;
        }
        match audit {
            Audit::Read(children) => Ok(Some(children)),
            Audit::Unreadable(repos) => {
                let message = RepoMessage::NestedUnreadable {
                    env: self.name.to_owned(),
                    repos,
                };
                self.env_error(message.to_string())?;
                Ok(None)
            }
        }
    }

    /// Whether removing the worktrees of `inventory` would lose no work: none holds uncommitted work, and no
    /// nested workspace of `children` holds uncommitted or unpushed work. A worktree that cannot be asked counts
    /// as holding some.
    fn nothing_lost(
        &mut self,
        inventory: &Inventory,
        children: &[Child<'_>],
    ) -> Result<bool, Termination> {
        let mut dirty = Vec::new();
        for (project, location) in &inventory.declared {
            let name = &project.common.name;
            match git::clean(self.ports.programs, self.ports.tracer, name, location) {
                Ok(true) => {}
                Ok(false) => dirty.push(name.clone()),
                Err(cause) => {
                    self.error(name, git_text(cause))?;
                    return Ok(false);
                }
            }
        }
        let (nested_dirty, unpushed) = teardown::losses(children);
        dirty.extend(nested_dirty);
        let nothing = dirty.is_empty() && unpushed.is_empty();
        if !dirty.is_empty() {
            let message = RepoMessage::Dirty {
                env: self.name.to_owned(),
                entries: dirty,
            };
            self.env_error(message.to_string())?;
        }
        if !unpushed.is_empty() {
            let message = RepoMessage::NestedUnpushed {
                env: self.name.to_owned(),
                entries: unpushed,
            };
            self.env_error(message.to_string())?;
        }
        Ok(nothing)
    }

    /// Destroys the environments of each of `children`, then stops their workspace services, and answers
    /// whether all of that succeeded. Nothing of `options` bypasses a failure.
    fn retire(&mut self, children: &[Child<'_>], options: Options) -> Result<bool, Termination> {
        let nesting = self.nesting;
        let forwarded = Forwarded {
            force: options.force,
            strict: options.strict,
            provision_teardown: options.provision_teardown,
        };
        if !self.streamed(|sink| teardown::retire_envs(nesting, children, forwarded, sink))? {
            let env = self.name.to_owned();
            let message = RepoMessage::NestedEnvNotDestroyed { env };
            self.env_error(message.to_string())?;
            return Ok(false);
        }
        if !self.streamed(|sink| teardown::stop_services(nesting, children, sink))? {
            let env = self.name.to_owned();
            let message = RepoMessage::NestedServicesNotStopped { env };
            self.env_error(message.to_string())?;
            return Ok(false);
        }
        Ok(true)
    }

    /// Runs `phase`, emitting each of its events as it happens, and answers what it does. The first ending of
    /// the sink drops the events after it, and is answered once the phase returns.
    fn streamed(
        &mut self,
        phase: impl FnOnce(&mut dyn FnMut(InitEvent)) -> bool,
    ) -> Result<bool, Termination> {
        let mut ending = None;
        let done = phase(&mut |event| {
            if ending.is_none() {
                ending = self.emit(event).err();
            }
        });
        ending.map_or(Ok(done), Err)
    }

    /// Destroys what the provision handlers made for the environment, data then resource, and answers whether
    /// the destroy goes on: not when a stage failed and `strict` was asked for. A failure that is not strict is
    /// reported, fails the target, and the teardown goes on.
    fn provision_teardown(&mut self, strict: bool) -> Result<bool, Termination> {
        let registry = match state_registry::read(self.ports.files, &self.workspace.root) {
            Ok(registry) => registry,
            Err(cause) => {
                for stage in provision_teardown::STAGES {
                    let cause = ProvisionCause::Config(cause.to_string());
                    self.provision_failure(stage, cause)?;
                }
                return self.strict_gate(strict, true);
            }
        };
        let teardown = self.run_provision(&registry, false);
        if let Some(ending) = teardown.stopped {
            return Err(ending);
        }
        // A handler's child may defer the interrupt, and leaves it to be read here, before any stage is reported.
        if self.dispatch.interrupts.pending() {
            return Err(Termination::Aborted { interrupted: true });
        }
        let mut failed = false;
        for (stage, end) in teardown.stages {
            let cause = match end {
                StageEnd::Ok => continue,
                StageEnd::Config(text) => ProvisionCause::Config(text),
                StageEnd::Status { status, stop } => ProvisionCause::Status {
                    status: status_name(status).to_owned(),
                    stop,
                },
            };
            failed = true;
            self.provision_failure(stage, cause)?;
        }
        let detail = if failed { "error" } else { "ok" };
        self.env_action(Action::ProvisionTeardownFinished, detail.to_owned())?;
        self.strict_gate(strict, failed)
    }

    /// Reports the provision teardown that would run, and fails nothing for what a stage would end as.
    fn preview_provision(&mut self) -> Result<(), Termination> {
        let registry = match state_registry::read(self.ports.files, &self.workspace.root) {
            Ok(registry) => registry,
            Err(cause) => {
                self.warn(&format!("provision teardown — {cause}"));
                return Ok(());
            }
        };
        let teardown = self.run_provision(&registry, true);
        if let Some(ending) = teardown.stopped {
            return Err(ending);
        }
        if self.dispatch.interrupts.pending() {
            return Err(Termination::Aborted { interrupted: true });
        }
        self.env_action(Action::ProvisionTeardownFinished, "ok".to_owned())
    }

    /// Runs [`provision_teardown::teardown`] with its events mapped onto the target's.
    fn run_provision(
        &mut self,
        registry: &std::collections::BTreeMap<String, i64>,
        dry_run: bool,
    ) -> provision_teardown::Teardown {
        let (name, directory) = (self.name, self.directory.clone());
        let sink = &mut *self.sink;
        let mut started = false;
        provision_teardown::teardown(
            self.ports,
            self.env,
            self.diagnostics,
            self.workspace,
            registry,
            name,
            dry_run,
            self.dispatch,
            &mut |event, diagnostics| {
                for mapped in mapped(name, &directory, event, &mut started) {
                    sink(&mapped, diagnostics)?;
                }
                Ok(())
            },
        )
    }

    fn provision_failure(
        &mut self,
        stage: Stage,
        cause: ProvisionCause,
    ) -> Result<(), Termination> {
        let message = RepoMessage::ProvisionTeardown {
            env: self.name.to_owned(),
            stage: stage.to_string(),
            cause,
        };
        self.env_error(message.to_string())
    }

    /// Whether the destroy goes on after a provision teardown that `failed`.
    fn strict_gate(&mut self, strict: bool, failed: bool) -> Result<bool, Termination> {
        if !(failed && strict) {
            return Ok(true);
        }
        let message = RepoMessage::StrictAbort {
            env: self.name.to_owned(),
            phase: StrictPhase::ProvisionTeardown,
        };
        self.env_error(message.to_string())?;
        Ok(false)
    }

    /// Stops the services of the environment in every active provider, and removes the state of each provider
    /// whose every call succeeded. A stop that fails is a warning and fails nothing.
    fn stop_services(&mut self) -> Result<(), Termination> {
        let index = match self.index {
            Ok(index) => index,
            Err(error) => {
                self.warn_unstopped(error);
                return Ok(());
            }
        };
        let patterns = [self.name.to_owned()];
        let cells = match dispatch::dispatch(
            self.dispatch,
            self.diagnostics,
            index,
            Verb::Down,
            &patterns,
        ) {
            Ok(Dispatched::Ran { cells, .. }) => cells,
            Ok(Dispatched::NoProvider | Dispatched::NoCell) => return Ok(()),
            Err(error) => {
                self.warn_unstopped(&error);
                return Ok(());
            }
        };
        for cell in &cells {
            self.report_cell(cell)?;
        }
        // A provider's call may defer the interrupt around its own child, and leaves it to be read here.
        if self.dispatch.interrupts.pending() {
            return Err(Termination::Aborted { interrupted: true });
        }
        self.remove_service_state(index, &cells)
    }

    /// Runs the `on_env_destroy` hook of each adopted extension in the environment directory, while its
    /// worktrees are still there. A hook that fails fails the target, and strict mode stops the teardown. The hooks are
    /// started through the target's ports, which drop the inherited variables that locate a repository.
    fn run_hooks(&mut self, strict: bool) -> Result<bool, Termination> {
        let (sink, diagnostics) = (&mut *self.sink, &mut *self.diagnostics);
        let mut emit = |event: InitEvent| sink(&event, diagnostics);
        let scope = Scope::Env {
            name: self.name,
            index: self.env_index,
        };
        let ran = hooks::dispatch(
            self.ports,
            self.env,
            self.workspace,
            Phase::OnEnvDestroy,
            scope,
            &mut emit,
        )?;
        self.success &= ran;
        if !ran && strict {
            let message = RepoMessage::StrictAbort {
                env: self.name.to_owned(),
                phase: StrictPhase::Hook,
            };
            self.env_error(message.to_string())?;
            return Ok(false);
        }
        Ok(true)
    }

    /// The warning of a refusal made before any provider was called.
    fn warn_unstopped(&mut self, error: &DispatchError) {
        let source = services::source_name;
        let named = match error {
            DispatchError::RemovedLayout { backend, .. } => Some(source(*backend).to_owned()),
            DispatchError::Collision { first, second, .. } => {
                Some(format!("{}, {}", source(*first), source(*second)))
            }
            DispatchError::Config(_) | DispatchError::Internal(_) => None,
        };
        let named = named.map_or_else(String::new, |named| format!("{named}: "));
        self.warn(&format!("stopping services — {named}{error}"));
    }

    fn report_cell(&mut self, cell: &CellOutcome) -> Result<(), Termination> {
        let provider = services::source_name(cell.backend);
        let cause = match &cell.result {
            CellResult::Ok => {
                let name = self.name;
                let location = Path::new(provider);
                return self.action(name, location, Action::ServicesStopped, String::new());
            }
            CellResult::Failed(failure) => failure.to_string(),
            CellResult::Scope(error) => error.to_string(),
            CellResult::NotMade => return Ok(()),
        };
        self.warn(&format!("stopping services — {provider}: {cause}"));
        Ok(())
    }

    /// Removes the state of each provider of `index` that was called, every call of which succeeded, and then the
    /// directory `.winter` of the environment when that leaves it empty. A provider with any other outcome keeps
    /// its state, so that its logs remain.
    fn remove_service_state(
        &mut self,
        index: &ProviderIndex<'_>,
        cells: &[CellOutcome],
    ) -> Result<(), Termination> {
        for entry in &index.entries {
            let backend = entry.provider.backend();
            let mut calls = cells
                .iter()
                .filter(|cell| cell.backend == backend)
                .peekable();
            if calls.peek().is_none() || !calls.all(|cell| matches!(cell.result, CellResult::Ok)) {
                continue;
            }
            for path in entry.provider.env_state(&self.workspace.root, self.name) {
                self.remove_state(&path)?;
            }
        }
        let holder = self.directory.join(".winter");
        let files = self.ports.files;
        // A link there is not a directory Winter made.
        if !files.is_dir(&holder) || !matches!(files.read_link(&holder), Ok(None)) {
            return Ok(());
        }
        let removed = match files.entries(&holder) {
            Ok(names) if names.is_empty() => self.ports.writer.remove_empty_dir(&holder),
            Ok(_) => Ok(()),
            Err(cause) => Err(cause),
        };
        match removed {
            Ok(()) => Ok(()),
            Err(cause) => self.state_error(&cause),
        }
    }

    /// Removes the state path `path`, whole, where there is something at it. A path that is not inside the
    /// environment directory, or that a symbolic link below that directory leads to, is kept and fails the target:
    /// the removal would reach what the environment does not hold.
    fn remove_state(&mut self, path: &Path) -> Result<(), Termination> {
        let files = self.ports.files;
        // A path that cannot be looked at is not taken for absent: what follows says why.
        if files.missing(path) && matches!(files.read_link(path), Ok(None)) {
            return Ok(());
        }
        let below = path.strip_prefix(&self.directory).ok().filter(|below| {
            let mut parts = below.components().peekable();
            parts.peek().is_some() && parts.all(|part| matches!(part, Component::Normal(_)))
        });
        let Some(below) = below else {
            let cause = format!("{} is not inside the environment directory", path.display());
            return self.state_error(&cause);
        };
        // The directory itself was confined before anything was done.
        let mut ancestor = self.directory.clone();
        for part in below.parent().into_iter().flat_map(Path::components) {
            ancestor.push(part);
            match files.read_link(&ancestor) {
                Ok(Some(_)) => {
                    let cause = format!(
                        "{} is reached through the symbolic link {}",
                        path.display(),
                        ancestor.display()
                    );
                    return self.state_error(&cause);
                }
                // Nothing is below a file, so there is nothing at the path.
                Ok(None) if files.is_file(&ancestor) => return Ok(()),
                Ok(None) => {}
                Err(cause) => return self.state_error(&cause),
            }
        }
        match self.ports.writer.remove(path) {
            Ok(()) => {
                let name = self.name;
                self.action(name, path, Action::ServiceStateRemoved, String::new())
            }
            Err(cause) => self.state_error(&cause),
        }
    }

    fn state_error(&mut self, cause: &dyn Display) -> Result<(), Termination> {
        self.env_error(format!("removing service state — {cause}"))
    }

    /// Removes each worktree of `inventory`, and answers whether every one went.
    fn remove_worktrees(
        &mut self,
        inventory: &Inventory,
        force: bool,
    ) -> Result<bool, Termination> {
        let mut failed = Vec::new();
        for (project, location) in &inventory.declared {
            let name = &project.common.name;
            // Asked again right before git removes, so that what was put there since is left alone.
            let removed = match self.owned(name, location) {
                Ok(true) => git::worktree_remove(
                    self.ports.programs,
                    self.ports.tracer,
                    name,
                    &self.source(name),
                    location,
                    force,
                )
                .map_err(git_text),
                Ok(false) => Err(RepoMessage::NotAWorktreeOf {
                    name: name.clone(),
                    path: location.clone(),
                }
                .to_string()),
                Err(cause) => Err(git_text(cause)),
            };
            match removed {
                Ok(()) => self.action(name, location, Action::WorktreeRemoved, String::new())?,
                Err(cause) => {
                    failed.push(name.clone());
                    self.error(name, cause)?;
                }
            }
        }
        if failed.is_empty() {
            return Ok(true);
        }
        let message = RepoMessage::WorktreesKept {
            env: self.name.to_owned(),
            path: self.directory.clone(),
            failed,
        };
        self.env_error(message.to_string())?;
        Ok(false)
    }

    /// Removes the environment directory when it holds nothing, and reports what keeps it otherwise.
    fn remove_directory(&mut self) -> Result<(), Termination> {
        let failure = |cause| format!("removing env directory — {cause}");
        let names: Vec<OsString> = match self.ports.files.entries(&self.directory) {
            Ok(names) => names,
            Err(cause) => return self.env_error(failure(cause)),
        };
        if !names.is_empty() {
            return self.env_action(Action::EnvKept, listed(names));
        }
        match self.ports.writer.remove_empty_dir(&self.directory) {
            Ok(()) => self.env_action(Action::EnvRemoved, String::new()),
            Err(cause) => self.env_error(failure(cause)),
        }
    }

    /// The name of the block of the environment in the workspace exclude file.
    fn block(&self) -> String {
        format!("winter-dir/{}", self.name)
    }

    /// Drops the block of the environment from the workspace exclude file, where there is one.
    fn strip_exclude(&mut self) -> Result<(), Termination> {
        let name = self.name;
        match workspace_exclude::remove_block(self.ports, &self.workspace.root, &self.block()) {
            Ok(None) => Ok(()),
            Ok(Some(file)) => {
                let detail = format!("removed /{name}/");
                self.action(name, &file, Action::WorkspaceExcludesUpdated, detail)
            }
            Err(error) => self.exclude_error(error),
        }
    }

    fn exclude_error(&mut self, error: BlockError) -> Result<(), Termination> {
        let message = match error {
            BlockError::Locate(cause) => format!("workspace exclude — {}", git_text(cause)),
            error => error.to_string(),
        };
        self.env_error(message)
    }

    /// Releases the index of the environment, and answers whether the registry could be written.
    fn release(&mut self) -> Result<bool, Termination> {
        match state_registry::release(self.ports.writer, &self.workspace.root, self.name) {
            Ok(_) => Ok(true),
            Err(cause) => {
                self.env_error(cause.to_string())?;
                Ok(false)
            }
        }
    }

    fn emit(&mut self, event: InitEvent) -> Result<(), Termination> {
        (self.sink)(&event, self.diagnostics)
    }

    fn warn(&mut self, line: &str) {
        diagnostics::notice(self.diagnostics.err, line);
    }

    fn error(&mut self, repo: &str, error: String) -> Result<(), Termination> {
        self.success = false;
        let repo = repo.to_owned();
        self.emit(InitEvent::RepoError { repo, error })
    }

    /// [`error`](Self::error), of the environment as a whole.
    fn env_error(&mut self, error: String) -> Result<(), Termination> {
        let name = self.name;
        self.error(name, error)
    }

    fn action(
        &mut self,
        repo: &str,
        location: &Path,
        action: Action,
        detail: String,
    ) -> Result<(), Termination> {
        self.emit(InitEvent::RepoAction {
            repo: repo.to_owned(),
            location: location.display().to_string(),
            action,
            detail,
        })
    }

    /// [`action`](Self::action), on the environment directory.
    fn env_action(&mut self, action: Action, detail: String) -> Result<(), Termination> {
        let (name, directory) = (self.name, self.directory.clone());
        self.action(name, &directory, action, detail)
    }
}

/// The events of the target that one event of a provision teardown reports; `started` is whether the teardown
/// has been reported as begun.
fn mapped(
    env: &str,
    directory: &Path,
    event: &ProvisionEvent,
    started: &mut bool,
) -> Vec<InitEvent> {
    let action = |location: String, action, detail: String| InitEvent::RepoAction {
        repo: env.to_owned(),
        location,
        action,
        detail,
    };
    let leg = |stage: Stage, scope: &dyn Display| format!("{SOURCE}/{stage}[{scope}]");
    match event {
        ProvisionEvent::Started { .. } if !*started => {
            *started = true;
            // Each stage is a phase of its own, but the teardown is one run of both.
            let chain: Vec<String> = provision_teardown::STAGES.map(|s| s.to_string()).to_vec();
            let location = directory.display().to_string();
            vec![action(
                location,
                Action::ProvisionTeardownStarted,
                chain.join(" → "),
            )]
        }
        ProvisionEvent::SubtargetStarted { stage } => vec![action(
            stage.to_string(),
            Action::ProvisionSubtargetStarted,
            String::new(),
        )],
        ProvisionEvent::NoHandlers { stage } => vec![action(
            stage.to_string(),
            Action::ProvisionNoHandlers,
            String::new(),
        )],
        ProvisionEvent::ExecutionStarted { label, .. } => vec![InitEvent::CmdStarted {
            repo: env.to_owned(),
            command: label.clone(),
        }],
        ProvisionEvent::ExecutionOutputLine { line, .. } => vec![InitEvent::CmdOutputLine {
            repo: env.to_owned(),
            line: line.clone(),
        }],
        ProvisionEvent::ExecutionCompleted { label, exit, .. } => vec![InitEvent::CmdCompleted {
            repo: env.to_owned(),
            command: label.clone(),
            returncode: *exit,
        }],
        ProvisionEvent::ExecutionError { label, error } => vec![InitEvent::RepoError {
            repo: label.clone(),
            error: error.clone(),
        }],
        ProvisionEvent::HandlerResult(outcome) => vec![action(
            leg(outcome.stage, &outcome.scope),
            Action::ProvisionHandlerDone,
            outcome.action.to_string(),
        )],
        ProvisionEvent::HandlerWarn {
            stage,
            scope,
            name,
            notice,
            ..
        } => vec![action(
            leg(*stage, scope),
            Action::ProvisionHandlerWarn,
            warning(notice, name.as_deref()),
        )],
        ProvisionEvent::PlanHandler(planned) => vec![action(
            leg(planned.stage, &planned.scope),
            Action::WouldProvisionTeardown,
            format!("{}: {}", planned.action, planned.commands.join(" && ")),
        )],
        ProvisionEvent::Started { .. }
        | ProvisionEvent::ServiceCheck { .. }
        | ProvisionEvent::Finished(_) => Vec::new(),
    }
}

/// The entry names of an environment directory as an event gives them: sorted and joined by `, `.
fn listed(mut names: Vec<OsString>) -> String {
    names.sort();
    let names: Vec<_> = names.iter().map(|name| name.to_string_lossy()).collect();
    names.join(", ")
}

#[cfg(test)]
mod tests {
    use std::io;

    use super::*;
    use crate::files::{Edit, MemoryFiles, WriteFiles};
    use crate::logging::Log;
    use crate::programs::{Call, Finished, RunPrograms};
    use crate::services::host::MemoryHost;
    use crate::trace::NoTrace;

    /// Ports that fail the test when a write or a program is asked of them.
    struct Untouched;

    impl WriteFiles for Untouched {
        fn symlink(&self, _: &Path, _: &Path) -> io::Result<()> {
            unreachable!()
        }
        fn rename(&self, _: &Path, _: &Path) -> io::Result<()> {
            unreachable!()
        }
        fn rename_new(&self, _: &Path, _: &Path) -> io::Result<()> {
            unreachable!()
        }
        fn exchange(&self, _: &Path, _: &Path) -> io::Result<()> {
            unreachable!()
        }
        fn copy_tree(&self, _: &Path, _: &Path) -> io::Result<()> {
            unreachable!()
        }
        fn replace(&self, _: &Path, _: Option<u32>, _: &[u8]) -> io::Result<()> {
            unreachable!()
        }
        fn writable_mode(&self, _: &Path) -> io::Result<u32> {
            unreachable!()
        }
        fn create_dir_all(&self, path: &Path) -> io::Result<()> {
            panic!("created {}", path.display())
        }

        fn remove(&self, path: &Path) -> io::Result<()> {
            panic!("removed {}", path.display())
        }

        fn remove_empty_dir(&self, path: &Path) -> io::Result<()> {
            panic!("removed {}", path.display())
        }

        fn update(&self, path: &Path, _: &mut Edit<'_>) -> io::Result<bool> {
            panic!("wrote {}", path.display())
        }
    }

    impl RunPrograms for Untouched {
        fn run(&self, _: &Call<'_>) -> io::Result<Finished> {
            panic!("started a program")
        }
    }

    #[test]
    fn globs_that_match_nothing_answer_no_match_with_every_pattern_and_ask_nothing() {
        let files = MemoryFiles::default()
            .with("/ws/.winter/config.toml", b"")
            .dir("/ws/alpha");
        let ports = Ports {
            files: &files,
            writer: &Untouched,
            programs: &Untouched,
            tracer: &NoTrace,
        };
        let mut err = Vec::new();
        let mut diagnostics = Diagnostics {
            err: &mut err,
            log: Log::DEFAULT,
        };
        let patterns = ["zz*".to_owned(), "y?".to_owned()];
        let options = Options {
            force: false,
            dry_run: false,
            strict: false,
            provision_teardown: true,
        };

        let destroyed = run(
            &ports,
            &MemoryHost::default(),
            &Interrupts::new(),
            &ProcessEnv::from_vars([]),
            &mut diagnostics,
            Path::new("/ws"),
            &patterns,
            options,
            &mut |names| panic!("asked about {names:?}"),
            &mut |event, _| panic!("emitted {event:?}"),
        );

        assert!(
            matches!(
                &destroyed,
                Ok(Destroyed::NoMatch { line }) if line == "No environments matched: zz* y?"
            ),
            "{destroyed:?}"
        );
    }
}
