//! The integration of one checkout onto a target ref: a fast-forward, the fallback asked for, the checks of an
//! autostash, what a refused call means, and the abort of a conflict.
//!
//! It fetches nothing. A non-zero exit of git is an outcome, except where a lock another process holds refuses a
//! merge or a rebase: that is a repo error.

use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt;
use std::path::Path;

use crate::diagnostics::{self, Diagnostics, Record};
use crate::git::{self, GitFailure};
use crate::logging::Level;
use crate::ports::Ports;
use crate::programs::{Exit, Finished};
use crate::termination::{GitOperation, RepoError};

/// The module a record of an integration names as its origin.
const ORIGIN: &str = "integration";

/// What git writes when a lock file another process holds is in its way.
const HELD_LOCK: &str = ".lock': File exists";

/// What git writes when it refuses to start because an untracked file or directory would be lost.
const UNTRACKED_IN_THE_WAY: [&str; 2] = [
    "untracked working tree files would be overwritten by",
    "would lose untracked files in them",
];

/// What an integration does when the checkout cannot be fast-forwarded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fallback {
    /// Nothing: the fast-forward alone.
    None,
    Merge,
    Rebase,
    /// A merge commit always: no fast-forward is tried.
    NoFf,
}

/// How one integration ended.
#[derive(Debug, PartialEq, Eq)]
pub enum Integrated {
    UpToDate,
    /// `commits` is `HEAD..target` before the integration.
    FastForwarded {
        commits: u64,
    },
    Merged {
        commits: u64,
    },
    Rebased {
        commits: u64,
    },
    /// No fast-forward, and no fallback asked or the fallback was refused.
    Diverged {
        ahead: u64,
        behind: u64,
    },
    /// The target names no commit.
    MissingRef,
    /// Git refused before starting, for local changes.
    DirtyBlocked,
    /// With autostash, git refused before saving the changes, or the saved changes could not be re-applied.
    AutostashFailed {
        step: AutostashStep,
        error: Box<RepoError>,
    },
    /// A conflicted merge or rebase whose abort failed. The checkout is left as git left it.
    AbortFailed {
        error: Box<RepoError>,
    },
}

/// Which half of an autostash failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutostashStep {
    Save,
    Restore,
}

/// A call that moves `HEAD`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Move {
    FastForward,
    Merge,
    Rebase,
    NoFf,
}

impl Move {
    fn subcommand(self) -> &'static str {
        match self {
            Self::Rebase => "rebase",
            Self::FastForward | Self::Merge | Self::NoFf => "merge",
        }
    }

    fn flag(self) -> Option<&'static str> {
        match self {
            Self::FastForward => Some("--ff-only"),
            Self::NoFf => Some("--no-ff"),
            Self::Merge | Self::Rebase => None,
        }
    }

    fn span(self) -> &'static str {
        match self {
            Self::Rebase => git::REBASE_SPAN,
            Self::FastForward | Self::Merge | Self::NoFf => git::MERGE_SPAN,
        }
    }
}

/// Integrates `target` into the checkout at `path`, the checkout of the repository `repo`: a fast-forward, and
/// where that is refused, `fallback`. With `autostash`, git saves the changes of the checkout around every merge
/// and rebase. No merge or rebase is left in progress, save one whose abort failed.
///
/// A count git cannot give is a warning through `diagnostics`, and reads as 0.
///
/// Fails when a lock another process holds refuses a merge or a rebase, and when git cannot be started.
pub fn integrate(
    ports: &Ports<'_>,
    diagnostics: &mut Diagnostics<'_>,
    repo: &str,
    path: &Path,
    target: &str,
    fallback: Fallback,
    autostash: bool,
) -> Result<Integrated, GitFailure> {
    let flow = Flow {
        ports,
        repo,
        path,
        target,
        autostash,
    };
    let commit = format!("{target}^{{commit}}");
    if flow.id_of(&commit)?.is_none() {
        return Ok(Integrated::MissingRef);
    }
    let commits = flow.commits(diagnostics)?;
    let stash = if autostash {
        flow.id_of("refs/stash")?
    } else {
        None
    };

    if fallback != Fallback::NoFf {
        let head = flow.head()?;
        let (finished, args) = flow.run_move(Move::FastForward)?;
        if finished.exit == Exit::Code(0) {
            if let Some(failed) = flow.unrestored(stash.as_deref(), &finished, &args)? {
                return Ok(failed);
            }
            return Ok(if flow.head()? == head {
                Integrated::UpToDate
            } else {
                Integrated::FastForwarded { commits }
            });
        }
        if let Some(ended) = flow.refused(diagnostics, Move::FastForward, &finished, &args)? {
            return Ok(ended);
        }
    }

    let step = match fallback {
        Fallback::None => return flow.diverged(diagnostics),
        Fallback::Merge => Move::Merge,
        Fallback::Rebase => Move::Rebase,
        Fallback::NoFf if commits == 0 => return Ok(Integrated::UpToDate),
        Fallback::NoFf => Move::NoFf,
    };
    let (finished, args) = flow.run_move(step)?;
    if finished.exit == Exit::Code(0) {
        if let Some(failed) = flow.unrestored(stash.as_deref(), &finished, &args)? {
            return Ok(failed);
        }
        return Ok(if step == Move::Rebase {
            Integrated::Rebased { commits }
        } else {
            Integrated::Merged { commits }
        });
    }
    match flow.refused(diagnostics, step, &finished, &args)? {
        Some(ended) => Ok(ended),
        None => flow.diverged(diagnostics),
    }
}

