//! The entry of `ws diff`, which reads the changes of each selected worktree.
//!
//! Nothing is fetched or written, and an untracked file is in no mode, as `git diff` leaves it out.

use std::path::Path;

use crate::config_load;
use crate::diagnostics::{self, Diagnostics};
use crate::drift;
use crate::env_selection::EnvRule;
use crate::git::{self, GitFailure};
use crate::ports::Ports;
use crate::state_registry;
use crate::targets::{self, Missing, Pattern, SelectError, Selected};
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
    /// The unified diff, its paths under `a/<name>/` and `b/<name>/`.
    pub text: String,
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

/// Loads the workspace of `start`, writes the drift notice, selects the worktrees of `patterns` among the
/// environments they name, and reads the changes of `mode` in each, one at a time in selection order.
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
    let workspace = config_load::load(ports.files, start)?;
    let root = &workspace.root;
    let config = &workspace.config;
    let drift = drift::detect(ports.files, root, &config.project_repositories)?;
    if let Some(line) = drift::notice_line(&drift) {
        diagnostics::notice(diagnostics.err, &line);
    }
    let registry = state_registry::read_in_order(ports.files, root)?;
    let selection = targets::select(
        ports.files,
        diagnostics,
        root,
        config,
        &registry,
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
    let (name, path) = (worktree.repo.as_str(), worktree.path.as_path());
    let range = format!("origin/{}...HEAD", worktree.main_branch);
    let selected: &[&str] = match mode {
        DiffMode::Uncommitted => &[],
        DiffMode::Staged => &["--staged"],
        DiffMode::Branch => &[&range],
    };
    let prefixes = [
        format!("--src-prefix=a/{name}/"),
        format!("--dst-prefix=b/{name}/"),
    ];
    let git_diff = |options: &[&str]| {
        let args = [selected, options].concat();
        git::diff(ports.programs, ports.tracer, name, path, &args)
    };
    let text = git_diff(&[&prefixes[0], &prefixes[1]])?;
    let counts = count(&git_diff(&["--numstat"])?);
    let ahead = if mode == DiffMode::Branch {
        let main = &worktree.main_branch;
        git::ahead_of_main(ports.programs, ports.tracer, name, path, main)?
    } else {
        0
    };
    Ok(RepoDiff {
        name: name.to_owned(),
        text: String::from_utf8_lossy(&text).into_owned(),
        ahead,
        files_changed: counts.files_changed,
        insertions: counts.insertions,
        deletions: counts.deletions,
    })
}

/// The totals of a `git diff --numstat`.
#[derive(Debug, Default, PartialEq, Eq)]
struct Counts {
    files_changed: u64,
    insertions: u64,
    deletions: u64,
}

/// One file per line that is not empty, `<insertions>\t<deletions>\t<path>`. A `-`, which git writes for a
/// binary file, counts 0.
fn count(numstat: &[u8]) -> Counts {
    let mut counts = Counts::default();
    for line in numstat.split(|byte| *byte == b'\n') {
        if line.is_empty() {
            continue;
        }
        let mut fields = line.split(|byte| *byte == b'\t').map(|field| {
            std::str::from_utf8(field)
                .ok()
                .and_then(|field| field.parse::<u64>().ok())
                .unwrap_or(0)
        });
        counts.files_changed += 1;
        counts.insertions += fields.next().unwrap_or(0);
        counts.deletions += fields.next().unwrap_or(0);
    }
    counts
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_line_is_one_file_and_a_binary_file_adds_no_line_count() {
        let numstat = b"3\t1\tsrc/a b.rs\n\n-\t-\tlogo.png\n2\t0\told => new\n";

        assert_eq!(
            count(numstat),
            Counts {
                files_changed: 3,
                insertions: 5,
                deletions: 1,
            }
        );
        assert_eq!(count(b""), Counts::default());
    }
}
