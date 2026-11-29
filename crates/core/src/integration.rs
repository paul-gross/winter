//! The integration of one checkout onto a target ref: a fast-forward, the fallback asked for, the checks of an
//! autostash, what a refused call means, and the abort of a conflict.
//!
//! It fetches nothing, and runs no merge or rebase in a checkout that already has an operation in progress. A non-zero exit of git is an outcome, except where a lock another process holds stops a
//! merge or a rebase: that is a repo error, after what the call had started is undone. Git's refusal to write a
//! ref another process moved counts as such a lock. Any other refusal during which the `HEAD` or the index of
//! the checkout changed says nothing about the checkout, and is tried again.

use std::ffi::OsString;
use std::path::Path;

use crate::diagnostics::{self, Diagnostics, Record};
use crate::git::integrate::{CheckoutGit, Move, Observed};
use crate::git::{GitFailure, OwnRepository, Sha};
use crate::logging::Level;
use crate::ports::Ports;
use crate::programs::{Exit, Finished};
use crate::termination::{GitOperation, RepoError};

/// The module a record of an integration names as its origin.
const ORIGIN: &str = "integration";

/// What git writes when a lock file another process holds is in its way.
const HELD_LOCK: &str = ".lock': File exists";

/// What git writes when the lock of an index is the one in its way.
const HELD_INDEX_LOCK: &str = "index.lock': File exists";

/// What git writes on the line of a lock that is of a ref, which a branch named `index` shares a file name with.
const REF_LOCK: &str = "cannot lock ref";

/// What git writes, both of them, when another process moved a ref between git's read of it and its write.
const MOVED_REF: [&str; 2] = [REF_LOCK, "but expected"];

/// How many times an integration is tried when another process moves the checkout under it.
const ATTEMPTS: usize = 3;

/// The ref git names the tree of a merge by, which it writes after the files of that merge.
const MERGE_RESULT: &str = "AUTO_MERGE";

/// The ref git names the changes it saved for a merge by, until it has put them back or stashed them. While it
/// exists, git refuses to save others.
const SAVED_BY_MERGE: &str = "MERGE_AUTOSTASH";

/// What git writes before the id of the changes it saves under `--autostash`.
const CREATED_AUTOSTASH: &str = "Created autostash: ";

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
    /// Git refused before starting, for local changes; or an operation was already in progress, and no merge or
    /// rebase ran.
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

/// What a checkout held before a move.
struct Before {
    head: Option<Sha>,
    /// The branch `HEAD` was on before a rebase; `None` when it was detached, and for every other move.
    branch: Option<OsString>,
    /// The tree of the index.
    tree: Option<Sha>,
    /// What [`SAVED_BY_MERGE`] named, which is not the move's to put back.
    pending: Option<Sha>,
}

/// One run of a [`Move`].
struct Ran {
    step: Move,
    call: Observed,
    before: Before,
}

impl Ran {
    /// The id, as git abbreviates it, of the changes this run saved.
    fn saved(&self) -> Option<String> {
        let finished = &self.call.finished;
        [&finished.stdout, &finished.stderr]
            .into_iter()
            .find_map(|stream| {
                let text = String::from_utf8_lossy(stream);
                let (_, after) = text.split_once(CREATED_AUTOSTASH)?;
                after.split_whitespace().next().map(str::to_owned)
            })
    }
}

/// Integrates `target` into the checkout at `path`, the checkout of the repository `repo`: a fast-forward, and
/// where that is refused, `fallback`. With `autostash`, git saves the changes of the checkout around every merge
/// and rebase; without it, git saves none, whatever its configuration says.
///
/// Where a merge, a rebase, a cherry-pick, or a revert is already in progress, no merge or rebase runs and the
/// answer is [`Integrated::DirtyBlocked`]: git can end such an operation, or leave a new one beside it.
///
/// A call git refused, for no lock and no moved ref, while the `HEAD` or the index of the checkout changed under
/// it is the work of another process on the same checkout: the integration is tried again, from its start,
/// against what is there now.
///
/// No merge or rebase this call started is left in progress, save one whose abort failed. With `autostash`, saved changes a call left neither in the checkout nor in the
/// stash are put back; changes of this call that stay in the stash are [`Integrated::AutostashFailed`] with
/// [`AutostashStep::Restore`].
///
/// A count git cannot give is a warning through `diagnostics`, and reads as 0.
///
/// Fails when git cannot be started, when a lock another process holds stops a merge or a rebase, and when git
/// cannot write a ref because another process moved it, which is not tried again. What git had begun is undone
/// first; where that fails, the answer is [`Integrated::AbortFailed`]. Where the lock of the index stopped git,
/// the index and the files are left as they are: they are the work of the lock's holder. A held lock on
/// `AUTO_MERGE` fails the call before a merge commit or a rebase is tried.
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
        git: CheckoutGit {
            programs: ports.programs,
            tracer: ports.tracer,
            repo,
            path,
        },
        target,
        autostash,
    };
    let mut attempt = 1;
    loop {
        // The last attempt answers whatever it meets.
        if let Some(ended) = flow.attempt(diagnostics, fallback, attempt < ATTEMPTS)? {
            return Ok(ended);
        }
        attempt += 1;
    }
}

