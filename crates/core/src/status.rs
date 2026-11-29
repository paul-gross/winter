//! The state of a workspace's checkouts: the probe of one worktree.

use std::path::Path;

use crate::git::{self, GitFailure, REPO_ATTRIBUTE, REPO_ERROR_TYPE, STATUS_SPAN};
use crate::locations;
use crate::ports::Ports;
use crate::programs::RunPrograms;

/// The state of one worktree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeRow {
    /// The name of the repository the worktree is of.
    pub repo: String,
    /// The branch `HEAD` is on; `None` when it is detached.
    pub branch: Option<String>,
    /// The upstream the branch is configured to track, whether or not it was fetched.
    pub upstream: Option<String>,
    /// The commits of `HEAD` that `origin/<main_branch>` lacks.
    pub ahead: u64,
    /// The commits of `origin/<main_branch>` that `HEAD` lacks.
    pub behind: u64,
    /// The commits of `HEAD` that the upstream lacks.
    pub tracking_ahead: u64,
    /// The commits of the upstream that `HEAD` lacks.
    pub tracking_behind: u64,
    /// Whether git counted against the upstream. Without it both tracking counts are 0.
    pub tracking_ref_present: bool,
    /// The paths that differ in the index, the unmerged ones among them.
    pub staged: u64,
    /// The paths that differ in the working tree, the unmerged ones among them.
    pub unstaged: u64,
    /// The untracked files.
    pub untracked: u64,
    /// The distinct staged and unstaged paths, plus the untracked files.
    pub dirty: u64,
    /// The subject of the commit `HEAD` names, read only when `ahead` is not 0.
    pub last_commit_subject: Option<String>,
    /// Whether the repository is pinned.
    pub pinned: bool,
    /// The main branch `ahead` and `behind` are counted against.
    pub main_branch: String,
}

/// What one probe of a worktree read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Probed {
    pub row: WorktreeRow,
    /// Whether the branch has no commit yet, which no field of the row tells.
    pub unborn: bool,
}

/// The state of the worktree at `path`, of the repository `repo`, against the branch `main_branch` of its remote
/// `origin`. `pinned` and `main_branch` are carried into the row as given.
///
/// One `git status` reads the branch, its tracking, and the changes. The commits ahead and behind are 0 and 0
/// when `main_branch` is empty or `origin/<main_branch>` does not resolve. A branch with no commit yet is
/// neither ahead nor behind and has no last commit subject, and nothing further is asked of git for it.
///
/// One `git status` operation span covers every call. The caller probes only a location that is a repository.
pub fn probe(
    ports: &Ports<'_>,
    repo: &str,
    path: &Path,
    main_branch: &str,
    pinned: bool,
) -> Result<Probed, GitFailure> {
    let mut span = ports
        .tracer
        .operation(STATUS_SPAN, &[(REPO_ATTRIBUTE, repo)]);
    let probed = read(ports.programs, repo, path, main_branch, pinned);
    if matches!(probed, Err(GitFailure::Repo(_))) {
        span.failed(REPO_ERROR_TYPE);
    }
    probed
}

fn read(
    programs: &dyn RunPrograms,
    repo: &str,
    path: &Path,
    main_branch: &str,
    pinned: bool,
) -> Result<Probed, GitFailure> {
    let status = locations::status(programs, path, repo)?;
    let (behind, ahead) = if status.unborn || main_branch.is_empty() {
        (0, 0)
    } else {
        locations::main_behind_and_ahead(programs, path, repo, main_branch)?
    };
    let last_commit_subject = if ahead == 0 {
        None
    } else {
        git::head_subject(programs, path)?
    };
    let (tracking_ahead, tracking_behind) = status.tracking.unwrap_or_default();
    Ok(Probed {
        unborn: status.unborn,
        row: WorktreeRow {
            repo: repo.to_owned(),
            branch: status.branch,
            upstream: status.upstream,
            ahead,
            behind,
            tracking_ahead,
            tracking_behind,
            tracking_ref_present: status.tracking.is_some(),
            staged: status.staged,
            unstaged: status.unstaged,
            untracked: status.untracked,
            dirty: status.dirty,
            last_commit_subject,
            pinned,
            main_branch: main_branch.to_owned(),
        },
    })
}
