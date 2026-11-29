//! The entry of `ws diff`, which reads the changes of each selected worktree.
//!
//! Nothing is fetched or written, and an untracked file is in no mode, as `git diff` leaves it out.

use std::path::Path;

use crate::diagnostics::Diagnostics;
use crate::env_selection::EnvRule;
use crate::git::{self, DiffRange, GitFailure};
use crate::load_select;
use crate::ports::Ports;
use crate::targets::{Missing, Pattern, SelectError, Selected};
use crate::termination::{ConfigError, EnvNameError, InternalError, RepoError, SelectionError};

/// Which changes of a worktree are read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DiffMode {
    /// The changes of the working tree that are not staged.
    Uncommitted,
    /// The staged changes.
    Staged,
    /// The commits of `HEAD` since it left the main branch of `origin`.
    Branch,
}

impl DiffMode {
    /// The name of the mode in a document.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Uncommitted => "uncommitted",
            Self::Staged => "staged",
            Self::Branch => "branch",
        }
    }
}

/// The changes of one worktree.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct RepoDiff {
    pub name: String,
    /// The unified diff, its paths under `a/<name>/` and `b/<name>/`, as git wrote it.
    pub text: Vec<u8>,
    /// The commits `HEAD` is ahead of the main branch of `origin`; 0 outside [`DiffMode::Branch`].
    pub ahead: u64,
    pub files_changed: u64,
    pub insertions: u64,
    pub deletions: u64,
}

/// The worktrees of one environment that have a diff.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct EnvDiff {
    pub env: String,
    pub repos: Vec<RepoDiff>,
}

/// What the selected worktrees hold.
#[derive(Debug)]
pub(crate) struct Diffs {
    /// The environments with a diff, in selection order.
    pub envs: Vec<EnvDiff>,
    /// The matched worktrees that are not there, each warned by the selection.
    pub missing: Vec<(Selected, Missing)>,
}

/// Why no diff was read.
#[derive(Debug, thiserror::Error)]
pub(crate) enum DiffError {
    #[error(transparent)]
    Config(Box<ConfigError>),
    #[error(transparent)]
    EnvName(EnvNameError),
    #[error(transparent)]
    Selection(SelectionError),
    #[error(transparent)]
    Repo(Box<RepoError>),
    #[error(transparent)]
    Internal(Box<InternalError>),
}

impl From<ConfigError> for DiffError {
    fn from(error: ConfigError) -> Self {
        Self::Config(Box::new(error))
    }
}

impl From<InternalError> for DiffError {
    fn from(error: InternalError) -> Self {
        Self::Internal(Box::new(error))
    }
}

impl From<SelectError> for DiffError {
    fn from(error: SelectError) -> Self {
        match error {
            SelectError::EnvName(error) => Self::EnvName(error),
            SelectError::Selection(error) => Self::Selection(error),
            SelectError::Internal(error) => error.into(),
        }
    }
}

impl From<GitFailure> for DiffError {
    fn from(failure: GitFailure) -> Self {
        match failure {
            GitFailure::Repo(error) => Self::Repo(error),
            GitFailure::Internal(error) => Self::Internal(error),
        }
    }
}

/// Reads the changes of `mode` in each worktree `load_select::load_and_select` selects among the environments
/// `patterns` name, one at a time in selection order.
///
/// The first failure ends the run. A worktree with no diff text is left out, as is, in [`DiffMode::Branch`], a
/// pinned one that is no commit ahead; so is an environment with no worktree left.
pub(crate) fn diff(
    ports: &Ports<'_>,
    diagnostics: &mut Diagnostics<'_>,
    start: &Path,
    patterns: &[Pattern],
    mode: DiffMode,
) -> Result<Diffs, DiffError> {
    let selection = load_select::load_and_select::<DiffError>(
        ports.files,
        diagnostics,
        start,
        patterns,
        EnvRule::Named,
    )?;

    let mut envs: Vec<EnvDiff> = Vec::new();
    for worktree in &selection.worktrees {
        let repo = read(ports, worktree, mode)?;
        let unmoved_pin = mode == DiffMode::Branch && worktree.pinned && repo.ahead == 0;
        if repo.text.is_empty() || unmoved_pin {
            continue;
        }
        match envs.last_mut() {
            Some(env) if env.env == worktree.env => env.repos.push(repo),
            _ => envs.push(EnvDiff {
                env: worktree.env.clone(),
                repos: vec![repo],
            }),
        }
    }
    Ok(Diffs {
        envs,
        missing: selection.missing,
    })
}

/// The diff of `worktree` in `mode`, its counts, and in [`DiffMode::Branch`] the commits it is ahead.
fn read(ports: &Ports<'_>, worktree: &Selected, mode: DiffMode) -> Result<RepoDiff, GitFailure> {
    let (programs, tracer) = (ports.programs, ports.tracer);
    let (name, path) = (worktree.repo.as_str(), worktree.path.as_path());
    let main = worktree.main_branch.as_str();
    let range = match mode {
        DiffMode::Uncommitted => DiffRange::Unstaged,
        DiffMode::Staged => DiffRange::Staged,
        DiffMode::Branch => DiffRange::SinceMain(main),
    };
    let text = git::patch(programs, tracer, name, path, range)?;
    let counts = git::numstat(programs, tracer, name, path, range)?;
    let ahead = if mode == DiffMode::Branch {
        git::ahead_of_main(programs, tracer, name, path, main)?
    } else {
        0
    };
    Ok(RepoDiff {
        name: name.to_owned(),
        text,
        ahead,
        files_changed: counts.files_changed,
        insertions: counts.insertions,
        deletions: counts.deletions,
    })
}
