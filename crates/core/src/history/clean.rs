//! The removal of the untracked content of each selected worktree, as `env clean` does.
//!
//! What would be removed is listed first, so that it can be asked about; the worktrees are then cleaned one at
//! a time, and each is reported as its call returns. Nothing removed can be brought back.

use std::path::Path;

use crate::diagnostics::Diagnostics;
use crate::env_selection::EnvRule;
use crate::git::{self, GitFailure};
use crate::load_select;
use crate::locations;
use crate::pins::outcome::rendered;
use crate::pins::repin::RunEnd;
use crate::ports::Ports;
use crate::programs::Exit;
use crate::targets::{Missing, Pattern, SelectError, Selected};
use crate::termination::{
    ConfigError, EnvNameError, InternalError, RepoError, RepoMessage, SelectionError, Termination,
};

/// Why `env clean` ended before anything was removed.
#[derive(Debug, thiserror::Error)]
pub enum CleanError {
    /// The workspace root was not found, or the configuration did not load.
    #[error(transparent)]
    Config(Box<ConfigError>),
    #[error(transparent)]
    EnvName(EnvNameError),
    #[error(transparent)]
    Selection(SelectionError),
    /// A git call that lists what would be removed failed.
    #[error(transparent)]
    Repo(Box<RepoError>),
    /// A git could not be started, or a candidate directory could not be listed.
    #[error(transparent)]
    Internal(Box<InternalError>),
}

impl From<ConfigError> for CleanError {
    fn from(error: ConfigError) -> Self {
        Self::Config(Box::new(error))
    }
}

impl From<InternalError> for CleanError {
    fn from(error: InternalError) -> Self {
        Self::Internal(Box::new(error))
    }
}

impl From<SelectError> for CleanError {
    fn from(error: SelectError) -> Self {
        match error {
            SelectError::EnvName(error) => Self::EnvName(error),
            SelectError::Selection(error) => Self::Selection(error),
            SelectError::Internal(error) => error.into(),
        }
    }
}

impl From<GitFailure> for CleanError {
    fn from(failure: GitFailure) -> Self {
        match failure {
            GitFailure::Repo(error) => Self::Repo(error),
            GitFailure::Internal(error) => Self::Internal(error),
        }
    }
}

/// The paths of one worktree: removed, or, before a removal and under a dry run, to be removed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RepoClean {
    pub env: String,
    pub repo: String,
    /// Each as git printed it.
    pub paths: Vec<String>,
}

/// Where a run stopped, and why.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CleanFailure {
    pub env: String,
    pub repo: String,
    /// The repo error's message and git's stderr, or what could not be read of its output.
    pub message: String,
    /// The environment and repository of every target not reached.
    pub unattempted: Vec<(String, String)>,
}

/// What a listing found, or what a run did.
#[derive(Clone, Debug)]
pub(crate) struct CleanReport {
    pub dry_run: bool,
    /// The matched worktrees that are not there, each warned by the selection.
    pub missing: Vec<(Selected, Missing)>,
    /// One for each target reached, in order, those without a path included. None when nothing matched.
    pub repos: Vec<RepoClean>,
    pub failure: Option<CleanFailure>,
}

impl CleanReport {
    /// The number of paths of every worktree together.
    pub(crate) fn total(&self) -> usize {
        self.repos.iter().map(|repo| repo.paths.len()).sum()
    }
}

/// One step of a run, as it is reached.
#[derive(Debug)]
pub(crate) enum CleanEvent<'r> {
    Started {
        dry_run: bool,
        /// The matched worktrees that are not there.
        missing: &'r [(Selected, Missing)],
    },
    Repo(&'r RepoClean),
    Completed {
        total: usize,
        /// The run succeeded when there is none.
        failure: Option<&'r CleanFailure>,
    },
}

/// The command's sink, called once per event as it is reached. An `Err` stops the run at once.
pub(crate) type CleanSink<'s> = dyn FnMut(&CleanEvent<'_>) -> Result<(), Termination> + 's;

