//! The creation and reconciliation of feature environments: the environment's index, its directory and
//! self-exclude block, and one worktree per project, run on reconciliation's scheduler. With them, the discovery of
//! the environments that exist and the reconciliation of the workspace with every one of them.

use std::collections::BTreeSet;
use std::path::Path;

use crate::bootstrap::{
    self, Action, BootstrapError, Emit, InitError, InitEvent, InitSink, Message,
};
use crate::config_load;
use crate::config_model::{Workspace, WorkspaceConfig};
use crate::diagnostics::{self, Diagnostics, Record};
use crate::env_index::{self, Allocation};
use crate::env_name::{self, Reserved};
use crate::git::{self, GitFailure};
use crate::hooks::{self, Phase, Scope};
use crate::logging::Level;
use crate::nested::Nesting;
use crate::pins::repin::RunEnd;
use crate::ports::Ports;
use crate::process::{Homes, ProcessEnv};
use crate::scope_env::WORKSPACE_SCOPE;
use crate::state_registry;
use crate::termination::{
    ConfigError, EnvNameError, InternalError, RepoError, RepoMessage, Termination,
};
use crate::workspace_files::{PROJECTS_DIR, STATE_FILE};

pub(crate) mod worktree;

/// The origin of the records of the registry findings.
const FINDINGS_ORIGIN: &str = "env_index";
/// The origin of the records of the registrations that discovery skips.
const DISCOVERY_ORIGIN: &str = "env_create";

