//! `ws clean`: removes the untracked content of each worktree the patterns select, after a confirmation.

use std::cell::RefCell;

use clap::{Arg, ArgAction, ArgMatches};
use serde_json::{Value, json};

use crate::arguments;
use crate::confirm;
use crate::context::Context;
use crate::diagnostics::Diagnostics;
use crate::history::HistoryError;
use crate::history::clean::{self, CleanError, CleanEvent, CleanFailure, CleanReport, RepoClean};
use crate::output;
use crate::pins::repin::RunEnd;
use crate::ports::Ports;
use crate::registry::Registration;
use crate::targets::{self, Pattern};
use crate::termination::{CommandError, Termination};

pub(crate) const REGISTRATION: Registration = Registration::Command {
    args,
    run,
    hidden: false,
};

fn args(command: clap::Command) -> clap::Command {
    let flag = |name: &'static str, help: &'static str| {
        Arg::new(name)
            .long(name)
            .action(ArgAction::SetTrue)
            .help(help)
    };
    command
        .about("Remove untracked files from matched worktrees")
        .arg(
            Arg::new("patterns")
                .value_name("PATTERNS")
                .required(true)
                .num_args(1..)
                .action(ArgAction::Append)
                .help("One or more <env>/<repo> patterns"),
        )
        .arg(flag("force", "Remove without asking"))
        .arg(flag(
            "dry-run",
            "Report what would be removed, and remove nothing",
        ))
        .arg(flag(
            "json",
            "Print each event as one line of JSON; needs --force or --dry-run",
        ))
}

#[derive(Debug)]
struct Params {
    /// The patterns as typed.
    typed: Vec<String>,
    patterns: Vec<Pattern>,
    force: bool,
    dry_run: bool,
    json: bool,
}

/// The parsed arguments: the shape of each pattern checked, then that a `--json` run does not need to ask.
fn params(matches: &ArgMatches) -> Result<Params, Termination> {
    let refused = |error: CommandError| Termination::Command(Box::new(error));
    let typed: Vec<String> = arguments::repeated::<String>(matches, "patterns")?
        .into_iter()
        .cloned()
        .collect();
    let patterns = targets::parse_all(&typed.iter().collect::<Vec<_>>())
        .map_err(|error| refused(error.into()))?;
    let force = matches.get_flag("force");
    let dry_run = matches.get_flag("dry-run");
    let json = matches.get_flag("json");
    if json && !force && !dry_run {
        return Err(refused(HistoryError::JsonNeedsForce.into()));
    }
    Ok(Params {
        typed,
        patterns,
        force,
        dry_run,
        json,
    })
}

fn run(matches: &ArgMatches, cx: &mut Context<'_>) -> Termination {
    let params = match params(matches) {
        Ok(params) => params,
        Err(ending) => return ending,
    };
    let ports = Ports {
        files: cx.files,
        writer: cx.file_writer,
        programs: cx.programs,
        tracer: cx.tracer,
    };
    let mut diagnostics = Diagnostics {
        err: &mut *cx.err,
        log: cx.log,
    };
    let terminal = cx.out_is_terminal;
    // The question and the events share stdout, and each borrows it only while it writes.
    let out = RefCell::new(&mut *cx.out);
    let stdin = &mut *cx.stdin;
    let mut ask = |listed: &CleanReport| {
        let mut out = out.borrow_mut();
        let mut results = output::Results::new(&mut **out);
        for line in preview_text(listed) {
            results.line(&line)?;
        }
        confirm::confirm(&mut **out, &mut *stdin, "Continue?")
    };
    let mut tally = Tally::default();
    let mut sink = |event: &CleanEvent<'_>| {
        let mut out = out.borrow_mut();
        let mut results = output::Results::new(&mut **out);
        if params.json {
            for document in documents(event) {
                results.event(&document)?;
            }
            return Ok(());
        }
        for line in text(&params, &mut tally, event, terminal) {
            results.line(&line)?;
        }
        Ok(())
    };
    let ran = clean::run(
        &ports,
        &mut diagnostics,
        cx.cwd,
        &params.patterns,
        params.force,
        params.dry_run,
        &mut ask,
        &mut sink,
    );
    match ran {
        Ok(RunEnd::Completed { success: true }) => Termination::Success,
        Ok(RunEnd::Completed { success: false }) => Termination::Reported,
        Ok(RunEnd::Stopped(ending)) => ending,
        Err(CleanError::Config(error)) => Termination::Config(error),
        Err(CleanError::EnvName(error)) => {
            Termination::Command(Box::new(CommandError::EnvName(error)))
        }
        Err(CleanError::Selection(error)) => {
            Termination::Command(Box::new(CommandError::Selection(error)))
        }
        Err(CleanError::Repo(error)) => Termination::Repo(error),
        Err(CleanError::Internal(error)) => Termination::Internal(error),
    }
}