/// What every call of one integration shares.
struct Flow<'a> {
    ports: &'a Ports<'a>,
    repo: &'a str,
    path: &'a Path,
    target: &'a str,
    autostash: bool,
}

impl<'a> Flow<'a> {
    /// One call of git under the span `span`, whatever its exit.
    fn observe(
        &self,
        span: &'static str,
        args: &[&str],
        failed: fn(&Finished) -> bool,
    ) -> Result<Finished, GitFailure> {
        git::observed(
            self.ports.programs,
            self.ports.tracer,
            span,
            self.repo,
            self.path,
            args,
            failed,
        )
    }

    /// The stdout of a read that exits 0, without its last newline; `None` on a non-zero exit.
    fn read(&self, span: &'static str, args: &[&str]) -> Result<Option<Vec<u8>>, GitFailure> {
        let finished = self.observe(span, args, |_| false)?;
        Ok((finished.exit == Exit::Code(0)).then(|| {
            let mut stdout = finished.stdout;
            if stdout.last() == Some(&b'\n') {
                stdout.pop();
            }
            stdout
        }))
    }

    /// The id `rev` names, `None` when it names none.
    fn id_of(&self, rev: &str) -> Result<Option<Vec<u8>>, GitFailure> {
        self.read(
            git::REV_PARSE_SPAN,
            &["rev-parse", "--verify", "--quiet", rev],
        )
    }

    fn head(&self) -> Result<Option<Vec<u8>>, GitFailure> {
        self.read(git::REV_PARSE_SPAN, &["rev-parse", "HEAD"])
    }

    fn count(&self, range: &str) -> Result<Option<u64>, GitFailure> {
        let stdout = self.read(git::REV_LIST_SPAN, &["rev-list", "--count", range])?;
        Ok(stdout.and_then(|stdout| String::from_utf8_lossy(&stdout).trim().parse().ok()))
    }

    /// How many commits the target holds that `HEAD` does not.
    fn commits(&self, diagnostics: &mut Diagnostics<'_>) -> Result<u64, GitFailure> {
        let range = format!("HEAD..{}", self.target);
        let count = self.count(&range)?;
        if count.is_none() {
            warn(
                diagnostics,
                &format!("could not count the commits of {range} in {}", self.repo),
            );
        }
        Ok(count.unwrap_or(0))
    }

    /// [`Integrated::Diverged`] with the counts of the checkout as it is now.
    fn diverged(&self, diagnostics: &mut Diagnostics<'_>) -> Result<Integrated, GitFailure> {
        let ahead = self.count(&format!("{}..HEAD", self.target))?;
        let behind = self.count(&format!("HEAD..{}", self.target))?;
        let (Some(ahead), Some(behind)) = (ahead, behind) else {
            warn(
                diagnostics,
                &format!(
                    "could not count how far {} is ahead of and behind {}",
                    self.repo, self.target
                ),
            );
            return Ok(Integrated::Diverged {
                ahead: 0,
                behind: 0,
            });
        };
        Ok(Integrated::Diverged { ahead, behind })
    }

    /// Runs `step` onto the target, and answers it with the arguments it was run with. A refusal for a held lock
    /// is the repo error.
    fn run_move(&self, step: Move) -> Result<(Finished, Vec<&'a str>), GitFailure> {
        let mut args = vec![step.subcommand()];
        args.extend(self.autostash.then_some("--autostash"));
        args.extend(step.flag());
        args.push(self.target);
        let finished = self.observe(step.span(), &args, locked)?;
        if locked(&finished) {
            return Err(GitFailure::Repo(self.error(
                &finished,
                GitOperation::Integrate,
                &args,
            )));
        }
        Ok((finished, args))
    }