/// A failure that ends the run before an environment's target begins.
#[derive(Debug, thiserror::Error)]
pub(crate) enum EnvInitError {
    #[error("{0}")]
    Config(#[source] Box<ConfigError>),
    #[error("{0}")]
    EnvName(#[source] EnvNameError),
    /// The name is that of the workspace service scope, which as a target has a refusal of its own.
    #[error("{0}")]
    Refused(#[source] BootstrapError),
    /// A git call of discovery failed.
    #[error("{0}")]
    Repo(#[source] Box<RepoError>),
    #[error("{0}")]
    Internal(#[source] Box<InternalError>),
}

impl From<GitFailure> for EnvInitError {
    fn from(failure: GitFailure) -> Self {
        match failure {
            GitFailure::Repo(error) => Self::Repo(error),
            GitFailure::Internal(error) => Self::Internal(error),
        }
    }
}

impl From<InitError> for EnvInitError {
    fn from(error: InitError) -> Self {
        match error {
            InitError::Config(error) => Self::Config(error),
            InitError::Internal(error) => Self::Internal(error),
        }
    }
}

fn config_error(error: ConfigError) -> EnvInitError {
    EnvInitError::Config(Box::new(error))
}

/// Creates or reconciles the environment `name` of the workspace found from `start`.
///
/// The workspace service scope is refused before anything is read. Then the configuration is loaded, the name
/// checked, and the env index registry read, each before any git call or write.
pub(crate) fn init_env(
    ports: &Ports<'_>,
    env: &ProcessEnv,
    diagnostics: &mut Diagnostics<'_>,
    start: &Path,
    name: &str,
    sink: &mut InitSink<'_>,
) -> Result<RunEnd, EnvInitError> {
    if name == WORKSPACE_SCOPE {
        return Err(EnvInitError::Refused(BootstrapError::WorkspaceTarget));
    }
    let workspace = config_load::load(ports.files, start).map_err(config_error)?;
    env_name::check(name, &Reserved::of(&workspace.config)).map_err(EnvInitError::EnvName)?;
    state_registry::read(ports.files, &workspace.root).map_err(config_error)?;
    Ok(reconcile_env(
        ports,
        env,
        diagnostics,
        &workspace,
        name,
        sink,
    ))
}

/// Reconciles the workspace found from `start`, and then every environment [`discover`] finds in it.
///
/// The configuration is loaded and the env index registry read before the workspace is reconciled. One warning for
/// each finding on the registry follows the workspace part. Every environment found is attempted, whatever the
/// workspace part or an earlier environment reported, and the run succeeds when all of them did. A sink that
/// refuses an event stops the run with the ending it gave.
pub(crate) fn init_all(
    ports: &Ports<'_>,
    env: &ProcessEnv,
    homes: &Homes,
    diagnostics: &mut Diagnostics<'_>,
    start: &Path,
    sink: &mut InitSink<'_>,
) -> Result<RunEnd, EnvInitError> {
    let workspace = config_load::load(ports.files, start).map_err(config_error)?;
    let registry =
        state_registry::read_in_order(ports.files, &workspace.root).map_err(config_error)?;
    let mut success = match bootstrap::reconcile(ports, env, homes, diagnostics, start, sink)? {
        RunEnd::Completed { success } => success,
        stopped @ RunEnd::Stopped(_) => return Ok(stopped),
    };
    warn_findings(diagnostics, &workspace.config, &registry);
    for name in discover(ports, diagnostics, &workspace)? {
        match reconcile_env(ports, env, diagnostics, &workspace, &name, sink) {
            RunEnd::Completed {
                success: reconciled,
            } => success &= reconciled,
            stopped @ RunEnd::Stopped(_) => return Ok(stopped),
        }
    }
    Ok(RunEnd::Completed { success })
}

/// Writes one warning for each finding on the env index registry, whose entries are in file order.
pub(crate) fn warn_findings(
    diagnostics: &mut Diagnostics<'_>,
    config: &WorkspaceConfig,
    registry: &[(String, i64)],
) {
    let slots = env_index::saturating_u32(config.ports.envs_per_workspace);
    for finding in env_index::findings(&config.ports.env_aliases, slots, registry) {
        warn(diagnostics, FINDINGS_ORIGIN, &finding.to_string());
    }
}

fn warn(diagnostics: &mut Diagnostics<'_>, origin: &str, message: &str) {
    diagnostics::record(
        diagnostics.err,
        diagnostics.log,
        &Record {
            level: Level::Warning,
            origin,
            message,
            only_when_switched: false,
        },
    );
}

/// The names, sorted and without repeats, of the environments that hold a worktree registered in the source
/// checkout of the first project. Without a project or that checkout there is none.
///
/// A registration counts when it lies two levels below the root, as `<root>/<env>/<dir>`. One whose environment
/// directory is gone, or whose name addresses no environment, is warned about and skipped. Nothing is created,
/// recorded, or removed.
pub(crate) fn discover(
    ports: &Ports<'_>,
    diagnostics: &mut Diagnostics<'_>,
    workspace: &Workspace,
) -> Result<Vec<String>, GitFailure> {
    let Some(project) = workspace.config.project_repositories.first() else {
        return Ok(Vec::new());
    };
    let repo = &project.common.name;
    let source = workspace.root.join(PROJECTS_DIR).join(repo);
    if !ports.files.exists(&source) {
        return Ok(Vec::new());
    }
    let root = ports.files.resolve(&workspace.root);
    let own = ports.files.resolve(&source);
    let reserved = Reserved::of(&workspace.config);
    let mut names = BTreeSet::new();
    for path in git::worktree_list(ports.programs, ports.tracer, repo, &source)? {
        let resolved = ports.files.resolve(&path);
        if resolved == own {
            continue;
        }
        let Some(directory) = resolved.parent() else {
            continue;
        };
        if directory
            .parent()
            .is_none_or(|above| ports.files.resolve(above) != root)
        {
            continue;
        }
        let Some(name) = directory.file_name() else {
            continue;
        };
        // A name that is not text addresses no environment, and its lossy form would address another.
        let Some(name) = name.to_str() else {
            let message = format!(
                "worktree registration {} names an env whose name is not UTF-8: skipped",
                path.display()
            );
            warn(diagnostics, DISCOVERY_ORIGIN, &message);
            continue;
        };
        if !ports.files.is_dir(directory) {
            let message = format!(
                "worktree registration {} names env {name}, whose directory is gone: not recreated",
                path.display()
            );
            warn(diagnostics, DISCOVERY_ORIGIN, &message);
        } else if let Err(fault) = env_name::check(name, &reserved) {
            warn(diagnostics, DISCOVERY_ORIGIN, &fault.to_string());
        } else {
            names.insert(name.to_owned());
        }
    }
    Ok(names.into_iter().collect())
}

/// Reconciles the environment `name`, which has passed [`env_name::check`], as one target.
///
/// It has no failure of its own: every fault is an event of the target. A sink that refuses an event stops the
/// run with the ending it gave. Nothing already recorded or created is rolled back.
pub(crate) fn reconcile_env(
    ports: &Ports<'_>,
    env: &ProcessEnv,
    diagnostics: &mut Diagnostics<'_>,
    workspace: &Workspace,
    name: &str,
    sink: &mut InitSink<'_>,
) -> RunEnd {
    let mut emit = |event: InitEvent| sink(&event, diagnostics);
    match target(ports, env, workspace, name, &mut emit) {
        Ok(success) => RunEnd::Completed { success },
        Err(ending) => RunEnd::Stopped(ending),
    }
}

fn target(
    ports: &Ports<'_>,
    env: &ProcessEnv,
    workspace: &Workspace,
    name: &str,
    emit: &mut Emit<'_>,
) -> Result<bool, Termination> {
    emit(InitEvent::TargetStarted {
        target: name.to_owned(),
    })?;
    let success = steps(ports, env, workspace, name, emit)?;
    emit(InitEvent::TargetCompleted {
        target: name.to_owned(),
        success,
    })?;
    Ok(success)
}

/// The steps of the target, in order, and whether all of them succeeded. A failed allocation or directory
/// leaves nothing for a later step to work in; any later failure leaves the steps after it, the environment's
/// hook last among them, to run.
fn steps(
    ports: &Ports<'_>,
    env: &ProcessEnv,
    workspace: &Workspace,
    name: &str,
    emit: &mut Emit<'_>,
) -> Result<bool, Termination> {
    let root = &workspace.root;
    let Some(index) = allocate(ports, workspace, name, emit)? else {
        return Ok(false);
    };
    if let Err(cause) = ports.writer.create_dir_all(&root.join(name)) {
        emit(InitEvent::TargetError {
            target: name.to_owned(),
            error: cause.to_string(),
        })?;
        return Ok(false);
    }
    let block = format!("winter-dir/{name}");
    let line = format!("/{name}/");
    let mut success = bootstrap::block(ports, root, &block, &[line], true, emit)?;

    let mut ready = Vec::new();
    for project in &workspace.config.project_repositories {
        let repo = &project.common.name;
        let source = root.join(PROJECTS_DIR).join(repo);
        if ports.files.exists(&source) {
            ready.push(worktree::EnvWorktree {
                project,
                source,
                location: root.join(name).join(repo),
                env: name,
                inferred: None,
            });
        } else {
            let message = RepoMessage::SourceCheckoutMissing {
                name: repo.clone(),
                path: source,
            };
            bootstrap::error(emit, repo, message.to_string())?;
            success = false;
        }
    }

    // Read before any worktree of this run is made, so that none of them votes. Only a worktree of the project
    // has a say: git answers for anything else at the location from a repository that encloses it, and its
    // upstream would be written to the other projects. The location step refuses what is no worktree.
    let mut upstreams = Vec::new();
    for w in &ready {
        if w.project.pinned {
            continue;
        }
        match upstream(ports, root, w) {
            Ok(upstream) => upstreams.extend(upstream),
            Err(cause) => {
                bootstrap::error(emit, &w.project.common.name, bootstrap::git_text(cause))?;
                success = false;
            }
        }
    }
    upstreams.sort();
    upstreams.dedup();
    if let [inferred] = upstreams.as_slice() {
        for w in &mut ready {
            w.inferred = Some(inferred);
        }
    }

    // One value for the target, so that a root verified once is not read again.
    let nesting = Nesting::new(ports, env, root);
    success &= bootstrap::schedule(ready.len(), emit, &|index, send| {
        let w = &ready[index];
        worktree::run(ports, env, workspace, w, &nesting, &mut |event| {
            // A refused send means the receiver stopped: the run ends with the sink's own failure.
            let _ = send.send(Message::Event(event));
        })
    })?;
    success &= hooks::dispatch(
        ports,
        env,
        workspace,
        Phase::OnEnvInit,
        Scope::Env { name, index },
        emit,
    )?;
    Ok(success)
}

/// What the existing worktree of `w` tracks; `None` when there is no worktree of the project at the location.
fn upstream(
    ports: &Ports<'_>,
    root: &Path,
    w: &worktree::EnvWorktree<'_>,
) -> Result<Option<String>, GitFailure> {
    if !worktree::belongs(ports, root, w)? {
        return Ok(None);
    }
    let repo = &w.project.common.name;
    worktree::tracking(ports.programs, ports.tracer, repo, &w.location)
}

/// Records the environment's index, reporting an alias that moves before the state file changes, and answers the
/// index recorded, or `None` when none is.
fn allocate(
    ports: &Ports<'_>,
    workspace: &Workspace,
    name: &str,
    emit: &mut Emit<'_>,
) -> Result<Option<i64>, Termination> {
    let root = &workspace.root;
    let allocation = &workspace.config.ports;
    // The callback cannot fail: a refusal of the sink is kept until the allocation returns.
    let mut refused = None;
    let allocated = state_registry::allocate(
        ports.writer,
        root,
        name,
        &allocation.env_aliases,
        env_index::saturating_u32(allocation.envs_per_workspace),
        &mut |from, to| {
            refused = emit(InitEvent::RepoAction {
                repo: name.to_owned(),
                location: root.join(STATE_FILE).display().to_string(),
                action: Action::IndexMoved,
                detail: format!("{from} -> {to}"),
            })
            .err();
        },
    );
    if let Some(ending) = refused {
        return Err(ending);
    }
    match allocated {
        Ok(
            Allocation::Recorded { index }
            | Allocation::New { index }
            | Allocation::Moved { to: index, .. },
        ) => Ok(Some(index)),
        Err(cause) => {
            emit(InitEvent::TargetError {
                target: name.to_owned(),
                error: cause.to_string(),
            })?;
            Ok(None)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::sync::{Condvar, Mutex};
    use std::time::Duration;

    use super::*;
    use crate::files::{Edit, MemoryFiles, WriteFiles};
    use crate::logging::Log;
    use crate::programs::{Call, Exit, Finished, RunPrograms, StreamError};
    use crate::trace::NoTrace;

    /// Takes every write and keeps none; an update is given a missing file.
    struct Writer;
    impl WriteFiles for Writer {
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
        fn create_dir_all(&self, _: &Path) -> io::Result<()> {
            Ok(())
        }
        fn remove(&self, _: &Path) -> io::Result<()> {
            unreachable!()
        }
        fn remove_empty_dir(&self, _: &Path) -> io::Result<()> {
            unreachable!()
        }
        fn update(&self, _: &Path, edit: &mut Edit<'_>) -> io::Result<bool> {
            Ok(edit(None).is_some())
        }
    }

    #[derive(Default)]
    struct Activity {
        active: usize,
        maximum: usize,
        started: usize,
        released: bool,
    }

    /// A git that adds any worktree and finds it on `alpha`, and a shell that holds each command until the
    /// first four have started. The command of `repo0` fails.
    #[derive(Default)]
    struct Recording {
        activity: Mutex<Activity>,
        changed: Condvar,
    }

    impl RunPrograms for Recording {
        fn run(&self, call: &Call<'_>) -> io::Result<Finished> {
            let (code, stdout): (i32, &[u8]) = match call.args[0].to_str() {
                Some("show-ref") => (1, b""),
                Some("symbolic-ref") => (0, b"refs/heads/alpha\n"),
                _ => (0, b""),
            };
            Ok(Finished {
                exit: Exit::Code(code),
                stdout: stdout.to_vec(),
                stderr: Vec::new(),
            })
        }

        fn stream(
            &self,
            call: &Call<'_>,
            line: &mut dyn FnMut(&[u8]),
        ) -> Result<Exit, StreamError> {
            {
                let mut state = self.activity.lock().expect("activity");
                state.active += 1;
                state.started += 1;
                state.maximum = state.maximum.max(state.active);
                self.changed.notify_all();
            }
            line(b"ready");
            let mut state = self.activity.lock().expect("activity");
            while !state.released {
                state = self.changed.wait(state).expect("release");
            }
            state.active -= 1;
            Ok(Exit::Code(i32::from(call.cwd.ends_with("repo0"))))
        }
    }

    impl Recording {
        fn release_first_batch(&self) {
            let state = self.activity.lock().expect("activity");
            // A broken admission limit fails within a bound rather than hanging the test suite.
            let (mut state, timeout) = self
                .changed
                .wait_timeout_while(state, Duration::from_secs(5), |state| state.started < 4)
                .expect("first batch");
            state.released = true;
            self.changed.notify_all();
            assert!(!timeout.timed_out(), "four workers must reach the barrier");
        }
    }

    #[test]
    fn four_projects_run_at_once_in_order_and_one_failure_stops_no_other() {
        let names: Vec<_> = (0..9).map(|i| format!("repo{i}")).collect();
        let config: String = names
            .iter()
            .map(|name| format!("[[project_repository]]\nname = '{name}'\ncmd = ['setup']\n"))
            .collect();
        let files = names.iter().fold(
            MemoryFiles::default().with("/ws/.winter/config.toml", config.as_bytes()),
            |files, name| files.dir(&format!("/ws/projects/{name}")),
        );
        let workspace = config_load::load(&files, Path::new("/ws")).expect("a configuration");
        let programs = Recording::default();
        let ports = Ports {
            files: &files,
            writer: &Writer,
            programs: &programs,
            tracer: &NoTrace,
        };
        let mut err = Vec::new();
        let mut diagnostics = Diagnostics {
            err: &mut err,
            log: Log::DEFAULT,
        };
        let mut events = Vec::new();
        let mut released = false;

        let ended = reconcile_env(
            &ports,
            &ProcessEnv::from_vars([]),
            &mut diagnostics,
            &workspace,
            "alpha",
            &mut |event, _| {
                if matches!(event, InitEvent::CmdOutputLine { .. }) && !released {
                    programs.release_first_batch();
                    released = true;
                }
                events.push(event.clone());
                Ok(())
            },
        );

        assert!(
            matches!(ended, RunEnd::Completed { success: false }),
            "{events:?}"
        );
        let state = programs.activity.lock().expect("activity");
        assert_eq!(state.maximum, 4, "bounded repository fan-out");
        assert_eq!(state.started, 9);
        for name in &names {
            let rows: Vec<_> = events
                .iter()
                .filter(|event| match event {
                    InitEvent::RepoAction { repo, .. }
                    | InitEvent::RepoError { repo, .. }
                    | InitEvent::CmdStarted { repo, .. }
                    | InitEvent::CmdOutputLine { repo, .. }
                    | InitEvent::CmdCompleted { repo, .. } => repo == name,
                    _ => false,
                })
                .collect();
            let returncode = i32::from(name == "repo0");
            assert!(
                matches!(
                    rows.as_slice(),
                    [
                        InitEvent::RepoAction {
                            action: Action::WorktreeCreated,
                            ..
                        },
                        InitEvent::CmdStarted { .. },
                        InitEvent::CmdOutputLine { .. },
                        InitEvent::CmdCompleted { returncode: ended, .. },
                        errors @ ..
                    ] if *ended == returncode && errors.len() == returncode as usize
                ),
                "{rows:?}"
            );
        }
    }
}
