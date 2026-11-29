//! The adoption of a feature branch into every non-pinned worktree of one environment, as `ws checkout` does.
//!
//! Nothing is fetched: every ref is read from the repository as it is. Every worktree is checked before any is
//! moved, and one refusal leaves them all as they were. The worktrees are then moved one at a time, and the
//! first failure stops the run with nothing rolled back.
//!
//! Every git call runs through [`Ports::in_own_repository`], so that an inherited variable cannot have a check
//! answer for, or a move change, a repository other than the selected one.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::path::Path;

use crate::config_load;
use crate::diagnostics::{self, Diagnostics};
use crate::drift;
use crate::env_name::{self, Reserved};
use crate::env_selection::EnvRule;
use crate::git::{self, GitFailure, Sha};
use crate::history::{self, Branch, HistoryError};
use crate::pins::outcome::rendered;
use crate::ports::Ports;
use crate::ref_tokens::{self, RefTokenError};
use crate::state_registry;
use crate::targets::{self, Missing, Pattern, SelectError, Selected};
use crate::termination::{
    ConfigError, EnvNameError, GitOperation, InternalError, RepoError, SelectionError,
};

/// What became of one worktree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CheckoutResult {
    /// Moved to `origin/<feature>`.
    ResetFeature,
    /// Moved to `origin/<main_branch>`, tracking `origin/<feature>`.
    ResetMain,
    /// A tracked file has a change. `--force` bypasses it.
    RefusedDirty,
    /// `HEAD` or the environment's branch holds commits the move would leave behind. `--force` bypasses it.
    RefusedAbandonment,
    /// No repository of the run has the feature branch. `--new` lifts it; `--force` does not.
    RefusedUnknownBranch,
    /// The repository has neither the feature branch nor its main branch. Nothing bypasses it.
    RefusedMissingRef,
    /// An untracked file is in the way of a file of the target. `--force` bypasses it.
    RefusedUntracked,
    /// A step of the move failed; the run stopped here.
    Failed,
    /// The run stopped before this worktree, which is untouched.
    Unattempted,
}

impl CheckoutResult {
    /// The name of the result in a document and in the table.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::ResetFeature => "reset-feature",
            Self::ResetMain => "reset-main",
            Self::RefusedDirty => "refused-dirty",
            Self::RefusedAbandonment => "refused-abandonment",
            Self::RefusedUnknownBranch => "refused-unknown-branch",
            Self::RefusedMissingRef => "refused-missing-ref",
            Self::RefusedUntracked => "refused-untracked",
            Self::Failed => "failed",
            Self::Unattempted => "unattempted",
        }
    }

    /// Whether the worktree was moved and connected.
    pub(crate) fn adopted(self) -> bool {
        matches!(self, Self::ResetFeature | Self::ResetMain)
    }
}

/// Where a worktree was before its pointer moved: the commit of `HEAD` and that of the environment's branch,
/// each `None` when it named no commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Previous {
    pub head: Option<Sha>,
    pub branch: Option<Sha>,
}

/// The step of the move of one worktree, in the order they run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Step {
    /// The move of the environment's branch and of `HEAD`, which failed with both where they were. git may have
    /// updated the files before it failed.
    Move,
    /// The same move, which failed after it had moved the branch or `HEAD`, or left them unreadable.
    PartialMove,
    /// The write of the branch's upstream. Until it succeeds the branch has its old tracking.
    Tracking,
    /// The write of `push.default`.
    PushDefault,
}

/// What a failed worktree stopped at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Stop {
    /// The step that failed.
    pub step: Step,
    /// The ref the worktree was being moved to.
    pub target_rev: String,
}

/// The row of one worktree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RepoCheckout {
    pub repo_name: String,
    pub result: CheckoutResult,
    /// Present once the worktree's pointer moved, also when the move then failed.
    pub previous: Option<Previous>,
    /// Of a failed worktree: the message of the error, with what git wrote.
    pub error: Option<String>,
    /// Of a worktree refused for untracked files: the paths in the way, each as git lists it, in that order.
    pub blocking: Vec<String>,
    /// Of a failed worktree: where it stopped. No document carries it.
    pub stop: Option<Stop>,
}