/// What [`remove`] would remove from each of `targets`, removing nothing. The first listing that fails ends
/// it.
pub(crate) fn preview(ports: &Ports<'_>, targets: &[Selected]) -> Result<CleanReport, CleanError> {
    let repos = targets
        .iter()
        .map(|target| Ok(repo_clean(target, list(ports, target)?)))
        .collect::<Result<_, GitFailure>>()?;
    Ok(CleanReport {
        dry_run: true,
        missing: Vec::new(),
        repos,
        failure: None,
    })
}

/// Removes the untracked content of each of `targets`, in order, or only lists it again under `dry_run`. Each
/// target's paths go to `sink` once its call returns, before the next target's call.
///
/// The first target whose call fails is the report's failure, holds the paths git named before it failed, and
/// ends the run: those after it are not touched. An `Err` of `sink` stops the run at once.
pub(crate) fn clean(
    ports: &Ports<'_>,
    targets: &[Selected],
    dry_run: bool,
    sink: &mut CleanSink<'_>,
) -> Result<CleanReport, Termination> {
    let mut report = CleanReport {
        dry_run,
        missing: Vec::new(),
        repos: Vec::new(),
        failure: None,
    };
    for (position, target) in targets.iter().enumerate() {
        let Removed { paths, failure } = if dry_run {
            match list(ports, target) {
                Ok(paths) => Removed {
                    paths,
                    failure: None,
                },
                Err(failure) => Removed {
                    paths: Vec::new(),
                    failure: Some(failure),
                },
            }
        } else {
            remove(ports, target)
        };
        let row = repo_clean(target, paths);
        sink(&CleanEvent::Repo(&row))?;
        report.repos.push(row);
        if let Some(failure) = failure {
            report.failure = Some(CleanFailure {
                env: target.env.clone(),
                repo: target.repo.clone(),
                message: match failure {
                    GitFailure::Repo(error) => rendered(&error),
                    GitFailure::Internal(error) => error.to_string(),
                },
                unattempted: targets[position + 1..]
                    .iter()
                    .map(|target| (target.env.clone(), target.repo.clone()))
                    .collect(),
            });
            break;
        }
    }
    Ok(report)
}

fn repo_clean(target: &Selected, paths: Vec<String>) -> RepoClean {
    RepoClean {
        env: target.env.clone(),
        repo: target.repo.clone(),
        paths,
    }
}

/// Removes the untracked content of each non-pinned worktree `patterns` select, in the workspace found from
/// `start`.
///
/// The drift notice of the workspace is written first. Every target is listed before any is cleaned, and a
/// listing that fails ends the run. With something to remove, and neither `force` nor `dry_run`, the listing is
/// handed to `confirm`, whose `Err` ends the run with nothing removed. The targets are then cleaned as
/// [`clean`] does, every one of them, also one the listing showed empty: what is removed is what is there at
/// the removal. A listing without a path removes nothing.
///
/// An `Err` of `confirm` or of `sink` stops the run, with nothing removed after it.
#[allow(
    clippy::too_many_arguments,
    reason = "the one call of a command: its ports, inputs, and the two callbacks it owns"
)]
pub(crate) fn run(
    ports: &Ports<'_>,
    diagnostics: &mut Diagnostics<'_>,
    start: &Path,
    patterns: &[Pattern],
    force: bool,
    dry_run: bool,
    confirm: &mut dyn FnMut(&CleanReport) -> Result<(), Termination>,
    sink: &mut CleanSink<'_>,
) -> Result<RunEnd, CleanError> {
    let selection = load_select::load_and_select::<CleanError>(
        ports.files,
        diagnostics,
        start,
        patterns,
        EnvRule::Named,
    )?;
    let targets: Vec<Selected> = selection
        .worktrees
        .into_iter()
        .filter(|worktree| !worktree.pinned)
        .collect();
    let mut listed = preview(ports, &targets)?;
    listed.dry_run = dry_run;
    listed.missing = selection.missing;
    if listed.total() > 0
        && !force
        && !dry_run
        && let Err(ending) = confirm(&listed)
    {
        return Ok(RunEnd::Stopped(ending));
    }
    Ok(match reported(ports, &targets, &listed, sink) {
        Ok(success) => RunEnd::Completed { success },
        Err(ending) => RunEnd::Stopped(ending),
    })
}

