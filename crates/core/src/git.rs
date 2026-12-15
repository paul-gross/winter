//! The git operations over the program port, what they answer on failure, and the commit id a git call returns.

use std::collections::BTreeSet;
use std::ffi::{OsStr, OsString};
use std::io;
use std::iter;
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub(crate) mod env_reset;
pub(crate) mod integrate;
mod remote;

use crate::diagnostics::Diagnostics;
use crate::files::{ReadFiles, ScratchFiles};
use crate::process::ProcessEnv;
use crate::programs::{
    Call, Exit, Finished, Group, InputAck, Pacing, Program, RunPrograms, StreamError,
};
use crate::termination::{GitOperation, InternalError, RepoError, RepoMessage};
use crate::trace::{CommandTracer, OperationSpan};

/// A commit or object id as git prints it. A lock commit is kept as read, unvalidated.
pub type Sha = String;

/// What a git operation answers on failure: the call's repo error, or a git that could not be started.
#[derive(Debug)]
pub enum GitFailure {
    Repo(Box<RepoError>),
    Internal(Box<InternalError>),
}

/// The operation spans of the git operations, named `git <operation>`.
pub(crate) const REV_PARSE_SPAN: &str = "git rev-parse";
pub(crate) const STATUS_SPAN: &str = "git status";
const WRITE_TREE_SPAN: &str = "git write-tree";
const CHECKOUT_SPAN: &str = "git checkout";
const FETCH_SPAN: &str = "git fetch";
const PUSH_SPAN: &str = "git push";
const UPDATE_REF_SPAN: &str = "git update-ref";
const RESET_SPAN: &str = "git reset";
const STASH_PUSH_SPAN: &str = "git stash push";
const STASH_POP_SPAN: &str = "git stash pop";
const CONFIG_SPAN: &str = "git config";
const CLONE_SPAN: &str = "git clone";
const REV_LIST_SPAN: &str = "git rev-list";
pub(crate) const CLEAN_SPAN: &str = "git clean";
pub(crate) const DIFF_SPAN: &str = "git diff";
const LS_FILES_SPAN: &str = "git ls-files";
const LS_TREE_SPAN: &str = "git ls-tree";
const SHOW_REF_SPAN: &str = "git show-ref";
pub(crate) const SYMBOLIC_REF_SPAN: &str = "git symbolic-ref";
const BRANCH_SPAN: &str = "git branch";
const MERGE_SPAN: &str = "git merge";
const WORKTREE_ADD_SPAN: &str = "git worktree add";
const WORKTREE_LIST_SPAN: &str = "git worktree list";
const WORKTREE_REMOVE_SPAN: &str = "git worktree remove";

pub(crate) use crate::trace::REPO_ATTRIBUTE;

/// The `error.type` of a span whose operation ended in a repo error.
pub(crate) const REPO_ERROR_TYPE: &str = "RepoError";

/// The commit `HEAD` names in the checkout at `path`, the checkout of the repository `repo`.
///
/// Fails when `path` is no repository or `HEAD` names no commit.
pub fn head(
    programs: &dyn RunPrograms,
    tracer: &dyn CommandTracer,
    repo: &str,
    path: &Path,
) -> Result<Sha, GitFailure> {
    let mut span = tracer.operation(REV_PARSE_SPAN, &[(REPO_ATTRIBUTE, repo)]);
    let args = ["rev-parse", "HEAD"];
    let finished = succeeded(programs, repo, path, GitOperation::Head, &args, &mut *span)?;
    Ok(String::from_utf8_lossy(&finished.stdout).trim().to_owned())
}

/// Fetches `origin` into the checkout at `path`, the checkout of the repository `repo`: `git fetch origin`,
/// bounded by `WINTER_GIT_TIMEOUT_S` of `env`, read on every call, and attempted up to three times while it
/// fails in a way that is transient. A tag the remote moved is kept as it is locally.
///
/// One span covers every attempt. A retry and a timeout value that is unusable are reported through
/// `diagnostics`.
pub fn fetch(
    programs: &dyn RunPrograms,
    tracer: &dyn CommandTracer,
    env: &ProcessEnv,
    diagnostics: &mut Diagnostics<'_>,
    repo: &str,
    path: &Path,
) -> Result<(), GitFailure> {
    let mut span = tracer.operation(FETCH_SPAN, &[(REPO_ATTRIBUTE, repo)]);
    let timeout = remote::timeout(env, diagnostics);
    let pacing = programs.pacing();
    let args = ["fetch", "origin"];
    let finished = remote::attempts(
        &mut || run_for(programs, path, &args, Some(timeout), &[]),
        &mut |duration| (pacing.sleep)(duration),
        &mut || (pacing.draw)(),
        diagnostics,
    )?;
    ended(finished, repo, path, GitOperation::Fetch, &args, &mut *span).map(drop)
}

/// The branch of the remote `origin` the branch of the checkout at `path` is configured to track, which a push
/// of it lands on: its `merge` less `refs/heads/`. `None` when `HEAD` is detached, the branch lacks its remote or
/// its merge ref, the remote is not `origin`, the merge ref is no branch, or its name is not UTF-8, which no
/// refspec built here could carry whole.
///
/// Configuration alone is read, so a branch the remote does not have yet is still the answer.
pub(crate) fn destination(
    programs: &dyn RunPrograms,
    tracer: &dyn CommandTracer,
    repo: &str,
    path: &Path,
) -> Result<Option<String>, GitFailure> {
    let operation = GitOperation::TrackingRead;
    let Some(head) = symbolic_head(programs, tracer, repo, path, operation)? else {
        return Ok(None);
    };
    let upstream = branch_upstream(programs, tracer, repo, path, operation, &head)?;
    let Some((remote, merge)) = upstream else {
        return Ok(None);
    };
    if remote != "origin" {
        return Ok(None);
    }
    Ok(merge
        .into_string()
        .ok()
        .and_then(|merge| merge.strip_prefix("refs/heads/").map(str::to_owned)))
}

/// Pushes from the checkout at `path`, the checkout of the repository `repo`, to `origin`: `git push -u origin
/// <refspec>`, or without a `refspec` `git push origin`, which lands where the configuration of the branch says.
/// The call is bounded and attempted again as [`fetch`] is.
///
/// One span covers every attempt. A retry and a timeout value that is unusable are reported through
/// `diagnostics`.
pub(crate) fn push(
    programs: &dyn RunPrograms,
    tracer: &dyn CommandTracer,
    env: &ProcessEnv,
    diagnostics: &mut Diagnostics<'_>,
    repo: &str,
    path: &Path,
    refspec: Option<&str>,
) -> Result<(), GitFailure> {
    let mut span = tracer.operation(PUSH_SPAN, &[(REPO_ATTRIBUTE, repo)]);
    let timeout = remote::timeout(env, diagnostics);
    let pacing = programs.pacing();
    let args = match refspec {
        Some(refspec) => vec!["push", "-u", "origin", refspec],
        None => vec!["push", "origin"],
    };
    let finished = remote::attempts(
        &mut || run_for(programs, path, &args, Some(timeout), &[]),
        &mut |duration| (pacing.sleep)(duration),
        &mut || (pacing.draw)(),
        diagnostics,
    )?;
    ended(finished, repo, path, GitOperation::Push, &args, &mut *span).map(drop)
}

/// Moves the ref `reference` of the repository of the checkout at `path` from `old` to `new`; git refuses a ref
/// that no longer names `old`.
pub(crate) fn update_ref(
    programs: &dyn RunPrograms,
    tracer: &dyn CommandTracer,
    repo: &str,
    path: &Path,
    reference: &str,
    new: &str,
    old: &str,
) -> Result<(), GitFailure> {
    let mut span = tracer.operation(UPDATE_REF_SPAN, &[(REPO_ATTRIBUTE, repo)]);
    let args = ["update-ref", reference, new, old];
    let operation = GitOperation::LocalFastForward;
    succeeded(programs, repo, path, operation, &args, &mut *span).map(drop)
}

/// The worktree of the repository of the source checkout at `source`, its own among them, that has the local
/// branch `branch` checked out; `None` when none has.
pub(crate) fn worktree_holding(
    programs: &dyn RunPrograms,
    tracer: &dyn CommandTracer,
    repo: &str,
    source: &Path,
    branch: &str,
) -> Result<Option<PathBuf>, GitFailure> {
    let mut span = tracer.operation(WORKTREE_LIST_SPAN, &[(REPO_ATTRIBUTE, repo)]);
    let args = ["worktree", "list", "--porcelain"];
    let operation = GitOperation::LocalFastForward;
    let finished = succeeded(programs, repo, source, operation, &args, &mut *span)?;
    let wanted = format!("branch refs/heads/{branch}");
    let mut worktree = None;
    for line in finished.stdout.split(|byte| *byte == b'\n') {
        if let Some(path) = line.strip_prefix(b"worktree ") {
            worktree = Some(path);
        } else if line == wanted.as_bytes() {
            return Ok(worktree.map(|path| PathBuf::from(OsString::from_vec(path.to_vec()))));
        }
    }
    Ok(None)
}

/// Whether a worktree of the repository whose common git directory is `common` is rebasing or bisecting the
/// branch `branch`, or rebasing one that carries it along. Git lists such a worktree as detached, and still
/// expects the branch to be where it left it.
///
/// A state that is there and cannot be read counts as holding the branch.
pub(crate) fn branch_in_operation(files: &dyn ReadFiles, common: &Path, branch: &str) -> bool {
    let linked = common.join("worktrees");
    let names = match files.entries(&linked) {
        Ok(names) => names,
        Err(_) if !files.is_dir(&linked) => Vec::new(),
        Err(_) => return true,
    };
    let reference = format!("refs/heads/{branch}");
    // The states, and the line of each that names the branch.
    let states = [
        ("rebase-merge/head-name", reference.as_str()),
        ("rebase-merge/update-refs", reference.as_str()),
        ("rebase-apply/head-name", reference.as_str()),
        ("BISECT_START", branch),
    ];
    iter::once(common.to_path_buf())
        .chain(names.into_iter().map(|name| linked.join(name)))
        .any(|directory| {
            states
                .iter()
                .any(|(state, named)| match files.read(&directory.join(state)) {
                    Ok(Some(content)) => content
                        .split(|byte| *byte == b'\n')
                        .any(|line| line == named.as_bytes()),
                    Ok(None) => false,
                    Err(_) => true,
                })
        })
}