impl RepoCheckout {
    /// A row with nothing but its result.
    fn of(repo: &str, result: CheckoutResult) -> Self {
        Self {
            repo_name: repo.to_owned(),
            result,
            previous: None,
            error: None,
            blocking: Vec::new(),
            stop: None,
        }
    }
}

/// What a checkout did.
#[derive(Debug)]
pub(crate) struct CheckoutReport {
    pub env: String,
    /// The feature branch as typed.
    pub feature_branch: String,
    /// A worktree was refused, and nothing was written: `repos` holds the refused ones alone. Otherwise it
    /// holds every target, in order.
    pub aborted: bool,
    pub repos: Vec<RepoCheckout>,
    /// The worktrees of the environment that are not there, each warned.
    pub missing: Vec<(Selected, Missing)>,
}

impl CheckoutReport {
    /// Every row is of a worktree that was moved and connected.
    pub(crate) fn success(&self) -> bool {
        self.repos.iter().all(|row| row.result.adopted())
    }
}

/// Why `ws checkout` ended before any effect.
#[derive(Debug, thiserror::Error)]
pub enum CheckoutError {
    /// The workspace root was not found, or the configuration did not load.
    #[error(transparent)]
    Config(Box<ConfigError>),
    #[error(transparent)]
    EnvName(EnvNameError),
    #[error(transparent)]
    Selection(SelectionError),
    #[error(transparent)]
    RefToken(RefTokenError),
    /// The feature branch, with its tokens expanded, is no branch name.
    #[error(transparent)]
    History(HistoryError),
    /// A git call of a safety probe failed.
    #[error(transparent)]
    Repo(Box<RepoError>),
    /// A git could not be started, or a candidate directory could not be listed.
    #[error(transparent)]
    Internal(Box<InternalError>),
}

impl From<ConfigError> for CheckoutError {
    fn from(error: ConfigError) -> Self {
        Self::Config(Box::new(error))
    }
}

impl From<InternalError> for CheckoutError {
    fn from(error: InternalError) -> Self {
        Self::Internal(Box::new(error))
    }
}

impl From<SelectError> for CheckoutError {
    fn from(error: SelectError) -> Self {
        match error {
            SelectError::EnvName(error) => Self::EnvName(error),
            SelectError::Selection(error) => Self::Selection(error),
            SelectError::Internal(error) => error.into(),
        }
    }
}

impl From<GitFailure> for CheckoutError {
    fn from(failure: GitFailure) -> Self {
        match failure {
            GitFailure::Repo(error) => Self::Repo(error),
            GitFailure::Internal(error) => Self::Internal(error),
        }
    }
}

/// One worktree to adopt the branch into, with the refs of its own repository.
struct Target {
    worktree: Selected,
    /// `origin/<feature branch>`, its tokens expanded for this repository.
    feature_ref: String,
    /// `origin/<main branch>` of this repository.
    main_ref: String,
}

/// A target with whether its repository has the feature branch. It says nothing of whether the target is
/// refused.
struct Probed<'t> {
    target: &'t Target,
    have: bool,
}

impl Probed<'_> {
    /// The ref the worktree moves to: the feature branch where the repository has it, else its main branch.
    fn target_rev(&self) -> &str {
        if self.have {
            &self.target.feature_ref
        } else {
            &self.target.main_ref
        }
    }
}

