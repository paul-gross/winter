//! The removal of the untracked content of each selected worktree, as `ws clean` does.

use crate::git::{self, GitFailure};
use crate::locations;
use crate::ports::Ports;
use crate::programs::Exit;
use crate::targets::Selected;
use crate::termination::{
    ConfigError, EnvNameError, InternalError, RepoError, RepoMessage, SelectionError,
};

/// Why `ws clean` ended before anything was removed.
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