/// The variables by which an environment points git at a repository, or at a part of one, other than the one
/// it finds from its working directory. Git exports several of them to its hooks and aliases.
const LOCATING_VARIABLES: [&str; 12] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_IMPLICIT_WORK_TREE",
    "GIT_COMMON_DIR",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_NAMESPACE",
    "GIT_GRAFT_FILE",
    "GIT_SHALLOW_FILE",
    "GIT_REPLACE_REF_BASE",
    "GIT_PREFIX",
];

/// A program port whose every call runs without [`LOCATING_VARIABLES`], so that git answers for the
/// repository of the working directory of the call. A caller whose answer decides a removal runs git
/// through it.
pub(crate) struct OwnRepository<'a>(pub(crate) &'a dyn RunPrograms);

/// The names a call of [`OwnRepository`] removes: those of `call`, then [`LOCATING_VARIABLES`].
fn without_locating<'a>(call: &Call<'a>) -> Vec<&'a OsStr> {
    let locating = LOCATING_VARIABLES.iter().map(|name| OsStr::new(*name));
    call.remove.iter().copied().chain(locating).collect()
}

impl RunPrograms for OwnRepository<'_> {
    fn pacing(&self) -> Pacing {
        self.0.pacing()
    }

    fn has_controlling_terminal(&self) -> bool {
        self.0.has_controlling_terminal()
    }

    fn run(&self, call: &Call<'_>) -> io::Result<Finished> {
        let remove = without_locating(call);
        self.0.run(&Call {
            remove: &remove,
            ..*call
        })
    }

    fn run_input(
        &self,
        call: &Call<'_>,
        bytes: &[u8],
        ack: Option<InputAck<'_>>,
    ) -> io::Result<Finished> {
        let remove = without_locating(call);
        self.0.run_input(
            &Call {
                remove: &remove,
                ..*call
            },
            bytes,
            ack,
        )
    }

    fn stream(&self, call: &Call<'_>, line: &mut dyn FnMut(&[u8])) -> Result<Exit, StreamError> {
        let remove = without_locating(call);
        self.0.stream(
            &Call {
                remove: &remove,
                ..*call
            },
            line,
        )
    }
}

/// Whether the checkout at `path` has no change: no modified tracked file and no untracked file.
/// Git does not take an optional lock to refresh the index.
///
/// Any failure of git reads as dirty. Only a git that cannot be started is an error.
pub fn clean(
    programs: &dyn RunPrograms,
    tracer: &dyn CommandTracer,
    repo: &str,
    path: &Path,
) -> Result<bool, GitFailure> {
    let _span = tracer.operation(STATUS_SPAN, &[(REPO_ATTRIBUTE, repo)]);
    let env = [(OsStr::new("GIT_OPTIONAL_LOCKS"), OsStr::new("0"))];
    let finished = run_for(programs, path, &["status", "--porcelain"], None, &env)?;
    Ok(finished.exit == Exit::Code(0) && finished.stdout.is_empty())
}

/// [`clean`], for a caller about to remove the checkout: neither `status.showUntrackedFiles` nor a setting
/// that ignores submodules hides a change, and the index of the checkout is not written. A submodule of a
/// submodule is still seen only as the settings of that submodule show it; [`submodules`] names the paths for
/// a caller that must ask each by itself.
///
/// Any failure of git reads as dirty. Only a git that cannot be started is an error.
pub fn pristine(
    programs: &dyn RunPrograms,
    tracer: &dyn CommandTracer,
    repo: &str,
    path: &Path,
) -> Result<bool, GitFailure> {
    let _span = tracer.operation(STATUS_SPAN, &[(REPO_ATTRIBUTE, repo)]);
    // The setting, unlike the option, also reaches the status git asks of each submodule.
    let args = [
        "-c",
        "status.showUntrackedFiles=normal",
        "status",
        "--porcelain",
        "--untracked-files=normal",
        "--ignore-submodules=none",
    ];
    let env = [(OsStr::new("GIT_OPTIONAL_LOCKS"), OsStr::new("0"))];
    let finished = run_for(programs, path, &args, None, &env)?;
    Ok(finished.exit == Exit::Code(0) && finished.stdout.is_empty())
}

/// The paths, from the top of the checkout at `path`, at which its index records a submodule; `None` when git
/// answers a non-zero exit.
pub(crate) fn submodules(
    programs: &dyn RunPrograms,
    tracer: &dyn CommandTracer,
    repo: &str,
    path: &Path,
) -> Result<Option<BTreeSet<PathBuf>>, GitFailure> {
    let _span = tracer.operation(LS_FILES_SPAN, &[(REPO_ATTRIBUTE, repo)]);
    let finished = run(programs, path, &["ls-files", "--stage", "-z"])?;
    if finished.exit != Exit::Code(0) {
        return Ok(None);
    }
    // One entry is `<mode> <object> <stage>\t<path>`, and a submodule is the mode of a commit.
    let recorded = finished
        .stdout
        .split(|byte| *byte == 0)
        .filter(|entry| entry.starts_with(b"160000 "))
        .filter_map(|entry| entry.splitn(2, |byte| *byte == b'\t').nth(1))
        .map(|name| PathBuf::from(OsString::from_vec(name.to_vec())));
    Ok(Some(recorded.collect()))
}

/// Whether the checkout at `path`, the checkout of the repository `repo`, holds a commit that no
/// remote-tracking branch holds: one reachable from `HEAD`, a local branch, or a tag.
///
/// A history that cannot be read is an error, a `HEAD` that names no commit among them.
pub fn local_only(
    programs: &dyn RunPrograms,
    tracer: &dyn CommandTracer,
    repo: &str,
    path: &Path,
) -> Result<bool, GitFailure> {
    let mut span = tracer.operation(REV_LIST_SPAN, &[(REPO_ATTRIBUTE, repo)]);
    let args = [
        "rev-list",
        "--max-count=1",
        "HEAD",
        "--branches",
        "--tags",
        "--not",
        "--remotes",
    ];
    let operation = GitOperation::LocalOnly;
    let finished = succeeded(programs, repo, path, operation, &args, &mut *span)?;
    Ok(!finished.stdout.is_empty())
}

/// Whether the repository of the checkout at `path`, the checkout of the repository `repo`, holds a stash.
///
/// Exit 1 is how git says there is none. Any other non-zero exit is an error.
pub fn stashed(
    programs: &dyn RunPrograms,
    tracer: &dyn CommandTracer,
    repo: &str,
    path: &Path,
) -> Result<bool, GitFailure> {
    let mut span = tracer.operation(REV_PARSE_SPAN, &[(REPO_ATTRIBUTE, repo)]);
    let args = ["rev-parse", "--verify", "--quiet", "refs/stash"];
    let finished = run(programs, path, &args)?;
    if finished.exit == Exit::Code(1) {
        return Ok(false);
    }
    let operation = GitOperation::StashList;
    ended(finished, repo, path, operation, &args, &mut *span).map(|_| true)
}

/// The subject of the commit `HEAD` names in the checkout at `path`, without the blank space around it; `None`
/// when it is empty, or git answers a non-zero exit.
///
/// A configuration that has git show signatures adds nothing to it, and a file named `HEAD` does not make the
/// name ambiguous.
///
/// Opens no span: the probe that calls it opens the one its calls share.
pub(crate) fn head_subject(
    programs: &dyn RunPrograms,
    path: &Path,
) -> Result<Option<String>, GitFailure> {
    let args = [
        "log",
        "-1",
        "--no-show-signature",
        "--format=%s",
        "HEAD",
        "--",
    ];
    let finished = run(programs, path, &args)?;
    if finished.exit != Exit::Code(0) {
        return Ok(None);
    }
    let subject = String::from_utf8_lossy(&finished.stdout).trim().to_owned();
    Ok((!subject.is_empty()).then_some(subject))
}

/// The lines of the commit graph of `rev` at `path`: `git log --graph --decorate [--boundary] [--max-count=<n>]
/// --no-color --no-show-signature --format=%h%d %s <rev> --`. The `--` keeps a path of the name of a revision
/// from making it ambiguous, and the two `--no-` flags keep a colour or signature setting of the user's
/// configuration out of the lines.
///
/// A non-zero exit is the failed call, an error of [`GitOperation::CommitHistoryProbe`] on `name`; a git that
/// could not be started is the outer error.
///
/// Opens no span: the probe that calls it opens the one its calls share.
pub(crate) fn graph(
    programs: &dyn RunPrograms,
    path: &Path,
    name: &str,
    rev: &str,
    boundary: bool,
    max_count: Option<usize>,
) -> Result<Result<Vec<String>, Box<RepoError>>, GitFailure> {
    let mut args: Vec<String> = ["log", "--graph", "--decorate"].map(str::to_owned).into();
    if boundary {
        args.push("--boundary".to_owned());
    }
    if let Some(count) = max_count {
        args.push(format!("--max-count={count}"));
    }
    args.extend(
        [
            "--no-color",
            "--no-show-signature",
            "--format=%h%d %s",
            rev,
            "--",
        ]
        .map(str::to_owned),
    );
    let finished = run(programs, path, &args)?;
    if finished.exit != Exit::Code(0) {
        return Ok(Err(call_error(
            &finished,
            name,
            path,
            GitOperation::CommitHistoryProbe,
            &args,
        )));
    }
    let text = String::from_utf8_lossy(&finished.stdout);
    let mut lines: Vec<String> = text.split('\n').map(str::to_owned).collect();
    if lines.last().is_some_and(String::is_empty) {
        lines.pop();
    }
    Ok(Ok(lines))
}

