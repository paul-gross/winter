//! The refresh of source checkouts and what follows it: the entries `ws fetch` and `ws pull` call, the refresh
//! of one project through its source checkout, the read of what a checkout tracks, and the writing of a fetch's
//! events as `--json` lines or human rows. It also owns what `ws merge`, `ws pull`, and `ws push` share with
//! `ws fetch`: the start of a run, and the refusal of a checkout git does not take for its own work tree.
//!
//! A refresh fetches `origin` and fast-forwards a source checkout that is on its main branch. It moves no
//! feature worktree and no standalone; a pull then integrates each selected one.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::config_load;
use crate::config_model::{StandaloneRepository, Workspace};
use crate::diagnostics::{self, Diagnostics, Record};
use crate::drift;
use crate::env_selection::EnvRule;
use crate::fan_out::{Group, Message, REMOTE_TASKS, fan_out};
use crate::files::ReadFiles;
use crate::git::{self, GitFailure};
pub(crate) use crate::integration::{AutostashStep, Fallback};
use crate::integration::{Integrated, integrate};
use crate::logging::{Level, Log};
use crate::output;
use crate::pins::PinError;
use crate::pins::advance::{Advanced, IntegrateCheckout, Integration, PullMode, advance};
use crate::pins::outcome::{PinResult, rendered};
use crate::pins::repin::RunEnd;
use crate::ports::Ports;
use crate::process::ProcessEnv;
use crate::programs::RunPrograms;
use crate::state_registry;
use crate::targets::{self, Missing, Pattern, SelectError, Selected};
use crate::termination::{
    ConfigError, EnvNameError, GitOperation, InternalError, RepoError, RepoMessage, SelectionError,
    Termination,
};
use crate::trace::CommandTracer;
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

/// A combination of the integration modes of a pull that is refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum PullModeError {
    #[error("--ff-only, --merge, and --rebase are mutually exclusive")]
    MoreThanOne,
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
    tracking_operand_with(ports.programs, ports.tracer, repo, path)
}

