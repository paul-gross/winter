//! The entry `push` calls: publishes each selected worktree to the branch its own configuration tracks on
//! `origin`, and each standalone to what it tracks, one repository at a time.
//!
//! After a push, the local copy of the branch pushed to is fast-forwarded in the source checkout when it was
//! level with the remote before.

use std::path::Path;

use crate::config_lock::RefKind;
use crate::config_model::WorkspaceConfig;
use crate::diagnostics::{self, Diagnostics, Record};
use crate::git::{self, GitFailure};
use crate::logging::Level;
use crate::pins::outcome::rendered;
use crate::pins::resolve;
use crate::ports::Ports;
use crate::process::ProcessEnv;
use crate::refresh::{self, Scope};
use crate::status;
use crate::targets::{Missing, Pattern, SelectError, Selected};
use crate::termination::{ConfigError, EnvNameError, GitOperation, InternalError, SelectionError};
use crate::workspace_files::{PROJECTS_DIR, location};

/// The module a record of a push names as its origin.
const ORIGIN: &str = "push";

/// The error of a worktree that tracks no branch of `origin`.
const NO_DESTINATION: &str = "no upstream — run `winter-workspace connect` first";

/// The error of a standalone that tracks nothing.
const NO_STANDALONE_UPSTREAM: &str = "no upstream — set one with `git branch --set-upstream-to`";

/// Which worktrees of the selected ones are pushed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PinnedScope {
    /// The default: those of the repositories that are not pinned.
    Exclude,
    /// `--include-pinned`.
    Include,
    /// `--only-pinned`.
    Only,
}

/// A combination of the pinned options that is refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum PinnedScopeError {
    #[error(
        "--include-pinned / --only-pinned cannot be combined with --standalone (standalone repos aren't pinned)"
    )]
    PinnedWithStandalone,
    #[error("--include-pinned and --only-pinned are mutually exclusive")]
    IncludeWithOnly,
}

impl PinnedScope {
    /// The scope of `--include-pinned` and `--only-pinned`, given whether `--standalone` was. The refusal of
    /// either with `--standalone` comes first.
    pub(crate) fn of(
        standalone: bool,
        include: bool,
        only: bool,
    ) -> Result<Self, PinnedScopeError> {
        match (include, only) {
            (false, false) => Ok(Self::Exclude),
            _ if standalone => Err(PinnedScopeError::PinnedWithStandalone),
            (true, true) => Err(PinnedScopeError::IncludeWithOnly),
            (true, false) => Ok(Self::Include),
            (false, true) => Ok(Self::Only),
        }
    }

    /// Whether a worktree of a repository that is `pinned`, or not, is in scope.
    fn keeps(self, pinned: bool) -> bool {
        match self {
            Self::Exclude => !pinned,
            Self::Include => true,
            Self::Only => pinned,
        }
    }
}

/// What became of one repository.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PushStatus {
    /// `git push` ran and succeeded.
    Pushed,
    /// Nothing is ahead; `git push` did not run.
    UpToDate,
    /// `git push`, or a read before it, failed.
    Failed,
    /// There is no destination to push to.
    NoUpstream,
    /// A pinned worktree with commits, left out by the pinned scope.
    SkippedPinned,
    /// A standalone held at a tag or a commit.
    HeldPin,
}

impl PushStatus {
    /// The name of the status in a document.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Pushed => "pushed",
            Self::UpToDate => "up_to_date",
            Self::Failed => "failed",
            Self::NoUpstream => "no_upstream",
            Self::SkippedPinned => "skipped_pinned",
            Self::HeldPin => "held_pin",
        }
    }
}

/// What became of the local copy of a branch that was pushed to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LocalFastForward {
    pub branch: String,
    pub advanced: bool,
    /// The commits it moved; 0 when it was skipped.
    pub commits: u64,
    /// `not in sync`, `dirty`, or `ff failed`.
    pub skipped_reason: Option<String>,
}

/// The row of one repository.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PushOutcome {
    pub repo_name: String,
    pub pushed: bool,
    /// The commits the push carried; 0 when nothing was pushed.
    pub commits: u64,
    pub error: Option<String>,
    pub local_ff: Option<LocalFastForward>,
    pub status: PushStatus,
}