/// The tree of the tracked content of the checkout at `path`, the checkout of the repository `repo`: what
/// `HEAD` plus every change to a tracked file makes, whether staged or not.
///
/// The tree is written from a scratch index under `temp`, a copy of the real one, or a `HEAD` read into a new
/// one where the real one does not exist, so the real index is never written and git has no stale stat entry
/// to trust. The scratch directory is removed on every way out.
pub fn tree(
    files: &dyn ReadFiles,
    scratch: &dyn ScratchFiles,
    programs: &dyn RunPrograms,
    tracer: &dyn CommandTracer,
    temp: &Path,
    repo: &str,
    path: &Path,
) -> Result<Sha, GitFailure> {
    let mut span = tracer.operation(WRITE_TREE_SPAN, &[(REPO_ATTRIBUTE, repo)]);
    let located = succeeded(
        programs,
        repo,
        path,
        GitOperation::ContentTree,
        &["rev-parse", "--git-path", "index"],
        &mut *span,
    )?;
    let real = path.join(String::from_utf8_lossy(&located.stdout).trim());
    let (index, seeded) = if files.is_file(&real) {
        (scratch.scratch_copy(temp, &real), true)
    } else {
        (scratch.scratch_path(temp, "index"), false)
    };
    let index =
        index.map_err(|error| GitFailure::Internal(Box::new(InternalError::unexpected(error))))?;
    let variable: OsString = index.path().into();
    let env = [(OsStr::new("GIT_INDEX_FILE"), variable.as_os_str())];
    let mut step = |args: &[&str]| -> Result<Finished, GitFailure> {
        let finished = run_for(programs, path, args, None, &env)?;
        ended(
            finished,
            repo,
            path,
            GitOperation::ContentTree,
            args,
            &mut *span,
        )
    };
    if !seeded {
        step(&["read-tree", "HEAD"])?;
    }
    step(&["add", "-u"])?;
    let written = step(&["write-tree"])?;
    Ok(String::from_utf8_lossy(&written.stdout).trim().to_owned())
}

/// Whether a tracked file of the checkout at `path`, the checkout of the repository `repo`, differs from
/// the index or from `HEAD`. An untracked file is no change, and git takes no optional lock.
///
/// Unlike [`clean`], a failure of git is an error.
pub fn dirty(
    programs: &dyn RunPrograms,
    tracer: &dyn CommandTracer,
    repo: &str,
    path: &Path,
) -> Result<bool, GitFailure> {
    let mut span = tracer.operation(STATUS_SPAN, &[(REPO_ATTRIBUTE, repo)]);
    let args = ["status", "--porcelain", "--untracked-files=no"];
    let env = [(OsStr::new("GIT_OPTIONAL_LOCKS"), OsStr::new("0"))];
    let finished = run_for(programs, path, &args, None, &env)?;
    let finished = ended(
        finished,
        repo,
        path,
        GitOperation::TrackedStatus,
        &args,
        &mut *span,
    )?;
    Ok(!finished.stdout.is_empty())
}

/// Which changes a diff reads.
#[derive(Debug, Clone, Copy)]
pub(crate) enum DiffRange<'a> {
    /// The changes of the working tree that are not staged.
    Unstaged,
    /// The staged changes.
    Staged,
    /// The commits of `HEAD` since it left this branch of the remote `origin`.
    SinceMain(&'a str),
}

/// The totals of the changes of a [`DiffRange`].
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Numstat {
    pub files_changed: u64,
    pub insertions: u64,
    pub deletions: u64,
}

/// What keeps the configuration of the user from changing what `git apply` is given: no colour, no external
/// diff or text conversion, a submodule as the commits it names, and three lines of context. A rename or a copy
/// is written as whole files, since git puts no prefix on the paths of its `rename` and `copy` lines.
const APPLICABLE: [&str; 6] = [
    "--no-color",
    "--no-ext-diff",
    "--no-textconv",
    "--no-renames",
    "--submodule=short",
    "--unified=3",
];

/// The unified diff of `range` in the checkout at `path`, the checkout of the repository `repo`, its paths
/// under `a/<repo>/` and `b/<repo>/`, with every byte kept.
pub(crate) fn patch(
    programs: &dyn RunPrograms,
    tracer: &dyn CommandTracer,
    repo: &str,
    path: &Path,
    range: DiffRange<'_>,
) -> Result<Vec<u8>, GitFailure> {
    let source = format!("--src-prefix=a/{repo}/");
    let destination = format!("--dst-prefix=b/{repo}/");
    let mut options = APPLICABLE.to_vec();
    options.extend([source.as_str(), destination.as_str()]);
    diff(programs, tracer, repo, path, range, &options)
}

/// The totals of `range` in the checkout at `path`, the checkout of the repository `repo`. Renames are found
/// as git is configured to find them, so a renamed file can count once where [`patch`] writes two.
pub(crate) fn numstat(
    programs: &dyn RunPrograms,
    tracer: &dyn CommandTracer,
    repo: &str,
    path: &Path,
    range: DiffRange<'_>,
) -> Result<Numstat, GitFailure> {
    let written = diff(programs, tracer, repo, path, range, &["--numstat"])?;
    Ok(count(&written))
}

/// What `git diff <range> <options>` writes. The index is not refreshed, so nothing is written to the
/// repository; a failure names the call from `diff` on.
fn diff(
    programs: &dyn RunPrograms,
    tracer: &dyn CommandTracer,
    repo: &str,
    path: &Path,
    range: DiffRange<'_>,
    options: &[&str],
) -> Result<Vec<u8>, GitFailure> {
    let mut span = tracer.operation(DIFF_SPAN, &[(REPO_ATTRIBUTE, repo)]);
    let since;
    let selected: &[&str] = match range {
        DiffRange::Unstaged => &[],
        DiffRange::Staged => &["--staged"],
        DiffRange::SinceMain(main) => {
            since = format!("origin/{main}...HEAD");
            &[&since]
        }
    };
    let setting = ["-c", "diff.autoRefreshIndex=false"];
    let args = [&setting[..], &["diff"], selected, options].concat();
    let finished = run(programs, path, &args)?;
    let named = &args[setting.len()..];
    let operation = GitOperation::Diff;
    let finished = ended(finished, repo, path, operation, named, &mut *span)?;
    Ok(finished.stdout)
}

/// The totals of a `git diff --numstat`, one `<insertions>\t<deletions>\t<path>` per line. A file is counted
/// once however many lines name it, as two name an unmerged one. A `-`, which git writes for a binary file,
/// counts 0.
fn count(numstat: &[u8]) -> Numstat {
    let mut counts = Numstat::default();
    let mut files = BTreeSet::new();
    let number = |field: Option<&[u8]>| {
        field
            .and_then(|field| std::str::from_utf8(field).ok())
            .and_then(|field| field.parse::<u64>().ok())
            .unwrap_or(0)
    };
    for line in numstat.split(|byte| *byte == b'\n') {
        if line.is_empty() {
            continue;
        }
        let mut fields = line.splitn(3, |byte| *byte == b'\t');
        counts.insertions += number(fields.next());
        counts.deletions += number(fields.next());
        files.extend(fields.next());
    }
    counts.files_changed = files.len() as u64;
    counts
}

/// The commits the `HEAD` of the checkout at `path`, the checkout of the repository `repo`, is ahead of the
/// branch `main` of its remote `origin`: 0 when the count fails and `origin/<main>` does not resolve.
pub fn ahead_of_main(
    programs: &dyn RunPrograms,
    tracer: &dyn CommandTracer,
    repo: &str,
    path: &Path,
    main: &str,
) -> Result<u64, GitFailure> {
    let mut span = tracer.operation(REV_LIST_SPAN, &[(REPO_ATTRIBUTE, repo)]);
    let main_ref = format!("origin/{main}");
    let range = format!("{main_ref}..HEAD");
    let args = ["rev-list", "--count", range.as_str()];
    let finished = run(programs, path, &args)?;
    if finished.exit != Exit::Code(0) && !verify(programs, path, &main_ref)? {
        return Ok(0);
    }
    let operation = GitOperation::BranchAheadProbe;
    let finished = ended(finished, repo, path, operation, &args, &mut *span)?;
    String::from_utf8_lossy(&finished.stdout)
        .trim()
        .parse()
        .map_err(|error| GitFailure::Internal(Box::new(InternalError::unexpected(error))))
}

/// Whether `rev` names an object in the repository at `path`. A non-zero exit is no match, not an error.
///
/// Opens no span: the resolution that calls it opens the one its verifies share.
pub fn verify(programs: &dyn RunPrograms, path: &Path, rev: &str) -> Result<bool, GitFailure> {
    Ok(verified(programs, path, rev)?.is_some())
}

/// The id `rev` names in the repository at `path`, `None` when it names no object. Opens no span.
pub(crate) fn verified(
    programs: &dyn RunPrograms,
    path: &Path,
    rev: &str,
) -> Result<Option<Sha>, GitFailure> {
    let finished = run(programs, path, &["rev-parse", "--verify", rev])?;
    Ok((finished.exit == Exit::Code(0))
        .then(|| String::from_utf8_lossy(&finished.stdout).trim().to_owned()))
}

/// The id `rev` names in the checkout at `path`, `None` when git answers a non-zero exit: `git rev-parse
/// --verify --quiet`.
///
/// Git takes a full object id as it is written, without looking for the object. A caller that needs the object
/// asks for `<rev>^{commit}`.
pub(crate) fn quiet_verified(
    programs: &dyn RunPrograms,
    tracer: &dyn CommandTracer,
    repo: &str,
    path: &Path,
    rev: &OsStr,
) -> Result<Option<Sha>, GitFailure> {
    let _span = tracer.operation(REV_PARSE_SPAN, &[(REPO_ATTRIBUTE, repo)]);
    let args = ["rev-parse", "--verify", "--quiet"].map(OsStr::new);
    let finished = run(programs, path, &[args[0], args[1], args[2], rev])?;
    Ok((finished.exit == Exit::Code(0))
        .then(|| String::from_utf8_lossy(&finished.stdout).trim().to_owned()))
}

