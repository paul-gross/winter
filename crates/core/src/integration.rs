//! The integration of one checkout onto a target ref: a fast-forward, the fallback asked for, the checks of an
//! autostash, what a refused call means, and the abort of a conflict.
//!
//! It fetches nothing. A non-zero exit of git is an outcome, except where a lock another process holds stops a
//! merge or a rebase: that is a repo error, after what the call had started is undone.

use std::ffi::{OsStr, OsString};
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

/// The ref git names the changes it saved for a merge by, until it has put them back or stashed them. While it
/// exists, git refuses to save others.
const SAVED_BY_MERGE: &str = "MERGE_AUTOSTASH";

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

/// One run of a [`Move`]: what git did, and what stood before it.
struct Ran<'a> {
    step: Move,
    args: Vec<&'a str>,
    finished: Finished,
    /// Whether a merge or a rebase was already in progress, which is not this run's to undo.
    standing: bool,
    /// The ref `HEAD` was on before a rebase; `None` when it was detached, and for every other move.
    branch: Option<OsString>,
    /// What [`SAVED_BY_MERGE`] named before, which is not this run's to put back.
    pending: Option<Vec<u8>>,
}

/// Integrates `target` into the checkout at `path`, the checkout of the repository `repo`: a fast-forward, and
/// where that is refused, `fallback`. With `autostash`, git saves the changes of the checkout around every merge
/// and rebase. No merge or rebase this call started is left in progress, save one whose abort failed.
///
/// With `autostash`, saved changes a call left neither in the checkout nor in the stash are put back. Changes
/// that stay in the stash are [`Integrated::AutostashFailed`] with [`AutostashStep::Restore`].
///
/// A count git cannot give is a warning through `diagnostics`, and reads as 0.
///
/// Fails when a lock another process holds stops a merge or a rebase, and when git cannot be started. A merge or
/// rebase the lock stopped midway is aborted first; one that cannot be undone is [`Integrated::AbortFailed`].
pub fn integrate(
    ports: &Ports<'_>,
    diagnostics: &mut Diagnostics<'_>,
    repo: &str,
    path: &Path,
    target: &str,
    fallback: Fallback,
    autostash: bool,
) -> Result<Integrated, GitFailure> {
    let mut flow = Flow {
        ports,
        repo,
        path,
        target,
        autostash,
        stash: None,
    };
    let commit = format!("{target}^{{commit}}");
    if flow.id_of(&commit)?.is_none() {
        return Ok(Integrated::MissingRef);
    }
    let commits = flow.commits(diagnostics)?;
    if autostash {
        flow.stash = flow.id_of("refs/stash")?;
    }

    if fallback != Fallback::NoFf {
        let head = flow.head()?;
        let ran = flow.run_move(Move::FastForward)?;
        if ran.finished.exit == Exit::Code(0) {
            if let Some(failed) = flow.unrestored(diagnostics, &ran)? {
                return Ok(failed);
            }
            return Ok(if flow.head()? == head {
                Integrated::UpToDate
            } else {
                Integrated::FastForwarded { commits }
            });
        }
        if let Some(ended) = flow.refused(diagnostics, &ran)? {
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
    let ran = flow.run_move(step)?;
    if ran.finished.exit == Exit::Code(0) {
        if let Some(failed) = flow.unrestored(diagnostics, &ran)? {
            return Ok(failed);
        }
        return Ok(if step == Move::Rebase {
            Integrated::Rebased { commits }
        } else {
            Integrated::Merged { commits }
        });
    }
    match flow.refused(diagnostics, &ran)? {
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
    /// What `refs/stash` named before the first move; read under `autostash` alone.
    stash: Option<Vec<u8>>,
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

    /// Runs `step` onto the target.
    fn run_move(&self, step: Move) -> Result<Ran<'a>, GitFailure> {
        // A fast-forward starts neither a merge nor a rebase, so nothing about it is ever undone.
        let standing = step != Move::FastForward && self.in_progress()?;
        let branch = if step == Move::Rebase {
            self.branch()?
        } else {
            None
        };
        let pending = if self.autostash {
            self.id_of(SAVED_BY_MERGE)?
        } else {
            None
        };
        let mut args = vec![step.subcommand()];
        args.extend(self.autostash.then_some("--autostash"));
        args.extend(step.flag());
        args.push(self.target);
        let finished = self.observe(step.span(), &args, locked)?;
        Ok(Ran {
            step,
            args,
            finished,
            standing,
            branch,
            pending,
        })
    }

    /// The ref `HEAD` is on, `None` when it is detached.
    fn branch(&self) -> Result<Option<OsString>, GitFailure> {
        let args = ["symbolic-ref", "--quiet", "HEAD"];
        Ok(self
            .read(git::SYMBOLIC_REF_SPAN, &args)?
            .map(OsString::from_vec))
    }

    fn error<A: AsRef<OsStr>>(
        &self,
        finished: &Finished,
        operation: GitOperation,
        args: &[A],
    ) -> Box<RepoError> {
        git::call_error(finished, self.repo, self.path, operation, args)
    }

    /// [`Integrated::AutostashFailed`] when a call that exited 0 left the saved changes unapplied: git exits 0
    /// when re-applying them conflicts, and keeps them in the stash.
    fn unrestored(
        &self,
        diagnostics: &mut Diagnostics<'_>,
        ran: &Ran<'_>,
    ) -> Result<Option<Integrated>, GitFailure> {
        if !self.autostash {
            return Ok(None);
        }
        let set_aside = self.set_aside(diagnostics, ran)?;
        let unmerged = self
            .read(git::LS_FILES_SPAN, &["ls-files", "-u"])?
            .is_some_and(|paths| !paths.is_empty());
        Ok((set_aside || unmerged).then(|| self.restore_failed(ran)))
    }

    fn restore_failed(&self, ran: &Ran<'_>) -> Integrated {
        Integrated::AutostashFailed {
            step: AutostashStep::Restore,
            error: self.error(&ran.finished, GitOperation::Integrate, &ran.args),
        }
    }

    /// Settles what a run left of the changes git saved for it, and answers whether any are set aside: in the
    /// stash, or still under [`SAVED_BY_MERGE`] where git would not stash them.
    ///
    /// A lock on a ref can stop git after it has saved the changes and reset the files, before it puts them back.
    /// They are applied here. One that cannot delete a ref leaves [`SAVED_BY_MERGE`] behind changes git has
    /// stashed; it is removed, so that a later autostash is not refused.
    fn set_aside(
        &self,
        diagnostics: &mut Diagnostics<'_>,
        ran: &Ran<'_>,
    ) -> Result<bool, GitFailure> {
        if !self.autostash {
            return Ok(false);
        }
        if let Some(saved) = self.id_of(SAVED_BY_MERGE)?
            && ran.pending.as_ref() != Some(&saved)
        {
            let saved = OsString::from_vec(saved);
            let stashed = self.id_of("refs/stash")?.map(OsString::from_vec);
            if stashed.as_ref() != Some(&saved) {
                let apply = [OsStr::new("stash"), OsStr::new("apply"), &saved];
                if self.change(git::STASH_APPLY_SPAN, &apply)? {
                    self.forget_saved(diagnostics)?;
                    return Ok(false);
                }
                let store = ["stash", "store", "-m", "autostash"].map(OsStr::new);
                let store = [&store[..], &[saved.as_os_str()]].concat();
                if !self.change(git::STASH_STORE_SPAN, &store)? {
                    return Ok(true);
                }
            }
            self.forget_saved(diagnostics)?;
        }
        Ok(self.id_of("refs/stash")? != self.stash)
    }

    /// Removes [`SAVED_BY_MERGE`], once what it names is safe elsewhere.
    fn forget_saved(&self, diagnostics: &mut Diagnostics<'_>) -> Result<(), GitFailure> {
        let args = ["update-ref", "-d", SAVED_BY_MERGE].map(OsStr::new);
        if self.change(git::UPDATE_REF_SPAN, &args)? {
            return Ok(());
        }
        // Git needs the lock of the packed refs to delete any ref, this one included, which is a file of its own.
        let args = ["rev-parse", "--git-path", SAVED_BY_MERGE];
        let removed = self
            .read(git::REV_PARSE_SPAN, &args)?
            .map(|file| self.path.join(OsString::from_vec(file)))
            .is_some_and(|file| self.ports.writer.remove(&file).is_ok());
        if !removed {
            warn(
                diagnostics,
                &format!("could not remove {SAVED_BY_MERGE} of {}", self.repo),
            );
        }
        Ok(())
    }

    /// Whether a call that changes the repository exited 0, under the span `span`.
    fn change(&self, span: &'static str, args: &[&OsStr]) -> Result<bool, GitFailure> {
        let finished = git::observed(
            self.ports.programs,
            self.ports.tracer,
            span,
            self.repo,
            self.path,
            args,
            |finished| finished.exit != Exit::Code(0),
        )?;
        Ok(finished.exit == Exit::Code(0))
    }

    /// What a refused run ends the integration as; `None` leaves it to what follows the step: the fallback after
    /// a fast-forward, else a divergence. A run a held lock stopped is the repo error, unless it left something
    /// to report.
    fn refused(
        &self,
        diagnostics: &mut Diagnostics<'_>,
        ran: &Ran<'_>,
    ) -> Result<Option<Integrated>, GitFailure> {
        if locked(&ran.finished) {
            return self.stopped_by_lock(diagnostics, ran).map(Some);
        }
        if self.in_progress()? {
            return self.conflicted(diagnostics, ran).map(Some);
        }
        // A fast-forward the history does not allow was refused for that, whatever the working tree holds.
        if ran.step == Move::FastForward && !self.head_is_behind()? {
            return Ok(None);
        }
        if self.autostash {
            if self.set_aside(diagnostics, ran)? {
                return Ok(Some(self.restore_failed(ran)));
            }
            return Ok(Some(Integrated::AutostashFailed {
                step: AutostashStep::Save,
                error: self.error(&ran.finished, GitOperation::Integrate, &ran.args),
            }));
        }
        let stderr = String::from_utf8_lossy(&ran.finished.stderr);
        let untracked = UNTRACKED_IN_THE_WAY
            .iter()
            .any(|text| stderr.contains(text));
        Ok((untracked || self.dirty()?).then_some(Integrated::DirtyBlocked))
    }

    /// Undoes what a run stopped by a held lock had started, and answers the repo error of the run. Git can meet
    /// a lock on a ref after it has begun a merge or a rebase. Whether the abort worked is read from the
    /// checkout: under the lock, git can exit non-zero from an abort that did.
    fn stopped_by_lock(
        &self,
        diagnostics: &mut Diagnostics<'_>,
        ran: &Ran<'_>,
    ) -> Result<Integrated, GitFailure> {
        if ran.step != Move::FastForward && !ran.standing && self.in_progress()? {
            let (finished, args) = self.abort(ran.step)?;
            if self.in_progress()? {
                return Ok(Integrated::AbortFailed {
                    error: self.error(&finished, GitOperation::Abort, &args),
                });
            }
            if let Some(error) = self.reattach(ran)? {
                return Ok(Integrated::AbortFailed { error });
            }
        }
        if self.set_aside(diagnostics, ran)? {
            return Ok(self.restore_failed(ran));
        }
        Err(GitFailure::Repo(self.error(
            &ran.finished,
            GitOperation::Integrate,
            &ran.args,
        )))
    }

    /// Aborts the merge or rebase that conflicted.
    fn conflicted(
        &self,
        diagnostics: &mut Diagnostics<'_>,
        ran: &Ran<'_>,
    ) -> Result<Integrated, GitFailure> {
        let (finished, args) = self.abort(ran.step)?;
        if finished.exit != Exit::Code(0) {
            return Ok(Integrated::AbortFailed {
                error: self.error(&finished, GitOperation::Abort, &args),
            });
        }
        if let Some(error) = self.reattach(ran)? {
            return Ok(Integrated::AbortFailed { error });
        }
        if self.set_aside(diagnostics, ran)? {
            return Ok(self.restore_failed(ran));
        }
        self.diverged(diagnostics)
    }

    /// Runs the abort that undoes `step`, and answers it with the arguments it was run with.
    fn abort(&self, step: Move) -> Result<(Finished, [&'static str; 2]), GitFailure> {
        let args = [step.subcommand(), "--abort"];
        let finished = self.observe(step.span(), &args, |finished| {
            finished.exit != Exit::Code(0)
        })?;
        Ok((finished, args))
    }

    /// Puts `HEAD` back on the branch a rebase left, where its abort did not: with a lock on the branch, git
    /// restores the tree, leaves `HEAD` detached, and exits 0. Only `HEAD` is written. Answers the error of a
    /// write git refused.
    fn reattach(&self, ran: &Ran<'_>) -> Result<Option<Box<RepoError>>, GitFailure> {
        let Some(branch) = &ran.branch else {
            return Ok(None);
        };
        if self.branch()?.is_some() {
            return Ok(None);
        }
        let args = [OsStr::new("symbolic-ref"), OsStr::new("HEAD"), branch];
        let finished = git::observed(
            self.ports.programs,
            self.ports.tracer,
            git::SYMBOLIC_REF_SPAN,
            self.repo,
            self.path,
            &args,
            |finished| finished.exit != Exit::Code(0),
        )?;
        Ok((finished.exit != Exit::Code(0))
            .then(|| self.error(&finished, GitOperation::Abort, &args)))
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
