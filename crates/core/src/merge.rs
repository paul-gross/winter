//! The merge of one typed ref into worktrees and standalones: the entry `ws merge` calls.
//!
//! Every integration is against local refs: nothing is fetched, and neither the lock nor the configuration is
//! written.

use std::path::{Path, PathBuf};

use crate::config_lock::RefKind;
use crate::config_model::WorkspaceConfig;
use crate::diagnostics::{self, Diagnostics};
use crate::fan_out::{Group, Message, REMOTE_TASKS, fan_out};
use crate::git::GitFailure;
use crate::integration::{self, Fallback, Integrated};
use crate::pins::repin::RunEnd;
use crate::pins::resolve;
use crate::ports::Ports;
use crate::ref_tokens::{self, RefTokenError};
use crate::refresh::{self, Reach, Scope};
use crate::targets::{Missing, Pattern, SelectError, Selected};
use crate::termination::{
    ConfigError, EnvNameError, InternalError, RepoError, SelectionError, Termination,
};

pub(crate) use crate::integration::AutostashStep;

/// The `scope` of a standalone.
const STANDALONE_SCOPE: &str = "standalone";

/// Which of the selected worktrees a merge acts on, by whether their project is pinned. Standalones are
/// outside it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PinnedScope {
    /// The default: every one.
    Include,
    /// `--exclude-pinned`: a pinned one is reported as left out.
    Exclude,
    /// `--only-pinned`: one that is not pinned is no target.
    Only,
}

/// How a checkout that cannot be fast-forwarded is merged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MergeMode {
    /// The default: it is not.
    FfOnly,
    /// `--merge`.
    Merge,
    /// `--no-ff`: a merge commit even where a fast-forward would do.
    NoFf,
}

impl MergeMode {
    fn fallback(self) -> Fallback {
        match self {
            Self::FfOnly => Fallback::None,
            Self::Merge => Fallback::Merge,
            Self::NoFf => Fallback::NoFf,
        }
    }
}

/// A combination of the arguments of `ws merge` that is refused, beside those of [`Scope`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum MergeOptionError {
    #[error("--exclude-pinned and --only-pinned cannot be combined with --standalone")]
    PinnedWithStandalone,
    #[error("a PATTERN is required unless --standalone is given")]
    PatternRequired,
    #[error("--ff-only, --merge, and --no-ff are mutually exclusive")]
    ModesTogether,
    #[error("--exclude-pinned and --only-pinned are mutually exclusive")]
    ExcludeWithOnly,
}

/// What the merge of one repository came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum MergeResult {
    FastForwarded,
    UpToDate,
    Merged,
    /// No fast-forward, and no merge was asked for or it conflicted and was aborted.
    Diverged,
    /// The ref names no commit in the repository.
    MissingRef,
    DirtyBlocked,
    AutostashFailed {
        step: AutostashStep,
        error: Box<RepoError>,
    },
    AbortFailed {
        error: Box<RepoError>,
    },
    /// A standalone held at a tag or a commit: nothing ran in it. `declared` is its `ref`.
    HeldPin {
        declared: String,
    },
    /// A pinned worktree that `--exclude-pinned` leaves out.
    SkippedPinned,
    Error(Box<RepoError>),
}

impl MergeResult {
    /// The `result` of a `repo_merged` event.
    pub(crate) fn wire_name(&self) -> &'static str {
        match self {
            Self::FastForwarded => "fast_forwarded",
            Self::UpToDate => "up_to_date",
            Self::Merged => "merged",
            Self::Diverged => "diverged",
            Self::MissingRef => "skipped-missing-ref",
            Self::DirtyBlocked => "dirty_blocked",
            Self::AutostashFailed { .. } => "autostash_failed",
            Self::AbortFailed { .. } => "abort_failed",
            Self::HeldPin { .. } => "held_pin",
            Self::SkippedPinned => "skipped_pinned",
            Self::Error(_) => "error",
        }
    }

    /// Whether a run that holds this result still succeeds.
    fn succeeded(&self) -> bool {
        match self {
            Self::FastForwarded
            | Self::UpToDate
            | Self::Merged
            | Self::HeldPin { .. }
            | Self::SkippedPinned => true,
            Self::Diverged
            | Self::MissingRef
            | Self::DirtyBlocked
            | Self::AutostashFailed { .. }
            | Self::AbortFailed { .. }
            | Self::Error(_) => false,
        }
    }
}

