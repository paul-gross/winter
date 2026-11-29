//! The commands that move or discard what a worktree holds: `ws checkout`, `ws reset`, and `ws clean`; and the
//! read-only probes run before a pointer moves.
//!
//! A probe writes nothing. Whether a tracked file has a change is `git::dirty`, which has no wrapper here.

use std::ffi::{OsStr, OsString};

use crate::git::{self, GitFailure, Sha};
use crate::ports::Ports;
use crate::targets::Selected;
use crate::termination::{BranchFault, GitOperation, repr};

pub(crate) mod checkout;
pub(crate) mod clean;
pub(crate) mod reset;

pub(crate) use checkout::{
    CheckoutReport, CheckoutResult, Previous, RepoCheckout, Step, Stop, checkout,
};

/// A rule of a history command that the invocation violates.
#[derive(Debug, thiserror::Error)]
pub enum HistoryError {
    /// `ws reset` was given more than one of its mode flags.
    #[error("`ws reset` takes at most one of `--soft`, `--mixed`, and `--hard`")]
    ResetModes,
    /// `ws clean --json` was given neither `--force` nor `--dry-run`, so it could not ask before removing.
    #[error("`ws clean --json` needs `--force` or `--dry-run`")]
    JsonNeedsForce,
    /// `ws checkout` was given a feature branch that is no branch name.
    #[error("feature branch {} is not a valid branch name: {fault}", repr(.name))]
    NotABranchName { name: String, fault: BranchFault },
}

/// The branch of a worktree a probe reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Branch<'b> {
    /// The branch `HEAD` is on.
    Head,
    /// The branch of this name, whether or not `HEAD` is on it.
    Named(&'b str),
}

/// Whether `rev` resolves in `wt`: a branch, a tag, a remote-tracking ref, or a commit id. A non-zero exit of
/// git is no, not an error. A full object id resolves whether or not the repository holds the object.
pub fn has_ref(ports: &Ports<'_>, wt: &Selected, rev: &str) -> Result<bool, GitFailure> {
    Ok(resolved(ports, wt, OsStr::new(rev))?.is_some())
}

/// What the commits of `branch` are measured against before the branch is moved: its configured upstream when
/// that ref exists locally, else `origin/<main_branch>`. A detached `HEAD` has no upstream.
pub fn safety_ref(
    ports: &Ports<'_>,
    wt: &Selected,
    branch: Branch<'_>,
) -> Result<String, GitFailure> {
    Ok(match upstream(ports, wt, branch)? {
        Some(upstream) => upstream.to_string_lossy().into_owned(),
        None => format!("origin/{}", wt.main_branch),
    })
}

/// The number of commits reachable from `from` and not from `safety`.
///
/// A count git cannot make, as when `safety` names nothing, is an error and never zero.
pub fn unpushed(
    ports: &Ports<'_>,
    wt: &Selected,
    from: &str,
    safety: &str,
) -> Result<u64, GitFailure> {
    git::count_beyond(
        ports.programs,
        ports.tracer,
        &wt.repo,
        &wt.path,
        GitOperation::AbandonmentProbe,
        from,
        safety,
    )
}

/// The branch `HEAD` of `wt` is on, also one with no commit yet; `None` when `HEAD` is detached.
pub fn active_branch(ports: &Ports<'_>, wt: &Selected) -> Result<Option<String>, GitFailure> {
    Ok(head_branch(ports, wt)?.map(|name| name.to_string_lossy().into_owned()))
}

/// The id of the commit `rev` names in `wt`; `None` when it names none, as `HEAD` does before the first commit.
pub fn commit(ports: &Ports<'_>, wt: &Selected, rev: &str) -> Result<Option<Sha>, GitFailure> {
    resolved(ports, wt, OsStr::new(&format!("{rev}^{{commit}}")))
}

fn resolved(ports: &Ports<'_>, wt: &Selected, rev: &OsStr) -> Result<Option<Sha>, GitFailure> {
    git::quiet_verified(ports.programs, ports.tracer, &wt.repo, &wt.path, rev)
}

/// [`active_branch`], with every byte of the name kept.
fn head_branch(ports: &Ports<'_>, wt: &Selected) -> Result<Option<OsString>, GitFailure> {
    git::symbolic_head(
        ports.programs,
        ports.tracer,
        &wt.repo,
        &wt.path,
        GitOperation::TrackingRead,
    )
}

/// The upstream of `branch` as `<remote>/<branch>`; `None` when `HEAD` is detached, the branch lacks its remote
/// or its merge ref, or the ref they name is not in the repository.
fn upstream(
    ports: &Ports<'_>,
    wt: &Selected,
    branch: Branch<'_>,
) -> Result<Option<OsString>, GitFailure> {
    let branch = match branch {
        Branch::Head => match head_branch(ports, wt)? {
            Some(name) => name,
            None => return Ok(None),
        },
        Branch::Named(name) => OsString::from(name),
    };
    let Some(upstream) = git::configured_upstream(
        ports.programs,
        ports.tracer,
        &wt.repo,
        &wt.path,
        GitOperation::TrackingRead,
        &branch,
    )?
    else {
        return Ok(None);
    };
    let mut object = upstream.clone();
    object.push("^{commit}");
    Ok(resolved(ports, wt, &object)?.map(|_| upstream))
}