/// The number of commits reachable from `from` and not from `excluded`, in the checkout at `path`: `git
/// rev-list --count <from> ^<excluded> --`. The `--` keeps a path of the name of a revision from making it
/// ambiguous.
///
/// A non-zero exit, as for a ref that does not exist, is an error of `operation`, and an output that is no
/// number is an internal failure: neither reads as zero.
pub(crate) fn count_beyond(
    programs: &dyn RunPrograms,
    tracer: &dyn CommandTracer,
    repo: &str,
    path: &Path,
    operation: GitOperation,
    from: &str,
    excluded: &str,
) -> Result<u64, GitFailure> {
    let mut span = tracer.operation(REV_LIST_SPAN, &[(REPO_ATTRIBUTE, repo)]);
    let excluded = format!("^{excluded}");
    let args = ["rev-list", "--count", from, &excluded, "--"];
    let finished = succeeded(programs, repo, path, operation, &args, &mut *span)?;
    parsed_count(&finished.stdout)
}

/// The one number a `git rev-list --count` wrote.
fn parsed_count(stdout: &[u8]) -> Result<u64, GitFailure> {
    let output = String::from_utf8_lossy(stdout);
    output.trim().parse().map_err(|_| {
        let message = format!("git rev-list --count answered no number: {output:?}");
        GitFailure::Internal(Box::new(InternalError::unexpected(message)))
    })
}

/// Resets the local branch `branch` to `origin/<branch>`, tracking it, and checks it out. Commits only the
/// local branch held are left to the reflog.
pub fn checkout_branch(
    programs: &dyn RunPrograms,
    tracer: &dyn CommandTracer,
    repo: &str,
    path: &Path,
    branch: &str,
) -> Result<(), GitFailure> {
    let origin = format!("origin/{branch}");
    checkout(
        programs,
        tracer,
        repo,
        path,
        &["checkout", "-B", branch, "--track", &origin],
    )
}

/// Checks out the commit `commit` with a detached `HEAD`.
pub fn checkout_detached(
    programs: &dyn RunPrograms,
    tracer: &dyn CommandTracer,
    repo: &str,
    path: &Path,
    commit: &str,
) -> Result<(), GitFailure> {
    checkout(
        programs,
        tracer,
        repo,
        path,
        &["checkout", "--detach", commit],
    )
}

fn checkout(
    programs: &dyn RunPrograms,
    tracer: &dyn CommandTracer,
    repo: &str,
    path: &Path,
    args: &[&str],
) -> Result<(), GitFailure> {
    let mut span = tracer.operation(CHECKOUT_SPAN, &[(REPO_ATTRIBUTE, repo)]);
    succeeded(
        programs,
        repo,
        path,
        GitOperation::Checkout,
        args,
        &mut *span,
    )
    .map(drop)
}

/// Resets the checkout at `path`, the checkout of the repository `repo`, to the commit `rev` names: `git reset
/// <mode> <rev> --`, `mode` being the flag that says what the reset rewrites. The `--` keeps a path of the name
/// of a revision from making it ambiguous.
pub(crate) fn reset(
    programs: &dyn RunPrograms,
    tracer: &dyn CommandTracer,
    repo: &str,
    path: &Path,
    mode: &str,
    rev: &str,
) -> Result<(), GitFailure> {
    let mut span = tracer.operation(RESET_SPAN, &[(REPO_ATTRIBUTE, repo)]);
    let args = ["reset", mode, rev, "--"];
    succeeded(programs, repo, path, GitOperation::Reset, &args, &mut *span).map(drop)
}

/// Puts `HEAD` of the checkout at `path` on the local branch `branch`, created or moved to `rev`, and gives the
/// branch no upstream: `git checkout -B <branch> --no-track <rev>`. Configuration the branch already has stays
/// as it is.
///
/// Without `force`, git refuses to overwrite a changed tracked file or an untracked file in the way; with it,
/// both are overwritten.
pub(crate) fn checkout_reset(
    programs: &dyn RunPrograms,
    tracer: &dyn CommandTracer,
    repo: &str,
    path: &Path,
    branch: &str,
    rev: &str,
    force: bool,
) -> Result<(), GitFailure> {
    let args: Vec<&str> = iter::once("checkout")
        .chain(force.then_some("--force"))
        .chain(["-B", branch, "--no-track", rev])
        .collect();
    checkout(programs, tracer, repo, path, &args)
}

/// The untracked files of the checkout at `path` that no exclude rule ignores, each as the bytes of its path
/// from the top of the checkout, in git's order: `git ls-files --others --exclude-standard -z`. An untracked
/// repository is one entry, its directory with a trailing `/`.
pub(crate) fn untracked(
    programs: &dyn RunPrograms,
    tracer: &dyn CommandTracer,
    repo: &str,
    path: &Path,
) -> Result<Vec<Vec<u8>>, GitFailure> {
    let mut span = tracer.operation(LS_FILES_SPAN, &[(REPO_ATTRIBUTE, repo)]);
    let args = ["ls-files", "--others", "--exclude-standard", "-z"];
    let operation = GitOperation::UntrackedProbe;
    let finished = succeeded(programs, repo, path, operation, &args, &mut *span)?;
    Ok(nul_separated(&finished.stdout))
}

/// The path of every file the tree of `rev` holds, each as its bytes from the top of the tree, in git's order:
/// `git ls-tree -r --name-only -z <rev>`, run in the checkout at `path`.
pub(crate) fn tree_paths(
    programs: &dyn RunPrograms,
    tracer: &dyn CommandTracer,
    repo: &str,
    path: &Path,
    rev: &str,
) -> Result<Vec<Vec<u8>>, GitFailure> {
    let mut span = tracer.operation(LS_TREE_SPAN, &[(REPO_ATTRIBUTE, repo)]);
    let args = ["ls-tree", "-r", "--name-only", "-z", rev];
    let operation = GitOperation::UntrackedProbe;
    let finished = succeeded(programs, repo, path, operation, &args, &mut *span)?;
    Ok(nul_separated(&finished.stdout))
}

/// The entries of a listing git wrote with `-z`, each ended by a NUL.
fn nul_separated(stdout: &[u8]) -> Vec<Vec<u8>> {
    stdout
        .split(|byte| *byte == 0)
        .filter(|entry| !entry.is_empty())
        .map(<[u8]>::to_vec)
        .collect()
}

/// Stashes the changes of the tracked files of the checkout at `path`. Untracked files are not stashed: a
/// tree dirty only by them stashes nothing, and a later [`stash_pop`] takes whatever stash is on top.
pub fn stash_push(
    programs: &dyn RunPrograms,
    tracer: &dyn CommandTracer,
    repo: &str,
    path: &Path,
) -> Result<(), GitFailure> {
    let mut span = tracer.operation(STASH_PUSH_SPAN, &[(REPO_ATTRIBUTE, repo)]);
    succeeded(
        programs,
        repo,
        path,
        GitOperation::StashPush,
        &["stash", "push"],
        &mut *span,
    )
    .map(drop)
}

/// Restores the stash on top of the stack into the checkout at `path`, and drops it.
pub fn stash_pop(
    programs: &dyn RunPrograms,
    tracer: &dyn CommandTracer,
    repo: &str,
    path: &Path,
) -> Result<(), GitFailure> {
    let mut span = tracer.operation(STASH_POP_SPAN, &[(REPO_ATTRIBUTE, repo)]);
    succeeded(
        programs,
        repo,
        path,
        GitOperation::StashPop,
        &["stash", "pop"],
        &mut *span,
    )
    .map(drop)
}

/// One `git clean <mode>` in the checkout at `path`, the checkout of the repository `repo`, under the C locale:
/// the finished call, whatever its exit, and the repo error that carries it.
///
/// `core.quotePath` is on whatever the configuration says, so that git writes a name that is not ASCII quoted,
/// and two names never read as one.
///
/// Opens no span: the caller opens it, since what the call wrote can fail it too.
pub(crate) fn clean_call(
    programs: &dyn RunPrograms,
    repo: &str,
    path: &Path,
    mode: &str,
) -> Result<(Finished, Box<RepoError>), GitFailure> {
    let args = ["-c", "core.quotePath=true", "clean", mode];
    let env = ["LC_ALL", "LANGUAGE", "LC_MESSAGES"].map(|name| (OsStr::new(name), OsStr::new("C")));
    let finished = run_for(programs, path, &args, None, &env)?;
    let call = call_error(&finished, repo, path, GitOperation::Clean, &args);
    Ok((finished, call))
}

/// Clones `url` into `dest`, the checkout of the repository `repo`, running git in `root`: `git clone
/// [--branch <branch>] -- <url> <dest>`, with the whole history and no submodule recursion. Without a `branch`
/// the clone lands on the remote's default `HEAD`. It has no timeout and is not retried.
pub fn clone(
    programs: &dyn RunPrograms,
    tracer: &dyn CommandTracer,
    repo: &str,
    root: &Path,
    url: &str,
    dest: &Path,
    branch: Option<&str>,
) -> Result<(), GitFailure> {
    let mut span = tracer.operation(CLONE_SPAN, &[(REPO_ATTRIBUTE, repo)]);
    let mut args = vec![OsStr::new("clone")];
    if let Some(branch) = branch {
        args.extend([OsStr::new("--branch"), OsStr::new(branch)]);
    }
    args.extend([OsStr::new("--"), OsStr::new(url), dest.as_os_str()]);
    succeeded(programs, repo, root, GitOperation::Clone, &args, &mut *span).map(drop)
}

