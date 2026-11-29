//! The refresh of source checkouts: the entry `ws fetch` calls, the refresh of one project through its source
//! checkout, and the read of what a checkout tracks. It also owns what `ws merge` and `ws push` share with
//! `ws fetch`: the start of a run, and the refusal of a checkout git does not take for its own work tree.
//!
//! A refresh fetches `origin` and fast-forwards a source checkout that is on its main branch. No feature
//! worktree and no standalone is moved.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use crate::config_load;
use crate::config_model::Workspace;
use crate::diagnostics::{self, Diagnostics, Record};
use crate::drift;
use crate::env_selection::EnvRule;
use crate::fan_out::{Group, Message, REMOTE_TASKS, fan_out};
use crate::files::ReadFiles;
use crate::git::{self, GitFailure};
use crate::logging::Level;
use crate::pins::outcome::rendered;
use crate::pins::repin::RunEnd;
use crate::ports::Ports;
use crate::process::ProcessEnv;
use crate::state_registry;
use crate::targets::{self, Missing, Pattern, SelectError, Selected};
use crate::termination::{
    ConfigError, EnvNameError, GitOperation, InternalError, RepoError, RepoMessage, SelectionError,
    Termination,
};
use crate::workspace_files::{PROJECTS_DIR, location};

/// The module a record of a refresh names as its origin.
const ORIGIN: &str = "refresh";

/// The repositories a command reaches: the project repositories through patterns, the standalones, or both.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Scope {
    /// The default.
    Project,
    /// `--standalone`.
    Standalone,
    /// `--all`.
    All,
}

/// A combination of patterns and scope options that is refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ScopeError {
    #[error("PATTERNS cannot be combined with --standalone")]
    PatternsWithStandalone,
    #[error("--standalone and --all are mutually exclusive")]
    StandaloneWithAll,
}

impl Scope {
    /// The scope of `--standalone` and `--all`, given whether any pattern was. The refusal of patterns with
    /// `--standalone` comes first.
    pub(crate) fn of(patterns: bool, standalone: bool, all: bool) -> Result<Self, ScopeError> {
        match (standalone, all) {
            (true, _) if patterns => Err(ScopeError::PatternsWithStandalone),
            (true, true) => Err(ScopeError::StandaloneWithAll),
            (true, false) => Ok(Self::Standalone),
            (false, true) => Ok(Self::All),
            (false, false) => Ok(Self::Project),
        }
    }
}

/// The tracking operand of the active branch at `path`, a checkout of the repository `repo`, with no commit
/// check: `<remote>/<merge less a leading refs/heads/>` of the branch's `remote` and `merge`; `None` when `HEAD`
/// is detached or either is unset.
pub fn tracking_operand(
    ports: &Ports<'_>,
    repo: &str,
    path: &Path,
) -> Result<Option<String>, GitFailure> {
    git::tracking(ports.programs, ports.tracer, repo, path)
}

/// The refresh of one project through its source checkout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SourceSync {
    /// How far the main branch of the source checkout moved; 0 when it was skipped or level.
    pub commits: u64,
    /// The checkout is not on its main branch: it was fetched and not fast-forwarded.
    pub warning: Option<String>,
}

/// Fetches `origin` into the source checkout `source` of the project `repo`, then fast-forwards it to
/// `origin/<main_branch>` when it is on `main_branch`.
///
/// A source checkout that is missing or is no repository, a failed fetch, and a fast-forward git refuses are repo
/// errors. A count of the new commits that cannot be taken is a warning and counts 0. No worktree is touched.
pub(crate) fn source_sync(
    ports: &Ports<'_>,
    env: &ProcessEnv,
    diagnostics: &mut Diagnostics<'_>,
    repo: &str,
    source: &Path,
    main_branch: &str,
) -> Result<SourceSync, GitFailure> {
    let (programs, tracer) = (ports.programs, ports.tracer);
    if !ports.files.exists(source) {
        return Err(refusal(RepoMessage::SourceCheckoutMissing {
            name: repo.to_owned(),
            path: source.to_path_buf(),
        }));
    }
    check_checkout(ports, repo, source)?;
    git::fetch(programs, tracer, env, diagnostics, repo, source)?;

    let operation = GitOperation::Tracking;
    let head = git::symbolic_head(programs, tracer, repo, source, operation)?;
    if head
        .as_deref()
        .is_none_or(|branch| branch.as_encoded_bytes() != main_branch.as_bytes())
    {
        let on = head.map_or_else(
            || "a detached HEAD".to_owned(),
            |branch| format!("branch '{}'", branch.to_string_lossy()),
        );
        return Ok(SourceSync {
            commits: 0,
            warning: Some(format!(
                "source checkout is on {on}, not main_branch '{main_branch}'; \
                 fetched origin but did not fast-forward"
            )),
        });
    }

    let before = git::head(programs, tracer, repo, source)?;
    let target = format!("origin/{main_branch}");
    let operation = GitOperation::SourceSync;
    git::fast_forward(programs, tracer, repo, source, &target, operation)?;
    let commits = match git::source_commits_since(programs, tracer, repo, source, &before) {
        Ok(commits) => commits,
        Err(GitFailure::Repo(error)) => {
            diagnostics::record(
                diagnostics.err,
                diagnostics.log,
                &Record {
                    level: Level::Warning,
                    origin: ORIGIN,
                    message: &format!(
                        "could not count the new commits of {repo}: {}",
                        rendered(&error)
                    ),
                    only_when_switched: false,
                },
            );
            0
        }
        Err(failure) => return Err(failure),
    };
    Ok(SourceSync {
        commits,
        warning: None,
    })
}