/// Adopts `feature_branch` into every worktree of the environment `env` whose repository is not pinned.
///
/// The drift notice of the workspace is written first. `env` is one environment by name, never a glob. Each
/// worktree is checked in order and takes its first refusal; any refusal answers the report of the refused
/// ones with nothing written. `new` lifts the refusal of a branch no repository has, and `force` those of
/// local work that the move would discard.
///
/// A failure before any worktree moved is the error. From the first move on, a failure is the row of its
/// worktree, and every worktree after it is left as it was.
pub(crate) fn checkout(
    ports: &Ports<'_>,
    diagnostics: &mut Diagnostics<'_>,
    start: &Path,
    env: &str,
    feature_branch: &str,
    force: bool,
    new: bool,
) -> Result<CheckoutReport, CheckoutError> {
    let workspace = config_load::load(ports.files, start)?;
    let root = &workspace.root;
    let config = &workspace.config;
    let drift = drift::detect(ports.files, root, &config.project_repositories)?;
    if let Some(line) = drift::notice_line(&drift) {
        diagnostics::notice(diagnostics.err, &line);
    }
    // The selection checks only a name that holds no glob character, and matches one that does.
    env_name::check(env, &Reserved::of(config)).map_err(CheckoutError::EnvName)?;
    let registry = state_registry::read_in_order(ports.files, root)?;
    let every = Pattern {
        env: env.to_owned(),
        repo: "*".to_owned(),
    };
    let selection = targets::select(
        ports.files,
        diagnostics,
        root,
        config,
        &registry,
        &[every],
        EnvRule::Named,
    )?;

    let targets = selection
        .worktrees
        .into_iter()
        .filter(|worktree| !worktree.pinned)
        .map(|worktree| {
            let typed = format!("origin/{feature_branch}");
            let feature_ref = ref_tokens::expand(&typed, &worktree.repo, &worktree.main_branch)
                .map_err(CheckoutError::RefToken)?;
            let branch = tracked_branch(&feature_ref);
            if let Some(fault) = env_name::feature_branch_fault(branch) {
                let name = branch.to_owned();
                let error = HistoryError::NotABranchName { name, fault };
                return Err(CheckoutError::History(error));
            }
            let main_ref = format!("origin/{}", worktree.main_branch);
            Ok(Target {
                worktree,
                feature_ref,
                main_ref,
            })
        })
        .collect::<Result<Vec<Target>, CheckoutError>>()?;

    let report = |aborted, repos| CheckoutReport {
        env: env.to_owned(),
        feature_branch: feature_branch.to_owned(),
        aborted,
        repos,
        missing: selection.missing,
    };
    ports.in_own_repository(|ports| match preflight(ports, env, &targets, force, new)? {
        Err(refused) => Ok(report(true, refused)),
        Ok(cleared) => Ok(report(false, execute(ports, env, &cleared, force)?)),
    })
}

/// The checks of every target, in order, before any is moved: the targets to move, or the rows of the refused
/// ones. Nothing is written.
fn preflight<'t>(
    ports: &Ports<'_>,
    env: &str,
    targets: &'t [Target],
    force: bool,
    new: bool,
) -> Result<Result<Vec<Probed<'t>>, Vec<RepoCheckout>>, GitFailure> {
    let mut probed = Vec::new();
    for target in targets {
        let have = history::has_ref(ports, &target.worktree, &target.feature_ref)?;
        probed.push(Probed { target, have });
    }
    if !new && !probed.is_empty() && probed.iter().all(|target| !target.have) {
        let result = CheckoutResult::RefusedUnknownBranch;
        let rows = targets
            .iter()
            .map(|target| RepoCheckout::of(&target.worktree.repo, result));
        return Ok(Err(rows.collect()));
    }

    let mut refused = Vec::new();
    for target in &probed {
        if let Some(row) = refusal(ports, env, target, force)? {
            refused.push(row);
        }
    }
    Ok(if refused.is_empty() {
        Ok(probed)
    } else {
        Err(refused)
    })
}