/// Whether the repository of the source checkout at `source` has the local branch `branch`.
///
/// Exit 1 is how git says it has none. Any other non-zero exit is an error.
pub fn branch_exists(
    programs: &dyn RunPrograms,
    tracer: &dyn CommandTracer,
    repo: &str,
    source: &Path,
    branch: &str,
) -> Result<bool, GitFailure> {
    let mut span = tracer.operation(SHOW_REF_SPAN, &[(REPO_ATTRIBUTE, repo)]);
    let reference = format!("refs/heads/{branch}");
    let args = ["show-ref", "--verify", "--quiet", &reference];
    let finished = run(programs, source, &args)?;
    if finished.exit == Exit::Code(1) {
        return Ok(false);
    }
    let operation = GitOperation::BranchExists;
    ended(finished, repo, source, operation, &args, &mut *span).map(|_| true)
}

/// Adds a worktree at `location` to the repository of the source checkout at `source`, on its existing local
/// branch `branch`.
pub fn worktree_add(
    programs: &dyn RunPrograms,
    tracer: &dyn CommandTracer,
    repo: &str,
    source: &Path,
    location: &Path,
    branch: &str,
) -> Result<(), GitFailure> {
    let args = [
        OsStr::new("worktree"),
        OsStr::new("add"),
        location.as_os_str(),
        OsStr::new(branch),
    ];
    add_worktree(programs, tracer, repo, source, &args)
}

/// Adds a worktree at `location` to the repository of the source checkout at `source`, on the new local branch
/// `branch` made from `base`, a name git resolves there. The branch is created with no upstream.
pub fn worktree_add_new(
    programs: &dyn RunPrograms,
    tracer: &dyn CommandTracer,
    repo: &str,
    source: &Path,
    location: &Path,
    branch: &str,
    base: &str,
) -> Result<(), GitFailure> {
    let args = [
        OsStr::new("worktree"),
        OsStr::new("add"),
        location.as_os_str(),
        OsStr::new("-b"),
        OsStr::new(branch),
        OsStr::new("--no-track"),
        OsStr::new(base),
    ];
    add_worktree(programs, tracer, repo, source, &args)
}

fn add_worktree(
    programs: &dyn RunPrograms,
    tracer: &dyn CommandTracer,
    repo: &str,
    source: &Path,
    args: &[&OsStr],
) -> Result<(), GitFailure> {
    let mut span = tracer.operation(WORKTREE_ADD_SPAN, &[(REPO_ATTRIBUTE, repo)]);
    let operation = GitOperation::WorktreeAdd;
    succeeded(programs, repo, source, operation, args, &mut *span).map(drop)
}

/// Removes the worktree at `location` from the repository of the source checkout at `source`, its directory
/// with it: `git worktree remove [--force] <location>`. The branch of the worktree stays.
///
/// Without `force`, git refuses a worktree it sees a change in, and a locked one it refuses either way.
pub fn worktree_remove(
    programs: &dyn RunPrograms,
    tracer: &dyn CommandTracer,
    repo: &str,
    source: &Path,
    location: &Path,
    force: bool,
) -> Result<(), GitFailure> {
    let mut span = tracer.operation(WORKTREE_REMOVE_SPAN, &[(REPO_ATTRIBUTE, repo)]);
    let mut args = vec![OsStr::new("worktree"), OsStr::new("remove")];
    if force {
        args.push(OsStr::new("--force"));
    }
    args.push(location.as_os_str());
    let operation = GitOperation::WorktreeRemove;
    succeeded(programs, repo, source, operation, &args, &mut *span).map(drop)
}

/// The paths of the worktrees registered in the repository of the source checkout at `source`, its own among
/// them, as git names them.
pub fn worktree_list(
    programs: &dyn RunPrograms,
    tracer: &dyn CommandTracer,
    repo: &str,
    source: &Path,
) -> Result<Vec<PathBuf>, GitFailure> {
    let mut span = tracer.operation(WORKTREE_LIST_SPAN, &[(REPO_ATTRIBUTE, repo)]);
    let args = ["worktree", "list", "--porcelain"];
    let operation = GitOperation::WorktreeList;
    let finished = succeeded(programs, repo, source, operation, &args, &mut *span)?;
    Ok(finished
        .stdout
        .split(|byte| *byte == b'\n')
        .filter_map(|line| line.strip_prefix(b"worktree "))
        .map(|path| PathBuf::from(OsString::from_vec(path.to_vec())))
        .collect())
}

/// The git directory the checkout at `path` shares with every other worktree of its repository: absolute, with
/// every symbolic link followed.
pub fn common_dir(
    files: &dyn ReadFiles,
    programs: &dyn RunPrograms,
    tracer: &dyn CommandTracer,
    repo: &str,
    path: &Path,
) -> Result<PathBuf, GitFailure> {
    let mut span = tracer.operation(REV_PARSE_SPAN, &[(REPO_ATTRIBUTE, repo)]);
    let args = ["rev-parse", "--path-format=absolute", "--git-common-dir"];
    let operation = GitOperation::CommonDir;
    let finished = succeeded(programs, repo, path, operation, &args, &mut *span)?;
    Ok(files.resolve(Path::new(&line(finished.stdout))))
}

/// Whether the repository of the source checkout at `source` is the one `common` names, the common directory
/// of a checkout that resolves to `resolved`, and registers a worktree there.
///
/// The source is asked first, whatever `common` is: `None`, a checkout with no answer of its own, is no
/// worktree of it, and a source that cannot be asked is still an error.
pub(crate) fn registers_worktree(
    files: &dyn ReadFiles,
    programs: &dyn RunPrograms,
    tracer: &dyn CommandTracer,
    repo: &str,
    source: &Path,
    common: Option<&Path>,
    resolved: &Path,
) -> Result<bool, GitFailure> {
    let shared = common_dir(files, programs, tracer, repo, source)?;
    if common != Some(shared.as_path()) {
        return Ok(false);
    }
    Ok(worktree_list(programs, tracer, repo, source)?
        .iter()
        .any(|path| files.resolve(path) == resolved))
}

/// Fast-forwards the branch checked out at `path`, of the repository `repo`, to `target`: `git merge
/// --ff-only`. A history that cannot be fast-forwarded is an error of `operation`.
pub(crate) fn fast_forward(
    programs: &dyn RunPrograms,
    tracer: &dyn CommandTracer,
    repo: &str,
    path: &Path,
    target: &str,
    operation: GitOperation,
) -> Result<(), GitFailure> {
    let mut span = tracer.operation(MERGE_SPAN, &[(REPO_ATTRIBUTE, repo)]);
    let args = ["merge", "--ff-only", target];
    succeeded(programs, repo, path, operation, &args, &mut *span).map(drop)
}

/// How many commits `HEAD` of the source checkout at `path`, of the repository `repo`, holds that `before` does
/// not.
pub(crate) fn source_commits_since(
    programs: &dyn RunPrograms,
    tracer: &dyn CommandTracer,
    repo: &str,
    path: &Path,
    before: &str,
) -> Result<u64, GitFailure> {
    let operation = GitOperation::SourceSync;
    count_beyond(programs, tracer, repo, path, operation, "HEAD", before)
}

/// The work of a checkout that no remote holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LocalWork {
    /// The commits of the local branches that no remote-tracking branch holds.
    pub commits: u64,
    pub stashes: u64,
}

/// The local work of the checkout at `path`, of the repository `repo`. There is no stash unless `refs/stash`
/// resolves. A count or a list git refuses is an error.
pub(crate) fn local_work(
    programs: &dyn RunPrograms,
    tracer: &dyn CommandTracer,
    repo: &str,
    path: &Path,
) -> Result<LocalWork, GitFailure> {
    let mut span = tracer.operation(REV_LIST_SPAN, &[(REPO_ATTRIBUTE, repo)]);
    let operation = GitOperation::LocalWorkProbe;
    let args = ["rev-list", "--count", "--branches", "--not", "--remotes"];
    let finished = succeeded(programs, repo, path, operation, &args, &mut *span)?;
    let commits = parsed_count(&finished.stdout)?;

    let resolve = ["rev-parse", "--verify", "--quiet", "refs/stash"];
    let stashes = if run(programs, path, &resolve)?.exit == Exit::Code(0) {
        // A configuration that has git show signatures would add lines to the list.
        let list = ["stash", "list", "--no-show-signature"];
        let finished = succeeded(programs, repo, path, operation, &list, &mut *span)?;
        let lines = finished
            .stdout
            .iter()
            .filter(|&&byte| byte == b'\n')
            .count();
        u64::try_from(lines)
            .map_err(|error| GitFailure::Internal(Box::new(InternalError::unexpected(error))))?
    } else {
        0
    };
    Ok(LocalWork { commits, stashes })
}

/// The commits `HEAD` of the checkout at `path`, of the repository `repo`, is ahead of and behind `operand`,
/// in that order. An operand that does not resolve is an error.
pub(crate) fn ahead_and_behind(
    programs: &dyn RunPrograms,
    tracer: &dyn CommandTracer,
    repo: &str,
    path: &Path,
    operand: &str,
) -> Result<(u64, u64), GitFailure> {
    let operation = GitOperation::TrackingAheadBehindProbe;
    let count =
        |from, excluded| count_beyond(programs, tracer, repo, path, operation, from, excluded);
    Ok((count("HEAD", operand)?, count(operand, "HEAD")?))
}

/// What the branch of the checkout at `path` tracks, as `<remote>/<branch>`; `None` when `HEAD` is detached,
/// or the branch lacks its remote or its merge ref. Whether the answer names a commit is not asked.
pub(crate) fn tracking(
    programs: &dyn RunPrograms,
    tracer: &dyn CommandTracer,
    repo: &str,
    path: &Path,
) -> Result<Option<String>, GitFailure> {
    let operation = GitOperation::Tracking;
    let Some(head) = symbolic_head(programs, tracer, repo, path, operation)? else {
        return Ok(None);
    };
    let upstream = configured_upstream(programs, tracer, repo, path, operation, &head)?;
    Ok(upstream.map(|upstream| upstream.to_string_lossy().into_owned()))
}

