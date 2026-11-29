//! The entries of `ws connect` and `ws disconnect`, which write and remove the upstream of each selected
//! worktree, and what the two commands share of their results.
//!
//! No network is reached and no branch is looked for: `origin` is the only remote, and a branch it does not
//! have can be an upstream.

use std::ffi::OsString;
use std::path::Path;

use serde_json::{Map, Value, json};

use crate::config_load;
use crate::diagnostics::{self, Diagnostics};
use crate::drift;
use crate::env_selection::EnvRule;
use crate::git::{self, GitFailure};
use crate::output;
use crate::pins::outcome::rendered;
use crate::ports::Ports;
use crate::state_registry;
use crate::targets::{self, Missing, Pattern, SelectError, Selected};
use crate::termination::{
    ConfigError, EnvNameError, GitOperation, InternalError, RepoError, SelectionError,
};

/// One worktree of a run.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Changed {
    pub env: String,
    pub repo: String,
}

/// The worktree whose step failed, and the failure.
#[derive(Debug)]
pub(crate) struct Stopped {
    pub at: Changed,
    pub error: Box<RepoError>,
}

/// What a run did to the worktrees its patterns selected, each list in selection order.
#[derive(Debug)]
pub(crate) struct TrackingRun {
    /// The worktrees connected, or disconnected.
    pub changed: Vec<Changed>,
    /// The first failure; the run stops there.
    pub failed: Option<Stopped>,
    /// The selected worktrees after the failure that are not pinned.
    pub unattempted: Vec<Changed>,
    /// Every selected pinned worktree, none of them touched.
    pub skipped_pinned: Vec<Changed>,
    /// The matched worktrees that are not there, each warned by the selection.
    pub missing: Vec<(Selected, Missing)>,
}

/// Why no worktree was acted on, or why the run could not go on.
#[derive(Debug, thiserror::Error)]
pub(crate) enum TrackingError {
    #[error(transparent)]
    Config(Box<ConfigError>),
    #[error(transparent)]
    EnvName(EnvNameError),
    #[error(transparent)]
    Selection(SelectionError),
    #[error(transparent)]
    Internal(Box<InternalError>),
}

impl From<ConfigError> for TrackingError {
    fn from(error: ConfigError) -> Self {
        Self::Config(Box::new(error))
    }
}

impl From<InternalError> for TrackingError {
    fn from(error: InternalError) -> Self {
        Self::Internal(Box::new(error))
    }
}

impl From<SelectError> for TrackingError {
    fn from(error: SelectError) -> Self {
        match error {
            SelectError::EnvName(error) => Self::EnvName(error),
            SelectError::Selection(error) => Self::Selection(error),
            SelectError::Internal(error) => error.into(),
        }
    }
}

/// Makes the branch of each worktree `patterns` select follow `feature_branch` of `origin`, and sets
/// `push.default` to `upstream`.
///
/// A detached worktree gets the configuration of the branch named as its environment, with a warning, and
/// stays detached. The rules of [`each`] apply.
pub(crate) fn connect(
    ports: &Ports<'_>,
    diagnostics: &mut Diagnostics<'_>,
    start: &Path,
    patterns: &[Pattern],
    feature_branch: &str,
) -> Result<TrackingRun, TrackingError> {
    each(
        ports,
        diagnostics,
        start,
        patterns,
        |diagnostics, worktree| {
            let (head, detached) = head(ports, worktree)?;
            if detached {
                let line = format!(
                    "{} is detached; writing branch.{}.* without attaching HEAD: the worktree stays \
                 detached and untracked until something attaches it",
                    worktree.repo,
                    head.to_string_lossy(),
                );
                diagnostics::notice(diagnostics.err, &line);
            }
            let (repo, path) = (worktree.repo.as_str(), worktree.path.as_path());
            git::write_upstream(
                ports.programs,
                ports.tracer,
                repo,
                path,
                GitOperation::Config,
                &head,
                ("origin", feature_branch),
            )?;
            git::set_push_default_upstream(ports.programs, ports.tracer, repo, path)
        },
    )
}

/// Removes the upstream of the branch of each worktree `patterns` select. A branch with no remote configured is
/// left as it is, and its worktree still counts as disconnected. The rules of [`each`] apply.
pub(crate) fn disconnect(
    ports: &Ports<'_>,
    diagnostics: &mut Diagnostics<'_>,
    start: &Path,
    patterns: &[Pattern],
) -> Result<TrackingRun, TrackingError> {
    each(ports, diagnostics, start, patterns, |_, worktree| {
        let (head, _) = head(ports, worktree)?;
        let (repo, path) = (worktree.repo.as_str(), worktree.path.as_path());
        if git::upstream_remote(ports.programs, ports.tracer, repo, path, &head)?.is_some() {
            git::unset_upstream(ports.programs, ports.tracer, repo, path, &head)?;
        }
        Ok(())
    })
}

/// The branch whose configuration the step of `worktree` acts on, and whether `HEAD` is detached: then the
/// branch is the one named as the environment, which every feature worktree is made on.
fn head(ports: &Ports<'_>, worktree: &Selected) -> Result<(OsString, bool), GitFailure> {
    let head = git::symbolic_head(ports.programs, ports.tracer, &worktree.repo, &worktree.path)?;
    Ok(match head {
        Some(head) => (head, false),
        None => (OsString::from(&worktree.env), true),
    })
}