/// [`tracking_operand`] over the programs and the tracer alone, for a caller that holds no [`Ports`].
pub(crate) fn tracking_operand_with(
    programs: &dyn RunPrograms,
    tracer: &dyn CommandTracer,
    repo: &str,
    path: &Path,
) -> Result<Option<String>, GitFailure> {
    git::tracking(programs, tracer, repo, path)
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

/// Why no repository was reached, or why the run could not go on.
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

/// Writes one event of a fetch as every command that runs one shows it: under `json` its lines through
/// `results`, and otherwise its row, through `results` or, for a row of stderr, as a notice.
pub(crate) fn write_event(
    results: &mut output::Results<'_>,
    diagnostics: &mut Diagnostics<'_>,
    json: bool,
    event: &FetchEvent,
) -> Result<(), Termination> {
    if json {
        for document in event_documents(event) {
            results.event(&document)?;
        }
        return Ok(());
    }
    match event_row(event) {
        Some(EventRow::Out(line)) => results.line(&line),
        Some(EventRow::Err(line)) => {
            diagnostics::notice(diagnostics.err, &line);
            Ok(())
        }
        None => Ok(()),
    }
}

/// The `--json` lines of one event.
fn event_documents(event: &FetchEvent) -> Vec<Value> {
    match event {
        FetchEvent::TargetsMissing {
            worktrees,
            standalones,
        } => targets::target_missing_events(worktrees, standalones),
        FetchEvent::Started => vec![json!({"type": "fetch_started"})],
        FetchEvent::Fetched {
            scope,
            repo,
            result,
        } => {
            let synced = result.as_ref().ok();
            vec![json!({
                "type": "repo_fetched",
                "scope": scope.name(),
                "repo": repo,
                "success": result.is_ok(),
                "commits": synced.map_or(0, |synced| synced.commits),
                "error": result.as_ref().err().map(|error| rendered(error)),
                "warning": synced.and_then(|synced| synced.warning.as_deref()),
            })]
        }
        FetchEvent::Completed { success } => {
            vec![json!({"type": "fetch_completed", "success": success})]
        }
    }
}

/// One human line of an event, and the stream it belongs on. Neither holds its last newline.
#[derive(Debug, PartialEq, Eq)]
enum EventRow {
    Out(String),
    Err(String),
}

/// The human line of one event; the missing targets have none, since each was already warned. The line of a
/// completion starts with a newline, which gives the blank line before it.
fn event_row(event: &FetchEvent) -> Option<EventRow> {
    Some(match event {
        FetchEvent::TargetsMissing { .. } => return None,
        FetchEvent::Started => EventRow::Out("→ fetching".to_owned()),
        FetchEvent::Fetched {
            scope,
            repo,
            result,
        } => fetched_row(*scope, repo, result),
        FetchEvent::Completed { success: true } => EventRow::Out("\n✓ fetch complete".to_owned()),
        FetchEvent::Completed { success: false } => {
            EventRow::Err("\n✗ fetch had errors".to_owned())
        }
    })
}

/// The line of one repository: its failure, else its warning, else the commits its main branch moved, else that
/// it is up to date.
fn fetched_row(scope: Label, repo: &str, result: &Result<SourceSync, Box<RepoError>>) -> EventRow {
    let prefix = format!("[{}/{repo}]", scope.name());
    match result {
        Err(error) => EventRow::Err(format!("{prefix} error: {}", rendered(error))),
        Ok(synced) => match &synced.warning {
            Some(warning) => EventRow::Err(format!("{prefix} warning: {warning}")),
            None if synced.commits > 0 => {
                EventRow::Out(format!("{prefix} ok (+{})", synced.commits))
            }
            None => EventRow::Out(format!("{prefix} up to date")),
        },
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

/// The start `ws fetch`, `ws merge`, `ws pull`, and `ws push` share: loads the workspace of `start`, writes the
/// drift notice, selects the worktrees of `patterns` among the environments present, every one when there is no
/// pattern, and finds the standalones, each as `scope` says. A missing target is warned. The failure is that of
/// the caller's entry.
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

/// How the pull of one target ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SyncResult {
    UpToDate,
    FastForwarded,
    Merged,
    Rebased,
    Diverged,
    /// There is nothing the checkout tracks, so nothing was integrated.
    NoUpstream,
    /// What a standalone's pin came to: held, re-pinned, or a pin error.
    Pin(PinResult),
    MissingRef,
    DirtyBlocked,
    AutostashFailed(AutostashStep),
    AbortFailed,
    /// A call of the target failed, a lock another process holds among the causes.
    Error,
}

impl SyncResult {
    /// The `result` of a `repo_synced` event.
    pub(crate) fn wire_name(self) -> &'static str {
        match self {
            Self::UpToDate => "up_to_date",
            Self::FastForwarded => "fast_forwarded",
            Self::Merged => "merged",
            Self::Rebased => "rebased",
            Self::Diverged => "diverged",
            Self::NoUpstream => "no_upstream",
            Self::Pin(pin) => pin.wire_name(),
            Self::MissingRef => "missing_ref",
            Self::DirtyBlocked => "dirty_blocked",
            Self::AutostashFailed(_) => "autostash_failed",
            Self::AbortFailed => "abort_failed",
            Self::Error => "error",
        }
    }

    /// Whether a target of this result fails the run. A worktree that tracks nothing does not; a standalone
    /// that tracks nothing does.
    fn fails(self, scope: Label) -> bool {
        match self {
            Self::UpToDate | Self::FastForwarded | Self::Merged | Self::Rebased => false,
            Self::NoUpstream => scope == Label::Standalone,
            Self::Pin(pin) => pin.failed(),
            Self::Diverged
            | Self::MissingRef
            | Self::DirtyBlocked
            | Self::AutostashFailed(_)
            | Self::AbortFailed
            | Self::Error => true,
        }
    }
}

/// What the pull of one target did.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Synced {
    /// Whether the target is a project's worktree or a standalone.
    pub label: Label,
    /// The env name, or `standalone`.
    pub scope: String,
    pub repo: String,
    pub result: SyncResult,
    /// The ref that was integrated; `None` when nothing was.
    pub upstream: Option<String>,
    pub commits: u64,
    pub ahead: u64,
    pub behind: u64,
    /// What a pin result carries; empty otherwise.
    pub pin_ref: String,
    /// Internal diagnostic detail, not part of the CLI event schema.
    pub detail: Option<SyncDetail>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum SyncDetail {
    Repo(Box<RepoError>),
    Other(String),
    DirtyPin,
}

impl Synced {
    /// A target that ended with `result` and integrated nothing; `env` is that of a worktree, `None` for a
    /// standalone.
    fn unmoved(env: Option<&str>, repo: &str, result: SyncResult) -> Self {
        let label = env.map_or(Label::Standalone, |_| Label::Project);
        Self {
            label,
            scope: env.unwrap_or(label.name()).to_owned(),
            repo: repo.to_owned(),
            result,
            upstream: None,
            commits: 0,
            ahead: 0,
            behind: 0,
            pin_ref: String::new(),
            detail: None,
        }
    }
}

/// What a pull reports as it is reached.
#[derive(Debug)]
pub(crate) enum PullEvent {
    /// As [`FetchEvent::TargetsMissing`].
    TargetsMissing {
        worktrees: Vec<(Selected, Missing)>,
        standalones: Vec<(String, Missing)>,
    },
    Started,
    /// The fetch of one repository failed. Its targets are still integrated, on the refs already local.
    RefreshFailed {
        scope: Label,
        repo: String,
        error: Box<RepoError>,
    },
    /// The source checkout of a project is not on its main branch.
    SourceWarning {
        repo: String,
        warning: String,
    },
    Synced(Synced),
    Completed {
        success: bool,
    },
}

/// The command's sink, as [`FetchSink`].
pub(crate) type PullSink<'s> =
    dyn FnMut(&PullEvent, &mut Diagnostics<'_>) -> Result<(), Termination> + 's;

/// One step of a pull: the refresh of a repository, or the integration of one target.
enum PullTask<'c> {
    Refresh {
        repo: String,
        source: PathBuf,
        main_branch: String,
    },
    Worktree(Selected),
    FetchStandalone {
        name: String,
        path: PathBuf,
    },
    Standalone {
        path: PathBuf,
        declared: &'c StandaloneRepository,
    },
}

/// What one step came to: the event it reports, if any, and the cause to write after the row of that event.
#[derive(Default)]
struct Step {
    event: Option<PullEvent>,
    cause: Option<String>,
}

impl Step {
    fn synced(synced: Synced) -> Self {
        Self {
            event: Some(PullEvent::Synced(synced)),
            cause: None,
        }
    }

    fn refresh_failed(scope: Label, repo: &str, error: Box<RepoError>) -> Self {
        Self {
            event: Some(PullEvent::RefreshFailed {
                scope,
                repo: repo.to_owned(),
                error,
            }),
            cause: None,
        }
    }
}

/// Refreshes each project of the worktrees `patterns` select once and each standalone of `scope`, then
/// integrates each selected checkout: a worktree onto its own upstream, a pinned worktree onto
/// `origin/<main_branch>`, a standalone without a ref onto its own upstream, and one with a ref as its pin
/// says. `fallback` is what is tried where a fast-forward is refused.
///
/// Repositories run at once, up to [`REMOTE_TASKS`]; the worktrees of one project run one after another, in
/// selection order, after its one refresh. A failed refresh is reported, fails the run, and stops no
/// integration. A call that fails ends its own target as [`SyncResult::Error`] and no other. A checkout git
/// does not take for a work tree of its own is never integrated. With nothing to pull there is no `Started` and
/// no `Completed`. A git that cannot be started ends the run as that error once the others have finished, with
/// no completion event.
#[allow(clippy::too_many_arguments)]
pub(crate) fn pull(
    ports: &Ports<'_>,
    env: &ProcessEnv,
    diagnostics: &mut Diagnostics<'_>,
    start: &Path,
    patterns: &[Pattern],
    scope: Scope,
    fallback: Fallback,
    autostash: bool,
    sink: &mut PullSink<'_>,
) -> Result<RunEnd, RefreshError> {
    let Reach {
        workspace,
        worktrees,
        missing_worktrees,
        standalones,
        missing_standalones,
    } = reach::<RefreshError>(ports.files, diagnostics, start, patterns, scope)?;
    let root = &workspace.root;
    let config = &workspace.config;

    let mut projects: Vec<Group<PullTask<'_>>> = Vec::new();
    let mut positions = BTreeMap::new();
    for worktree in worktrees {
        let position = *positions.entry(worktree.repo.clone()).or_insert_with(|| {
            let source = location(root, &Path::new(PROJECTS_DIR).join(&worktree.repo));
            projects.push(Group {
                key: source.display().to_string(),
                tasks: vec![PullTask::Refresh {
                    repo: worktree.repo.clone(),
                    source,
                    main_branch: worktree.main_branch.clone(),
                }],
            });
            projects.len() - 1
        });
        projects[position].tasks.push(PullTask::Worktree(worktree));
    }
    let mut groups = projects;
    for (name, path) in standalones {
        let declared = config
            .standalone_repositories
            .iter()
            .find(|repository| repository.common.name == name);
        let Some(declared) = declared else {
            return Err(InternalError::unexpected(format!(
                "no configuration of the standalone {name}"
            ))
            .into());
        };
        groups.push(Group {
            key: path.display().to_string(),
            tasks: vec![
                PullTask::FetchStandalone {
                    name,
                    path: path.clone(),
                },
                PullTask::Standalone { path, declared },
            ],
        });
    }

    if !missing_worktrees.is_empty() || !missing_standalones.is_empty() {
        let event = PullEvent::TargetsMissing {
            worktrees: missing_worktrees,
            standalones: missing_standalones,
        };
        if let Err(termination) = sink(&event, diagnostics) {
            return Ok(RunEnd::Stopped(termination));
        }
    }
    if groups.is_empty() {
        return Ok(RunEnd::Completed { success: true });
    }
    if let Err(termination) = sink(&PullEvent::Started, diagnostics) {
        return Ok(RunEnd::Stopped(termination));
    }
    let puller = Puller {
        ports,
        env,
        root,
        log: diagnostics.log,
        fallback,
        autostash,
    };
    let success = match puller.run(diagnostics, groups, sink) {
        Ok(success) => success?,
        Err(termination) => return Ok(RunEnd::Stopped(termination)),
    };
    match sink(&PullEvent::Completed { success }, diagnostics) {
        Ok(()) => Ok(RunEnd::Completed { success }),
        Err(termination) => Ok(RunEnd::Stopped(termination)),
    }
}

/// What every step of one pull shares.
struct Puller<'a> {
    ports: &'a Ports<'a>,
    env: &'a ProcessEnv,
    root: &'a Path,
    /// The log of the invocation, which the handle of a task does not carry.
    log: Log,
    fallback: Fallback,
    autostash: bool,
}