/// What the configuration has the branch `head` of the checkout at `path` track, as `<remote>/<branch>`, with
/// every byte kept; `None` when the branch lacks its remote or its merge ref. A failed read is an error of
/// `operation`.
pub(crate) fn configured_upstream(
    programs: &dyn RunPrograms,
    tracer: &dyn CommandTracer,
    repo: &str,
    path: &Path,
    operation: GitOperation,
    head: &OsStr,
) -> Result<Option<OsString>, GitFailure> {
    let Some((remote, merge)) = branch_upstream(programs, tracer, repo, path, operation, head)?
    else {
        return Ok(None);
    };
    let merge = merge.as_encoded_bytes();
    let branch = merge.strip_prefix(b"refs/heads/").unwrap_or(merge);
    let upstream = [remote.as_encoded_bytes(), b"/", branch].concat();
    Ok(Some(OsString::from_vec(upstream)))
}

/// The `remote` and the `merge` the configuration gives the branch `head` of the checkout at `path`; `None`
/// when it lacks either. A failed read is an error of `operation`.
fn branch_upstream(
    programs: &dyn RunPrograms,
    tracer: &dyn CommandTracer,
    repo: &str,
    path: &Path,
    operation: GitOperation,
    head: &OsStr,
) -> Result<Option<(OsString, OsString)>, GitFailure> {
    let read = |name| {
        let key = branch_key(head, name);
        let args = [OsStr::new("--get"), key.as_os_str()];
        config_get(programs, tracer, repo, path, operation, &args)
    };
    let (remote, merge) = (read("remote")?, read("merge")?);
    Ok(remote.zip(merge))
}

/// The name, below `refs/heads/`, of the branch the `HEAD` of the checkout at `path` is on, with every byte
/// kept; `None` when `HEAD` is detached.
///
/// The full ref is read: git's short form of it is `heads/<branch>` where a tag has the name of the branch.
/// Exit 1 is how git says `HEAD` is detached. Any other non-zero exit is an error of `operation`.
pub(crate) fn symbolic_head(
    programs: &dyn RunPrograms,
    tracer: &dyn CommandTracer,
    repo: &str,
    path: &Path,
    operation: GitOperation,
) -> Result<Option<OsString>, GitFailure> {
    let mut span = tracer.operation(SYMBOLIC_REF_SPAN, &[(REPO_ATTRIBUTE, repo)]);
    let args = ["symbolic-ref", "--quiet", "HEAD"];
    let finished = run(programs, path, &args)?;
    if finished.exit == Exit::Code(1) {
        return Ok(None);
    }
    let finished = ended(finished, repo, path, operation, &args, &mut *span)?;
    let reference = line(finished.stdout).into_vec();
    let name = reference.strip_prefix(b"refs/heads/").unwrap_or(&reference);
    Ok(Some(OsString::from_vec(name.to_vec())))
}

/// What a git read answered, `None` when git had no answer, and the call that asked, for an error that rests
/// on it. The message of `call` is that of a failure of the operation; a caller states its own.
pub(crate) struct Probe<T> {
    pub(crate) answer: Option<T>,
    pub(crate) call: Box<RepoError>,
}

/// The top directory of the work tree that holds `path`, as git names it; `None` when git answers none, a
/// non-zero exit.
pub fn toplevel(
    programs: &dyn RunPrograms,
    tracer: &dyn CommandTracer,
    repo: &str,
    path: &Path,
) -> Result<Option<PathBuf>, GitFailure> {
    probe_toplevel(programs, tracer, repo, path).map(|probe| probe.answer)
}

/// [`toplevel`], with the call.
pub(crate) fn probe_toplevel(
    programs: &dyn RunPrograms,
    tracer: &dyn CommandTracer,
    repo: &str,
    path: &Path,
) -> Result<Probe<PathBuf>, GitFailure> {
    let _span = tracer.operation(REV_PARSE_SPAN, &[(REPO_ATTRIBUTE, repo)]);
    let args = ["rev-parse", "--show-toplevel"];
    let finished = run(programs, path, &args)?;
    let call = call_error(&finished, repo, path, GitOperation::Toplevel, &args);
    let answer = (finished.exit == Exit::Code(0)).then(|| line(finished.stdout).into());
    Ok(Probe { answer, call })
}

/// The `remote.origin.url` of the checkout at `path`, as its configuration holds it; `None` when it is unset.
pub fn origin_url(
    programs: &dyn RunPrograms,
    tracer: &dyn CommandTracer,
    repo: &str,
    path: &Path,
) -> Result<Option<OsString>, GitFailure> {
    probe_origin_url(programs, tracer, repo, path).map(|probe| probe.answer)
}

/// [`origin_url`], with the call.
pub(crate) fn probe_origin_url(
    programs: &dyn RunPrograms,
    tracer: &dyn CommandTracer,
    repo: &str,
    path: &Path,
) -> Result<Probe<OsString>, GitFailure> {
    let mut span = tracer.operation(CONFIG_SPAN, &[(REPO_ATTRIBUTE, repo)]);
    let args = ["config", "--get", "remote.origin.url"];
    let operation = GitOperation::OriginUrl;
    let finished = run(programs, path, &args)?;
    let call = call_error(&finished, repo, path, operation, &args);
    // Exit 1 is how git says the key is unset.
    if finished.exit == Exit::Code(1) {
        return Ok(Probe { answer: None, call });
    }
    let finished = ended(finished, repo, path, operation, &args, &mut *span)?;
    let answer = Some(line(finished.stdout));
    Ok(Probe { answer, call })
}

/// Sets `key` to `value` in the configuration of the repository of the checkout at `path`.
pub fn set_config(
    programs: &dyn RunPrograms,
    tracer: &dyn CommandTracer,
    repo: &str,
    path: &Path,
    key: &str,
    value: &str,
) -> Result<(), GitFailure> {
    let args = [key, value].map(OsStr::new);
    config_write(programs, tracer, repo, path, GitOperation::Config, &args)
}

const PUSH_DEFAULT: &str = "push.default";

/// The effective `push.default` the checkout at `path` reads, every scope merged; `None` when unset.
pub fn push_default(
    programs: &dyn RunPrograms,
    tracer: &dyn CommandTracer,
    repo: &str,
    path: &Path,
) -> Result<Option<String>, GitFailure> {
    let args = ["--get", PUSH_DEFAULT].map(OsStr::new);
    let value = config_get(programs, tracer, repo, path, GitOperation::Config, &args)?;
    Ok(value.map(|value| value.to_string_lossy().into_owned()))
}

/// Sets `push.default` to `upstream` in the configuration of the repository of the checkout at `path`, the file
/// its source checkout and every worktree share, also with `extensions.worktreeConfig` on.
pub fn set_push_default_upstream(
    programs: &dyn RunPrograms,
    tracer: &dyn CommandTracer,
    repo: &str,
    path: &Path,
) -> Result<(), GitFailure> {
    let args = ["--local", PUSH_DEFAULT, "upstream"].map(OsStr::new);
    config_write(programs, tracer, repo, path, GitOperation::Config, &args)
}

/// `branch.<head>.<name>`, with every byte of `head` kept.
pub(crate) fn branch_key(head: &OsStr, name: &str) -> OsString {
    let mut key = OsString::from("branch.");
    key.push(head);
    key.push(".");
    key.push(name);
    key
}

/// Writes `branch.<head>.remote` and then `branch.<head>.merge` for `upstream`, a remote and a branch of it,
/// directly, so that a branch the remote does not have can be the upstream. A failed write is an error of
/// `operation`.
pub(crate) fn write_upstream(
    programs: &dyn RunPrograms,
    tracer: &dyn CommandTracer,
    repo: &str,
    path: &Path,
    operation: GitOperation,
    head: &OsStr,
    upstream: (&str, &str),
) -> Result<(), GitFailure> {
    let (remote, branch) = upstream;
    let merge = format!("refs/heads/{branch}");
    for (name, value) in [("remote", remote), ("merge", merge.as_str())] {
        let key = branch_key(head, name);
        let args = [key.as_os_str(), OsStr::new(value)];
        config_write(programs, tracer, repo, path, operation, &args)?;
    }
    Ok(())
}

/// The remote the branch `head` of the checkout at `path` has configured; `None` when it has none.
pub(crate) fn upstream_remote(
    programs: &dyn RunPrograms,
    tracer: &dyn CommandTracer,
    repo: &str,
    path: &Path,
    head: &OsStr,
) -> Result<Option<OsString>, GitFailure> {
    let key = branch_key(head, "remote");
    let args = [OsStr::new("--get"), key.as_os_str()];
    config_get(
        programs,
        tracer,
        repo,
        path,
        GitOperation::UpstreamProbe,
        &args,
    )
}

/// Removes the upstream of the branch `head` of the checkout at `path`. Git refuses a branch that has none.
pub(crate) fn unset_upstream(
    programs: &dyn RunPrograms,
    tracer: &dyn CommandTracer,
    repo: &str,
    path: &Path,
    head: &OsStr,
) -> Result<(), GitFailure> {
    let mut span = tracer.operation(BRANCH_SPAN, &[(REPO_ATTRIBUTE, repo)]);
    let args = [OsStr::new("branch"), OsStr::new("--unset-upstream"), head];
    let operation = GitOperation::UnsetUpstream;
    succeeded(programs, repo, path, operation, &args, &mut *span).map(drop)
}

/// The git directory whose `info/exclude` the checkout at `path` reads, absolute, as git names it.
pub(crate) fn exclude_git_directory(
    programs: &dyn RunPrograms,
    tracer: &dyn CommandTracer,
    repo: &str,
    path: &Path,
) -> Result<PathBuf, GitFailure> {
    exclude_lookup(programs, tracer, repo, path, "--absolute-git-dir")
}