/// The first refusal of one target, if it has any.
fn refusal(
    ports: &Ports<'_>,
    env: &str,
    target: &Probed<'_>,
    force: bool,
) -> Result<Option<RepoCheckout>, GitFailure> {
    let worktree = &target.target.worktree;
    let (programs, tracer) = (ports.programs, ports.tracer);
    let (repo, path) = (worktree.repo.as_str(), worktree.path.as_path());
    let refused = |result| Ok(Some(RepoCheckout::of(repo, result)));

    if !target.have && !history::has_ref(ports, worktree, &target.target.main_ref)? {
        return refused(CheckoutResult::RefusedMissingRef);
    }
    if force {
        return Ok(None);
    }
    if git::dirty(programs, tracer, repo, path)? {
        return refused(CheckoutResult::RefusedDirty);
    }
    let safety = history::safety_ref(ports, worktree, Branch::Head)?;
    if history::unpushed(ports, worktree, "HEAD", &safety)? > 0 {
        return refused(CheckoutResult::RefusedAbandonment);
    }
    // The commits of the environment's branch are those of `HEAD` when `HEAD` is on it.
    let env_branch = format!("refs/heads/{env}");
    if history::active_branch(ports, worktree)?.as_deref() != Some(env)
        && history::has_ref(ports, worktree, &env_branch)?
    {
        let safety = history::safety_ref(ports, worktree, Branch::Named(env))?;
        if history::unpushed(ports, worktree, &env_branch, &safety)? > 0 {
            return refused(CheckoutResult::RefusedAbandonment);
        }
    }
    let untracked = git::untracked(programs, tracer, repo, path)?;
    let incoming = git::tree_paths(programs, tracer, repo, path, target.target_rev())?;
    let blocking = blocking(&untracked, &incoming);
    if !blocking.is_empty() {
        return Ok(Some(RepoCheckout {
            blocking,
            ..RepoCheckout::of(repo, CheckoutResult::RefusedUntracked)
        }));
    }
    Ok(None)
}

/// The paths of `untracked` that are in the way of `incoming`, the paths of the files the target holds, in the
/// order of `untracked` and each as text.
///
/// A path is in the way when it is one of `incoming`, when it is a directory above one, or when it lies below
/// one. Paths are compared as bytes. The entry of an untracked repository ends in `/` and is compared without
/// it.
fn blocking(untracked: &[Vec<u8>], incoming: &[Vec<u8>]) -> Vec<String> {
    let files: BTreeSet<&[u8]> = incoming.iter().map(Vec::as_slice).collect();
    let directories: BTreeSet<&[u8]> = incoming.iter().flat_map(|path| above(path)).collect();
    untracked
        .iter()
        .filter(|listed| {
            let path = listed.strip_suffix(b"/").unwrap_or(listed);
            files.contains(path)
                || directories.contains(path)
                || above(path).any(|directory| files.contains(directory))
        })
        .map(|listed| String::from_utf8_lossy(listed).into_owned())
        .collect()
}

/// Every directory above `path`, each without a trailing `/`.
fn above(path: &[u8]) -> impl Iterator<Item = &[u8]> {
    path.iter()
        .enumerate()
        .filter(|(_, byte)| **byte == b'/')
        .map(|(at, _)| &path[..at])
}

