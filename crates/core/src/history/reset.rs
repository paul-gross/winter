//! The move of the pointer of each selected worktree to a ref, as `ws reset` does.
//!
//! Every worktree is checked before any is moved, and they are then moved one at a time. Tracking and
//! attachment are never touched, and nothing is rolled back. Every git call runs through
//! [`Ports::in_own_repository`], so that an inherited variable cannot have a probe answer for, or a reset
//! move, a repository other than the selected one.

use std::path::Path;

use crate::diagnostics::Diagnostics;
use crate::env_selection::EnvRule;
use crate::git::{self, GitFailure, Sha};
use crate::history::{self, Branch};
use crate::load_select;
use crate::pins::outcome::rendered;
use crate::pins::repin::RunEnd;
use crate::ports::Ports;
use crate::ref_tokens::{self, RefTokenError};
use crate::targets::{Missing, Pattern, SelectError, Selected};
use crate::termination::{
    ConfigError, EnvNameError, InternalError, RepoError, SelectionError, Termination,
};

/// What a reset rewrites besides the pointer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ResetMode {
    /// Nothing.
    Soft,
    /// The index.
    Mixed,
    /// The index and the tracked files.
    Hard,
}

impl ResetMode {
    /// The mode's name in a result.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Soft => "soft",
            Self::Mixed => "mixed",
            Self::Hard => "hard",
        }
    }

    /// The flag git takes for the mode.
    fn flag(self) -> &'static str {
        match self {
            Self::Soft => "--soft",
            Self::Mixed => "--mixed",
            Self::Hard => "--hard",
        }
    }
}

/// What came of one worktree.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ResetResult {
    /// It was moved; under a dry run, it would be.
    Reset,
    /// The ref reads as an abbreviated commit id and there is more than one worktree.
    RefusedAmbiguousSha,
    /// The ref names nothing in the worktree.
    RefusedMissingRef,
    /// A hard reset would discard changes of tracked files.
    RefusedDirty,
    /// A hard reset would leave commits its upstream lacks.
    RefusedAbandonment,
    /// Git failed on it.
    Failed,
    /// An earlier worktree failed, so it was not touched.
    Unattempted,
}

impl ResetResult {
    /// The result's name.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Reset => "reset",
            Self::RefusedAmbiguousSha => "refused-ambiguous-sha",
            Self::RefusedMissingRef => "refused-missing-ref",
            Self::RefusedDirty => "refused-dirty",
            Self::RefusedAbandonment => "refused-abandonment",
            Self::Failed => "failed",
            Self::Unattempted => "unattempted",
        }
    }
}

/// One step of a run, as it is reached.
#[derive(Debug)]
pub(crate) enum ResetEvent<'r> {
    /// The worktrees are checked, and none is moved yet.
    Started {
        /// The ref as typed.
        r#ref: &'r str,
        mode: ResetMode,
        dry_run: bool,
        /// The matched worktrees that are not there, each warned by the selection.
        missing: &'r [(Selected, Missing)],
    },
    Repo(&'r RepoReset),
    Completed {
        success: bool,
    },
}

/// What came of one worktree, and from where.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RepoReset {
    pub env: String,
    pub repo: String,
    pub result: ResetResult,
    /// The expanded ref; empty on a refusal.
    pub r#ref: String,
    /// The commit `HEAD` named before a worktree was moved.
    pub previous: Option<Sha>,
    /// Why git failed on a failed worktree.
    pub error: Option<String>,
}

impl RepoReset {
    fn of(target: &Selected, result: ResetResult, r#ref: &str) -> Self {
        Self {
            env: target.env.clone(),
            repo: target.repo.clone(),
            result,
            r#ref: r#ref.to_owned(),
            previous: None,
            error: None,
        }
    }
}

/// The command's sink, called once per event as it is reached. An `Err` stops the run at once.
pub(crate) type ResetSink<'s> =
    dyn FnMut(&ResetEvent<'_>, &mut Diagnostics<'_>) -> Result<(), Termination> + 's;

/// Why `ws reset` ended before any effect.
#[derive(Debug, thiserror::Error)]
pub enum ResetError {
    /// The workspace root was not found, or the configuration did not load.
    #[error(transparent)]
    Config(Box<ConfigError>),
    #[error(transparent)]
    EnvName(EnvNameError),
    #[error(transparent)]
    Selection(SelectionError),
    #[error(transparent)]
    RefToken(RefTokenError),
    /// A git call of a safety probe failed.
    #[error(transparent)]
    Repo(Box<RepoError>),
    /// A git could not be started, or a candidate directory could not be listed.
    #[error(transparent)]
    Internal(Box<InternalError>),
}