impl PushOutcome {
    /// A row of a repository that was not pushed and has nothing to tell.
    fn unpushed(repo: &str, status: PushStatus) -> Self {
        Self {
            repo_name: repo.to_owned(),
            pushed: false,
            commits: 0,
            error: None,
            local_ff: None,
            status,
        }
    }

    /// The row of a repository that was not pushed, with why.
    fn refused(repo: &str, status: PushStatus, error: String) -> Self {
        Self {
            error: Some(error),
            ..Self::unpushed(repo, status)
        }
    }
}

/// The rows of one environment, in selection order, those of the skipped pinned worktrees last.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EnvPush {
    pub env: String,
    pub repos: Vec<PushOutcome>,
}

/// An environment of which nothing was in scope while commits were waiting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EnvSkipped {
    pub env: String,
    pub reason: String,
}

/// What a push did.
#[derive(Debug, Default)]
pub(crate) struct PushReport {
    pub envs: Vec<EnvPush>,
    pub standalone: Vec<PushOutcome>,
    pub skipped: Vec<EnvSkipped>,
    /// The matched worktrees that are not there, each warned.
    pub missing_worktrees: Vec<(Selected, Missing)>,
    /// The standalones that are not there, each warned.
    pub missing_standalones: Vec<(String, Missing)>,
}

impl PushReport {
    /// No row is failed or without an upstream, and no environment was skipped.
    pub(crate) fn success(&self) -> bool {
        self.skipped.is_empty()
            && self
                .envs
                .iter()
                .flat_map(|env| &env.repos)
                .chain(&self.standalone)
                .all(|row| !matches!(row.status, PushStatus::Failed | PushStatus::NoUpstream))
    }
}

/// Why nothing was pushed, or why the run could not go on.
#[derive(Debug, thiserror::Error)]
pub(crate) enum PushError {
    #[error(transparent)]
    Config(Box<ConfigError>),
    #[error(transparent)]
    EnvName(EnvNameError),
    #[error(transparent)]
    Selection(SelectionError),
    #[error(transparent)]
    Internal(Box<InternalError>),
}

impl From<ConfigError> for PushError {
    fn from(error: ConfigError) -> Self {
        Self::Config(Box::new(error))
    }
}

impl From<InternalError> for PushError {
    fn from(error: InternalError) -> Self {
        Self::Internal(Box::new(error))
    }
}

impl From<SelectError> for PushError {
    fn from(error: SelectError) -> Self {
        match error {
            SelectError::EnvName(error) => Self::EnvName(error),
            SelectError::Selection(error) => Self::Selection(error),
            SelectError::Internal(error) => error.into(),
        }
    }
}

/// Pushes the worktrees `patterns` select among the environments present, every one when there is none, and
/// the standalones, as `scope` says; `pinned` says which of the worktrees are pushed.
///
/// The drift notice of the workspace is written first. Repositories are pushed one at a time on this thread:
/// each environment in order, then each standalone. The failure of one is its row and stops no other. A git
/// that cannot be started ends the run.
pub(crate) fn push(
    ports: &Ports<'_>,
    env: &ProcessEnv,
    diagnostics: &mut Diagnostics<'_>,
    start: &Path,
    patterns: &[Pattern],
    scope: Scope,
    pinned: PinnedScope,
) -> Result<PushReport, PushError> {
    let reached = refresh::reach::<PushError>(ports.files, diagnostics, start, patterns, scope)?;
    let root = &reached.workspace.root;
    let config = &reached.workspace.config;
    let mut report = PushReport {
        missing_worktrees: reached.missing_worktrees,
        missing_standalones: reached.missing_standalones,
        ..PushReport::default()
    };

    let mut run = Run {
        ports,
        env,
        diagnostics,
        root,
    };
    // The selection lists the worktrees of an environment next to each other.
    for worktrees in reached.worktrees.chunk_by(|one, next| one.env == next.env) {
        run.environment(worktrees, pinned, &mut report)?;
    }
    for (name, path) in &reached.standalones {
        let row = run.standalone(config, name, path);
        report
            .standalone
            .push(row.or_else(|failure| failed(name, failure))?);
    }
    Ok(report)
}

/// The failed row of a repository whose git call failed; a git that could not be started ends the run.
fn failed(repo: &str, failure: GitFailure) -> Result<PushOutcome, PushError> {
    match failure {
        GitFailure::Repo(error) => Ok(PushOutcome::refused(
            repo,
            PushStatus::Failed,
            rendered(&error),
        )),
        GitFailure::Internal(error) => Err(PushError::Internal(error)),
    }
}