/// The events of a run past its question. Answers whether the run succeeded.
fn reported(
    ports: &Ports<'_>,
    targets: &[Selected],
    listed: &CleanReport,
    sink: &mut CleanSink<'_>,
) -> Result<bool, Termination> {
    sink(&CleanEvent::Started {
        dry_run: listed.dry_run,
        missing: &listed.missing,
    })?;
    let (total, failure) = if listed.total() == 0 {
        for row in &listed.repos {
            sink(&CleanEvent::Repo(row))?;
        }
        (0, None)
    } else {
        let done = clean(ports, targets, listed.dry_run, sink)?;
        (done.total(), done.failure)
    };
    sink(&CleanEvent::Completed {
        total,
        failure: failure.as_ref(),
    })?;
    Ok(failure.is_none())
}

/// The start of a line of `git clean -nd` that names what would be removed.
const WOULD_REMOVE: &str = "Would remove ";
/// The start of a line of `git clean -fd` that names what was removed.
const REMOVING: &str = "Removing ";
/// The starts of the lines of `git clean` that name no removal and are expected.
const PASSED_OVER: [&str; 3] = ["Would skip ", "Skipping ", "warning:"];

/// What [`remove`] did in one worktree.
#[derive(Debug)]
pub struct Removed {
    /// The paths git reported removed, each as git printed it. They are gone, whether or not the call failed.
    pub paths: Vec<String>,
    pub failure: Option<GitFailure>,
}

/// How [`parse`] takes an output in which it finds no path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Parse {
    /// A line it cannot place makes the output unrecognised.
    Strict,
    /// Every line it cannot place is passed over.
    Lenient,
}

/// The paths of the output of `git clean`: of each line that starts with `prefix`, blank space before it
/// aside, the rest, as git printed it: quoting and trailing blank space included, which can end a file's name,
/// and a directory with its trailing `/`.
///
/// Under [`Parse::Strict`], an output with no path and a line that is no line `git clean` is expected to write is
/// an error: the first such line.
pub fn parse(output: &str, prefix: &str, parse: Parse) -> Result<Vec<String>, String> {
    let mut paths = Vec::new();
    let mut unplaced = None;
    for line in output.lines().map(str::trim_start) {
        if let Some(path) = line.strip_prefix(prefix) {
            paths.push(path.to_owned());
        } else if !line.is_empty() && !PASSED_OVER.iter().any(|start| line.starts_with(start)) {
            unplaced.get_or_insert(line.trim_end());
        }
    }
    match unplaced {
        Some(line) if parse == Parse::Strict && paths.is_empty() => Err(line.to_owned()),
        _ => Ok(paths),
    }
}

/// The untracked files and directories [`remove`] would remove from the worktree `wt`, never an ignored one nor
/// a nested repository.
pub fn list(ports: &Ports<'_>, wt: &Selected) -> Result<Vec<String>, GitFailure> {
    let Removed { paths, failure } = cleaned(ports, wt, "-nd", WOULD_REMOVE);
    match failure {
        Some(failure) => Err(failure),
        None => Ok(paths),
    }
}

/// Removes the untracked files and directories of the worktree `wt`, never an ignored one nor a nested
/// repository. A call that fails still answers what it had removed.
pub fn remove(ports: &Ports<'_>, wt: &Selected) -> Removed {
    cleaned(ports, wt, "-fd", REMOVING)
}

