//! One project's worktree in one environment: its steps in order, and the reads and write of its tracking, which
//! are the branch it is on, what that branch tracks, and the write of it.
//!
//! The steps are location, identity, excludes, tracking, `cmd`, and, for a nested project, the nested step.
//! Each runs only after the one before it succeeded, except that `cmd` also runs after a tracking failure.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

use crate::bootstrap::{Action, InitEvent, checkout};
use crate::config_model::{ProjectRepository, Workspace};
use crate::git::{
    self, GitFailure, branch_exists, common_dir, config_get, push_default, registers_worktree,
    set_push_default_upstream, symbolic_head, toplevel, worktree_add, worktree_add_new,
    write_upstream,
};
use crate::nested::{Nesting, delegate};
use crate::ports::Ports;
use crate::process::ProcessEnv;
use crate::programs::RunPrograms;
use crate::termination::{GitOperation, RepoError, RepoMessage};
use crate::trace::CommandTracer;

/// The name, under a source checkout, whose directory lock serializes the worktree adds to that source. The file
/// is never written.
const WORKTREE_ADD_LOCK: &str = ".winter-worktree-add.lock";

/// One project's worktree in one environment.
pub struct EnvWorktree<'r> {
    pub project: &'r ProjectRepository,
    /// The project's source checkout, `<root>/projects/<name>`.
    pub source: PathBuf,
    /// `<root>/<env>/<name>`.
    pub location: PathBuf,
    /// The environment's name, which is also the name of its branch.
    pub env: &'r str,
    /// The upstream, `<remote>/<branch>`, the environment's other worktrees agree on.
    pub inferred: Option<&'r str>,
}

/// A step of a worktree's reconciliation, in the order the steps run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    Location,
    Identity,
    Excludes,
    Tracking,
    Cmd,
    Nested,
}

impl Step {
    const ALL: [Self; 6] = [
        Self::Location,
        Self::Identity,
        Self::Excludes,
        Self::Tracking,
        Self::Cmd,
        Self::Nested,
    ];

    fn name(self) -> &'static str {
        match self {
            Self::Location => "location",
            Self::Identity => "identity",
            Self::Excludes => "excludes",
            Self::Tracking => "tracking",
            Self::Cmd => "cmd",
            Self::Nested => "nested",
        }
    }
}

/// A failed step of a worktree.
#[derive(Debug, thiserror::Error)]
#[error("{cause} {}", outcome(*.step, *.nested))]
struct StepError {
    step: Step,
    #[source]
    cause: checkout::Cause,
    /// Whether the project declares `nested`, and so has that step.
    nested: bool,
}

/// The end of a failure's text: the step that failed and the steps that are therefore not attempted. A tracking
/// failure keeps no later step from running.
fn outcome(failed: Step, nested: bool) -> String {
    let after: Vec<&str> = Step::ALL
        .into_iter()
        .skip_while(|step| *step != failed)
        .skip(1)
        .filter(|step| failed != Step::Tracking && (nested || *step != Step::Nested))
        .map(Step::name)
        .collect();
    if after.is_empty() {
        format!("(failed at {})", failed.name())
    } else {
        format!(
            "(failed at {}; not attempted: {})",
            failed.name(),
            after.join(", ")
        )
    }
}