/// The lines of one worktree: none when it holds no path.
fn listing(row: &RepoClean) -> Vec<String> {
    if row.paths.is_empty() {
        return Vec::new();
    }
    let mut lines = vec![format!("{}/{} ({})", row.env, row.repo, row.paths.len())];
    lines.extend(row.paths.iter().map(|path| format!("  {path}")));
    lines
}

/// The lines ahead of the question: every path of every worktree, and that the removal is final.
fn preview_text(listed: &CleanReport) -> Vec<String> {
    let mut lines: Vec<String> = listed.repos.iter().flat_map(listing).collect();
    let touched = listed
        .repos
        .iter()
        .filter(|row| !row.paths.is_empty())
        .count();
    lines.push(format!(
        "This will remove {} untracked path(s) from {touched} worktree(s). It cannot be undone.",
        listed.total()
    ));
    lines
}

/// The `--json` lines of `event`.
fn documents(event: &CleanEvent<'_>) -> Vec<Value> {
    match event {
        CleanEvent::Started { dry_run, missing } => {
            let mut documents = targets::target_missing_events(missing, &[]);
            documents.push(json!({"type": "clean_started", "dry_run": dry_run}));
            documents
        }
        CleanEvent::Repo(row) => vec![json!({
            "type": "repo_clean",
            "env": row.env,
            "repo": row.repo,
            "count": row.paths.len(),
            "paths": row.paths,
        })],
        CleanEvent::Completed { total, failure } => {
            let mut completed = json!({
                "type": "clean_completed",
                "success": failure.is_none(),
                "total": total,
            });
            if let Some(failure) = failure {
                completed["failure"] = failure_document(failure);
            }
            vec![completed]
        }
    }
}

fn failure_document(failure: &CleanFailure) -> Value {
    let unattempted: Vec<Value> = failure
        .unattempted
        .iter()
        .map(|(env, repo)| json!({"env": env, "repo": repo}))
        .collect();
    json!({
        "env": failure.env,
        "repo": failure.repo,
        "message": failure.message,
        "unattempted": unattempted,
    })
}

/// What the text of a run has counted of the worktrees reported so far.
#[derive(Debug, Default)]
struct Tally {
    /// The worktrees reported.
    reached: usize,
    /// Those of them with a path.
    touched: usize,
}

/// The text of `event`: each worktree's listing as it is reported, and then what came of the run.
fn text(params: &Params, tally: &mut Tally, event: &CleanEvent<'_>, terminal: bool) -> Vec<String> {
    match event {
        CleanEvent::Started { .. } => Vec::new(),
        CleanEvent::Repo(row) => {
            tally.reached += 1;
            tally.touched += usize::from(!row.paths.is_empty());
            listing(row)
        }
        CleanEvent::Completed { total, failure } => {
            closing(params, tally, *total, *failure, terminal)
        }
    }
}

