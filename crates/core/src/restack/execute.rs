//! The execution of a restack plan: each link, bottom first, replayed onto its predecessor, and the report of
//! what completed and where the run stopped.
//!
//! The links and their repositories run in plan order, and the first conflict or failure ends the run. A
//! rebase that stops on a conflict is left as git left it. Nothing is written for a later run, which plans
//! from git alone.

use std::path::Path;

use crate::git::{
    self, DIFF_SPAN, GitFailure, REPO_ATTRIBUTE, REPO_ERROR_TYPE, REV_PARSE_SPAN, Sha,
};
use crate::pins::outcome::rendered;
use crate::ports::Ports;
use crate::programs::Exit;
use crate::restack::{Link, LinkRepo, Source, ancestor, tip};
use crate::termination::{GitOperation, RepoMessage};

const REBASE_SPAN: &str = "git rebase";

/// The files in which each rebase backend names the commit it stopped on, in the order they are looked for.
const STOPPED_COMMIT_MARKERS: [&str; 2] =
    ["rebase-merge/stopped-sha", "rebase-apply/original-commit"];

/// What a repository of a link came to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// The environment already holds the tip of its predecessor, and nothing was written.
    UpToDate,
    Rebased,
}

/// One repository of a link that the run finished with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Completed {
    pub env: String,
    pub repo_name: String,
    pub result: Outcome,
}

/// A replay that stopped on a conflict. The repository is left mid-rebase.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Conflict {
    pub env: String,
    /// As typed.
    pub predecessor: String,
    pub repo_name: String,
    /// The commit that was being replayed, as git recorded it.
    pub replayed_commit: Sha,
    pub conflicted_paths: Vec<String>,
}

/// A repository that could not be replayed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    pub env: String,
    pub repo_name: String,
    pub message: String,
}

/// Why a run stopped before the end of its plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stop {
    Conflict(Conflict),
    Failure(Failure),
}

/// What a run did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    pub completed: Vec<Completed>,
    /// `None` when the whole plan ran.
    pub stop: Option<Stop>,
    /// The links from the one the run stopped on to the top, as planned. Empty when the whole plan ran.
    pub remaining: Vec<Link>,
}

/// What ends the replay of one repository without an outcome.
enum Halt {
    Conflict {
        replayed_commit: Sha,
        conflicted_paths: Vec<String>,
    },
    Failure(String),
}

impl From<GitFailure> for Halt {
    fn from(failure: GitFailure) -> Self {
        Self::Failure(match failure {
            GitFailure::Repo(error) => rendered(&error),
            GitFailure::Internal(error) => error.to_string(),
        })
    }
}

/// Runs the plan of `links`, bottom first, in the workspace at `root`. A repository a link has no boundary in
/// is passed over. Nothing is pushed, nothing is rolled back, and no upstream setting changes.
pub fn execute(ports: &Ports<'_>, root: &Path, links: &[Link]) -> Report {
    let mut completed = Vec::new();
    for (at, link) in links.iter().enumerate() {
        for repo in &link.repos {
            let Some(boundary) = &repo.boundary else {
                continue;
            };
            let path = root.join(&link.env).join(&repo.repo_name);
            match replay(ports, &path, &link.env, repo, boundary) {
                Ok(result) => completed.push(Completed {
                    env: link.env.clone(),
                    repo_name: repo.repo_name.clone(),
                    result,
                }),
                Err(halt) => {
                    return Report {
                        completed,
                        stop: Some(stop(link, &repo.repo_name, halt)),
                        remaining: links[at..].to_vec(),
                    };
                }
            }
        }
    }
    Report {
        completed,
        stop: None,
        remaining: Vec::new(),
    }
}

fn stop(link: &Link, repo_name: &str, halt: Halt) -> Stop {
    let env = link.env.clone();
    let repo_name = repo_name.to_owned();
    match halt {
        Halt::Conflict {
            replayed_commit,
            conflicted_paths,
        } => Stop::Conflict(Conflict {
            env,
            predecessor: link.predecessor.clone(),
            repo_name,
            replayed_commit,
            conflicted_paths,
        }),
        Halt::Failure(message) => Stop::Failure(Failure {
            env,
            repo_name,
            message,
        }),
    }
}