/// Reconciles one project's worktree: makes it exist on the environment's branch or verifies the one that is
/// there, writes the git identity, appends the excludes, sets what its branch tracks, and runs its commands. For
/// a project that declares `nested` it then delegates to the child workspace and reconciles it, through
/// `nesting`, the nested calls of the invocation in this workspace.
///
/// What was done is handed to `sink` as it happens, and so is one [`InitEvent::RepoError`] for each step that
/// failed. Answers whether none did. The environment directory is the caller's to create.
pub fn run(
    ports: &Ports<'_>,
    env: &ProcessEnv,
    workspace: &Workspace,
    w: &EnvWorktree<'_>,
    nesting: &Nesting<'_>,
    sink: &mut dyn FnMut(InitEvent),
) -> bool {
    let config = &workspace.config;
    let common = &w.project.common;
    let nested = w.project.nested.is_some();
    let declared = checkout::Declared {
        root: &workspace.root,
        identity: config.git_identity.as_ref(),
        projects: &config.project_repositories,
        standalones: &config.standalone_repositories,
    };
    let c = checkout::Checkout {
        name: &common.name,
        url: None,
        location: w.location.clone(),
        git_excludes: config
            .git_excludes
            .iter()
            .chain(&common.git_excludes)
            .cloned()
            .collect(),
        cmd: &common.cmd,
        nested,
        branch: None,
        standalone: None,
    };
    let failed = |sink: &mut dyn FnMut(InitEvent), step, cause| {
        let error = StepError {
            step,
            cause,
            nested,
        };
        sink(InitEvent::RepoError {
            repo: common.name.clone(),
            error: error.to_string(),
        });
    };

    let created_branch = match location(ports, &workspace.root, w, sink) {
        Ok(created_branch) => created_branch,
        Err(cause) => {
            failed(sink, Step::Location, cause);
            return false;
        }
    };
    if let Err(cause) = checkout::identity(ports, &declared, &c) {
        failed(sink, Step::Identity, cause);
        return false;
    }
    if let Err(cause) = checkout::excludes(ports, &c, sink) {
        failed(sink, Step::Excludes, cause);
        return false;
    }
    let mut succeeded = true;
    if let Err(cause) = track(ports, w, created_branch, sink) {
        failed(sink, Step::Tracking, cause.into());
        succeeded = false;
    }
    if let Err(cause) = checkout::commands(ports, env, &c, sink) {
        failed(sink, Step::Cmd, cause);
        return false;
    }
    let delegated = delegate::reconcile(nesting, workspace, w.project, &w.location, w.env, sink);
    if let Err(cause) = delegated {
        failed(sink, Step::Nested, cause);
        succeeded = false;
    }
    succeeded
}

fn action(w: &EnvWorktree<'_>, action: Action, detail: String) -> InitEvent {
    InitEvent::RepoAction {
        repo: w.project.common.name.clone(),
        location: w.location.display().to_string(),
        action,
        detail,
    }
}

/// Adds the worktree at an absent location, or verifies that what is there is a worktree of the project's source
/// checkout. Answers whether this call created the environment's branch.
fn location(
    ports: &Ports<'_>,
    root: &Path,
    w: &EnvWorktree<'_>,
    sink: &mut dyn FnMut(InitEvent),
) -> Result<bool, checkout::Cause> {
    let name = &w.project.common.name;
    let refused = || {
        let message = RepoMessage::NotAWorktreeOf {
            name: name.clone(),
            path: w.location.clone(),
        };
        checkout::Cause::from(refusal(message, &w.location))
    };
    let (files, programs, tracer) = (ports.files, ports.programs, ports.tracer);

    // A link whose target is gone is something at the location, and is never handed to git.
    if files.missing(&w.location) && files.read_link(&w.location)?.is_none() {
        let exists = branch_exists(programs, tracer, name, &w.source, w.env)?;
        // Checked here, right before git writes, so that a link put in place of the directory is caught.
        if files.resolve(&root.join(w.env)) != files.resolve(root).join(w.env) {
            return Err(refused());
        }
        // Git picks each worktree's metadata directory under the source without a lock of its own: two adds to
        // one source at once can read one another's half-written directory. The directory lock of the source
        // makes them take turns, across processes.
        let mut added = None;
        ports
            .writer
            .update(&w.source.join(WORKTREE_ADD_LOCK), &mut |_| {
                added = Some(if exists {
                    worktree_add(programs, tracer, name, &w.source, &w.location, w.env)
                } else {
                    let base = &w.project.common.main_branch;
                    worktree_add_new(programs, tracer, name, &w.source, &w.location, w.env, base)
                });
                None
            })?;
        added.expect("the locked update ran its edit")?;
        sink(action(w, Action::WorktreeCreated, String::new()));
        return Ok(!exists);
    }

    if !belongs(ports, root, w)? {
        return Err(refused());
    }
    sink(action(w, Action::Exists, String::new()));
    Ok(false)
}

/// Whether what is at the location is the worktree of the project's source checkout that belongs there: a
/// directory that no link leads away from the location, that is its own top level, and that the source checkout
/// lists. Nothing at the location is none.
pub(crate) fn belongs(
    ports: &Ports<'_>,
    root: &Path,
    w: &EnvWorktree<'_>,
) -> Result<bool, GitFailure> {
    let name = &w.project.common.name;
    let (files, programs, tracer) = (ports.files, ports.programs, ports.tracer);
    let resolved = files.resolve(&w.location);
    // Git cannot start in what is no directory.
    if resolved != files.resolve(root).join(w.env).join(name) || !files.is_dir(&w.location) {
        return Ok(false);
    }
    if toplevel(programs, tracer, name, &w.location)?.as_ref() != Some(&resolved) {
        return Ok(false);
    }
    let common = common_dir(files, programs, tracer, name, &w.location)?;
    let common = Some(common.as_path());
    registers_worktree(files, programs, tracer, name, &w.source, common, &resolved)
}