impl Puller<'_> {
    /// Runs `groups` and hands each event to `sink` on this thread. The outer error is the ending the sink or a
    /// panic gave; the inner answer is whether the run succeeded.
    fn run(
        &self,
        diagnostics: &mut Diagnostics<'_>,
        groups: Vec<Group<PullTask<'_>>>,
        sink: &mut PullSink<'_>,
    ) -> Result<Result<bool, RefreshError>, Termination> {
        let work = |task: &PullTask<'_>, told: &mut Diagnostics<'_>| {
            let mut diagnostics = Diagnostics {
                err: &mut *told.err,
                log: self.log,
            };
            self.step(&mut diagnostics, task)
        };
        let mut success = true;
        let results = fan_out(REMOTE_TASKS, groups, &work, &mut |message| {
            let step = match message {
                Message::Line(_, line) => {
                    diagnostics::notice(diagnostics.err, line);
                    return Ok(());
                }
                Message::Done(_, Ok(step)) => step,
                // The run answers it once every task has finished.
                Message::Done(_, Err(_)) => return Ok(()),
            };
            let Some(event) = &step.event else {
                return Ok(());
            };
            success &= match event {
                PullEvent::RefreshFailed { .. } => false,
                PullEvent::Synced(synced) => !synced.result.fails(synced.label),
                _ => true,
            };
            sink(event, diagnostics)?;
            if let Some(cause) = &step.cause {
                diagnostics::notice(diagnostics.err, cause);
            }
            Ok(())
        })?;

        for result in results {
            if let Err(error) = result {
                return Ok(Err(RefreshError::Internal(error)));
            }
        }
        Ok(Ok(success))
    }

    /// Runs one task. An error is a git that cannot be started, or another failure that ends the run.
    fn step(
        &self,
        diagnostics: &mut Diagnostics<'_>,
        task: &PullTask<'_>,
    ) -> Result<Step, Box<InternalError>> {
        match task {
            PullTask::Refresh {
                repo,
                source,
                main_branch,
            } => match source_sync(self.ports, self.env, diagnostics, repo, source, main_branch) {
                Ok(synced) => Ok(Step {
                    event: synced.warning.map(|warning| PullEvent::SourceWarning {
                        repo: repo.clone(),
                        warning,
                    }),
                    cause: None,
                }),
                Err(GitFailure::Repo(error)) => {
                    Ok(Step::refresh_failed(Label::Project, repo, error))
                }
                Err(GitFailure::Internal(error)) => Err(error),
            },
            PullTask::FetchStandalone { name, path } => {
                match fetch_standalone(self.ports, self.env, diagnostics, name, path) {
                    Ok(_) => Ok(Step::default()),
                    Err(GitFailure::Repo(error)) => {
                        Ok(Step::refresh_failed(Label::Standalone, name, error))
                    }
                    Err(GitFailure::Internal(error)) => Err(error),
                }
            }
            PullTask::Worktree(worktree) => match self.worktree(diagnostics, worktree) {
                Ok(step) => Ok(step),
                Err(failure) => failed(Some(&worktree.env), &worktree.repo, failure.into()),
            },
            PullTask::Standalone { path, declared } => {
                match self.standalone(diagnostics, path, declared) {
                    Ok(step) => Ok(step),
                    Err(error) => failed(None, &declared.common.name, error),
                }
            }
        }
    }

    /// Integrates one worktree onto the upstream it has now that its project is refreshed.
    fn worktree(
        &self,
        diagnostics: &mut Diagnostics<'_>,
        worktree: &Selected,
    ) -> Result<Step, GitFailure> {
        let Selected {
            env, repo, path, ..
        } = worktree;
        check_checkout(self.ports, repo, path)?;
        let upstream = if worktree.pinned {
            Some(format!("origin/{}", worktree.main_branch))
        } else {
            self.fetched_upstream(repo, path)?
        };
        let Some(upstream) = upstream else {
            return Ok(Step::synced(Synced::unmoved(
                Some(env),
                repo,
                SyncResult::NoUpstream,
            )));
        };
        let integrated = integrate(
            self.ports,
            diagnostics,
            repo,
            path,
            &upstream,
            self.fallback,
            self.autostash,
        )?;
        Ok(integrated_step(
            Some(env),
            repo,
            upstream,
            integrated.into(),
        ))
    }

    /// The tracking operand of the checkout, when it names a commit.
    fn fetched_upstream(&self, repo: &str, path: &Path) -> Result<Option<String>, GitFailure> {
        let Some(operand) = tracking_operand(self.ports, repo, path)? else {
            return Ok(None);
        };
        let commit = format!("{operand}^{{commit}}");
        let found = git::quiet_verified(
            self.ports.programs,
            self.ports.tracer,
            repo,
            path,
            OsStr::new(&commit),
        )?;
        Ok(found.map(|_| operand))
    }

    /// Integrates one standalone: onto its own upstream, or as the pin it declares says.
    fn standalone(
        &self,
        diagnostics: &mut Diagnostics<'_>,
        path: &Path,
        declared: &StandaloneRepository,
    ) -> Result<Step, PinError> {
        let name = declared.common.name.as_str();
        check_checkout(self.ports, name, path)?;
        let Some(reference) = &declared.reference else {
            let Some(upstream) = tracking_operand(self.ports, name, path)? else {
                return Ok(Step::synced(Synced::unmoved(
                    None,
                    name,
                    SyncResult::NoUpstream,
                )));
            };
            let integrated = integrate(
                self.ports,
                diagnostics,
                name,
                path,
                &upstream,
                self.fallback,
                self.autostash,
            )?;
            return Ok(integrated_step(None, name, upstream, integrated.into()));
        };

        let upstream = format!("origin/{reference}");
        let mode = match self.fallback {
            Fallback::None => PullMode::FfOnly,
            Fallback::Merge | Fallback::NoFf => PullMode::Merge,
            Fallback::Rebase => PullMode::Rebase,
        };
        // The advance and the integration it calls both report, so they share the one handle.
        let log = diagnostics.log;
        let err: &mut dyn Write = &mut *diagnostics.err;
        let shared = RefCell::new(err);
        let checkout = PulledCheckout {
            ports: self.ports,
            repo: name,
            err: &shared,
            log,
        };
        let mut handle = SharedHandle(&shared);
        let advanced = advance(
            self.ports,
            &mut Diagnostics {
                err: &mut handle,
                log,
            },
            self.root,
            declared,
            mode,
            self.autostash,
            &checkout,
        )?;
        Ok(match advanced {
            Advanced::Integrated(integration) => integrated_step(None, name, upstream, integration),
            Advanced::DirtyPin(outcome) => Step::synced(Synced {
                pin_ref: outcome.pin_ref,
                detail: Some(SyncDetail::DirtyPin),
                ..Synced::unmoved(None, name, SyncResult::Pin(outcome.result))
            }),
            Advanced::Pin(outcome) => Step::synced(Synced {
                upstream: (outcome.result == PinResult::RePinned).then_some(upstream),
                pin_ref: outcome.pin_ref,
                ..Synced::unmoved(None, name, SyncResult::Pin(outcome.result))
            }),
        })
    }
}