/// The lines after the listings: that nothing matched or was there to clean, or the totals, with where the run
/// stopped.
fn closing(
    params: &Params,
    tally: &Tally,
    total: usize,
    failure: Option<&CleanFailure>,
    terminal: bool,
) -> Vec<String> {
    if tally.reached == 0 {
        let line = format!("No worktrees matched: {}", params.typed.join(" "));
        return vec![output::dim(&line, terminal)];
    }
    if total == 0 && failure.is_none() {
        return vec![output::dim("Nothing to clean", terminal)];
    }
    let counted = format!("{total} path(s) from {} worktree(s)", tally.touched);
    let mut lines = Vec::new();
    if params.dry_run {
        lines.push(format!("would remove {counted}"));
        lines.push("nothing was removed".to_owned());
    } else if failure.is_none() {
        lines.push(format!("✓ removed {counted}"));
    } else {
        lines.push(format!("removed {counted}"));
    }
    if let Some(failure) = failure {
        lines.push(format!(
            "stopped on {}/{}: {}",
            failure.env, failure.repo, failure.message
        ));
        if !params.dry_run && total > 0 {
            lines.push("the paths listed above are gone for good".to_owned());
        }
        let unattempted: Vec<String> = failure
            .unattempted
            .iter()
            .map(|(env, repo)| format!("{env}/{repo}"))
            .collect();
        let unattempted = if unattempted.is_empty() {
            "none".to_owned()
        } else {
            unattempted.join(", ")
        };
        lines.push(format!("not reached: {unattempted}"));
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::termination::SelectionError;

    fn read(arguments: &[&str]) -> Result<Params, Termination> {
        let matches = args(clap::Command::new("clean").no_binary_name(true))
            .try_get_matches_from(arguments)
            .expect("accepted by the parser");
        params(&matches)
    }

    fn refused(arguments: &[&str]) -> CommandError {
        match read(arguments) {
            Err(Termination::Command(error)) => *error,
            other => panic!("{arguments:?}: {other:?}"),
        }
    }

    #[test]
    fn each_option_sets_its_parameter() {
        args(clap::Command::new("clean")).debug_assert();

        let plain = read(&["alpha/*", "beta"]).expect("parameters");
        let all = read(&["alpha", "--force", "--dry-run", "--json"]).expect("parameters");

        assert_eq!(plain.typed, ["alpha/*", "beta"]);
        assert_eq!(plain.patterns.len(), 2);
        assert_eq!(
            (plain.force, plain.dry_run, plain.json),
            (false, false, false)
        );
        assert_eq!((all.force, all.dry_run, all.json), (true, true, true));
    }

    #[test]
    fn json_needs_a_force_or_a_dry_run_once_the_patterns_have_their_shape() {
        assert!(matches!(
            refused(&["a/b/c", "--json"]),
            CommandError::Selection(SelectionError::NotEnvRepo { .. })
        ));
        assert!(matches!(
            refused(&["alpha", "--json"]),
            CommandError::History(HistoryError::JsonNeedsForce)
        ));
        for flag in ["--force", "--dry-run"] {
            assert!(read(&["alpha", "--json", flag]).is_ok(), "{flag}");
        }
    }

    fn row(repo: &str, paths: &[&str]) -> RepoClean {
        RepoClean {
            env: "alpha".to_owned(),
            repo: repo.to_owned(),
            paths: paths.iter().map(|&path| path.to_owned()).collect(),
        }
    }

    /// The text of a run of `arguments` that reported `rows` and ended with `failure`.
    fn run_text(
        arguments: &[&str],
        rows: &[RepoClean],
        failure: Option<&CleanFailure>,
    ) -> Vec<String> {
        let params = read(arguments).expect("parameters");
        let mut tally = Tally::default();
        let mut lines = Vec::new();
        for row in rows {
            lines.extend(text(&params, &mut tally, &CleanEvent::Repo(row), false));
        }
        let completed = CleanEvent::Completed {
            total: rows.iter().map(|row| row.paths.len()).sum(),
            failure,
        };
        lines.extend(text(&params, &mut tally, &completed, false));
        lines
    }

    #[test]
    fn no_worktree_and_no_path_are_one_line_each() {
        assert_eq!(
            run_text(&["a*", "b/c"], &[], None),
            ["No worktrees matched: a* b/c"]
        );
        assert_eq!(
            run_text(&["alpha"], &[row("api", &[]), row("web", &[])], None),
            ["Nothing to clean"]
        );
    }

    #[test]
    fn a_removal_lists_what_went_and_a_dry_run_says_nothing_was_removed() {
        let rows = [row("api", &["a", "build/"]), row("web", &[])];

        assert_eq!(
            run_text(&["alpha", "--force"], &rows, None),
            [
                "alpha/api (2)",
                "  a",
                "  build/",
                "✓ removed 2 path(s) from 1 worktree(s)",
            ]
        );
        assert_eq!(
            run_text(&["alpha", "--dry-run"], &rows, None)[3..],
            [
                "would remove 2 path(s) from 1 worktree(s)",
                "nothing was removed",
            ]
        );
    }

    #[test]
    fn a_stopped_run_says_what_is_gone_where_it_stopped_and_what_was_not_reached() {
        let failure = CleanFailure {
            env: "alpha".to_owned(),
            repo: "web".to_owned(),
            message: "git said no".to_owned(),
            unattempted: vec![("alpha".to_owned(), "lib".to_owned())],
        };
        let rows = [row("api", &["a"]), row("web", &[])];

        assert_eq!(
            run_text(&["alpha", "--force"], &rows, Some(&failure))[2..],
            [
                "removed 1 path(s) from 1 worktree(s)",
                "stopped on alpha/web: git said no",
                "the paths listed above are gone for good",
                "not reached: alpha/lib",
            ]
        );
    }

    #[test]
    fn a_stopped_run_that_removed_no_path_does_not_say_that_any_is_gone() {
        let failure = CleanFailure {
            env: "alpha".to_owned(),
            repo: "api".to_owned(),
            message: "git said no".to_owned(),
            unattempted: Vec::new(),
        };

        assert_eq!(
            run_text(&["alpha", "--force"], &[row("api", &[])], Some(&failure)),
            [
                "removed 0 path(s) from 0 worktree(s)",
                "stopped on alpha/api: git said no",
                "not reached: none",
            ]
        );
    }

    #[test]
    fn the_preview_names_every_path_and_that_the_removal_is_final() {
        let listed = CleanReport {
            dry_run: false,
            missing: Vec::new(),
            repos: vec![row("api", &["a"]), row("web", &[]), row("lib", &["b"])],
            failure: None,
        };

        assert_eq!(
            preview_text(&listed),
            [
                "alpha/api (1)",
                "  a",
                "alpha/lib (1)",
                "  b",
                "This will remove 2 untracked path(s) from 2 worktree(s). It cannot be undone.",
            ]
        );
    }
}