impl From<ConfigError> for ResetError {
    fn from(error: ConfigError) -> Self {
        Self::Config(Box::new(error))
    }
}

impl From<InternalError> for ResetError {
    fn from(error: InternalError) -> Self {
        Self::Internal(Box::new(error))
    }
}

impl From<SelectError> for ResetError {
    fn from(error: SelectError) -> Self {
        match error {
            SelectError::EnvName(error) => Self::EnvName(error),
            SelectError::Selection(error) => Self::Selection(error),
            SelectError::Internal(error) => error.into(),
        }
    }
}

impl From<GitFailure> for ResetError {
    fn from(failure: GitFailure) -> Self {
        match failure {
            GitFailure::Repo(error) => Self::Repo(error),
            GitFailure::Internal(error) => Self::Internal(error),
        }
    }
}

/// Moves each non-pinned worktree `patterns` select, in the workspace found from `start`, to `ref`, expanded
/// for its repository.
///
/// The drift notice of the workspace is written first. A hard reset of more than one worktree, unless `force`
/// or `dry_run`, then hands them to `confirm`, whose `Err` ends the run with nothing read further. Every
/// worktree is checked before any is moved: one refusal keeps all of them where they are, and only the
/// refused ones are reported. A hard reset also refuses lost work, unless `force`. A `dry_run` ends after
/// the checks. The first worktree git fails on is reported failed, and those after it unattempted.
///
/// An `Err` of `confirm` or of `sink` stops the run, with nothing written to a worktree after it.
#[allow(
    clippy::too_many_arguments,
    reason = "the one call of a command: its ports, inputs, and the two callbacks it owns"
)]
pub(crate) fn run(
    ports: &Ports<'_>,
    diagnostics: &mut Diagnostics<'_>,
    start: &Path,
    patterns: &[Pattern],
    r#ref: &str,
    mode: ResetMode,
    force: bool,
    dry_run: bool,
    confirm: &mut dyn FnMut(&[Selected]) -> Result<(), Termination>,
    sink: &mut ResetSink<'_>,
) -> Result<RunEnd, ResetError> {
    let selection = load_select::load_and_select::<ResetError>(
        ports.files,
        diagnostics,
        start,
        patterns,
        EnvRule::Named,
    )?;
    let targets: Vec<Selected> = selection
        .worktrees
        .into_iter()
        .filter(|worktree| !worktree.pinned)
        .collect();
    let started = ResetEvent::Started {
        r#ref,
        mode,
        dry_run,
        missing: &selection.missing,
    };
    if targets.is_empty() {
        return Ok(ended(report(&started, &[], true, diagnostics, sink)));
    }
    if mode == ResetMode::Hard
        && targets.len() > 1
        && !force
        && !dry_run
        && let Err(ending) = confirm(&targets)
    {
        return Ok(RunEnd::Stopped(ending));
    }

    ports.in_own_repository(|ports| {
        let refs = match preflight(ports, &targets, r#ref, mode, force)? {
            Preflight::Refused(refusals) => {
                return Ok(ended(report(&started, &refusals, false, diagnostics, sink)));
            }
            Preflight::Clear(refs) => refs,
        };
        if dry_run {
            let planned: Vec<RepoReset> = targets
                .iter()
                .zip(&refs)
                .map(|(target, resolved)| RepoReset::of(target, ResetResult::Reset, resolved))
                .collect();
            return Ok(ended(report(&started, &planned, true, diagnostics, sink)));
        }
        Ok(ended(execute(
            ports,
            &started,
            &targets,
            &refs,
            mode,
            diagnostics,
            sink,
        )))
    })
}

/// The ending of a run whose events came to `reported`.
fn ended(reported: Result<bool, Termination>) -> RunEnd {
    match reported {
        Ok(success) => RunEnd::Completed { success },
        Err(ending) => RunEnd::Stopped(ending),
    }
}

/// The events of a run that moves nothing: `started`, `rows`, and the completion with `success`.
fn report(
    started: &ResetEvent<'_>,
    rows: &[RepoReset],
    success: bool,
    diagnostics: &mut Diagnostics<'_>,
    sink: &mut ResetSink<'_>,
) -> Result<bool, Termination> {
    sink(started, diagnostics)?;
    for row in rows {
        sink(&ResetEvent::Repo(row), diagnostics)?;
    }
    sink(&ResetEvent::Completed { success }, diagnostics)?;
    Ok(success)
}

/// What the checks of the targets came to.
enum Preflight {
    /// No target is refused: the expanded ref of each, in their order.
    Clear(Vec<String>),
    /// The refusals that keep every target where it is.
    Refused(Vec<RepoReset>),
}