/// Refuses a checkout that git does not take for the top of a work tree of its own. Git started in a directory it
/// does not accept as a repository searches the directories above it, and would fetch into, push from,
/// fast-forward, or merge into the repository that encloses the checkout; so git is asked which work tree it would
/// act on.
pub(crate) fn check_checkout(ports: &Ports<'_>, repo: &str, path: &Path) -> Result<(), GitFailure> {
    let message = RepoMessage::CheckoutNotARepository {
        name: repo.to_owned(),
        path: path.to_path_buf(),
    };
    // A program cannot be started in what is no directory.
    if !ports.files.is_dir(path) {
        return Err(refusal(message));
    }
    let probe = git::probe_toplevel(ports.programs, ports.tracer, repo, path)?;
    match probe.answer {
        Some(top) if top == ports.files.resolve(path) => Ok(()),
        Some(_) => Err(refusal(message)),
        // The details of the call say why git would not answer.
        None => Err(GitFailure::Repo(Box::new(RepoError {
            message,
            ..*probe.call
        }))),
    }
}

/// A repo error that no call of git carries.
fn refusal(message: RepoMessage) -> GitFailure {
    GitFailure::Repo(Box::new(RepoError {
        message,
        program: None,
        subcommand: None,
        args: Vec::new(),
        cwd: None,
        exit: None,
        stderr: None,
    }))
}

/// What a repository of a run is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Label {
    Project,
    Standalone,
}

impl Label {
    /// The name in an event and a row.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Project => "project",
            Self::Standalone => "standalone",
        }
    }
}

/// What a fetch reports as it is reached.
#[derive(Debug)]
pub(crate) enum FetchEvent {
    /// The matched worktrees and the standalones that are not there, each already warned. Sent before
    /// `Started`, and also when nothing is left to fetch.
    TargetsMissing {
        worktrees: Vec<(Selected, Missing)>,
        standalones: Vec<(String, Missing)>,
    },
    Started,
    /// One repository, as it finishes. The commits of a standalone are always 0.
    Fetched {
        scope: Label,
        repo: String,
        result: Result<SourceSync, Box<RepoError>>,
    },
    Completed {
        success: bool,
    },
}