/// Sets what the worktree's branch tracks: the main branch for a pinned project, and the inferred upstream for
/// any other whose branch is new or tracks nothing. A worktree on another branch is left as it is.
fn track(
    ports: &Ports<'_>,
    w: &EnvWorktree<'_>,
    created_branch: bool,
    sink: &mut dyn FnMut(InitEvent),
) -> Result<(), GitFailure> {
    let name = &w.project.common.name;
    let path = &w.location;
    let (programs, tracer) = (ports.programs, ports.tracer);
    match head_branch(programs, tracer, name, path)? {
        // A write that is still needed fails on the detached `HEAD`.
        None => sink(action(w, Action::WorktreeDetached, String::new())),
        Some(branch) if branch != w.env => {
            sink(action(w, Action::WorktreeParked, branch));
            return Ok(());
        }
        Some(_) => {}
    }
    if w.project.pinned {
        let desired = format!("origin/{}", w.project.common.main_branch);
        let mut changes = Vec::new();
        if tracking(programs, tracer, name, path)?.as_ref() != Some(&desired) {
            set_upstream(programs, tracer, name, path, &desired)?;
            changes.push(desired);
        }
        if push_default(programs, tracer, name, path)?.as_deref() != Some("upstream") {
            set_push_default_upstream(programs, tracer, name, path)?;
            changes.push("push.default=upstream".to_owned());
        }
        if !changes.is_empty() {
            sink(action(w, Action::PinnedTrackingSet, changes.join(", ")));
        }
        return Ok(());
    }
    let Some(inferred) = w.inferred else {
        return Ok(());
    };
    let current = tracking(programs, tracer, name, path)?;
    // Tracking that a branch of an earlier run holds is the operator's own.
    if current.as_deref() == Some(inferred) || (current.is_some() && !created_branch) {
        return Ok(());
    }
    set_upstream(programs, tracer, name, path, inferred)?;
    set_push_default_upstream(programs, tracer, name, path)?;
    sink(action(w, Action::UpstreamInferred, inferred.to_owned()));
    Ok(())
}

/// The branch the `HEAD` of the checkout at `path`, a checkout of the repository `repo`, is on; `None` when
/// `HEAD` is detached.
pub fn head_branch(
    programs: &dyn RunPrograms,
    tracer: &dyn CommandTracer,
    repo: &str,
    path: &Path,
) -> Result<Option<String>, GitFailure> {
    Ok(symbolic_head(programs, tracer, repo, path, GitOperation::Tracking)?.map(text))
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
    git::tracking(programs, tracer, repo, path)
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
    let Some(head) = symbolic_head(programs, tracer, repo, path, GitOperation::Tracking)? else {
        let message = RepoMessage::HeadDetached {
            name: repo.to_owned(),
            path: path.to_path_buf(),
            upstream: upstream.to_owned(),
        };
        return Err(refusal(message, path));
    };
    let operation = GitOperation::SetUpstream;
    write_upstream(
        programs,
        tracer,
        repo,
        path,
        operation,
        &head,
        (remote, branch),
    )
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

#[cfg(test)]
mod tests {
    use std::io;

    use super::*;

    fn failure(step: Step, nested: bool) -> String {
        StepError {
            step,
            cause: checkout::Cause::Io(io::Error::other("boom")),
            nested,
        }
        .to_string()
    }

    #[test]
    fn a_failure_names_its_step_and_the_steps_not_attempted() {
        for (step, nested, text) in [
            (
                Step::Location,
                true,
                "boom (failed at location; not attempted: identity, excludes, tracking, cmd, nested)",
            ),
            (
                Step::Location,
                false,
                "boom (failed at location; not attempted: identity, excludes, tracking, cmd)",
            ),
            (
                Step::Identity,
                false,
                "boom (failed at identity; not attempted: excludes, tracking, cmd)",
            ),
            (
                Step::Excludes,
                true,
                "boom (failed at excludes; not attempted: tracking, cmd, nested)",
            ),
            (Step::Tracking, true, "boom (failed at tracking)"),
            (Step::Tracking, false, "boom (failed at tracking)"),
            (
                Step::Cmd,
                true,
                "boom (failed at cmd; not attempted: nested)",
            ),
            (Step::Cmd, false, "boom (failed at cmd)"),
        ] {
            assert_eq!(failure(step, nested), text);
        }
    }
}
