//! The tracking of one worktree of an environment: the branch it is on, what that branch tracks, and the write of
//! it.

use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::Path;

use crate::git::{self, CONFIG_SPAN, GitFailure, REPO_ATTRIBUTE};
use crate::programs::{Exit, RunPrograms};
use crate::termination::{GitOperation, RepoError, RepoMessage};
use crate::trace::CommandTracer;

const SYMBOLIC_REF_SPAN: &str = "git symbolic-ref";

/// The branch the `HEAD` of the checkout at `path`, a checkout of the repository `repo`, is on; `None` when
/// `HEAD` is detached.
pub fn head_branch(
    programs: &dyn RunPrograms,
    tracer: &dyn CommandTracer,
    repo: &str,
    path: &Path,
) -> Result<Option<String>, GitFailure> {
    Ok(head_name(programs, tracer, repo, path)?.map(text))
}

/// The value of `key` in the git configuration the checkout at `path` reads, every scope merged; `None` when it
/// is unset.
pub fn setting(
    programs: &dyn RunPrograms,
    tracer: &dyn CommandTracer,
    repo: &str,
    path: &Path,
    key: &str,
) -> Result<Option<String>, GitFailure> {
    Ok(value(programs, tracer, repo, path, OsStr::new(key))?.map(text))
}

/// What the branch of the checkout at `path` tracks, as `<remote>/<branch>`; `None` when `HEAD` is detached,
/// or the branch lacks its remote or its merge ref.
pub fn tracking(
    programs: &dyn RunPrograms,
    tracer: &dyn CommandTracer,
    repo: &str,
    path: &Path,
) -> Result<Option<String>, GitFailure> {
    let Some(head) = head_name(programs, tracer, repo, path)? else {
        return Ok(None);
    };
    let read = |name| value(programs, tracer, repo, path, &branch_key(&head, name));
    let (remote, merge) = (read("remote")?, read("merge")?);
    let (Some(remote), Some(merge)) = (remote, merge) else {
        return Ok(None);
    };
    let merge = merge.as_bytes();
    let branch = merge.strip_prefix(b"refs/heads/").unwrap_or(merge);
    let upstream = [remote.as_bytes(), b"/", branch].concat();
    Ok(Some(text(OsString::from_vec(upstream))))
}

/// Makes the branch of the checkout at `path` track `upstream`, `<remote>/<branch>` split at its first `/`.
///
/// The configuration is written directly, so a branch the remote does not have can be the upstream. An upstream
/// with no branch is refused before git is started, and a detached `HEAD` before anything is written.
pub fn set_upstream(
    programs: &dyn RunPrograms,
    tracer: &dyn CommandTracer,
    repo: &str,
    path: &Path,
    upstream: &str,
) -> Result<(), GitFailure> {
    let (remote, branch) = match upstream.split_once('/') {
        Some((remote, branch)) if !branch.is_empty() => (remote, branch),
        _ => {
            let message = RepoMessage::BadUpstream {
                name: repo.to_owned(),
                upstream: upstream.to_owned(),
            };
            return Err(refusal(message, path));
        }
    };
    let Some(head) = head_name(programs, tracer, repo, path)? else {
        let message = RepoMessage::HeadDetached {
            name: repo.to_owned(),
            path: path.to_path_buf(),
            upstream: upstream.to_owned(),
        };
        return Err(refusal(message, path));
    };
    let merge = format!("refs/heads/{branch}");
    for (name, value) in [("remote", remote), ("merge", merge.as_str())] {
        let mut span = tracer.operation(CONFIG_SPAN, &[(REPO_ATTRIBUTE, repo)]);
        let key = branch_key(&head, name);
        let args = [OsStr::new("config"), &key, OsStr::new(value)];
        let finished = git::run(programs, path, &args)?;
        let operation = GitOperation::SetUpstream;
        git::ended(finished, repo, path, operation, &args, &mut *span)?;
    }
    Ok(())
}

/// [`head_branch`], with every byte of the name kept, as a configuration key of the branch needs it.
fn head_name(
    programs: &dyn RunPrograms,
    tracer: &dyn CommandTracer,
    repo: &str,
    path: &Path,
) -> Result<Option<OsString>, GitFailure> {
    let args = ["symbolic-ref", "--quiet", "--short", "HEAD"].map(OsStr::new);
    read(programs, tracer, repo, path, SYMBOLIC_REF_SPAN, &args)
}

/// [`setting`], with every byte of the key and of the value kept.
fn value(
    programs: &dyn RunPrograms,
    tracer: &dyn CommandTracer,
    repo: &str,
    path: &Path,
    key: &OsStr,
) -> Result<Option<OsString>, GitFailure> {
    let args = [OsStr::new("config"), OsStr::new("--get"), key];
    read(programs, tracer, repo, path, CONFIG_SPAN, &args)
}

/// The line a read of the tracking answers; `None` on exit 1, which is how git says there is none. Any other
/// non-zero exit is an error.
fn read(
    programs: &dyn RunPrograms,
    tracer: &dyn CommandTracer,
    repo: &str,
    path: &Path,
    span: &'static str,
    args: &[&OsStr],
) -> Result<Option<OsString>, GitFailure> {
    let mut span = tracer.operation(span, &[(REPO_ATTRIBUTE, repo)]);
    let finished = git::run(programs, path, args)?;
    if finished.exit == Exit::Code(1) {
        return Ok(None);
    }
    let operation = GitOperation::Tracking;
    let finished = git::ended(finished, repo, path, operation, args, &mut *span)?;
    Ok(Some(git::line(finished.stdout)))
}

/// `branch.<head>.<name>`.
fn branch_key(head: &OsStr, name: &str) -> OsString {
    let mut key = OsString::from("branch.");
    key.push(head);
    key.push(".");
    key.push(name);
    key
}

fn text(value: OsString) -> String {
    value.to_string_lossy().into_owned()
}

/// A repo error that no call of git carries. It marks no span: none is open when it is made.
fn refusal(message: RepoMessage, path: &Path) -> GitFailure {
    GitFailure::Repo(Box::new(RepoError {
        message,
        program: None,
        subcommand: None,
        args: Vec::new(),
        cwd: Some(path.to_path_buf()),
        exit: None,
        stderr: None,
    }))
}