    fn error(&self, finished: &Finished, operation: GitOperation, args: &[&str]) -> Box<RepoError> {
        git::call_error(finished, self.repo, self.path, operation, args)
    }

    /// [`Integrated::AutostashFailed`] when a call that exited 0 left the saved changes unapplied: git exits 0
    /// when re-applying them conflicts, and keeps them in the stash. `stash` is what `refs/stash` named before.
    fn unrestored(
        &self,
        stash: Option<&[u8]>,
        finished: &Finished,
        args: &[&str],
    ) -> Result<Option<Integrated>, GitFailure> {
        if !self.autostash {
            return Ok(None);
        }
        let unmerged = self
            .read(git::LS_FILES_SPAN, &["ls-files", "-u"])?
            .is_some_and(|paths| !paths.is_empty());
        if !unmerged && self.id_of("refs/stash")?.as_deref() == stash {
            return Ok(None);
        }
        Ok(Some(Integrated::AutostashFailed {
            step: AutostashStep::Restore,
            error: self.error(finished, GitOperation::Integrate, args),
        }))
    }

    /// What a refused `step` ends the integration as; `None` leaves it to what follows the step: the fallback
    /// after a fast-forward, else a divergence.
    fn refused(
        &self,
        diagnostics: &mut Diagnostics<'_>,
        step: Move,
        finished: &Finished,
        args: &[&str],
    ) -> Result<Option<Integrated>, GitFailure> {
        if self.in_progress()? {
            return self.abort(diagnostics, step).map(Some);
        }
        // A fast-forward the history does not allow was refused for that, whatever the working tree holds.
        if step == Move::FastForward && !self.head_is_behind()? {
            return Ok(None);
        }
        if self.autostash {
            return Ok(Some(Integrated::AutostashFailed {
                step: AutostashStep::Save,
                error: self.error(finished, GitOperation::Integrate, args),
            }));
        }
        let stderr = String::from_utf8_lossy(&finished.stderr);
        let untracked = UNTRACKED_IN_THE_WAY
            .iter()
            .any(|text| stderr.contains(text));
        Ok((untracked || self.dirty()?).then_some(Integrated::DirtyBlocked))
    }

    /// Whether a merge or a rebase is in progress in the checkout.
    fn in_progress(&self) -> Result<bool, GitFailure> {
        if self.id_of("MERGE_HEAD")?.is_some() {
            return Ok(true);
        }
        for name in ["rebase-merge", "rebase-apply"] {
            let args = ["rev-parse", "--git-path", name];
            if let Some(directory) = self.read(git::REV_PARSE_SPAN, &args)?
                // Git answers relative to the checkout in a clone, and absolute in a linked worktree.
                && self
                    .ports
                    .files
                    .is_dir(&self.path.join(OsString::from_vec(directory)))
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn abort(
        &self,
        diagnostics: &mut Diagnostics<'_>,
        step: Move,
    ) -> Result<Integrated, GitFailure> {
        let args = [step.subcommand(), "--abort"];
        let finished = self.observe(step.span(), &args, |finished| {
            finished.exit != Exit::Code(0)
        })?;
        if finished.exit == Exit::Code(0) {
            return self.diverged(diagnostics);
        }
        Ok(Integrated::AbortFailed {
            error: self.error(&finished, GitOperation::Abort, &args),
        })
    }

    fn head_is_behind(&self) -> Result<bool, GitFailure> {
        let args = ["merge-base", "--is-ancestor", "HEAD", self.target];
        Ok(self.read(git::MERGE_BASE_SPAN, &args)?.is_some())
    }

    /// Whether a tracked file has a change; a git that fails reads as no.
    fn dirty(&self) -> Result<bool, GitFailure> {
        match git::dirty(self.ports.programs, self.ports.tracer, self.repo, self.path) {
            Err(GitFailure::Repo(_)) => Ok(false),
            answer => answer,
        }
    }
}

/// Whether git refused the call for a lock another process holds.
fn locked(finished: &Finished) -> bool {
    finished.exit != Exit::Code(0) && String::from_utf8_lossy(&finished.stderr).contains(HELD_LOCK)
}

fn warn(diagnostics: &mut Diagnostics<'_>, message: &str) {
    diagnostics::record(
        diagnostics.err,
        diagnostics.log,
        &Record {
            level: Level::Warning,
            origin: ORIGIN,
            message,
            only_when_switched: false,
        },
    );
}