/// Moves each target in turn, and answers the row of every one. The first that fails stops the run: those
/// after it are not attempted, and nothing is rolled back.
///
/// A git that cannot be started is the error only while no worktree has moved; after that it is the failure
/// of its row, so that the report still tells what moved.
fn execute(
    ports: &Ports<'_>,
    env: &str,
    targets: &[Probed<'_>],
    force: bool,
) -> Result<Vec<RepoCheckout>, CheckoutError> {
    let mut rows: Vec<RepoCheckout> = Vec::new();
    let mut stopped = false;
    let mut any_moved = false;
    for target in targets {
        let repo = target.target.worktree.repo.as_str();
        if stopped {
            rows.push(RepoCheckout::of(repo, CheckoutResult::Unattempted));
            continue;
        }
        let mut previous = None;
        let moved = adopt(ports, env, target, force, &mut previous);
        any_moved |= previous.is_some();
        let row = match moved {
            Ok(()) => RepoCheckout {
                previous,
                ..RepoCheckout::of(repo, result_of(target.have))
            },
            Err((_, GitFailure::Internal(error))) if !any_moved => {
                return Err(CheckoutError::Internal(error));
            }
            Err((step, failure)) => {
                stopped = true;
                RepoCheckout {
                    previous,
                    error: Some(match failure {
                        GitFailure::Repo(error) => rendered(&error),
                        GitFailure::Internal(error) => error.to_string(),
                    }),
                    stop: Some(Stop {
                        step,
                        target_rev: target.target_rev().to_owned(),
                    }),
                    ..RepoCheckout::of(repo, CheckoutResult::Failed)
                }
            }
        };
        rows.push(row);
    }
    Ok(rows)
}

/// The result of a worktree that was moved, by whether its repository has the feature branch.
fn result_of(have: bool) -> CheckoutResult {
    if have {
        CheckoutResult::ResetFeature
    } else {
        CheckoutResult::ResetMain
    }
}

/// Where a worktree is: the branch `HEAD` is on, and the commits of `HEAD` and of the environment's branch.
fn position(
    ports: &Ports<'_>,
    env: &str,
    worktree: &Selected,
) -> Result<(Option<String>, Previous), GitFailure> {
    let attached = history::active_branch(ports, worktree)?;
    let commits = Previous {
        head: history::commit(ports, worktree, "HEAD")?,
        branch: history::commit(ports, worktree, &format!("refs/heads/{env}"))?,
    };
    Ok((attached, commits))
}

/// The steps of one target: where it is read, its branch and `HEAD` moved, its upstream written, and
/// `push.default` set. `previous` is filled once a pointer moved. A failure names the step it was in.
///
/// A failed `git checkout` may have moved a pointer: it runs the `post-checkout` hook after the move and exits
/// with the hook's status, and it can write the branch and then fail to write `HEAD`. So the worktree is read
/// again.
fn adopt(
    ports: &Ports<'_>,
    env: &str,
    target: &Probed<'_>,
    force: bool,
    previous: &mut Option<Previous>,
) -> Result<(), (Step, GitFailure)> {
    let worktree = &target.target.worktree;
    let (programs, tracer) = (ports.programs, ports.tracer);
    let (repo, path) = (worktree.repo.as_str(), worktree.path.as_path());
    let at = |step| move |failure| (step, failure);

    let before = position(ports, env, worktree).map_err(at(Step::Move))?;
    let moved = git::checkout_reset(
        programs,
        tracer,
        repo,
        path,
        env,
        target.target_rev(),
        force,
    );
    if let Err(failure) = moved {
        // A git that could not be started moved nothing.
        let stayed = matches!(failure, GitFailure::Internal(_))
            || position(ports, env, worktree).is_ok_and(|now| now == before);
        if stayed {
            return Err((Step::Move, failure));
        }
        *previous = Some(before.1);
        return Err((Step::PartialMove, failure));
    }
    *previous = Some(before.1);

    // Written directly, so that a branch `origin` does not have yet can be tracked.
    let feature = tracked_branch(&target.target.feature_ref);
    let operation = GitOperation::SetUpstream;
    let head = OsStr::new(env);
    git::write_upstream(
        programs,
        tracer,
        repo,
        path,
        operation,
        head,
        ("origin", feature),
    )
    .map_err(at(Step::Tracking))?;
    git::set_push_default_upstream(programs, tracer, repo, path).map_err(at(Step::PushDefault))
}

/// The branch of `origin` that `feature_ref`, an `origin/<branch>`, names.
fn tracked_branch(feature_ref: &str) -> &str {
    feature_ref
        .split_once('/')
        .map_or(feature_ref, |(_, branch)| branch)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths(paths: &[&str]) -> Vec<Vec<u8>> {
        paths.iter().map(|path| path.as_bytes().to_vec()).collect()
    }

    fn blocked(untracked: &[&str], incoming: &[&str]) -> Vec<String> {
        blocking(&paths(untracked), &paths(incoming))
    }

    #[test]
    fn an_untracked_path_at_an_incoming_one_blocks() {
        assert_eq!(blocked(&["a.txt"], &["a.txt"]), ["a.txt"]);
        assert_eq!(blocked(&["src/a.txt"], &["b", "src/a.txt"]), ["src/a.txt"]);
    }

    #[test]
    fn an_untracked_path_that_is_a_directory_above_an_incoming_one_blocks() {
        assert_eq!(blocked(&["docs"], &["docs/a"]), ["docs"]);
        assert_eq!(blocked(&["a/b"], &["a/b/c/d.txt"]), ["a/b"]);
    }

    #[test]
    fn an_untracked_path_below_an_incoming_one_blocks() {
        assert_eq!(blocked(&["docs/a"], &["docs"]), ["docs/a"]);
        assert_eq!(blocked(&["a/b/c/d.txt"], &["a/b"]), ["a/b/c/d.txt"]);
    }

    #[test]
    fn a_sibling_that_only_shares_a_prefix_does_not_block() {
        assert!(blocked(&["doc"], &["docs/a"]).is_empty());
        assert!(blocked(&["docs/a"], &["doc"]).is_empty());
        assert!(blocked(&["docs/b"], &["docs/a"]).is_empty());
        assert!(blocked(&["docs-old/a"], &["docs/a"]).is_empty());
        assert!(blocked(&["a.txt"], &[]).is_empty());
        assert!(blocked(&[], &["a.txt"]).is_empty());
    }

    #[test]
    fn an_untracked_repository_is_compared_without_its_slash_and_reported_with_it() {
        assert_eq!(blocked(&["vendor/"], &["vendor/lib.rs"]), ["vendor/"]);
        assert_eq!(blocked(&["vendor/"], &["vendor"]), ["vendor/"]);
        assert!(blocked(&["vendor/"], &["vendored"]).is_empty());
    }

    #[test]
    fn the_blocking_paths_keep_the_order_of_the_untracked_listing() {
        assert_eq!(
            blocked(&["z", "free", "a/b", "m"], &["a/b", "m/n", "z"]),
            ["z", "a/b", "m"]
        );
    }

    #[test]
    fn paths_are_compared_as_bytes_and_one_that_is_no_text_is_reported_lossily() {
        let untracked = vec![b"n\xff".to_vec(), b"n\xfe".to_vec()];
        let incoming = vec![b"n\xff".to_vec()];

        assert_eq!(blocking(&untracked, &incoming), ["n\u{fffd}"]);
    }

    #[test]
    fn the_tracked_branch_is_the_ref_after_its_first_slash() {
        assert_eq!(tracked_branch("origin/feat/x"), "feat/x");
        assert_eq!(tracked_branch("origin/main"), "main");
    }

    #[test]
    fn each_result_has_its_name() {
        let names = [
            (CheckoutResult::ResetFeature, "reset-feature"),
            (CheckoutResult::ResetMain, "reset-main"),
            (CheckoutResult::RefusedDirty, "refused-dirty"),
            (CheckoutResult::RefusedAbandonment, "refused-abandonment"),
            (
                CheckoutResult::RefusedUnknownBranch,
                "refused-unknown-branch",
            ),
            (CheckoutResult::RefusedMissingRef, "refused-missing-ref"),
            (CheckoutResult::RefusedUntracked, "refused-untracked"),
            (CheckoutResult::Failed, "failed"),
            (CheckoutResult::Unattempted, "unattempted"),
        ];

        for (result, name) in names {
            assert_eq!(result.name(), name);
        }
    }

    #[test]
    fn a_run_succeeds_only_when_every_worktree_was_moved() {
        let report = |results: &[CheckoutResult]| CheckoutReport {
            env: "alpha".to_owned(),
            feature_branch: "feat/x".to_owned(),
            aborted: false,
            repos: results
                .iter()
                .map(|result| RepoCheckout::of("api", *result))
                .collect(),
            missing: Vec::new(),
        };

        assert!(report(&[]).success());
        assert!(report(&[CheckoutResult::ResetFeature, CheckoutResult::ResetMain]).success());
        for result in [
            CheckoutResult::RefusedDirty,
            CheckoutResult::RefusedAbandonment,
            CheckoutResult::RefusedUnknownBranch,
            CheckoutResult::RefusedMissingRef,
            CheckoutResult::RefusedUntracked,
            CheckoutResult::Failed,
            CheckoutResult::Unattempted,
        ] {
            assert!(
                !report(&[CheckoutResult::ResetFeature, result]).success(),
                "{result:?}"
            );
        }
    }
}
