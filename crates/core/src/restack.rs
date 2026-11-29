//! The restack of a chain of environments. This file holds the errors of `ws restack` and the git reads of a
//! link.
//!
//! Each read is of the worktree at `path` of the repository `repo` and opens one operation span. In every
//! read, a git that cannot be started is [`GitFailure::Internal`].

pub(crate) mod execute;

use std::path::Path;

use crate::git::{
    self, GitFailure, REPO_ATTRIBUTE, REPO_ERROR_TYPE, REV_PARSE_SPAN, SYMBOLIC_REF_SPAN, Sha,
};
use crate::locations;
use crate::ports::Ports;
use crate::programs::Exit;
use crate::ref_tokens::RefTokenError;
use crate::termination::{ConfigError, GitOperation, InternalError, RepoError, RepoMessage};

const MERGE_BASE_SPAN: &str = "git merge-base";

/// The id of the object `ref` names, which for an annotated tag is that of the tag and not of its commit.
/// `None` when `ref` names no object, the worktree is missing, or `path` is no repository. Git takes a full
/// object id as it is written, without looking for the object, so such a `ref` is answered whether or not the
/// repository holds it.
///
/// A caller that means a branch passes its full name, so that a tag of the same name never stands in for it.
pub fn tip(
    ports: &Ports<'_>,
    repo: &str,
    path: &Path,
    r#ref: &str,
) -> Result<Option<Sha>, GitFailure> {
    let _span = ports
        .tracer
        .operation(REV_PARSE_SPAN, &[(REPO_ATTRIBUTE, repo)]);
    // Git searches the directories above `path`, so it would answer for a repository that holds it.
    if !locations::is_repository(ports.files, path) {
        return Ok(None);
    }
    let args = ["rev-parse", "--verify", "--quiet", r#ref];
    let finished = git::run(ports.programs, path, &args)?;
    Ok((finished.exit == Exit::Code(0))
        .then(|| String::from_utf8_lossy(&finished.stdout).trim().to_owned()))
}

/// Whether `a` is `b` or one of its ancestors. False when git cannot tell, the worktree is missing, or `path`
/// is no repository.
pub fn ancestor(
    ports: &Ports<'_>,
    repo: &str,
    path: &Path,
    a: &str,
    b: &str,
) -> Result<bool, GitFailure> {
    let _span = ports
        .tracer
        .operation(MERGE_BASE_SPAN, &[(REPO_ATTRIBUTE, repo)]);
    if !locations::is_repository(ports.files, path) {
        return Ok(false);
    }
    let args = ["merge-base", "--is-ancestor", a, b];
    Ok(git::run(ports.programs, path, &args)?.exit == Exit::Code(0))
}

/// The commit at which `env_ref` forked from `pred_ref`, found through the reflog of `pred_ref`, so that it
/// survives a rewrite of that ref. `None` when git finds none, the worktree is missing, or `path` is no
/// repository; there is no fallback to the merge base.
pub fn fork(
    ports: &Ports<'_>,
    repo: &str,
    path: &Path,
    pred_ref: &str,
    env_ref: &str,
) -> Result<Option<Sha>, GitFailure> {
    let _span = ports
        .tracer
        .operation(MERGE_BASE_SPAN, &[(REPO_ATTRIBUTE, repo)]);
    if !locations::is_repository(ports.files, path) {
        return Ok(None);
    }
    let args = ["merge-base", "--fork-point", pred_ref, env_ref];
    let finished = git::run(ports.programs, path, &args)?;
    let sha = String::from_utf8_lossy(&finished.stdout).trim().to_owned();
    Ok((finished.exit == Exit::Code(0) && !sha.is_empty()).then_some(sha))
}

/// Whether a rebase of either backend is stopped in the worktree. False when the worktree is missing or
/// `path` is no repository; a marker git cannot locate counts as absent.
pub fn rebasing(ports: &Ports<'_>, repo: &str, path: &Path) -> Result<bool, GitFailure> {
    let _span = ports
        .tracer
        .operation(REV_PARSE_SPAN, &[(REPO_ATTRIBUTE, repo)]);
    if !locations::is_repository(ports.files, path) {
        return Ok(false);
    }
    for marker in ["rebase-merge", "rebase-apply"] {
        let args = ["rev-parse", "--git-path", marker];
        let finished = git::run(ports.programs, path, &args)?;
        // Git names the marker absolutely, or relative to the worktree.
        if finished.exit == Exit::Code(0)
            && ports.files.exists(&path.join(git::line(finished.stdout)))
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The branch `HEAD` is on, or `None` when it is detached.
///
/// Unlike the other reads, a worktree that is missing, that is no repository, or that git cannot answer for is
/// an error.
pub fn branch(ports: &Ports<'_>, repo: &str, path: &Path) -> Result<Option<String>, GitFailure> {
    let operation = GitOperation::TrackingRead;
    if !locations::is_repository(ports.files, path) {
        let mut span = ports
            .tracer
            .operation(SYMBOLIC_REF_SPAN, &[(REPO_ATTRIBUTE, repo)]);
        span.failed(REPO_ERROR_TYPE);
        return Err(GitFailure::Repo(Box::new(RepoError {
            message: RepoMessage::GitFailure {
                operation,
                repo: repo.to_owned(),
            },
            program: None,
            subcommand: None,
            args: Vec::new(),
            cwd: Some(path.to_path_buf()),
            exit: None,
            stderr: None,
        })));
    }
    let head = git::symbolic_head(ports.programs, ports.tracer, repo, path, operation)?;
    Ok(head.map(|name| name.to_string_lossy().into_owned()))
}

/// Why the tokens of a chain are refused, before anything is read. `element` is one element of the chain as typed.
#[derive(Debug, thiserror::Error)]
pub enum ChainError {
    #[error("restack requires at least one ENV and a trailing BASE")]
    OneToken,
    #[error("Empty chain element is not allowed")]
    EmptyElement,
    #[error("Invalid chain element '{element}' — restack takes literal env names, not globs")]
    GlobElement { element: String },
    #[error("Invalid chain element '{element}' — restack has no '<env>/<repo>' scoping")]
    ScopedElement { element: String },
    #[error("Empty BASE is not allowed")]
    EmptyBase,
}

/// Why a restack could not be planned. The run ends before any write.
#[derive(Debug, thiserror::Error)]
pub enum RestackError {
    /// Root discovery and the load.
    #[error(transparent)]
    Config(Box<ConfigError>),
    /// A token of BASE or of the cut that cannot be expanded.
    #[error(transparent)]
    RefToken(RefTokenError),
    /// A git read of a worktree that failed.
    #[error(transparent)]
    Repo(Box<RepoError>),
    /// A git that could not be started.
    #[error(transparent)]
    Internal(Box<InternalError>),
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::sync::Mutex;

    use super::*;
    use crate::files::{MemoryFiles, OsFiles};
    use crate::programs::{Call, Finished, RunPrograms};
    use crate::trace::{CommandTracer, NoTrace, OperationSpan, TraceLog};

    /// A git that succeeds and writes one line.
    struct Answers;

    impl RunPrograms for Answers {
        fn run(&self, _: &Call<'_>) -> io::Result<Finished> {
            Ok(Finished {
                exit: Exit::Code(0),
                stdout: b"refs/heads/alpha\n".to_vec(),
                stderr: Vec::new(),
            })
        }
    }

    struct CannotStart;

    impl RunPrograms for CannotStart {
        fn run(&self, _: &Call<'_>) -> io::Result<Finished> {
            Err(io::Error::other("no git"))
        }
    }

    /// The name of a span and its attributes.
    type Span = (&'static str, Vec<(&'static str, String)>);

    #[derive(Default)]
    struct Spans(Mutex<Vec<Span>>);

    struct Open;

    impl OperationSpan for Open {
        fn failed(&mut self, _: &'static str) {}
    }

    impl CommandTracer for Spans {
        fn command_started(&self, _: &[String], _: TraceLog) {}

        fn operation(
            &self,
            name: &'static str,
            attributes: &[(&'static str, &str)],
        ) -> Box<dyn OperationSpan + '_> {
            let attributes = attributes
                .iter()
                .map(|(key, value)| (*key, (*value).to_owned()))
                .collect();
            self.0.lock().expect("the spans").push((name, attributes));
            Box::new(Open)
        }
    }

    #[test]
    fn a_git_that_cannot_be_started_is_an_internal_failure_of_every_read() {
        let files = MemoryFiles::default().with("/ws/alpha/api/.git", b"gitdir: /nowhere\n");
        let ports = Ports {
            files: &files,
            writer: &OsFiles,
            programs: &CannotStart,
            tracer: &NoTrace,
        };
        let path = Path::new("/ws/alpha/api");

        let failures = [
            tip(&ports, "api", path, "a").err(),
            ancestor(&ports, "api", path, "a", "b").err(),
            fork(&ports, "api", path, "a", "b").err(),
            rebasing(&ports, "api", path).err(),
            branch(&ports, "api", path).err(),
        ];

        for failure in failures {
            assert!(
                matches!(failure, Some(GitFailure::Internal(_))),
                "{failure:?}"
            );
        }
    }

    #[test]
    fn each_read_opens_the_span_of_its_git_subcommand_with_the_repository() {
        let files = MemoryFiles::default().with("/ws/alpha/api/.git", b"gitdir: /nowhere\n");
        let spans = Spans::default();
        // No read writes, so the writer is never called.
        let ports = Ports {
            files: &files,
            writer: &OsFiles,
            programs: &Answers,
            tracer: &spans,
        };
        let path = Path::new("/ws/alpha/api");
        let opened = || std::mem::take(&mut *spans.0.lock().expect("the spans"));
        let one = |name| vec![(name, vec![("winter.repo", "api".to_owned())])];

        tip(&ports, "api", path, "refs/heads/alpha").expect("a tip");
        assert_eq!(opened(), one("git rev-parse"), "tip");
        ancestor(&ports, "api", path, "a", "b").expect("an answer");
        assert_eq!(opened(), one("git merge-base"), "ancestor");
        fork(&ports, "api", path, "a", "b").expect("a fork point");
        assert_eq!(opened(), one("git merge-base"), "fork");
        rebasing(&ports, "api", path).expect("an answer");
        assert_eq!(opened(), one("git rev-parse"), "rebasing");
        branch(&ports, "api", path).expect("a branch");
        assert_eq!(opened(), one("git symbolic-ref"), "branch");
    }

    #[test]
    fn each_chain_error_renders_the_specs_wording() {
        let element = || "it's*".to_owned();
        let cases = [
            (
                ChainError::OneToken,
                "restack requires at least one ENV and a trailing BASE",
            ),
            (
                ChainError::EmptyElement,
                "Empty chain element is not allowed",
            ),
            (
                ChainError::GlobElement { element: element() },
                "Invalid chain element 'it's*' — restack takes literal env names, not globs",
            ),
            (
                ChainError::ScopedElement { element: element() },
                "Invalid chain element 'it's*' — restack has no '<env>/<repo>' scoping",
            ),
            (ChainError::EmptyBase, "Empty BASE is not allowed"),
        ];
        for (error, text) in cases {
            assert_eq!(error.to_string(), text);
        }
    }
}
