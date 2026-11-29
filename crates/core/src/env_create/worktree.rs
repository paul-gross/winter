//! The tracking of one worktree of an environment: the branch it is on, what that branch tracks, and the write of
//! it.

use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::Path;

use crate::git::{GitFailure, config_get, config_write, symbolic_head};
use crate::programs::RunPrograms;
use crate::termination::{GitOperation, RepoError, RepoMessage};
use crate::trace::CommandTracer;

/// The branch the `HEAD` of the checkout at `path`, a checkout of the repository `repo`, is on; `None` when
/// `HEAD` is detached.
pub fn head_branch(
    programs: &dyn RunPrograms,
    tracer: &dyn CommandTracer,
    repo: &str,
    path: &Path,
) -> Result<Option<String>, GitFailure> {
    Ok(symbolic_head(programs, tracer, repo, path)?.map(text))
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
    let Some(head) = symbolic_head(programs, tracer, repo, path)? else {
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
    let Some(head) = symbolic_head(programs, tracer, repo, path)? else {
        let message = RepoMessage::HeadDetached {
            name: repo.to_owned(),
            path: path.to_path_buf(),
            upstream: upstream.to_owned(),
        };
        return Err(refusal(message, path));
    };
    let merge = format!("refs/heads/{branch}");
    for (name, value) in [("remote", remote), ("merge", merge.as_str())] {
        let key = branch_key(&head, name);
        let args = [key.as_os_str(), OsStr::new(value)];
        let operation = GitOperation::SetUpstream;
        config_write(programs, tracer, repo, path, operation, &args)?;
    }
    Ok(())
}

/// [`setting`], with every byte of the key and of the value kept.
fn value(
    programs: &dyn RunPrograms,
    tracer: &dyn CommandTracer,
    repo: &str,
    path: &Path,
    key: &OsStr,
) -> Result<Option<OsString>, GitFailure> {
    let args = [OsStr::new("--get"), key];
    config_get(programs, tracer, repo, path, GitOperation::Tracking, &args)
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