/// What a merge reports as it is reached.
#[derive(Debug)]
pub(crate) enum MergeEvent {
    /// The matched worktrees and the standalones that are not there, each already warned. Sent before
    /// `Started`, and also when there is no target.
    TargetsMissing {
        worktrees: Vec<(Selected, Missing)>,
        standalones: Vec<(String, Missing)>,
    },
    /// The ref as typed.
    Started {
        source_ref: String,
    },
    /// One repository, as it finishes. `scope` is an environment, or `standalone`; the counts are those of a
    /// diverged checkout, and 0 otherwise.
    Merged {
        scope: String,
        repo: String,
        result: MergeResult,
        ahead: u64,
        behind: u64,
    },
    Completed {
        success: bool,
    },
}

/// The command's sink, called once per event as it is reached, with the diagnostics of the entry so that a row
/// that belongs on stderr can be written. An `Err` stops the run.
pub(crate) type MergeSink<'s> =
    dyn FnMut(&MergeEvent, &mut Diagnostics<'_>) -> Result<(), Termination> + 's;

/// Why no repository was merged, or why the run could not go on.
#[derive(Debug, thiserror::Error)]
pub(crate) enum MergeError {
    #[error(transparent)]
    Config(Box<ConfigError>),
    #[error(transparent)]
    EnvName(EnvNameError),
    #[error(transparent)]
    Selection(SelectionError),
    #[error(transparent)]
    RefToken(RefTokenError),
    #[error(transparent)]
    Internal(Box<InternalError>),
}

impl From<ConfigError> for MergeError {
    fn from(error: ConfigError) -> Self {
        Self::Config(Box::new(error))
    }
}

impl From<InternalError> for MergeError {
    fn from(error: InternalError) -> Self {
        Self::Internal(Box::new(error))
    }
}

impl From<SelectError> for MergeError {
    fn from(error: SelectError) -> Self {
        match error {
            SelectError::EnvName(error) => Self::EnvName(error),
            SelectError::Selection(error) => Self::Selection(error),
            SelectError::Internal(error) => error.into(),
        }
    }
}

/// One target of a run.
struct Task {
    scope: String,
    repo: String,
    path: PathBuf,
    action: Action,
}

/// What is done with a target.
enum Action {
    /// A pinned worktree that is left out: no git runs in it.
    SkipPinned,
    /// The merge of `target`, the typed ref as expanded for the repository; `declared` is the `ref` of a
    /// standalone that declares one.
    Integrate {
        target: String,
        declared: Option<String>,
    },
}

/// A result with the counts its event carries.
#[derive(Debug, Clone)]
struct Outcome {
    result: MergeResult,
    ahead: u64,
    behind: u64,
}

impl From<MergeResult> for Outcome {
    fn from(result: MergeResult) -> Self {
        Self {
            result,
            ahead: 0,
            behind: 0,
        }
    }
}

/// Merges `source_ref` into the worktrees `patterns` select among the environments present and into the
/// standalones, as `scope` says; `pinned` says which of the worktrees are merged into. With `autostash`, git
/// saves the changes of a checkout around its merge.
///
/// The drift notice of the workspace is written first. The ref is expanded against the main branch of every
/// target before the first call of git, and a token that cannot be expanded refuses the run. The worktrees of
/// one project are merged one after another, and repositories run at once, up to [`REMOTE_TASKS`], reported in
/// the order they finish; the failure of one stops no other. With no target there is no `Started` and no
/// `Completed`. A git that cannot be started ends the run as that error once the others have finished, with no
/// completion event.
#[allow(
    clippy::too_many_arguments,
    reason = "the one call of a command: its ports, inputs, and the sink it hands"
)]
pub(crate) fn merge(
    ports: &Ports<'_>,
    diagnostics: &mut Diagnostics<'_>,
    start: &Path,
    source_ref: &str,
    patterns: &[Pattern],
    scope: Scope,
    mode: MergeMode,
    autostash: bool,
    pinned: PinnedScope,
    sink: &mut MergeSink<'_>,
) -> Result<RunEnd, MergeError> {
    let Reach {
        workspace,
        worktrees,
        missing_worktrees,
        standalones,
        missing_standalones,
    } = refresh::reach::<MergeError>(ports.files, diagnostics, start, patterns, scope)?;
    let groups = plan(
        &workspace.config,
        source_ref,
        pinned,
        worktrees,
        standalones,
    )
    .map_err(MergeError::RefToken)?;

    if !missing_worktrees.is_empty() || !missing_standalones.is_empty() {
        let event = MergeEvent::TargetsMissing {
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
    let started = MergeEvent::Started {
        source_ref: source_ref.to_owned(),
    };
    if let Err(termination) = sink(&started, diagnostics) {
        return Ok(RunEnd::Stopped(termination));
    }
    let success = match run(ports, diagnostics, groups, mode, autostash, sink) {
        Ok(success) => success?,
        Err(termination) => return Ok(RunEnd::Stopped(termination)),
    };
    match sink(&MergeEvent::Completed { success }, diagnostics) {
        Ok(()) => Ok(RunEnd::Completed { success }),
        Err(termination) => Ok(RunEnd::Stopped(termination)),
    }
}

/// The targets of a run in their groups: one per project, holding its worktrees in selection order, and then
/// one per standalone. No git is started.
fn plan(
    config: &WorkspaceConfig,
    source_ref: &str,
    pinned: PinnedScope,
    worktrees: Vec<Selected>,
    standalones: Vec<(String, PathBuf)>,
) -> Result<Vec<Group<Task>>, RefTokenError> {
    let mut groups: Vec<Group<Task>> = Vec::new();
    for worktree in worktrees {
        if pinned == PinnedScope::Only && !worktree.pinned {
            continue;
        }
        let target = ref_tokens::expand(source_ref, &worktree.repo, &worktree.main_branch)?;
        let action = if pinned == PinnedScope::Exclude && worktree.pinned {
            Action::SkipPinned
        } else {
            Action::Integrate {
                target,
                declared: None,
            }
        };
        // The worktrees of a project share one git store.
        let key = format!("project/{}", worktree.repo);
        let task = Task {
            scope: worktree.env,
            repo: worktree.repo,
            path: worktree.path,
            action,
        };
        match groups.iter_mut().find(|group| group.key == key) {
            Some(group) => group.tasks.push(task),
            None => groups.push(Group {
                key,
                tasks: vec![task],
            }),
        }
    }
    for (name, path) in standalones {
        let declared = config
            .standalone_repositories
            .iter()
            .find(|standalone| standalone.common.name == name);
        let main_branch = declared.map_or("", |standalone| &standalone.common.main_branch);
        let action = Action::Integrate {
            target: ref_tokens::expand(source_ref, &name, main_branch)?,
            declared: declared.and_then(|standalone| standalone.reference.clone()),
        };
        groups.push(Group {
            key: format!("{STANDALONE_SCOPE}/{name}"),
            tasks: vec![Task {
                scope: STANDALONE_SCOPE.to_owned(),
                repo: name,
                path,
                action,
            }],
        });
    }
    Ok(groups)
}

/// Merges one target.
fn merge_target(
    ports: &Ports<'_>,
    diagnostics: &mut Diagnostics<'_>,
    task: &Task,
    mode: MergeMode,
    autostash: bool,
) -> Result<Outcome, GitFailure> {
    let Action::Integrate { target, declared } = &task.action else {
        return Ok(MergeResult::SkippedPinned.into());
    };
    let (repo, path) = (task.repo.as_str(), task.path.as_path());
    // Git started in a directory it does not take for a repository would merge into the one above it.
    refresh::check_checkout(ports, repo, path)?;
    if let Some(declared) = declared
        && matches!(
            resolve::resolve(ports, repo, path, declared)?.kind,
            RefKind::Tag | RefKind::Commit
        )
    {
        return Ok(MergeResult::HeldPin {
            declared: declared.clone(),
        }
        .into());
    }
    let integrated = integration::integrate(
        ports,
        diagnostics,
        repo,
        path,
        target,
        mode.fallback(),
        autostash,
    )?;
    Ok(match integrated {
        Integrated::UpToDate => MergeResult::UpToDate.into(),
        Integrated::FastForwarded { .. } => MergeResult::FastForwarded.into(),
        Integrated::Merged { .. } => MergeResult::Merged.into(),
        Integrated::Rebased { .. } => unreachable!("no merge mode falls back to a rebase"),
        Integrated::Diverged { ahead, behind } => Outcome {
            result: MergeResult::Diverged,
            ahead,
            behind,
        },
        Integrated::MissingRef => MergeResult::MissingRef.into(),
        Integrated::DirtyBlocked => MergeResult::DirtyBlocked.into(),
        Integrated::AutostashFailed { step, error } => {
            MergeResult::AutostashFailed { step, error }.into()
        }
        Integrated::AbortFailed { error } => MergeResult::AbortFailed { error }.into(),
    })
}

/// Merges the targets of `groups` and hands each result to `sink` on this thread. The outer error is the ending
/// the sink or a panic gave; the inner answer is whether every target succeeded.
fn run(
    ports: &Ports<'_>,
    diagnostics: &mut Diagnostics<'_>,
    groups: Vec<Group<Task>>,
    mode: MergeMode,
    autostash: bool,
    sink: &mut MergeSink<'_>,
) -> Result<Result<bool, MergeError>, Termination> {
    let labels: Vec<(String, String)> = groups
        .iter()
        .flat_map(|group| &group.tasks)
        .map(|task| (task.scope.clone(), task.repo.clone()))
        .collect();

    let log = diagnostics.log;
    let work = |task: &Task, told: &mut Diagnostics<'_>| {
        // The handle of a task carries the default log, not that of the invocation.
        let mut diagnostics = Diagnostics {
            err: &mut *told.err,
            log,
        };
        merge_target(ports, &mut diagnostics, task, mode, autostash)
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
        let outcome = match result {
            Ok(outcome) => outcome.clone(),
            Err(GitFailure::Repo(error)) => MergeResult::Error(error.clone()).into(),
            // The run answers it once every task has finished.
            Err(GitFailure::Internal(_)) => return Ok(()),
        };
        success &= outcome.result.succeeded();
        let (scope, repo) = &labels[index];
        let event = MergeEvent::Merged {
            scope: scope.clone(),
            repo: repo.clone(),
            result: outcome.result,
            ahead: outcome.ahead,
            behind: outcome.behind,
        };
        sink(&event, diagnostics)
    })?;

    for result in results {
        if let Err(GitFailure::Internal(error)) = result {
            return Ok(Err(MergeError::Internal(error)));
        }
    }
    Ok(Ok(success))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::files::MemoryFiles;
    use crate::termination::{GitOperation, RepoMessage};

    const CONFIG: &str = "main_branch = \"main\"\n\n\
        [[project_repository]]\nname = \"api\"\n\n[[project_repository]]\nname = \"web\"\n\n\
        [[standalone_repository]]\nname = \"lib\"\n\n[[standalone_repository]]\nname = \"tool\"\n";

    fn worktree(env: &str, repo: &str) -> Selected {
        Selected {
            env: env.to_owned(),
            repo: repo.to_owned(),
            path: PathBuf::from(format!("/ws/{env}/{repo}")),
            main_branch: "main".to_owned(),
            pinned: false,
            nested: false,
        }
    }

    #[test]
    fn the_worktrees_of_a_project_share_a_group_and_each_standalone_has_its_own() {
        let files = MemoryFiles::default().with("/ws/.winter/config.toml", CONFIG.as_bytes());
        let config = crate::config_load::load(&files, Path::new("/ws"))
            .expect("a workspace")
            .config;
        let worktrees = [
            ("alpha", "api"),
            ("alpha", "web"),
            ("beta", "api"),
            ("beta", "web"),
        ]
        .map(|(env, repo)| worktree(env, repo))
        .to_vec();
        let standalones = ["lib", "tool"]
            .map(|name| (name.to_owned(), PathBuf::from(format!("/ws/{name}"))))
            .to_vec();

        let groups = plan(
            &config,
            "{main}",
            PinnedScope::Include,
            worktrees,
            standalones,
        )
        .expect("a plan");

        let grouped: Vec<Vec<String>> = groups
            .iter()
            .map(|group| {
                group
                    .tasks
                    .iter()
                    .map(|task| format!("{}/{}", task.scope, task.repo))
                    .collect()
            })
            .collect();
        assert_eq!(
            grouped,
            [
                vec!["alpha/api", "beta/api"],
                vec!["alpha/web", "beta/web"],
                vec!["standalone/lib"],
                vec!["standalone/tool"],
            ]
        );
    }

    #[test]
    fn a_run_succeeds_only_with_what_was_merged_held_or_left_out_on_request() {
        let error = || {
            Box::new(RepoError {
                message: RepoMessage::GitFailure {
                    operation: GitOperation::Integrate,
                    repo: "api".to_owned(),
                },
                program: None,
                subcommand: None,
                args: Vec::new(),
                cwd: None,
                exit: None,
                stderr: None,
            })
        };
        let held = MergeResult::HeldPin {
            declared: "v1".to_owned(),
        };
        for result in [
            MergeResult::FastForwarded,
            MergeResult::UpToDate,
            MergeResult::Merged,
            held,
            MergeResult::SkippedPinned,
        ] {
            assert!(result.succeeded(), "{result:?}");
        }
        for result in [
            MergeResult::Diverged,
            MergeResult::MissingRef,
            MergeResult::DirtyBlocked,
            MergeResult::AutostashFailed {
                step: AutostashStep::Restore,
                error: error(),
            },
            MergeResult::AbortFailed { error: error() },
            MergeResult::Error(error()),
        ] {
            assert!(!result.succeeded(), "{result:?}");
        }
    }
}