/// Whether a worktree has commits to push, given the commits it is ahead of what it tracks and of the main
/// branch, and whether what it tracks was there to count against.
///
/// A pinned one is ahead only of what it tracks. One that is not pinned also has them when nothing it tracks
/// was there and it is ahead of the main branch, so that a branch never pushed is published.
fn candidate(
    pinned: bool,
    tracking_ahead: u64,
    tracking_ref_present: bool,
    main_ahead: u64,
) -> bool {
    tracking_ahead > 0 || (!pinned && !tracking_ref_present && main_ahead > 0)
}

/// Why an environment of which `waiting` pinned worktrees had commits, and nothing was in scope, was skipped.
fn skip_reason(waiting: usize) -> String {
    format!("{waiting} pinned repo(s) with commits skipped — use --include-pinned or --only-pinned")
}

/// What every repository of a run is pushed with.
struct Run<'r, 'p, 'd> {
    ports: &'r Ports<'p>,
    env: &'r ProcessEnv,
    diagnostics: &'r mut Diagnostics<'d>,
    root: &'r Path,
}

impl Run<'_, '_, '_> {
    /// Adds what one environment came to, `worktrees` being its selected ones.
    fn environment(
        &mut self,
        worktrees: &[Selected],
        pinned: PinnedScope,
        report: &mut PushReport,
    ) -> Result<(), PushError> {
        let Some(env) = worktrees.first().map(|worktree| worktree.env.clone()) else {
            return Ok(());
        };
        let mut rows = Vec::new();
        let any_in_scope = worktrees
            .iter()
            .any(|worktree| pinned.keeps(worktree.pinned));
        for worktree in worktrees
            .iter()
            .filter(|worktree| pinned.keeps(worktree.pinned))
        {
            let row = match self.has_commits(worktree) {
                Ok(true) => self.worktree(worktree),
                Ok(false) => Ok(PushOutcome::unpushed(&worktree.repo, PushStatus::UpToDate)),
                Err(failure) => Err(failure),
            };
            rows.push(row.or_else(|failure| failed(&worktree.repo, failure))?);
        }

        // Only the default leaves a pinned worktree out and still says that it has commits.
        let mut waiting = Vec::new();
        if pinned == PinnedScope::Exclude {
            for worktree in worktrees.iter().filter(|worktree| worktree.pinned) {
                match self.has_commits(worktree) {
                    Ok(true) => waiting.push(&worktree.repo),
                    Ok(false) => {}
                    Err(failure) => rows.push(failed(&worktree.repo, failure)?),
                }
            }
        }
        if any_in_scope {
            rows.extend(
                waiting
                    .iter()
                    .map(|repo| PushOutcome::unpushed(repo, PushStatus::SkippedPinned)),
            );
        } else if !waiting.is_empty() {
            report.skipped.push(EnvSkipped {
                env: env.clone(),
                reason: skip_reason(waiting.len()),
            });
        }
        if !rows.is_empty() {
            report.envs.push(EnvPush { env, repos: rows });
        }
        Ok(())
    }

    /// Whether the worktree is a candidate for a push. One git does not take for a work tree of its own is an
    /// error, so that nothing is pushed from a repository above it.
    fn has_commits(&self, worktree: &Selected) -> Result<bool, GitFailure> {
        refresh::check_checkout(self.ports, &worktree.repo, &worktree.path)?;
        let probed = status::probe(
            self.ports,
            &worktree.repo,
            &worktree.path,
            &worktree.main_branch,
            worktree.pinned,
        )?;
        let row = probed.row;
        Ok(candidate(
            worktree.pinned,
            row.tracking_ahead,
            row.tracking_ref_present,
            row.ahead,
        ))
    }

    /// Pushes one candidate worktree.
    fn worktree(&mut self, worktree: &Selected) -> Result<PushOutcome, GitFailure> {
        let (programs, tracer) = (self.ports.programs, self.ports.tracer);
        let (repo, path) = (worktree.repo.as_str(), worktree.path.as_path());
        let destination = git::destination(programs, tracer, repo, path)?;
        let (commits, refspec) = if worktree.pinned {
            let commits = match refresh::tracking_operand(self.ports, repo, path)? {
                Some(upstream) => self.count_or_zero(repo, path, &full_ref(&upstream))?,
                None => 0,
            };
            (commits, None)
        } else {
            let Some(branch) = destination.as_deref() else {
                return Ok(PushOutcome::refused(
                    repo,
                    PushStatus::NoUpstream,
                    NO_DESTINATION.to_owned(),
                ));
            };
            let published = remote_ref(branch);
            let base = if git::verify(programs, path, &published)? {
                published
            } else {
                remote_ref(&worktree.main_branch)
            };
            let commits = self.count_or_zero(repo, path, &base)?;
            (commits, Some(format!("HEAD:refs/heads/{branch}")))
        };
        // The tip of the branch before the push is what a local copy must have matched to be moved.
        let landing = match destination {
            Some(branch) => {
                git::verified(programs, path, &remote_ref(&branch))?.map(|tip| (branch, tip))
            }
            None => None,
        };

        let mut row = self.send(repo, path, refspec.as_deref(), commits)?;
        if let (true, Some((branch, before))) = (row.pushed, landing) {
            row.local_ff = self.fast_forward(repo, branch, &before)?;
        }
        Ok(row)
    }

    /// The commits of `HEAD` that `base` lacks; a count that cannot be taken is warned and is 0.
    fn count_or_zero(&mut self, repo: &str, path: &Path, base: &str) -> Result<u64, GitFailure> {
        match self.count(repo, path, base) {
            Err(GitFailure::Repo(error)) => {
                self.warn(&format!(
                    "could not count the commits to push of {repo}: {}",
                    rendered(&error)
                ));
                Ok(0)
            }
            counted => counted,
        }
    }

    fn count(&self, repo: &str, path: &Path, base: &str) -> Result<u64, GitFailure> {
        git::count_beyond(
            self.ports.programs,
            self.ports.tracer,
            repo,
            path,
            GitOperation::TrackingAheadProbe,
            "HEAD",
            base,
        )
    }

    /// Runs the push, and answers its row: a failed one is warned.
    fn send(
        &mut self,
        repo: &str,
        path: &Path,
        refspec: Option<&str>,
        commits: u64,
    ) -> Result<PushOutcome, GitFailure> {
        let sent = git::push(
            self.ports.programs,
            self.ports.tracer,
            self.env,
            self.diagnostics,
            repo,
            path,
            refspec,
        );
        match sent {
            Ok(()) => Ok(PushOutcome {
                pushed: true,
                commits,
                ..PushOutcome::unpushed(repo, PushStatus::Pushed)
            }),
            Err(GitFailure::Repo(error)) => {
                self.warn(&rendered(&error));
                Ok(PushOutcome::refused(
                    repo,
                    PushStatus::Failed,
                    rendered(&error),
                ))
            }
            Err(failure) => Err(failure),
        }
    }

    /// [`local_copy`] in the source checkout of `repo`. A git call of it that fails is warned and skips the
    /// copy, since the commits are on the remote by now.
    fn fast_forward(
        &mut self,
        repo: &str,
        branch: String,
        before: &str,
    ) -> Result<Option<LocalFastForward>, GitFailure> {
        let source = location(self.root, &Path::new(PROJECTS_DIR).join(repo));
        match local_copy(self.ports, repo, &source, &branch, before) {
            Ok(None) => Ok(None),
            Ok(Some(Copy::Advanced(commits))) => Ok(Some(LocalFastForward {
                branch,
                advanced: true,
                commits,
                skipped_reason: None,
            })),
            Ok(Some(Copy::Skipped(reason))) => Ok(Some(skipped(branch, reason))),
            Ok(Some(Copy::Left(why))) => {
                self.warn(&format!("local fast-forward failed for {repo}: {why}"));
                Ok(Some(skipped(branch, "ff failed")))
            }
            Err(GitFailure::Repo(error)) => {
                self.warn(&rendered(&error));
                Ok(Some(skipped(branch, "ff failed")))
            }
            Err(failure) => Err(failure),
        }
    }

    /// Pushes one standalone that is there, if it follows a branch and is ahead of what it tracks.
    fn standalone(
        &mut self,
        config: &WorkspaceConfig,
        name: &str,
        path: &Path,
    ) -> Result<PushOutcome, GitFailure> {
        refresh::check_checkout(self.ports, name, path)?;
        let declared = config
            .standalone_repositories
            .iter()
            .find(|standalone| standalone.common.name == name)
            .and_then(|standalone| standalone.reference.as_deref());
        if let Some(r#ref) = declared {
            let kind = resolve::resolve(self.ports, name, path, r#ref)?.kind;
            if matches!(kind, RefKind::Tag | RefKind::Commit) {
                return Ok(PushOutcome::unpushed(name, PushStatus::HeldPin));
            }
        }
        let Some(upstream) = refresh::tracking_operand(self.ports, name, path)? else {
            return Ok(PushOutcome::refused(
                name,
                PushStatus::NoUpstream,
                NO_STANDALONE_UPSTREAM.to_owned(),
            ));
        };
        match self.count(name, path, &full_ref(&upstream))? {
            0 => Ok(PushOutcome::unpushed(name, PushStatus::UpToDate)),
            ahead => self.send(name, path, None, ahead),
        }
    }

    fn warn(&mut self, message: &str) {
        diagnostics::record(
            &mut *self.diagnostics.err,
            self.diagnostics.log,
            &Record {
                level: Level::Warning,
                origin: ORIGIN,
                message,
                only_when_switched: false,
            },
        );
    }
}