/// Loads the workspace of `start`, writes the drift notice, selects the worktrees of `patterns` among the
/// environments they name, and applies `step` to each in turn.
///
/// A pinned worktree is listed and not touched. The first step that fails on its repository stops the run:
/// nothing is rolled back, and the worktrees after it are not attempted.
fn each(
    ports: &Ports<'_>,
    diagnostics: &mut Diagnostics<'_>,
    start: &Path,
    patterns: &[Pattern],
    mut step: impl FnMut(&mut Diagnostics<'_>, &Selected) -> Result<(), GitFailure>,
) -> Result<TrackingRun, TrackingError> {
    let workspace = config_load::load(ports.files, start)?;
    let root = &workspace.root;
    let config = &workspace.config;
    let drift = drift::detect(ports.files, root, &config.project_repositories)?;
    if let Some(line) = drift::notice_line(&drift) {
        diagnostics::notice(diagnostics.err, &line);
    }
    let registry = state_registry::read_in_order(ports.files, root)?;
    let selection = targets::select(
        ports.files,
        diagnostics,
        root,
        config,
        &registry,
        patterns,
        EnvRule::Named,
    )?;

    let mut run = TrackingRun {
        changed: Vec::new(),
        failed: None,
        unattempted: Vec::new(),
        skipped_pinned: Vec::new(),
        missing: selection.missing,
    };
    for worktree in &selection.worktrees {
        let at = Changed {
            env: worktree.env.clone(),
            repo: worktree.repo.clone(),
        };
        if worktree.pinned {
            run.skipped_pinned.push(at);
        } else if run.failed.is_some() {
            run.unattempted.push(at);
        } else {
            match step(diagnostics, worktree) {
                Ok(()) => run.changed.push(at),
                Err(GitFailure::Repo(error)) => run.failed = Some(Stopped { at, error }),
                Err(GitFailure::Internal(error)) => return Err(TrackingError::Internal(error)),
            }
        }
    }
    Ok(run)
}

/// The document of a run: `patterns` as typed, the changed worktrees under `changed_member`, and what both
/// commands report beside them.
pub(crate) fn document(
    run: &TrackingRun,
    patterns: &[String],
    changed_member: &str,
) -> Map<String, Value> {
    let entry = |at: &Changed| json!({"env": at.env, "repo": at.repo});
    let entries = |list: &[Changed]| list.iter().map(entry).collect::<Value>();
    let failed = run.failed.as_ref().map(|stopped| {
        json!({"env": stopped.at.env, "repo": stopped.at.repo, "error": rendered(&stopped.error)})
    });
    [
        ("patterns", json!(patterns)),
        (changed_member, entries(&run.changed)),
        ("count", json!(run.changed.len())),
        ("failed", json!(failed)),
        ("unattempted", entries(&run.unattempted)),
        ("skipped_pinned", entries(&run.skipped_pinned)),
        (
            "missing",
            json!(targets::missing_entries(&run.missing, &[])),
        ),
    ]
    .into_iter()
    .map(|(member, value)| (member.to_owned(), value))
    .collect()
}

/// The stdout text of a run: `header` over the changed worktrees, then the skipped pinned ones. A run that
/// changed, failed, and skipped nothing says that `patterns` matched no worktree, dim on a terminal.
pub(crate) fn text(run: &TrackingRun, patterns: &[String], header: &str, terminal: bool) -> String {
    if run.changed.is_empty() && run.failed.is_none() && run.skipped_pinned.is_empty() {
        let line = format!("No worktrees matched: {}", patterns.join(" "));
        return format!("{}\n", output::dim(&line, terminal));
    }
    let mut text = String::new();
    if !run.changed.is_empty() {
        text.push_str(header);
        text.push('\n');
    }
    for at in &run.changed {
        text.push_str(&format!("  {}/{}\n", at.env, at.repo));
    }
    for at in &run.skipped_pinned {
        text.push_str(&format!("  skipped (pinned): {}/{}\n", at.env, at.repo));
    }
    text
}

/// Whether the run stopped at a failure; to be asked once the result is written. For a text result, writes
/// the rows of the stop that belong on stderr: the failure, then the worktrees not attempted. Under `json` the
/// document carries the failure, and nothing is written.
pub(crate) fn report_stop(
    diagnostics: &mut Diagnostics<'_>,
    run: &TrackingRun,
    json: bool,
) -> bool {
    let Some(stopped) = &run.failed else {
        return false;
    };
    if !json {
        for row in failure_rows(stopped, &run.unattempted) {
            diagnostics::notice(diagnostics.err, &row);
        }
    }
    true
}

fn failure_rows(stopped: &Stopped, unattempted: &[Changed]) -> Vec<String> {
    let Changed { env, repo } = &stopped.at;
    let mut rows = vec![format!("{env}/{repo}: {}", rendered(&stopped.error))];
    if !unattempted.is_empty() {
        let names: Vec<String> = unattempted
            .iter()
            .map(|at| format!("{}/{}", at.env, at.repo))
            .collect();
        rows.push(format!("not attempted: {}", names.join(", ")));
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_run_that_reached_nothing_names_the_patterns_and_is_dim_only_on_a_terminal() {
        let run = TrackingRun {
            changed: Vec::new(),
            failed: None,
            unattempted: Vec::new(),
            skipped_pinned: Vec::new(),
            missing: Vec::new(),
        };
        let patterns = ["a*".to_owned(), "b/c".to_owned()];

        assert_eq!(
            text(&run, &patterns, "unused", false),
            "No worktrees matched: a* b/c\n"
        );
        assert_eq!(
            text(&run, &patterns, "unused", true),
            "\x1b[2mNo worktrees matched: a* b/c\x1b[0m\n"
        );
    }
}