/// The step of a target whose call failed: its result is `error` and the error follows its row. A git that
/// cannot be started is no result of a target.
fn failed(env: Option<&str>, repo: &str, error: PinError) -> Result<Step, Box<InternalError>> {
    let (cause, detail) = match error {
        PinError::Repo(error) => (rendered(&error), SyncDetail::Repo(error)),
        PinError::Config(error) => {
            let message = error.to_string();
            (message.clone(), SyncDetail::Other(message))
        }
        PinError::Internal(error) => return Err(error),
    };
    Ok(Step {
        cause: Some(cause),
        ..Step::synced(Synced {
            detail: Some(detail),
            ..Synced::unmoved(env, repo, SyncResult::Error)
        })
    })
}

/// The step of a target that `upstream` was integrated into, or was to be.
fn integrated_step(
    env: Option<&str>,
    repo: &str,
    upstream: String,
    integration: Integration,
) -> Step {
    let mut synced = Synced::unmoved(env, repo, SyncResult::UpToDate);
    let mut cause = None;
    let mut moved = true;
    match integration {
        Integration::UpToDate => {}
        Integration::FastForwarded { commits } => {
            synced.result = SyncResult::FastForwarded;
            synced.commits = commits;
        }
        Integration::Merged { commits } => {
            synced.result = SyncResult::Merged;
            synced.commits = commits;
        }
        Integration::Rebased { commits } => {
            synced.result = SyncResult::Rebased;
            synced.commits = commits;
        }
        Integration::Diverged { ahead, behind } => {
            synced.result = SyncResult::Diverged;
            synced.ahead = ahead;
            synced.behind = behind;
            moved = false;
        }
        Integration::MissingRef => {
            synced.result = SyncResult::MissingRef;
            moved = false;
        }
        Integration::DirtyBlocked => {
            synced.result = SyncResult::DirtyBlocked;
            moved = false;
        }
        Integration::AutostashFailed { step, error } => {
            synced.result = SyncResult::AutostashFailed(step);
            cause = Some(rendered(&error));
            synced.detail = Some(SyncDetail::Repo(error));
            // Only a restore follows an integration that ran.
            moved = step == AutostashStep::Restore;
        }
        Integration::AbortFailed { error } => {
            synced.result = SyncResult::AbortFailed;
            cause = Some(rendered(&error));
            synced.detail = Some(SyncDetail::Repo(error));
            moved = false;
        }
    }
    synced.upstream = moved.then_some(upstream);
    Step {
        cause,
        ..Step::synced(synced)
    }
}