/// The command's sink, called once per event as it is reached, with the diagnostics of the entry so that a row
/// that belongs on stderr can be written. An `Err` stops the run.
pub(crate) type FetchSink<'s> =
    dyn FnMut(&FetchEvent, &mut Diagnostics<'_>) -> Result<(), Termination> + 's;

/// Why no repository was fetched, or why the run could not go on.
#[derive(Debug, thiserror::Error)]
pub(crate) enum RefreshError {
    #[error(transparent)]
    Config(Box<ConfigError>),
    #[error(transparent)]
    EnvName(EnvNameError),
    #[error(transparent)]
    Selection(SelectionError),
    #[error(transparent)]
    Internal(Box<InternalError>),
}

impl From<ConfigError> for RefreshError {
    fn from(error: ConfigError) -> Self {
        Self::Config(Box::new(error))
    }
}

impl From<InternalError> for RefreshError {
    fn from(error: InternalError) -> Self {
        Self::Internal(Box::new(error))
    }
}

impl From<SelectError> for RefreshError {
    fn from(error: SelectError) -> Self {
        match error {
            SelectError::EnvName(error) => Self::EnvName(error),
            SelectError::Selection(error) => Self::Selection(error),
            SelectError::Internal(error) => error.into(),
        }
    }
}

/// One repository to fetch.
enum Task {
    Project {
        repo: String,
        source: PathBuf,
        main_branch: String,
    },
    Standalone {
        name: String,
        path: PathBuf,
    },
}

impl Task {
    fn label(&self) -> (Label, &str) {
        match self {
            Self::Project { repo, .. } => (Label::Project, repo),
            Self::Standalone { name, .. } => (Label::Standalone, name),
        }
    }
}

/// What a command of a [`Scope`] reaches in the workspace it loaded.
pub(crate) struct Reach {
    pub workspace: Workspace,
    /// The selected worktrees that are there, those of an environment next to each other.
    pub worktrees: Vec<Selected>,
    pub missing_worktrees: Vec<(Selected, Missing)>,
    /// The name and path of each standalone that is there.
    pub standalones: Vec<(String, PathBuf)>,
    pub missing_standalones: Vec<(String, Missing)>,
}

/// The start `ws fetch`, `ws merge`, and `ws push` share: loads the workspace of `start`, writes the drift notice,
/// selects the worktrees of `patterns` among the environments present, every one when there is no pattern, and
/// finds the standalones, each as `scope` says. A missing target is warned. The failure is that of the caller's
/// entry.
pub(crate) fn reach<E>(
    files: &dyn ReadFiles,
    diagnostics: &mut Diagnostics<'_>,
    start: &Path,
    patterns: &[Pattern],
    scope: Scope,
) -> Result<Reach, E>
where
    E: From<ConfigError> + From<InternalError> + From<SelectError>,
{
    let workspace = config_load::load(files, start)?;
    let root = &workspace.root;
    let config = &workspace.config;
    let drift = drift::detect(files, root, &config.project_repositories)?;
    if let Some(line) = drift::notice_line(&drift) {
        diagnostics::notice(diagnostics.err, &line);
    }

    let (mut worktrees, mut missing_worktrees) = (Vec::new(), Vec::new());
    if scope != Scope::Standalone {
        let registry = state_registry::read_in_order(files, root)?;
        let selection = targets::select(
            files,
            diagnostics,
            root,
            config,
            &registry,
            &targets::or_every(patterns),
            EnvRule::Present,
        )?;
        worktrees = selection.worktrees;
        missing_worktrees = selection.missing;
    }
    let (mut standalones, mut missing_standalones) = (Vec::new(), Vec::new());
    if scope != Scope::Project {
        let found = targets::standalones(files, diagnostics, root, config);
        standalones = found.present;
        missing_standalones = found.missing;
    }
    Ok(Reach {
        workspace,
        worktrees,
        missing_worktrees,
        standalones,
        missing_standalones,
    })
}

/// Refreshes, once each, the projects of the worktrees `patterns` select, every worktree when there is none, and
/// fetches the standalones, as `scope` says.
///
/// The drift notice of the workspace is written first. Repositories run at once, up to [`REMOTE_TASKS`], and are
/// reported in the order they finish; the failure of one stops no other. With nothing to fetch there is no
/// `Started` and no `Completed`. A git that cannot be started ends the run as that error once the others have
/// finished, with no completion event.
pub(crate) fn fetch(
    ports: &Ports<'_>,
    env: &ProcessEnv,
    diagnostics: &mut Diagnostics<'_>,
    start: &Path,
    patterns: &[Pattern],
    scope: Scope,
    sink: &mut FetchSink<'_>,
) -> Result<RunEnd, RefreshError> {
    let Reach {
        workspace,
        worktrees,
        missing_worktrees,
        standalones,
        missing_standalones,
    } = reach::<RefreshError>(ports.files, diagnostics, start, patterns, scope)?;
    let root = &workspace.root;

    let mut tasks = Vec::new();
    let mut seen = BTreeSet::new();
    for worktree in worktrees {
        if seen.insert(worktree.repo.clone()) {
            let relative = Path::new(PROJECTS_DIR).join(&worktree.repo);
            tasks.push(Task::Project {
                source: location(root, &relative),
                repo: worktree.repo,
                main_branch: worktree.main_branch,
            });
        }
    }
    tasks.extend(
        standalones
            .into_iter()
            .map(|(name, path)| Task::Standalone { name, path }),
    );

    if !missing_worktrees.is_empty() || !missing_standalones.is_empty() {
        let event = FetchEvent::TargetsMissing {
            worktrees: missing_worktrees,
            standalones: missing_standalones,
        };
        if let Err(termination) = sink(&event, diagnostics) {
            return Ok(RunEnd::Stopped(termination));
        }
    }
    if tasks.is_empty() {
        return Ok(RunEnd::Completed { success: true });
    }
    if let Err(termination) = sink(&FetchEvent::Started, diagnostics) {
        return Ok(RunEnd::Stopped(termination));
    }
    let success = match run(ports, env, diagnostics, tasks, sink) {
        Ok(success) => success?,
        Err(termination) => return Ok(RunEnd::Stopped(termination)),
    };
    match sink(&FetchEvent::Completed { success }, diagnostics) {
        Ok(()) => Ok(RunEnd::Completed { success }),
        Err(termination) => Ok(RunEnd::Stopped(termination)),
    }
}

/// Fetches `origin` into the standalone `name` at `path` and moves nothing.
fn fetch_standalone(
    ports: &Ports<'_>,
    env: &ProcessEnv,
    diagnostics: &mut Diagnostics<'_>,
    name: &str,
    path: &Path,
) -> Result<SourceSync, GitFailure> {
    check_checkout(ports, name, path)?;
    git::fetch(ports.programs, ports.tracer, env, diagnostics, name, path)?;
    Ok(SourceSync {
        commits: 0,
        warning: None,
    })
}

/// Fetches each of `tasks` as a group of its own and hands each result to `sink` on this thread. The outer
/// error is the ending the sink or a panic gave; the inner answer is whether every repository succeeded.
fn run(
    ports: &Ports<'_>,
    env: &ProcessEnv,
    diagnostics: &mut Diagnostics<'_>,
    tasks: Vec<Task>,
    sink: &mut FetchSink<'_>,
) -> Result<Result<bool, RefreshError>, Termination> {
    let labels: Vec<(Label, String)> = tasks
        .iter()
        .map(|task| {
            let (scope, repo) = task.label();
            (scope, repo.to_owned())
        })
        .collect();
    let groups = tasks
        .into_iter()
        .map(|task| Group {
            key: match &task {
                Task::Project { source: path, .. } | Task::Standalone { path, .. } => {
                    path.display().to_string()
                }
            },
            tasks: vec![task],
        })
        .collect();

    let log = diagnostics.log;
    let work = |task: &Task, told: &mut Diagnostics<'_>| {
        // The handle of a task carries the default log, not that of the invocation.
        let mut diagnostics = Diagnostics {
            err: &mut *told.err,
            log,
        };
        match task {
            Task::Project {
                repo,
                source,
                main_branch,
            } => source_sync(ports, env, &mut diagnostics, repo, source, main_branch),
            Task::Standalone { name, path } => {
                fetch_standalone(ports, env, &mut diagnostics, name, path)
            }
        }
    };
    let mut success = true;
    let results = fan_out(REMOTE_TASKS, groups, &work, &mut |message| {
        let (index, result) = match message {
            Message::Line(_, line) => {
                diagnostics::notice(diagnostics.err, line);
                return Ok(());
            }
            Message::Done(index, result) => (*index, result),
        };
        let result = match result {
            Ok(synced) => Ok(synced.clone()),
            Err(GitFailure::Repo(error)) => Err(error.clone()),
            // The run answers it once every task has finished.
            Err(GitFailure::Internal(_)) => return Ok(()),
        };
        success &= result.is_ok();
        let (scope, repo) = &labels[index];
        let event = FetchEvent::Fetched {
            scope: *scope,
            repo: repo.clone(),
            result,
        };
        sink(&event, diagnostics)
    })?;

    for result in results {
        if let Err(GitFailure::Internal(error)) = result {
            return Ok(Err(RefreshError::Internal(error)));
        }
    }
    Ok(Ok(success))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_option_gives_its_scope_and_patterns_go_with_all_and_with_neither() {
        for patterns in [false, true] {
            assert_eq!(Scope::of(patterns, false, false), Ok(Scope::Project));
            assert_eq!(Scope::of(patterns, false, true), Ok(Scope::All));
        }
        assert_eq!(Scope::of(false, true, false), Ok(Scope::Standalone));
    }

    #[test]
    fn patterns_with_standalone_are_refused_before_standalone_with_all() {
        assert_eq!(
            Scope::of(true, true, true),
            Err(ScopeError::PatternsWithStandalone)
        );
        assert_eq!(
            Scope::of(true, true, false),
            Err(ScopeError::PatternsWithStandalone)
        );
        assert_eq!(
            Scope::of(false, true, true),
            Err(ScopeError::StandaloneWithAll)
        );
        assert_eq!(
            ScopeError::PatternsWithStandalone.to_string(),
            "PATTERNS cannot be combined with --standalone"
        );
        assert_eq!(
            ScopeError::StandaloneWithAll.to_string(),
            "--standalone and --all are mutually exclusive"
        );
    }
}