/// Replays the commits of `env` above `boundary` onto the predecessor, in the worktree at `path`. Both tips are
/// read now, so a predecessor replayed earlier in the run is read as it was rewritten.
fn replay(
    ports: &Ports<'_>,
    path: &Path,
    env: &str,
    link_repo: &LinkRepo,
    boundary: &str,
) -> Result<Outcome, Halt> {
    let repo = link_repo.repo_name.as_str();
    let resolved = |r#ref: &str| {
        tip(ports, repo, path, r#ref)?.ok_or_else(|| {
            let unresolvable = RepoMessage::UnresolvableRef {
                r#ref: r#ref.to_owned(),
                path: path.to_path_buf(),
            };
            Halt::Failure(unresolvable.to_string())
        })
    };
    let env_tip = resolved(&format!("refs/heads/{env}"))?;
    let new_base = resolved(&link_repo.pred_ref)?;
    // A cut that is still in the environment has commits to drop, wherever the predecessor is.
    let drops_cut =
        link_repo.source == Some(Source::Cut) && ancestor(ports, repo, path, boundary, &env_tip)?;
    if !drops_cut && ancestor(ports, repo, path, &new_base, &env_tip)? {
        return Ok(Outcome::UpToDate);
    }
    rebase(ports, repo, path, &new_base, boundary, env)
}

/// `git rebase --onto <new_base> <old_base> <env>`, which checks `env` out. `env` is passed bare: a qualified
/// ref would leave `HEAD` detached.
fn rebase(
    ports: &Ports<'_>,
    repo: &str,
    path: &Path,
    new_base: &str,
    old_base: &str,
    env: &str,
) -> Result<Outcome, Halt> {
    let mut span = ports
        .tracer
        .operation(REBASE_SPAN, &[(REPO_ATTRIBUTE, repo)]);
    let args = ["rebase", "--onto", new_base, old_base, env];
    let finished = git::run(ports.programs, path, &args)?;
    if finished.exit == Exit::Code(0) {
        return Ok(Outcome::Rebased);
    }
    if let Some(conflict) = conflict(ports, repo, path)? {
        return Err(conflict);
    }
    span.failed(REPO_ERROR_TYPE);
    let error = git::call_error(&finished, repo, path, GitOperation::Rebase, &args);
    Err(GitFailure::Repo(error).into())
}

/// The conflict a rebase that exited non-zero stopped on, told by the state git left. `None` when git left no
/// commit it stopped on, so that the rebase failed otherwise.
fn conflict(ports: &Ports<'_>, repo: &str, path: &Path) -> Result<Option<Halt>, Halt> {
    for marker in STOPPED_COMMIT_MARKERS {
        let args = ["rev-parse", "--git-path", marker];
        let located = read(ports, repo, path, REV_PARSE_SPAN, &args)?;
        // Git names the marker absolutely, or relative to the worktree.
        let content = ports
            .files
            .read(&path.join(git::line(located)))
            .map_err(|error| Halt::Failure(error.to_string()))?;
        let Some(content) = content else {
            continue;
        };
        let args = ["diff", "--name-only", "--diff-filter=U"];
        let unmerged = read(ports, repo, path, DIFF_SPAN, &args)?;
        return Ok(Some(Halt::Conflict {
            replayed_commit: String::from_utf8_lossy(&content).trim().to_owned(),
            conflicted_paths: String::from_utf8_lossy(&unmerged)
                .lines()
                .map(str::to_owned)
                .collect(),
        }));
    }
    Ok(None)
}