/// The common directory behind the exclude file of the checkout at `path`, as git names it: absolute, or
/// relative to `path`.
pub(crate) fn exclude_common_directory(
    programs: &dyn RunPrograms,
    tracer: &dyn CommandTracer,
    repo: &str,
    path: &Path,
) -> Result<PathBuf, GitFailure> {
    exclude_lookup(programs, tracer, repo, path, "--git-common-dir")
}

/// One `git rev-parse <flag>` of the lookup of an exclude file, which is the operation a failure names.
fn exclude_lookup(
    programs: &dyn RunPrograms,
    tracer: &dyn CommandTracer,
    repo: &str,
    path: &Path,
    flag: &str,
) -> Result<PathBuf, GitFailure> {
    let mut span = tracer.operation(REV_PARSE_SPAN, &[(REPO_ATTRIBUTE, repo)]);
    let args = ["rev-parse", flag];
    let finished = succeeded(
        programs,
        repo,
        path,
        GitOperation::ExcludeLocate,
        &args,
        &mut *span,
    )?;
    Ok(line(finished.stdout).into())
}

const WORKTREE_CONFIG: &str = "extensions.worktreeConfig";
const EXCLUDES_FILE: &str = "core.excludesFile";

/// Whether the repository of the checkout at `path` has `extensions.worktreeConfig` on in its own
/// configuration.
pub(crate) fn worktree_config_enabled(
    programs: &dyn RunPrograms,
    tracer: &dyn CommandTracer,
    repo: &str,
    path: &Path,
) -> Result<bool, GitFailure> {
    let args = ["--local", "--type=bool", "--get", WORKTREE_CONFIG].map(OsStr::new);
    let value = config_get(programs, tracer, repo, path, GitOperation::Config, &args)?;
    Ok(value.is_some_and(|value| value == "true"))
}

/// Turns `extensions.worktreeConfig` on for the repository of the checkout at `path`.
pub(crate) fn enable_worktree_config(
    programs: &dyn RunPrograms,
    tracer: &dyn CommandTracer,
    repo: &str,
    path: &Path,
) -> Result<(), GitFailure> {
    let args = [WORKTREE_CONFIG, "true"].map(OsStr::new);
    config_write(programs, tracer, repo, path, GitOperation::Config, &args)
}

/// The value of `key` in the configuration file `file`, `None` when it is unset there.
pub(crate) fn file_setting(
    programs: &dyn RunPrograms,
    tracer: &dyn CommandTracer,
    repo: &str,
    path: &Path,
    file: &Path,
    key: &str,
) -> Result<Option<OsString>, GitFailure> {
    let args = [
        OsStr::new("--file"),
        file.as_os_str(),
        OsStr::new("--get"),
        OsStr::new(key),
    ];
    config_get(programs, tracer, repo, path, GitOperation::Config, &args)
}

/// Sets `key` to `value` in the configuration file `file`.
pub(crate) fn set_file_setting(
    programs: &dyn RunPrograms,
    tracer: &dyn CommandTracer,
    repo: &str,
    path: &Path,
    file: &Path,
    key: &str,
    value: &OsStr,
) -> Result<(), GitFailure> {
    let args = [
        OsStr::new("--file"),
        file.as_os_str(),
        OsStr::new(key),
        value,
    ];
    config_write(programs, tracer, repo, path, GitOperation::Config, &args)
}

/// Removes `key` from the configuration file `file`, which must hold it once.
pub(crate) fn unset_file_setting(
    programs: &dyn RunPrograms,
    tracer: &dyn CommandTracer,
    repo: &str,
    path: &Path,
    file: &Path,
    key: &str,
) -> Result<(), GitFailure> {
    let args = [
        OsStr::new("--file"),
        file.as_os_str(),
        OsStr::new("--unset"),
        OsStr::new(key),
    ];
    config_write(programs, tracer, repo, path, GitOperation::Config, &args)
}

/// The `core.excludesFile` the worktree at `path` has of its own, `None` when it has none. It is the text as
/// git holds it: git reads a trailing `/` as part of the name, which a comparison of paths would not.
pub(crate) fn worktree_excludes_file(
    programs: &dyn RunPrograms,
    tracer: &dyn CommandTracer,
    repo: &str,
    path: &Path,
) -> Result<Option<OsString>, GitFailure> {
    let args = ["--worktree", "--get", EXCLUDES_FILE].map(OsStr::new);
    config_get(programs, tracer, repo, path, GitOperation::Config, &args)
}

/// Sets the `core.excludesFile` of the worktree at `path` alone to `file`.
pub(crate) fn set_worktree_excludes_file(
    programs: &dyn RunPrograms,
    tracer: &dyn CommandTracer,
    repo: &str,
    path: &Path,
    file: &Path,
) -> Result<(), GitFailure> {
    let args = [
        OsStr::new("--worktree"),
        OsStr::new(EXCLUDES_FILE),
        file.as_os_str(),
    ];
    config_write(programs, tracer, repo, path, GitOperation::Config, &args)
}

/// What `git config <args>`, a `--get`, reads in `path`: `None` on exit 1, which is how git says the key is
/// unset. Any other non-zero exit is an error of `operation`.
pub(crate) fn config_get(
    programs: &dyn RunPrograms,
    tracer: &dyn CommandTracer,
    repo: &str,
    path: &Path,
    operation: GitOperation,
    args: &[&OsStr],
) -> Result<Option<OsString>, GitFailure> {
    let mut span = tracer.operation(CONFIG_SPAN, &[(REPO_ATTRIBUTE, repo)]);
    let args = config_arguments(args);
    let finished = run(programs, path, &args)?;
    if finished.exit == Exit::Code(1) {
        return Ok(None);
    }
    let finished = ended(finished, repo, path, operation, &args, &mut *span)?;
    Ok(Some(line(finished.stdout)))
}

/// Runs `git config <args>`, a write of git configuration, in `path`; a non-zero exit is an error of
/// `operation`.
pub(crate) fn config_write(
    programs: &dyn RunPrograms,
    tracer: &dyn CommandTracer,
    repo: &str,
    path: &Path,
    operation: GitOperation,
    args: &[&OsStr],
) -> Result<(), GitFailure> {
    let mut span = tracer.operation(CONFIG_SPAN, &[(REPO_ATTRIBUTE, repo)]);
    let args = config_arguments(args);
    succeeded(programs, repo, path, operation, &args, &mut *span).map(drop)
}

fn config_arguments<'a>(args: &[&'a OsStr]) -> Vec<&'a OsStr> {
    iter::once(OsStr::new("config"))
        .chain(args.iter().copied())
        .collect()
}

/// The one line git wrote, without its line end, with every other byte kept.
pub(crate) fn line(mut stdout: Vec<u8>) -> OsString {
    if stdout.last() == Some(&b'\n') {
        stdout.pop();
    }
    OsString::from_vec(stdout)
}

/// Runs git with `args` in `cwd`. A git that cannot be started is an internal failure.
pub(crate) fn run<A: AsRef<OsStr>>(
    programs: &dyn RunPrograms,
    cwd: &Path,
    args: &[A],
) -> Result<Finished, GitFailure> {
    run_for(programs, cwd, args, None, &[])
}

/// [`run`], killed when it outlives `timeout`.
fn run_for<A: AsRef<OsStr>>(
    programs: &dyn RunPrograms,
    cwd: &Path,
    args: &[A],
    timeout: Option<Duration>,
    env: &[(&OsStr, &OsStr)],
) -> Result<Finished, GitFailure> {
    let args: Vec<&OsStr> = args.iter().map(AsRef::as_ref).collect();
    programs
        .run(&Call {
            program: Program::Git,
            stdin: crate::programs::Stdin::Null,
            remove: &[],
            args: &args,
            cwd,
            timeout,
            env,
            group: Group::Inherit,
            interrupts: None,
        })
        .map_err(|error| GitFailure::Internal(Box::new(InternalError::unexpected(error))))
}

/// Runs git with `args` in `cwd` for `operation` on the repository `repo`; a non-zero exit is the repo error
/// of the call, which marks `span` failed.
pub(crate) fn succeeded<A: AsRef<OsStr>>(
    programs: &dyn RunPrograms,
    repo: &str,
    cwd: &Path,
    operation: GitOperation,
    args: &[A],
    span: &mut dyn OperationSpan,
) -> Result<Finished, GitFailure> {
    let finished = run(programs, cwd, args)?;
    ended(finished, repo, cwd, operation, args, span)
}

/// What a finished call answers for `operation`: itself on a zero exit, else the repo error of the call, which
/// marks `span` failed.
fn ended<A: AsRef<OsStr>>(
    finished: Finished,
    repo: &str,
    cwd: &Path,
    operation: GitOperation,
    args: &[A],
    span: &mut dyn OperationSpan,
) -> Result<Finished, GitFailure> {
    if finished.exit == Exit::Code(0) {
        return Ok(finished);
    }
    span.failed(REPO_ERROR_TYPE);
    Err(GitFailure::Repo(call_error(
        &finished, repo, cwd, operation, args,
    )))
}