impl From<Integrated> for Integration {
    fn from(integrated: Integrated) -> Self {
        match integrated {
            Integrated::UpToDate => Self::UpToDate,
            Integrated::FastForwarded { commits } => Self::FastForwarded { commits },
            Integrated::Merged { commits } => Self::Merged { commits },
            Integrated::Rebased { commits } => Self::Rebased { commits },
            Integrated::Diverged { ahead, behind } => Self::Diverged { ahead, behind },
            Integrated::MissingRef => Self::MissingRef,
            Integrated::DirtyBlocked => Self::DirtyBlocked,
            Integrated::AutostashFailed { step, error } => Self::AutostashFailed { step, error },
            Integrated::AbortFailed { error } => Self::AbortFailed { error },
        }
    }
}

/// The pull's integration of a branch pin's checkout, which the advance of the pin calls.
struct PulledCheckout<'a, 'e> {
    ports: &'a Ports<'a>,
    repo: &'a str,
    err: &'a RefCell<&'e mut dyn Write>,
    log: Log,
}

impl IntegrateCheckout for PulledCheckout<'_, '_> {
    fn integrate(
        &self,
        path: &Path,
        target: &str,
        mode: PullMode,
        autostash: bool,
    ) -> Result<Integration, GitFailure> {
        let fallback = match mode {
            PullMode::FfOnly => Fallback::None,
            PullMode::Merge => Fallback::Merge,
            PullMode::Rebase => Fallback::Rebase,
        };
        let mut handle = SharedHandle(self.err);
        let mut diagnostics = Diagnostics {
            err: &mut handle,
            log: self.log,
        };
        integrate(
            self.ports,
            &mut diagnostics,
            self.repo,
            path,
            target,
            fallback,
            autostash,
        )
        .map(Integration::from)
    }
}