/// Checks every target, writing nothing: that the ref cannot name a different commit in each, that it expands
/// and names something, and, for a hard reset without `force`, that no work would be lost. The refusals of a
/// missing ref come first, then those of lost work, each group in the order of the targets.
fn preflight(
    ports: &Ports<'_>,
    targets: &[Selected],
    r#ref: &str,
    mode: ResetMode,
    force: bool,
) -> Result<Preflight, ResetError> {
    if targets.len() > 1 && reads_as_commit_id(r#ref) {
        let refused = targets
            .iter()
            .map(|target| RepoReset::of(target, ResetResult::RefusedAmbiguousSha, ""))
            .collect();
        return Ok(Preflight::Refused(refused));
    }
    let refs = targets
        .iter()
        .map(|target| ref_tokens::expand(r#ref, &target.repo, &target.main_branch))
        .collect::<Result<Vec<_>, _>>()
        .map_err(ResetError::RefToken)?;

    let mut refused = Vec::new();
    let mut present = Vec::new();
    for (target, resolved) in targets.iter().zip(&refs) {
        if history::has_ref(ports, target, resolved)? {
            present.push(target);
        } else {
            refused.push(RepoReset::of(target, ResetResult::RefusedMissingRef, ""));
        }
    }
    if mode == ResetMode::Hard && !force {
        for target in present {
            if let Some(result) = lost_work(ports, target)? {
                refused.push(RepoReset::of(target, result, ""));
            }
        }
    }
    Ok(if refused.is_empty() {
        Preflight::Clear(refs)
    } else {
        Preflight::Refused(refused)
    })
}

/// Whether `ref` could be an abbreviated, or a full, commit id: 4 to 40 hexadecimal digits.
fn reads_as_commit_id(r#ref: &str) -> bool {
    (4..=40).contains(&r#ref.len()) && r#ref.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// The refusal of a hard reset of `target`, when it would lose work: changes of tracked files, or commits that
/// what the current branch is measured against lacks.
fn lost_work(ports: &Ports<'_>, target: &Selected) -> Result<Option<ResetResult>, GitFailure> {
    if git::dirty(ports.programs, ports.tracer, &target.repo, &target.path)? {
        return Ok(Some(ResetResult::RefusedDirty));
    }
    let safety = history::safety_ref(ports, target, Branch::Head)?;
    let unpushed = history::unpushed(ports, target, "HEAD", &safety)?;
    Ok((unpushed > 0).then_some(ResetResult::RefusedAbandonment))
}

/// Moves each target to its ref, in order, each reported as it is reached. Answers whether all were moved.
fn execute(
    ports: &Ports<'_>,
    started: &ResetEvent<'_>,
    targets: &[Selected],
    refs: &[String],
    mode: ResetMode,
    diagnostics: &mut Diagnostics<'_>,
    sink: &mut ResetSink<'_>,
) -> Result<bool, Termination> {
    sink(started, diagnostics)?;
    let mut success = true;
    for (target, resolved) in targets.iter().zip(refs) {
        let row = if !success {
            RepoReset::of(target, ResetResult::Unattempted, resolved)
        } else {
            match moved(ports, target, mode, resolved) {
                Ok(previous) => RepoReset {
                    previous,
                    ..RepoReset::of(target, ResetResult::Reset, resolved)
                },
                Err(failure) => {
                    success = false;
                    let error = match failure {
                        GitFailure::Repo(error) => rendered(&error),
                        GitFailure::Internal(error) => error.to_string(),
                    };
                    RepoReset {
                        error: Some(error),
                        ..RepoReset::of(target, ResetResult::Failed, resolved)
                    }
                }
            }
        };
        sink(&ResetEvent::Repo(&row), diagnostics)?;
    }
    sink(&ResetEvent::Completed { success }, diagnostics)?;
    Ok(success)
}

/// Resets `target` to `ref`, and answers the commit `HEAD` named just before.
fn moved(
    ports: &Ports<'_>,
    target: &Selected,
    mode: ResetMode,
    r#ref: &str,
) -> Result<Option<Sha>, GitFailure> {
    let previous = history::commit(ports, target, "HEAD")?;
    git::reset(
        ports.programs,
        ports.tracer,
        &target.repo,
        &target.path,
        mode.flag(),
        r#ref,
    )?;
    Ok(previous)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn four_to_forty_hexadecimal_digits_read_as_a_commit_id() {
        for id in ["abc1", "ABC1234", &"0".repeat(40)] {
            assert!(reads_as_commit_id(id), "{id}");
        }
        for other in [
            "abc",
            &"0".repeat(41),
            "main",
            "refs/heads/abc1234",
            "abc1~1",
            "",
        ] {
            assert!(!reads_as_commit_id(other), "{other}");
        }
    }
}