/// The repo error that carries the finished call of git made for `operation`.
pub(crate) fn call_error<A: AsRef<OsStr>>(
    finished: &Finished,
    repo: &str,
    cwd: &Path,
    operation: GitOperation,
    args: &[A],
) -> Box<RepoError> {
    let stderr = String::from_utf8_lossy(&finished.stderr);
    let stderr = stderr.trim();
    let mut args = args
        .iter()
        .map(|arg| arg.as_ref().to_string_lossy().into_owned());
    Box::new(RepoError {
        message: RepoMessage::GitFailure {
            operation,
            repo: repo.to_owned(),
        },
        program: Some(Program::Git.name().to_owned()),
        subcommand: args.next(),
        args: args.collect(),
        cwd: Some(cwd.to_path_buf()),
        exit: Some(finished.exit.number()),
        stderr: (!stderr.is_empty()).then(|| stderr.to_owned()),
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_listing_written_with_nul_ends_is_its_entries_with_every_byte_kept() {
        assert_eq!(
            super::nul_separated(b"a b.txt\0dir/\0n\xff\n.rs\0"),
            [&b"a b.txt"[..], b"dir/", b"n\xff\n.rs"]
        );
        assert!(super::nul_separated(b"").is_empty());
    }

    #[test]
    fn a_numstat_counts_each_path_once_and_a_binary_file_adds_no_line_count() {
        let written =
            b"3\t1\tsrc/a b.rs\n\n-\t-\tlogo.png\n2\t0\told => new\n0\t0\tboth\n4\t0\tboth\n";

        assert_eq!(
            super::count(written),
            super::Numstat {
                files_changed: 4,
                insertions: 9,
                deletions: 1,
            }
        );
        assert_eq!(super::count(b""), super::Numstat::default());
    }

    /// What a call was given to remove, by each way of starting a program.
    #[derive(Default)]
    struct Removed(std::sync::Mutex<Vec<Vec<String>>>);

    impl Removed {
        fn note(&self, call: &Call<'_>) {
            let names = call.remove.iter().map(|name| name.to_string_lossy());
            let names = names.map(|name| name.into_owned()).collect();
            self.0.lock().expect("the record").push(names);
        }
    }

    impl RunPrograms for Removed {
        fn pacing(&self) -> Pacing {
            Pacing {
                draw: || 0.25,
                ..Pacing::real()
            }
        }

        fn has_controlling_terminal(&self) -> bool {
            true
        }

        fn run(&self, call: &Call<'_>) -> io::Result<Finished> {
            self.note(call);
            Ok(Finished {
                exit: Exit::Code(0),
                stdout: Vec::new(),
                stderr: Vec::new(),
            })
        }

        fn stream(&self, call: &Call<'_>, _: &mut dyn FnMut(&[u8])) -> Result<Exit, StreamError> {
            self.note(call);
            Ok(Exit::Code(7))
        }
    }

    #[test]
    fn a_program_of_its_own_repository_is_given_none_of_the_variables_that_locate_one() {
        let inner = Removed::default();
        let own = OwnRepository(&inner);
        let call = Call {
            program: Program::Git,
            args: &[],
            cwd: std::path::Path::new("/ws"),
            timeout: None,
            env: &[],
            remove: &[OsStr::new("KEPT")],
            stdin: crate::programs::Stdin::Null,
            group: Group::Inherit,
            interrupts: None,
        };

        own.run(&call).expect("a run");
        let streamed = own.stream(&call, &mut |_| {}).expect("a stream");
        let drawn = (own.pacing().draw)();
        assert!(own.has_controlling_terminal());

        let expected = [
            "KEPT",
            "GIT_DIR",
            "GIT_WORK_TREE",
            "GIT_IMPLICIT_WORK_TREE",
            "GIT_COMMON_DIR",
            "GIT_INDEX_FILE",
            "GIT_OBJECT_DIRECTORY",
            "GIT_ALTERNATE_OBJECT_DIRECTORIES",
            "GIT_NAMESPACE",
            "GIT_GRAFT_FILE",
            "GIT_SHALLOW_FILE",
            "GIT_REPLACE_REF_BASE",
            "GIT_PREFIX",
        ];
        assert_eq!((streamed, drawn), (Exit::Code(7), 0.25));
        assert_eq!(*inner.0.lock().expect("the record"), [expected, expected]);
    }

    use std::io;

    use super::*;
    use crate::files::MemoryFiles;
    use crate::trace::NoTrace;

    struct CannotStart;

    impl RunPrograms for CannotStart {
        fn run(&self, _: &Call<'_>) -> io::Result<Finished> {
            Err(io::Error::other("no git"))
        }
    }

    /// A git that writes `stdout` and succeeds.
    struct Writes(&'static str);

    impl RunPrograms for Writes {
        fn run(&self, _: &Call<'_>) -> io::Result<Finished> {
            Ok(Finished {
                exit: Exit::Code(0),
                stdout: self.0.as_bytes().to_vec(),
                stderr: Vec::new(),
            })
        }
    }

    /// A git that records the arguments it was given and answers `exit` with `stdout` and `stderr`.
    struct Answers {
        seen: std::sync::Mutex<Vec<Vec<String>>>,
        exit: i32,
        stdout: &'static str,
        stderr: &'static str,
    }

    impl RunPrograms for Answers {
        fn run(&self, call: &Call<'_>) -> io::Result<Finished> {
            let args = call
                .args
                .iter()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect();
            self.seen.lock().expect("seen").push(args);
            Ok(Finished {
                exit: Exit::Code(self.exit),
                stdout: self.stdout.as_bytes().to_vec(),
                stderr: self.stderr.as_bytes().to_vec(),
            })
        }
    }

    fn answers(exit: i32, stdout: &'static str, stderr: &'static str) -> Answers {
        Answers {
            seen: std::sync::Mutex::default(),
            exit,
            stdout,
            stderr,
        }
    }

    #[test]
    fn a_graph_is_the_lines_of_its_log_with_the_boundary_and_count_only_when_asked() {
        let git = answers(
            0,
            "* abc1234 (HEAD) one\n* def5678 two\no 1111111 base\n",
            "",
        );
        let path = Path::new("/ws/api");

        let beyond = graph(&git, path, "api", "origin/main..HEAD", true, None)
            .expect("a run")
            .expect("a log");
        let head = graph(&git, path, "api", "HEAD", false, Some(30))
            .expect("a run")
            .expect("a log");

        assert_eq!(
            beyond,
            ["* abc1234 (HEAD) one", "* def5678 two", "o 1111111 base"]
        );
        assert_eq!(head, beyond);
        let seen = git.seen.lock().expect("seen").clone();
        let words = |text: &str| text.split(' ').map(str::to_owned).collect::<Vec<_>>();
        assert_eq!(
            seen[0],
            [
                words("log --graph --decorate --boundary --no-color --no-show-signature"),
                vec!["--format=%h%d %s".to_owned()],
                words("origin/main..HEAD --")
            ]
            .concat()
        );
        assert_eq!(
            seen[1],
            [
                words("log --graph --decorate --max-count=30 --no-color --no-show-signature"),
                vec!["--format=%h%d %s".to_owned()],
                words("HEAD --")
            ]
            .concat()
        );
    }

    #[test]
    fn a_graph_of_no_output_is_no_lines() {
        let git = answers(0, "", "");

        let lines = graph(&git, Path::new("/ws/api"), "api", "HEAD", false, None)
            .expect("a run")
            .expect("a log");

        assert!(lines.is_empty());
    }

    #[test]
    fn a_failed_graph_is_the_call_as_a_commit_history_error() {
        let git = answers(128, "", "fatal: bad revision\n");

        let error = graph(&git, Path::new("/ws/api"), "api", "x..HEAD", true, None)
            .expect("a run")
            .expect_err("a failed log");

        assert_eq!(error.to_string(), "commit-history probe failed for api");
        assert_eq!(error.program.as_deref(), Some("git"));
        assert_eq!(error.subcommand.as_deref(), Some("log"));
        assert_eq!(error.args.last().map(String::as_str), Some("--"));
        assert_eq!(error.cwd.as_deref(), Some(Path::new("/ws/api")));
        assert_eq!(error.exit, Some(128));
        assert_eq!(error.stderr.as_deref(), Some("fatal: bad revision"));
    }

    #[test]
    fn a_graph_answers_internal_when_the_port_cannot_start_git() {
        let failure = graph(
            &CannotStart,
            Path::new("/ws/api"),
            "api",
            "HEAD",
            false,
            None,
        )
        .expect_err("a git that cannot start");

        assert!(matches!(failure, GitFailure::Internal(_)));
    }

    #[test]
    fn the_holder_of_a_branch_is_the_worktree_whose_record_names_it() {
        let listing = "worktree /ws/projects/api\nHEAD 1\nbranch refs/heads/main\n\n\
                       worktree /ws/side\nHEAD 2\ndetached\n\n\
                       worktree /ws/alpha/api\nHEAD 3\nbranch refs/heads/feat/x\n\n";
        let holder = |branch| {
            worktree_holding(
                &Writes(listing),
                &NoTrace,
                "api",
                Path::new("/ws/projects/api"),
                branch,
            )
            .expect("a listing")
        };

        assert_eq!(holder("main"), Some(PathBuf::from("/ws/projects/api")));
        assert_eq!(holder("feat/x"), Some(PathBuf::from("/ws/alpha/api")));
        assert_eq!(holder("feat"), None);
    }

    #[test]
    fn each_state_of_a_rebase_or_bisect_holds_its_branch_in_any_worktree() {
        let common = Path::new("/ws/projects/api/.git");
        for (state, content) in [
            ("rebase-merge/head-name", "refs/heads/feat/x\n"),
            (
                "worktrees/side/rebase-merge/update-refs",
                "refs/heads/feat/x\n1\n2\n",
            ),
            (
                "worktrees/side/rebase-apply/head-name",
                "refs/heads/feat/x\n",
            ),
            ("worktrees/side/BISECT_START", "feat/x\n"),
        ] {
            let files = MemoryFiles::default().with(
                &format!("/ws/projects/api/.git/{state}"),
                content.as_bytes(),
            );

            assert!(branch_in_operation(&files, common, "feat/x"), "{state}");
            assert!(!branch_in_operation(&files, common, "feat"), "{state}");
        }
        assert!(!branch_in_operation(
            &MemoryFiles::default(),
            common,
            "feat/x"
        ));
    }

    #[test]
    fn head_answers_internal_when_the_port_cannot_start_git() {
        let answer = head(&CannotStart, &NoTrace, "api", Path::new("/nowhere"));

        assert!(matches!(answer, Err(GitFailure::Internal(_))), "{answer:?}");
    }
}