/// The ref of the branch `branch` as last seen on `origin`, in full, so that a local branch named
/// `origin/<branch>` cannot stand in for it.
fn remote_ref(branch: &str) -> String {
    format!("refs/remotes/origin/{branch}")
}

/// The full ref of a tracking operand, `<remote>/<branch>`; a branch that tracks the remote `.` tracks a local
/// branch.
fn full_ref(upstream: &str) -> String {
    match upstream.strip_prefix("./") {
        Some(local) => format!("refs/heads/{local}"),
        None => format!("refs/remotes/{upstream}"),
    }
}

/// A local copy that was left where it was.
fn skipped(branch: String, reason: &str) -> LocalFastForward {
    LocalFastForward {
        branch,
        advanced: false,
        commits: 0,
        skipped_reason: Some(reason.to_owned()),
    }
}

/// What was done with a local copy that had something to do.
enum Copy {
    /// It moved by this many commits.
    Advanced(u64),
    Skipped(&'static str),
    /// It could not be moved, for a reason no call of git failed on.
    Left(String),
}

/// Moves the local branch `branch` of the repository of `source` to what was pushed to `origin`, when it was
/// at `before`, the tip of the remote's branch before the push.
///
/// `None` when there is no local branch, or nothing to move it to. A branch no worktree holds is moved with
/// its old value, so that one that changed meanwhile is refused; a clean worktree that holds it is
/// fast-forwarded. A branch being rebased or bisected is left where it is.
fn local_copy(
    ports: &Ports<'_>,
    repo: &str,
    source: &Path,
    branch: &str,
    before: &str,
) -> Result<Option<Copy>, GitFailure> {
    let (programs, tracer) = (ports.programs, ports.tracer);
    // A project with no source checkout has no local copy.
    if !ports.files.exists(source) {
        return Ok(None);
    }
    refresh::check_checkout(ports, repo, source)?;
    let reference = format!("refs/heads/{branch}");
    let Some(local) = git::verified(programs, source, &reference)? else {
        return Ok(None);
    };
    if local != before {
        return Ok(Some(Copy::Skipped("not in sync")));
    }
    let published = remote_ref(branch);
    let Some(new) = git::verified(programs, source, &published)? else {
        return Ok(None);
    };
    if new == local {
        return Ok(None);
    }
    let operation = GitOperation::LocalFastForward;
    let common = git::common_dir(ports.files, programs, tracer, repo, source)?;
    if git::branch_in_operation(ports.files, &common, branch) {
        return Ok(Some(Copy::Left(format!(
            "{branch} is being rebased or bisected"
        ))));
    }
    let Some(holder) = git::worktree_holding(programs, tracer, repo, source, branch)? else {
        git::update_ref(programs, tracer, repo, source, &reference, &new, &local)?;
        let commits = git::count_beyond(programs, tracer, repo, source, operation, &new, &local)?;
        return Ok(Some(Copy::Advanced(commits)));
    };
    // A program cannot be started in a worktree whose directory is gone.
    if !ports.files.is_dir(&holder) {
        return Ok(Some(Copy::Left(format!(
            "the worktree that holds {branch} is gone: {}",
            holder.display()
        ))));
    }
    if git::dirty(programs, tracer, repo, &holder)? {
        return Ok(Some(Copy::Skipped("dirty")));
    }
    git::fast_forward(programs, tracer, repo, &holder, &published, operation)?;
    let commits = git::count_beyond(programs, tracer, repo, &holder, operation, "HEAD", &local)?;
    Ok(Some(Copy::Advanced(commits)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(status: PushStatus) -> PushOutcome {
        PushOutcome::unpushed("api", status)
    }

    #[test]
    fn a_tracking_operand_is_read_as_a_full_ref() {
        assert_eq!(full_ref("origin/feat/x"), "refs/remotes/origin/feat/x");
        assert_eq!(full_ref("./main"), "refs/heads/main");
    }

    #[test]
    fn a_pinned_worktree_has_commits_only_ahead_of_what_it_tracks() {
        assert!(candidate(true, 1, true, 0));
        assert!(!candidate(true, 0, true, 3));
        assert!(!candidate(true, 0, false, 3));
    }

    #[test]
    fn an_unpinned_worktree_also_has_commits_over_main_when_it_tracks_nothing_there() {
        assert!(candidate(false, 1, true, 0));
        assert!(candidate(false, 0, false, 3));
        assert!(!candidate(false, 0, true, 3));
        assert!(!candidate(false, 0, false, 0));
    }

    #[test]
    fn each_pinned_scope_keeps_its_worktrees() {
        let kept = |scope: PinnedScope| [scope.keeps(false), scope.keeps(true)];

        assert_eq!(kept(PinnedScope::Exclude), [true, false]);
        assert_eq!(kept(PinnedScope::Include), [true, true]);
        assert_eq!(kept(PinnedScope::Only), [false, true]);
    }

    #[test]
    fn each_pinned_option_gives_its_scope_and_the_standalone_refusal_comes_first() {
        for standalone in [false, true] {
            assert_eq!(
                PinnedScope::of(standalone, false, false),
                Ok(PinnedScope::Exclude)
            );
        }
        assert_eq!(
            PinnedScope::of(false, true, false),
            Ok(PinnedScope::Include)
        );
        assert_eq!(PinnedScope::of(false, false, true), Ok(PinnedScope::Only));
        for (include, only) in [(true, false), (false, true), (true, true)] {
            assert_eq!(
                PinnedScope::of(true, include, only),
                Err(PinnedScopeError::PinnedWithStandalone)
            );
        }
        assert_eq!(
            PinnedScope::of(false, true, true),
            Err(PinnedScopeError::IncludeWithOnly)
        );
        assert_eq!(
            PinnedScopeError::PinnedWithStandalone.to_string(),
            "--include-pinned / --only-pinned cannot be combined with --standalone (standalone repos \
             aren't pinned)"
        );
        assert_eq!(
            PinnedScopeError::IncludeWithOnly.to_string(),
            "--include-pinned and --only-pinned are mutually exclusive"
        );
    }

    #[test]
    fn a_skipped_environment_counts_its_pinned_repositories() {
        assert_eq!(
            skip_reason(2),
            "2 pinned repo(s) with commits skipped — use --include-pinned or --only-pinned"
        );
    }

    #[test]
    fn a_run_succeeds_unless_a_row_failed_or_lacks_an_upstream_or_an_environment_was_skipped() {
        let report = |envs: &[PushStatus], standalone: &[PushStatus]| PushReport {
            envs: vec![EnvPush {
                env: "alpha".to_owned(),
                repos: envs.iter().copied().map(row).collect(),
            }],
            standalone: standalone.iter().copied().map(row).collect(),
            ..PushReport::default()
        };
        let fine = [
            PushStatus::Pushed,
            PushStatus::UpToDate,
            PushStatus::SkippedPinned,
            PushStatus::HeldPin,
        ];

        assert!(report(&fine, &fine).success());
        for status in [PushStatus::Failed, PushStatus::NoUpstream] {
            assert!(!report(&[status], &[]).success(), "{status:?}");
            assert!(!report(&[], &[status]).success(), "{status:?}");
        }
        let skipped = PushReport {
            skipped: vec![EnvSkipped {
                env: "alpha".to_owned(),
                reason: skip_reason(1),
            }],
            ..PushReport::default()
        };
        assert!(!skipped.success());
    }
}
