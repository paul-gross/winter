//! The git calls of the integration of one checkout onto a target ref.
//!
//! A non-zero exit is an answer here and never an error: the integration reads an outcome from it. Only a git
//! that cannot be started fails.

use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};

use super::{
    GitFailure, LS_FILES_SPAN, REPO_ATTRIBUTE, REPO_ERROR_TYPE, REV_LIST_SPAN, REV_PARSE_SPAN,
    SYMBOLIC_REF_SPAN, Sha, call_error, run,
};
use crate::programs::{Exit, Finished, RunPrograms};
use crate::termination::{GitOperation, RepoError};
use crate::trace::CommandTracer;

const MERGE_SPAN: &str = "git merge";
const REBASE_SPAN: &str = "git rebase";
const MERGE_BASE_SPAN: &str = "git merge-base";
const WRITE_TREE_SPAN: &str = "git write-tree";
const READ_TREE_SPAN: &str = "git read-tree";
const STASH_LIST_SPAN: &str = "git stash list";
const STASH_APPLY_SPAN: &str = "git stash apply";
const STASH_STORE_SPAN: &str = "git stash store";
const UPDATE_REF_SPAN: &str = "git update-ref";

/// A merge or rebase that moves `HEAD` onto a target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Move {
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
            Self::Rebase => REBASE_SPAN,
            Self::FastForward | Self::Merge | Self::NoFf => MERGE_SPAN,
        }
    }
}

/// One call of git and what it did, whatever its exit.
pub(crate) struct Observed {
    pub(crate) finished: Finished,
    args: Vec<OsString>,
}

impl Observed {
    pub(crate) fn succeeded(&self) -> bool {
        self.finished.exit == Exit::Code(0)
    }
}

/// The calls on the checkout at `path`, the checkout of the repository `repo`. Each runs under a span of its
/// own.
#[derive(Clone, Copy)]
pub(crate) struct CheckoutGit<'a> {
    pub(crate) programs: &'a dyn RunPrograms,
    pub(crate) tracer: &'a dyn CommandTracer,
    pub(crate) repo: &'a str,
    pub(crate) path: &'a Path,
}