/// One of several writers of a stderr handle on one thread.
struct SharedHandle<'a, 'e>(&'a RefCell<&'e mut dyn Write>);

impl Write for SharedHandle<'_, '_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.borrow_mut().write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.borrow_mut().flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::targets::Missing;
    use crate::termination::RepoMessage;

    fn synced(commits: u64, warning: Option<&str>) -> FetchEvent {
        FetchEvent::Fetched {
            scope: Label::Project,
            repo: "api".to_owned(),
            result: Ok(SourceSync {
                commits,
                warning: warning.map(str::to_owned),
            }),
        }
    }

    fn failed() -> FetchEvent {
        FetchEvent::Fetched {
            scope: Label::Standalone,
            repo: "lib".to_owned(),
            result: Err(Box::new(RepoError {
                message: RepoMessage::GitFailure {
                    operation: GitOperation::Fetch,
                    repo: "lib".to_owned(),
                },
                program: None,
                subcommand: None,
                args: Vec::new(),
                cwd: None,
                exit: None,
                stderr: None,
            })),
        }
    }

    #[test]
    fn each_option_gives_its_scope_and_patterns_go_with_all_and_with_neither() {
        for patterns in [false, true] {
            assert_eq!(Scope::of(patterns, false, false), Ok(Scope::Project));
            assert_eq!(Scope::of(patterns, false, true), Ok(Scope::All));
        }
        assert_eq!(Scope::of(false, true, false), Ok(Scope::Standalone));
    }

    #[test]
    fn a_worktree_without_an_upstream_succeeds_where_a_standalone_without_one_fails() {
        assert!(!SyncResult::NoUpstream.fails(Label::Project));
        assert!(SyncResult::NoUpstream.fails(Label::Standalone));
    }

    #[test]
    fn integration_failure_keeps_git_details_with_the_synced_event() {
        let error = Box::new(RepoError {
            message: RepoMessage::GitFailure {
                operation: GitOperation::Fetch,
                repo: "api".into(),
            },
            program: Some("git".into()),
            subcommand: Some("merge".into()),
            args: vec!["--ff-only".into()],
            cwd: None,
            exit: Some(128),
            stderr: Some("index.lock exists".into()),
        });
        let step = super::failed(Some("alpha"), "api", PinError::Repo(error.clone())).unwrap();
        let Some(PullEvent::Synced(sync)) = step.event else {
            panic!("expected synced event");
        };
        assert_eq!(sync.result, SyncResult::Error);
        assert_eq!(sync.detail, Some(SyncDetail::Repo(error)));
        assert!(step.cause.unwrap().contains("index.lock exists"));
    }

    #[test]
    fn each_result_that_left_a_target_behind_fails_the_run() {
        for scope in [Label::Project, Label::Standalone] {
            for result in [
                SyncResult::UpToDate,
                SyncResult::FastForwarded,
                SyncResult::Merged,
                SyncResult::Rebased,
                SyncResult::Pin(PinResult::HeldPin),
                SyncResult::Pin(PinResult::RePinned),
            ] {
                assert!(!result.fails(scope), "{result:?}");
            }
            for result in [
                SyncResult::Diverged,
                SyncResult::MissingRef,
                SyncResult::DirtyBlocked,
                SyncResult::AutostashFailed(AutostashStep::Save),
                SyncResult::AbortFailed,
                SyncResult::Error,
                SyncResult::Pin(PinResult::PinError),
                SyncResult::Pin(PinResult::Refused),
            ] {
                assert!(result.fails(scope), "{result:?}");
            }
        }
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

    #[test]
    fn each_event_has_its_json_lines() {
        let missing = FetchEvent::TargetsMissing {
            worktrees: Vec::new(),
            standalones: vec![("lib".to_owned(), Missing::Absent)],
        };

        assert_eq!(
            event_documents(&missing),
            [
                json!({"type": "target_missing", "env": "standalone", "repo": "lib", "reason": "absent"})
            ]
        );
        assert_eq!(
            event_documents(&FetchEvent::Started),
            [json!({"type": "fetch_started"})]
        );
        assert_eq!(
            event_documents(&synced(2, Some("off main"))),
            [json!({
                "type": "repo_fetched", "scope": "project", "repo": "api", "success": true,
                "commits": 2, "error": null, "warning": "off main",
            })]
        );
        assert_eq!(
            event_documents(&failed()),
            [json!({
                "type": "repo_fetched", "scope": "standalone", "repo": "lib", "success": false,
                "commits": 0, "error": "fetch failed for lib", "warning": null,
            })]
        );
        assert_eq!(
            event_documents(&FetchEvent::Completed { success: false }),
            [json!({"type": "fetch_completed", "success": false})]
        );
    }

    #[test]
    fn each_event_has_its_row_on_its_stream() {
        let out = |line: &str| Some(EventRow::Out(line.to_owned()));
        let err = |line: &str| Some(EventRow::Err(line.to_owned()));

        assert_eq!(event_row(&FetchEvent::Started), out("→ fetching"));
        assert_eq!(event_row(&synced(3, None)), out("[project/api] ok (+3)"));
        assert_eq!(event_row(&synced(0, None)), out("[project/api] up to date"));
        assert_eq!(
            event_row(&synced(0, Some("off main"))),
            err("[project/api] warning: off main")
        );
        assert_eq!(
            event_row(&failed()),
            err("[standalone/lib] error: fetch failed for lib")
        );
        assert_eq!(
            event_row(&FetchEvent::Completed { success: true }),
            out("\n✓ fetch complete")
        );
        assert_eq!(
            event_row(&FetchEvent::Completed { success: false }),
            err("\n✗ fetch had errors")
        );
        let missing = FetchEvent::TargetsMissing {
            worktrees: Vec::new(),
            standalones: Vec::new(),
        };
        assert_eq!(event_row(&missing), None);
    }
}