/// One `git clean <mode>` in `wt`, read for the lines that start with `prefix`: strictly on exit 0, and
/// leniently otherwise, since git removes what it can and then exits non-zero.
fn cleaned(ports: &Ports<'_>, wt: &Selected, mode: &str, prefix: &str) -> Removed {
    let failed = |failure| Removed {
        paths: Vec::new(),
        failure: Some(failure),
    };
    // Git started in a directory that is no repository would answer for one above it.
    if !locations::is_repository(ports.files, &wt.path) {
        return failed(GitFailure::Repo(not_a_worktree(wt)));
    }
    let mut span = ports
        .tracer
        .operation(git::CLEAN_SPAN, &[(git::REPO_ATTRIBUTE, &wt.repo)]);
    // An inherited variable such as `GIT_DIR` must not point the removal at another repository.
    let called =
        ports.in_own_repository(|ports| git::clean_call(ports.programs, &wt.repo, &wt.path, mode));
    let (finished, mut call) = match called {
        Ok(called) => called,
        Err(failure) => return failed(failure),
    };
    let output = String::from_utf8_lossy(&finished.stdout);
    let (paths, error) = if finished.exit == Exit::Code(0) {
        match parse(&output, prefix, Parse::Strict) {
            Ok(paths) => (paths, None),
            Err(line) => {
                call.message = RepoMessage::UnrecognisedClean {
                    path: wt.path.clone(),
                    line,
                };
                (Vec::new(), Some(call))
            }
        }
    } else {
        // A lenient parse has no error.
        let paths = parse(&output, prefix, Parse::Lenient).unwrap_or_default();
        (paths, Some(call))
    };
    if error.is_some() {
        span.failed(git::REPO_ERROR_TYPE);
    }
    Removed {
        paths,
        failure: error.map(GitFailure::Repo),
    }
}

/// The repo error of a worktree that is no repository, behind which stands no call.
fn not_a_worktree(wt: &Selected) -> Box<RepoError> {
    Box::new(RepoError {
        message: RepoMessage::NotAGitWorktree {
            path: wt.path.clone(),
        },
        program: None,
        subcommand: None,
        args: Vec::new(),
        cwd: None,
        exit: None,
        stderr: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_prefixed_line_is_one_path_kept_as_printed() {
        let output = "Removing a.txt\n  \n  Removing \"caf\\303\\251\"\nRemoving build/\n";

        let paths = parse(output, REMOVING, Parse::Strict);

        let expected = ["a.txt", "\"caf\\303\\251\"", "build/"].map(str::to_owned);
        assert_eq!(paths, Ok(expected.to_vec()));
    }

    #[test]
    fn the_blank_space_of_a_name_is_kept() {
        let output = "Removing trail \nRemoving  lead\nRemoving  \n";

        let paths = parse(output, REMOVING, Parse::Strict);

        assert_eq!(
            paths,
            Ok(["trail ", " lead", " "].map(str::to_owned).to_vec())
        );
    }

    #[test]
    fn a_strict_parse_of_an_unrecognised_output_names_its_first_such_line() {
        let output = "Skipping repository vendored/\nDeleted a.txt\nDeleted b.txt\n";

        assert_eq!(
            parse(output, REMOVING, Parse::Strict),
            Err("Deleted a.txt".to_owned())
        );
        assert_eq!(parse(output, REMOVING, Parse::Lenient), Ok(Vec::new()));
    }

    #[test]
    fn a_strict_parse_of_one_unrecognised_line_fails_with_it() {
        let paths = parse("Deleted a.txt\n", REMOVING, Parse::Strict);

        assert_eq!(paths, Err("Deleted a.txt".to_owned()));
    }

    #[test]
    fn the_expected_lines_that_name_no_removal_are_not_unrecognised() {
        let output = "Would skip repository vendored/\nSkipping repository other/\n\
            warning: failed to remove a.txt\n";

        assert_eq!(parse(output, WOULD_REMOVE, Parse::Strict), Ok(Vec::new()));
    }

    #[test]
    fn a_strict_parse_with_a_path_passes_over_a_line_it_cannot_place() {
        let output = "Deleted a.txt\nRemoving b.txt\n";

        assert_eq!(
            parse(output, REMOVING, Parse::Strict),
            Ok(vec!["b.txt".to_owned()])
        );
    }
}