/// What every step of one integration shares.
struct Flow<'a> {
    ports: &'a Ports<'a>,
    git: CheckoutGit<'a>,
    target: &'a str,
    autostash: bool,
}

impl Flow<'_> {
    /// One integration from its start. `None` when `again` allows another and a call was overtaken.
    fn attempt(
        &self,
        diagnostics: &mut Diagnostics<'_>,
        fallback: Fallback,
        again: bool,
    ) -> Result<Option<Integrated>, GitFailure> {
        let target = self.target;
        if self.git.id_of(&format!("{target}^{{commit}}"))?.is_none() {
            return Ok(Some(Integrated::MissingRef));
        }
        let commits = self.commits(diagnostics)?;
        if fallback == Fallback::NoFf && commits == 0 {
            return Ok(Some(Integrated::UpToDate));
        }
        if self.occupied()? {
            return Ok(Some(Integrated::DirtyBlocked));
        }

        if fallback != Fallback::NoFf {
            let ran = self.run_move(Move::FastForward)?;
            if ran.call.succeeded() {
                if let Some(failed) = self.unrestored(diagnostics, &ran)? {
                    return Ok(Some(failed));
                }
                return Ok(Some(if self.git.head()? == ran.before.head {
                    Integrated::UpToDate
                } else {
                    Integrated::FastForwarded { commits }
                }));
            }
            if again && self.overtaken(&ran)? {
                return Ok(None);
            }
            if let Some(ended) = self.refused(diagnostics, &ran)? {
                return Ok(Some(ended));
            }
        }

        let step = match fallback {
            Fallback::None => return self.diverged(diagnostics).map(Some),
            Fallback::Merge => Move::Merge,
            Fallback::Rebase => Move::Rebase,
            Fallback::NoFf => Move::NoFf,
        };
        let ran = self.run_move(step)?;
        if ran.call.succeeded() {
            if let Some(failed) = self.unrestored(diagnostics, &ran)? {
                return Ok(Some(failed));
            }
            return Ok(Some(if step == Move::Rebase {
                Integrated::Rebased { commits }
            } else {
                Integrated::Merged { commits }
            }));
        }
        if again && self.overtaken(&ran)? {
            return Ok(None);
        }
        match self.refused(diagnostics, &ran)? {
            Some(ended) => Ok(Some(ended)),
            None => self.diverged(diagnostics).map(Some),
        }
    }

    /// Whether a refused run left nothing of its own behind while the `HEAD` or the index of the checkout
    /// changed: another process moved the checkout, and the refusal was of a state that is gone. A run stopped by
    /// a held lock or a moved ref is never such a run, nor is one that saved changes, which moves the index
    /// itself.
    fn overtaken(&self, ran: &Ran) -> Result<bool, GitFailure> {
        if locked(&ran.call.finished) || ran.saved().is_some() || self.in_progress()? {
            return Ok(false);
        }
        Ok(self.git.head()? != ran.before.head || self.git.index_tree()? != ran.before.tree)
    }

    /// How many commits the target holds that `HEAD` does not.
    fn commits(&self, diagnostics: &mut Diagnostics<'_>) -> Result<u64, GitFailure> {
        let range = format!("HEAD..{}", self.target);
        let count = self.git.count(&range)?;
        if count.is_none() {
            warn(
                diagnostics,
                &format!(
                    "could not count the commits of {range} in {}",
                    self.git.repo
                ),
            );
        }
        Ok(count.unwrap_or(0))
    }

    /// [`Integrated::Diverged`] with the counts of the checkout as it is now.
    fn diverged(&self, diagnostics: &mut Diagnostics<'_>) -> Result<Integrated, GitFailure> {
        let ahead = self.git.count(&format!("{}..HEAD", self.target))?;
        let behind = self.git.count(&format!("HEAD..{}", self.target))?;
        let (Some(ahead), Some(behind)) = (ahead, behind) else {
            warn(
                diagnostics,
                &format!(
                    "could not count how far {} is ahead of and behind {}",
                    self.git.repo, self.target
                ),
            );
            return Ok(Integrated::Diverged {
                ahead: 0,
                behind: 0,
            });
        };
        Ok(Integrated::Diverged { ahead, behind })
    }

    /// Reads what the checkout holds, then runs `step` onto the target.
    fn run_move(&self, step: Move) -> Result<Ran, GitFailure> {
        if step != Move::FastForward
            && let Some(error) = self.locked_merge_result()?
        {
            return Err(GitFailure::Repo(error));
        }
        let before = Before {
            head: self.git.head()?,
            branch: if step == Move::Rebase {
                self.git.branch()?
            } else {
                None
            },
            tree: self.git.index_tree()?,
            pending: if self.autostash {
                self.git.id_of(SAVED_BY_MERGE)?
            } else {
                None
            },
        };
        let call = self
            .git
            .run_move(step, self.autostash, self.target, locked)?;
        Ok(Ran { step, call, before })
    }

    /// The repo error of a lock another process holds on [`MERGE_RESULT`]. Git meets it only once it has written
    /// the files of a merge, which it then leaves behind untracked or unstaged, so it is asked for beforehand.
    fn locked_merge_result(&self) -> Result<Option<Box<RepoError>>, GitFailure> {
        let lock = self.git.git_path(&format!("{MERGE_RESULT}.lock"))?;
        if !lock.is_some_and(|lock| self.ports.files.is_file(&lock)) {
            return Ok(None);
        }
        // Git rewrites this ref at every merge, and no operation is in progress that reads it.
        self.git.delete_ref(MERGE_RESULT, GitOperation::Integrate)
    }

    /// Whether the checkout holds an operation that a merge or rebase of this call must not run beside.
    fn occupied(&self) -> Result<bool, GitFailure> {
        // A sequence of several picks or reverts keeps its directory between one commit and the next.
        Ok(self.in_progress()?
            || self.git.id_of("CHERRY_PICK_HEAD")?.is_some()
            || self.git.id_of("REVERT_HEAD")?.is_some()
            || self.has_directory("sequencer")?)
    }

    /// Whether a merge or a rebase is in progress in the checkout.
    fn in_progress(&self) -> Result<bool, GitFailure> {
        if self.git.id_of("MERGE_HEAD")?.is_some() {
            return Ok(true);
        }
        Ok(self.has_directory("rebase-merge")? || self.has_directory("rebase-apply")?)
    }

    /// Whether the git directory of the checkout holds the directory `name`.
    fn has_directory(&self, name: &str) -> Result<bool, GitFailure> {
        let directory = self.git.git_path(name)?;
        Ok(directory.is_some_and(|directory| self.ports.files.is_dir(&directory)))
    }

    /// [`Integrated::AutostashFailed`] when a move that exited 0 left the saved changes unapplied: git exits 0
    /// when re-applying them conflicts, and keeps them in the stash.
    fn unrestored(
        &self,
        diagnostics: &mut Diagnostics<'_>,
        ran: &Ran,
    ) -> Result<Option<Integrated>, GitFailure> {
        if !self.autostash {
            return Ok(None);
        }
        let stashed = self.put_back_autostash(diagnostics, ran)?;
        Ok((stashed || self.git.has_unmerged()?).then(|| self.restore_failed(ran)))
    }

    fn restore_failed(&self, ran: &Ran) -> Integrated {
        Integrated::AutostashFailed {
            step: AutostashStep::Restore,
            error: self.git.error(&ran.call, GitOperation::Integrate),
        }
    }

    /// What a refused run ends the integration as; `None` leaves it to what follows the step: the fallback after
    /// a fast-forward, else a divergence. A run a held lock stopped is the repo error, unless it left something
    /// to report.
    fn refused(
        &self,
        diagnostics: &mut Diagnostics<'_>,
        ran: &Ran,
    ) -> Result<Option<Integrated>, GitFailure> {
        if locked(&ran.call.finished) {
            return self.stopped_by_lock(diagnostics, ran).map(Some);
        }
        if self.in_progress()? {
            return self.conflicted(diagnostics, ran).map(Some);
        }
        // A fast-forward the history does not allow was refused for that, whatever the working tree holds.
        if ran.step == Move::FastForward && !self.git.head_is_ancestor_of(self.target)? {
            return Ok(None);
        }
        if self.autostash {
            if self.put_back_autostash(diagnostics, ran)? {
                return Ok(Some(self.restore_failed(ran)));
            }
            return Ok(Some(Integrated::AutostashFailed {
                step: AutostashStep::Save,
                error: self.git.error(&ran.call, GitOperation::Integrate),
            }));
        }
        let stderr = String::from_utf8_lossy(&ran.call.finished.stderr);
        let untracked = UNTRACKED_IN_THE_WAY
            .iter()
            .any(|text| stderr.contains(text));
        Ok((untracked || self.git.dirty()?).then_some(Integrated::DirtyBlocked))
    }

    /// Undoes what a run stopped by a held lock had begun, and answers the repo error of the run. Git can meet a
    /// lock on a ref after it has started a merge or a rebase, or rewritten the index and the files.
    fn stopped_by_lock(
        &self,
        diagnostics: &mut Diagnostics<'_>,
        ran: &Ran,
    ) -> Result<Integrated, GitFailure> {
        // Whether the abort worked is read from the checkout: under the lock, git can exit non-zero from an abort
        // that did.
        if self.in_progress()? {
            let abort = self.git.abort(ran.step)?;
            if self.in_progress()? {
                return Ok(self.abort_failed(&abort));
            }
            if let Some(error) = self.reattach(ran)? {
                return Ok(Integrated::AbortFailed { error });
            }
        }
        // Git that could not take the index moved nothing in it, so a difference there is another process's.
        if !index_locked(&ran.call.finished)
            && let Some(error) = self.restore_tree(ran)?
        {
            return Ok(Integrated::AbortFailed { error });
        }
        if self.put_back_autostash(diagnostics, ran)? {
            return Ok(self.restore_failed(ran));
        }
        Err(GitFailure::Repo(
            self.git.error(&ran.call, GitOperation::Integrate),
        ))
    }

    fn abort_failed(&self, abort: &Observed) -> Integrated {
        Integrated::AbortFailed {
            error: self.git.error(abort, GitOperation::Abort),
        }
    }

    /// Aborts the merge or rebase that conflicted.
    fn conflicted(
        &self,
        diagnostics: &mut Diagnostics<'_>,
        ran: &Ran,
    ) -> Result<Integrated, GitFailure> {
        let abort = self.git.abort(ran.step)?;
        if !abort.succeeded() {
            return Ok(self.abort_failed(&abort));
        }
        if let Some(error) = self.reattach(ran)? {
            return Ok(Integrated::AbortFailed { error });
        }
        if self.put_back_autostash(diagnostics, ran)? {
            return Ok(self.restore_failed(ran));
        }
        self.diverged(diagnostics)
    }

    /// Puts `HEAD` back on the branch a rebase left, where its abort did not: with a lock on the branch, git
    /// restores the tree, leaves `HEAD` detached, and exits 0. Answers the error of a write git refused.
    fn reattach(&self, ran: &Ran) -> Result<Option<Box<RepoError>>, GitFailure> {
        match &ran.before.branch {
            Some(branch) if self.git.branch()?.is_none() => self.git.set_head(branch),
            _ => Ok(None),
        }
    }

    /// Takes the index and the files back where a lock stopped git after it had moved them to the target and
    /// before it moved `HEAD`. Answers the error of a move git refused.
    fn restore_tree(&self, ran: &Ran) -> Result<Option<Box<RepoError>>, GitFailure> {
        let Some(before) = &ran.before.tree else {
            return Ok(None);
        };
        if self.git.head()? != ran.before.head || self.git.index_tree()?.as_ref() == Some(before) {
            return Ok(None);
        }
        // A rebase applies the saved changes onto the tree it moved to. Where they conflict there, git keeps them
        // in the stash, and only then may the conflicted paths be dropped. They apply to the tree of `HEAD`.
        if self.autostash
            && self.git.has_unmerged()?
            && let Some(own) = self.saved_commit(ran)?
            && self.git.stashes()?.contains(&own)
        {
            let refused = self.git.reset_tree("HEAD^{tree}")?;
            if refused.is_none() {
                // The changes stay in the stash whether or not git applies them.
                self.git.apply_stash(&own)?;
            }
            return Ok(refused);
        }
        // Saved changes were taken out of the checkout first, so what git moved from is the tree of `HEAD`.
        let to = if self.autostash && ran.saved().is_some() {
            "HEAD^{tree}"
        } else {
            before
        };
        if self.git.index_tree()? == self.git.id_of(to)? {
            return Ok(None);
        }
        self.git.move_tree(&format!("{}^{{tree}}", self.target), to)
    }

    /// The commit of the changes a run says it saved.
    fn saved_commit(&self, ran: &Ran) -> Result<Option<Sha>, GitFailure> {
        match ran.saved() {
            Some(short) => self.git.id_of(&format!("{short}^{{commit}}")),
            None => Ok(None),
        }
    }

    /// Puts back the changes git saved for a run and left behind, and answers whether any of them stay out of
    /// the checkout's care: in the stash, or still under [`SAVED_BY_MERGE`] where git would not stash them.
    ///
    /// This writes. A lock on a ref can stop git after it has saved the changes, before it puts them back: they
    /// are applied here. A git that cannot delete a ref leaves [`SAVED_BY_MERGE`] behind changes it has
    /// stashed: it is removed, so that a later autostash is not refused.
    fn put_back_autostash(
        &self,
        diagnostics: &mut Diagnostics<'_>,
        ran: &Ran,
    ) -> Result<bool, GitFailure> {
        if !self.autostash {
            return Ok(false);
        }
        let pending = self
            .git
            .id_of(SAVED_BY_MERGE)?
            .filter(|id| ran.before.pending.as_ref() != Some(id));
        // The stash is shared by every worktree of the repository, so an entry counts only when it is this
        // run's own.
        let own = match &pending {
            Some(id) => id.clone(),
            None => match self.saved_commit(ran)? {
                Some(id) => id,
                None => return Ok(false),
            },
        };
        let stashed = self.git.stashes()?.contains(&own);
        if pending.is_none() {
            return Ok(stashed);
        }
        if !stashed {
            if self.git.apply_stash(&own)? {
                self.forget_saved(diagnostics)?;
                return Ok(false);
            }
            if !self.git.store_stash(&own)? {
                return Ok(true);
            }
        }
        self.forget_saved(diagnostics)?;
        Ok(true)
    }

    /// Removes [`SAVED_BY_MERGE`], once what it names is safe elsewhere.
    fn forget_saved(&self, diagnostics: &mut Diagnostics<'_>) -> Result<(), GitFailure> {
        let refused = self.git.delete_ref(SAVED_BY_MERGE, GitOperation::Abort)?;
        if refused.is_none() {
            return Ok(());
        }
        // Git needs the lock of the packed refs to delete any ref, this one included, which is a file of its own.
        // What permits the removal is asked of the repository at the path alone.
        let programs = OwnRepository(self.ports.programs);
        let own = CheckoutGit {
            programs: &programs,
            ..self.git
        };
        if let Some(file) = own.git_path(SAVED_BY_MERGE)?
            && !self.ports.files.is_file(&file.with_extension("lock"))
            && self.ports.writer.remove(&file).is_ok()
            && own.id_of(SAVED_BY_MERGE)?.is_none()
        {
            return Ok(());
        }
        warn(
            diagnostics,
            &format!("could not remove {SAVED_BY_MERGE} of {}", self.git.repo),
        );
        Ok(())
    }
}

/// Whether git refused the call for the lock of another process, or for a ref another process moved.
fn locked(finished: &Finished) -> bool {
    let stderr = String::from_utf8_lossy(&finished.stderr);
    finished.exit != Exit::Code(0)
        && (stderr.contains(HELD_LOCK) || MOVED_REF.iter().all(|text| stderr.contains(text)))
}

/// Whether git was refused the lock of the index.
fn index_locked(finished: &Finished) -> bool {
    String::from_utf8_lossy(&finished.stderr)
        .lines()
        .any(|line| line.contains(HELD_INDEX_LOCK) && !line.contains(REF_LOCK))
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