impl CheckoutGit<'_> {
    /// Runs git under the span `span_name`, which is marked failed when `failed` holds of the answer.
    fn observe(
        &self,
        span_name: &'static str,
        args: &[&OsStr],
        failed: fn(&Finished) -> bool,
    ) -> Result<Observed, GitFailure> {
        let mut span = self
            .tracer
            .operation(span_name, &[(REPO_ATTRIBUTE, self.repo)]);
        let finished = run(self.programs, self.path, args)?;
        if failed(&finished) {
            span.failed(REPO_ERROR_TYPE);
        }
        Ok(Observed {
            finished,
            args: args.iter().map(|arg| (*arg).to_owned()).collect(),
        })
    }

    /// The stdout of a read that exits 0, without its last newline; `None` on a non-zero exit.
    fn read(&self, span: &'static str, args: &[&str]) -> Result<Option<Vec<u8>>, GitFailure> {
        let args: Vec<&OsStr> = args.iter().map(OsStr::new).collect();
        let observed = self.observe(span, &args, |_| false)?;
        Ok(observed.succeeded().then(|| {
            let mut stdout = observed.finished.stdout;
            if stdout.last() == Some(&b'\n') {
                stdout.pop();
            }
            stdout
        }))
    }

    fn text(&self, span: &'static str, args: &[&str]) -> Result<Option<String>, GitFailure> {
        let stdout = self.read(span, args)?;
        Ok(stdout.map(|stdout| String::from_utf8_lossy(&stdout).into_owned()))
    }

    /// A call that changes the checkout: the repo error of `operation` when git refuses it.
    fn change(
        &self,
        span: &'static str,
        operation: GitOperation,
        args: &[&OsStr],
    ) -> Result<Option<Box<RepoError>>, GitFailure> {
        let observed = self.observe(span, args, |finished| finished.exit != Exit::Code(0))?;
        Ok((!observed.succeeded()).then(|| self.error(&observed, operation)))
    }

    /// The repo error of `operation` that carries `observed`.
    pub(crate) fn error(&self, observed: &Observed, operation: GitOperation) -> Box<RepoError> {
        call_error(
            &observed.finished,
            self.repo,
            self.path,
            operation,
            &observed.args,
        )
    }

    /// The id `rev` names, `None` when it names none.
    pub(crate) fn id_of(&self, rev: &str) -> Result<Option<Sha>, GitFailure> {
        self.text(REV_PARSE_SPAN, &["rev-parse", "--verify", "--quiet", rev])
    }

    /// The commit `HEAD` names, `None` when it names none.
    pub(crate) fn head(&self) -> Result<Option<Sha>, GitFailure> {
        answered(super::head(self.programs, self.tracer, self.repo, self.path).map(Some))
    }

    /// The branch `HEAD` is on, `None` when it is detached or git cannot say.
    pub(crate) fn branch(&self) -> Result<Option<OsString>, GitFailure> {
        answered(super::symbolic_head(
            self.programs,
            self.tracer,
            self.repo,
            self.path,
            GitOperation::Tracking,
        ))
    }

    /// Whether a tracked file has a change; `false` when git cannot say.
    pub(crate) fn dirty(&self) -> Result<bool, GitFailure> {
        let dirty = super::dirty(self.programs, self.tracer, self.repo, self.path);
        answered(dirty.map(Some)).map(|dirty| dirty == Some(true))
    }

    /// How many commits `range` holds, `None` when git cannot say.
    pub(crate) fn count(&self, range: &str) -> Result<Option<u64>, GitFailure> {
        let count = self.text(REV_LIST_SPAN, &["rev-list", "--count", range])?;
        Ok(count.and_then(|count| count.parse().ok()))
    }

    /// Whether `HEAD` is an ancestor of `target`.
    pub(crate) fn head_is_ancestor_of(&self, target: &str) -> Result<bool, GitFailure> {
        let args = ["merge-base", "--is-ancestor", "HEAD", target];
        Ok(self.read(MERGE_BASE_SPAN, &args)?.is_some())
    }

    /// The file or directory `name` of the git directory of the checkout.
    pub(crate) fn git_path(&self, name: &str) -> Result<Option<PathBuf>, GitFailure> {
        let args = ["rev-parse", "--git-path", name];
        // Git answers relative to the checkout in a clone, and absolute in a linked worktree.
        let answer = self.read(REV_PARSE_SPAN, &args)?;
        Ok(answer.map(|path| self.path.join(OsString::from_vec(path))))
    }

    /// Whether the index holds an unmerged path.
    pub(crate) fn has_unmerged(&self) -> Result<bool, GitFailure> {
        let paths = self.read(LS_FILES_SPAN, &["ls-files", "-u"])?;
        Ok(paths.is_some_and(|paths| !paths.is_empty()))
    }

    /// The tree the index holds; `None` when it holds unmerged paths, or another process holds its lock.
    pub(crate) fn index_tree(&self) -> Result<Option<Sha>, GitFailure> {
        self.text(WRITE_TREE_SPAN, &["write-tree"])
    }

    /// The commits of the stash entries.
    pub(crate) fn stashes(&self) -> Result<Vec<Sha>, GitFailure> {
        let list = self.text(STASH_LIST_SPAN, &["stash", "list", "--format=%H"])?;
        Ok(list
            .map(|list| list.lines().map(str::to_owned).collect())
            .unwrap_or_default())
    }

    /// Runs `step` onto `target`. Git saves the changes around it when `autostash`, and otherwise never, whatever
    /// `merge.autoStash` or `rebase.autoStash` says. Its span is marked failed when `failed` holds of the answer.
    pub(crate) fn run_move(
        &self,
        step: Move,
        autostash: bool,
        target: &str,
        failed: fn(&Finished) -> bool,
    ) -> Result<Observed, GitFailure> {
        let saving = if autostash {
            "--autostash"
        } else {
            "--no-autostash"
        };
        let mut args = vec![step.subcommand(), saving];
        args.extend(step.flag());
        args.push(target);
        let args: Vec<&OsStr> = args.into_iter().map(OsStr::new).collect();
        self.observe(step.span(), &args, failed)
    }

    /// Aborts the merge or rebase `step` started.
    pub(crate) fn abort(&self, step: Move) -> Result<Observed, GitFailure> {
        let args = [step.subcommand(), "--abort"].map(OsStr::new);
        self.observe(step.span(), &args, |finished| {
            finished.exit != Exit::Code(0)
        })
    }

    /// Puts `HEAD` on `branch`, writing nothing else.
    pub(crate) fn set_head(&self, branch: &OsStr) -> Result<Option<Box<RepoError>>, GitFailure> {
        let mut reference = OsString::from("refs/heads/");
        reference.push(branch);
        let args = [OsStr::new("symbolic-ref"), OsStr::new("HEAD"), &reference];
        self.change(SYMBOLIC_REF_SPAN, GitOperation::Abort, &args)
    }

    /// Moves the index and the files from the tree `from` to the tree `to`, keeping every change of a path the
    /// two trees agree on. Git refuses, and changes nothing, where a change would be lost.
    pub(crate) fn move_tree(
        &self,
        from: &str,
        to: &str,
    ) -> Result<Option<Box<RepoError>>, GitFailure> {
        let args = ["read-tree", "-m", "-u", from, to].map(OsStr::new);
        self.change(READ_TREE_SPAN, GitOperation::Abort, &args)
    }

    /// Sets the index and the files it tracks to the tree `to`, dropping what the index holds, unmerged paths
    /// among it.
    pub(crate) fn reset_tree(&self, to: &str) -> Result<Option<Box<RepoError>>, GitFailure> {
        let args = ["read-tree", "--reset", "-u", to].map(OsStr::new);
        self.change(READ_TREE_SPAN, GitOperation::Abort, &args)
    }

    /// Applies the changes the stash commit `saved` holds; whether git did.
    pub(crate) fn apply_stash(&self, saved: &str) -> Result<bool, GitFailure> {
        let args = ["stash", "apply", saved].map(OsStr::new);
        let refused = self.change(STASH_APPLY_SPAN, GitOperation::StashPop, &args)?;
        Ok(refused.is_none())
    }

    /// Adds the stash commit `saved` to the stash; whether git did.
    pub(crate) fn store_stash(&self, saved: &str) -> Result<bool, GitFailure> {
        let args = ["stash", "store", "-m", "autostash", saved].map(OsStr::new);
        let refused = self.change(STASH_STORE_SPAN, GitOperation::StashPush, &args)?;
        Ok(refused.is_none())
    }

    /// Deletes the ref `name`; the repo error of `operation` when git refuses.
    pub(crate) fn delete_ref(
        &self,
        name: &str,
        operation: GitOperation,
    ) -> Result<Option<Box<RepoError>>, GitFailure> {
        let args = ["update-ref", "-d", name].map(OsStr::new);
        self.change(UPDATE_REF_SPAN, operation, &args)
    }
}

/// The answer of a read that has none where git refuses it.
fn answered<T>(read: Result<Option<T>, GitFailure>) -> Result<Option<T>, GitFailure> {
    match read {
        Err(GitFailure::Repo(_)) => Ok(None),
        read => read,
    }
}