/// The stdout of a read of a stopped rebase, under the span `span_name`. A non-zero exit is a repo error of the
/// rebase.
fn read(
    ports: &Ports<'_>,
    repo: &str,
    path: &Path,
    span_name: &'static str,
    args: &[&str],
) -> Result<Vec<u8>, GitFailure> {
    let mut span = ports.tracer.operation(span_name, &[(REPO_ATTRIBUTE, repo)]);
    let operation = GitOperation::Rebase;
    let finished = git::succeeded(ports.programs, repo, path, operation, args, &mut *span)?;
    Ok(finished.stdout)
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::sync::Mutex;

    use super::*;
    use crate::files::{MemoryFiles, OsFiles};
    use crate::programs::{Call, Finished, RunPrograms};
    use crate::trace::NoTrace;

    /// A git that answers each call from its working directory and arguments, and records both.
    struct Scripted {
        answer: fn(&str, &str) -> io::Result<(i32, &'static str)>,
        calls: Mutex<Vec<String>>,
    }

    impl Scripted {
        fn new(answer: fn(&str, &str) -> io::Result<(i32, &'static str)>) -> Self {
            Self {
                answer,
                calls: Mutex::default(),
            }
        }
    }

    impl RunPrograms for Scripted {
        fn run(&self, call: &Call<'_>) -> io::Result<Finished> {
            let args: Vec<_> = call.args.iter().map(|arg| arg.to_string_lossy()).collect();
            let args = args.join(" ");
            let cwd = call.cwd.to_string_lossy();
            self.calls
                .lock()
                .expect("the calls")
                .push(format!("{cwd}: {args}"));
            let (code, stdout) = (self.answer)(&cwd, &args)?;
            Ok(Finished {
                exit: Exit::Code(code),
                stdout: stdout.as_bytes().to_vec(),
                stderr: Vec::new(),
            })
        }
    }

    fn worktrees() -> MemoryFiles {
        MemoryFiles::default()
            .with("/ws/alpha/web/.git", b"gitdir: /nowhere\n")
            .with("/ws/alpha/api/.git", b"gitdir: /nowhere\n")
    }

    fn link_repo(repo: &str, boundary: Option<&str>) -> LinkRepo {
        LinkRepo {
            repo_name: repo.to_owned(),
            boundary: boundary.map(str::to_owned),
            source: boundary.map(|_| Source::ForkPoint),
            pred_ref: "main".to_owned(),
        }
    }

    fn link(repos: Vec<LinkRepo>) -> Link {
        Link {
            env: "alpha".to_owned(),
            predecessor: "main".to_owned(),
            repos,
        }
    }

    fn run(files: &MemoryFiles, programs: &Scripted, links: &[Link]) -> Report {
        // The stub starts no git, so nothing is written.
        let ports = Ports {
            files,
            writer: &OsFiles,
            programs,
            tracer: &NoTrace,
        };
        execute(&ports, Path::new("/ws"), links)
    }

    fn failed(repo: &str, message: &str) -> Option<Stop> {
        Some(Stop::Failure(Failure {
            env: "alpha".to_owned(),
            repo_name: repo.to_owned(),
            message: message.to_owned(),
        }))
    }

    /// A git whose rebase exits non-zero, and which places the markers under `/state`.
    fn refused_rebase(_: &str, args: &str) -> io::Result<(i32, &'static str)> {
        Ok(match args.split(' ').next() {
            Some("merge-base") => (1, ""),
            Some("rebase") => (1, ""),
            _ if args.starts_with("rev-parse --git-path") => (0, "/state/marker\n"),
            _ => (0, "abc\n"),
        })
    }

    #[test]
    fn a_git_that_cannot_be_started_in_a_read_is_a_failure_that_keeps_what_completed() {
        let programs = Scripted::new(|cwd, _| {
            if cwd.ends_with("api") {
                return Err(io::Error::other("no git"));
            }
            Ok((0, "abc\n"))
        });
        let links = [link(vec![
            link_repo("web", Some("old")),
            link_repo("api", Some("old")),
        ])];

        let report = run(&worktrees(), &programs, &links);

        let web = Completed {
            env: "alpha".to_owned(),
            repo_name: "web".to_owned(),
            result: Outcome::UpToDate,
        };
        assert_eq!(
            report,
            Report {
                completed: vec![web],
                stop: failed("api", "no git"),
                remaining: links.to_vec(),
            }
        );
    }

    #[test]
    fn a_git_that_cannot_be_started_for_the_rebase_is_a_failure_with_its_message() {
        let programs = Scripted::new(|_, args| match args.split(' ').next() {
            Some("rebase") => Err(io::Error::other("no git")),
            Some("merge-base") => Ok((1, "")),
            _ => Ok((0, "abc\n")),
        });
        let links = [link(vec![link_repo("web", Some("old"))])];

        let report = run(&worktrees(), &programs, &links);

        assert_eq!(report.stop, failed("web", "no git"));
    }

    #[test]
    fn a_repository_with_no_boundary_is_passed_over_without_a_call() {
        let programs = Scripted::new(|_, _| Err(io::Error::other("no git")));
        let links = [link(vec![link_repo("web", None)])];

        let report = run(&worktrees(), &programs, &links);

        assert_eq!(
            report,
            Report {
                completed: Vec::new(),
                stop: None,
                remaining: Vec::new(),
            }
        );
        assert!(programs.calls.lock().expect("the calls").is_empty());
    }

    #[test]
    fn a_read_of_the_stopped_rebase_that_fails_is_a_failure_of_that_call() {
        let programs = Scripted::new(|cwd, args| {
            if args.starts_with("rev-parse --git-path") {
                return Ok((128, ""));
            }
            refused_rebase(cwd, args)
        });
        let links = [link(vec![link_repo("web", Some("old"))])];

        let report = run(&worktrees(), &programs, &links);

        let message = "rebase failed for web\n  $ git rev-parse --git-path rebase-merge/stopped-sha\n  \
            cwd: /ws/alpha/web\n  exit 128";
        assert_eq!(report.stop, failed("web", message));
    }

    #[test]
    fn a_marker_that_cannot_be_read_is_a_failure_with_the_io_error() {
        let files = worktrees().failing("/state/marker", io::ErrorKind::PermissionDenied);
        let programs = Scripted::new(refused_rebase);
        let links = [link(vec![link_repo("web", Some("old"))])];

        let report = run(&files, &programs, &links);

        let message = io::Error::from(io::ErrorKind::PermissionDenied).to_string();
        assert_eq!(report.stop, failed("web", &message));
    }
}
