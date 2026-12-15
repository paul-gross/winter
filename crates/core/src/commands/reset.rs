//! Move the pointer of each worktree the patterns select to a ref, after a confirmation where a
//! hard reset would reach more than one.

use std::cell::RefCell;

use clap::{Arg, ArgAction, ArgMatches};
use serde_json::{Value, json};

use crate::arguments;
use crate::confirm;
use crate::context::Context;
use crate::diagnostics::{self, Diagnostics};
use crate::history::HistoryError;
use crate::history::reset::{self, RepoReset, ResetError, ResetEvent, ResetMode, ResetResult};
use crate::output;
use crate::pins::repin::RunEnd;
use crate::ports::Ports;
use crate::registry::Registration;
use crate::targets::{self, Pattern, Selected};
use crate::termination::{CommandError, Termination};

pub(crate) const REGISTRATION: Registration = Registration::Command {
    args,
    run,
    hidden: false,
};

fn args(command: clap::Command) -> clap::Command {
    let path = arguments::invocation(&command);
    let flag = |name: &'static str, help: &'static str| {
        Arg::new(name)
            .long(name)
            .action(ArgAction::SetTrue)
            .help(help)
    };
    command
        .about("Reset worktrees to a ref without changing upstream tracking")
        .override_usage(format!("{path} [OPTIONS] <TARGET>... <REF>"))
        .after_help(format!("Preview: {path} beta 'origin/{{main}}' --hard --dry-run\nTo also disconnect an entire environment, see 'help env reset'."))
        .arg(
            Arg::new("tokens")
                .value_name("TARGET")
                .required(true)
                .num_args(1..)
                .action(ArgAction::Append)
                .help("Environment names or <env>/<repo> patterns, then a ref such as 'origin/{main}'"),
        )
        .arg(flag("soft", "Move the pointer only"))
        .arg(flag(
            "mixed",
            "Move the pointer and reset the index (the default)",
        ))
        .arg(flag(
            "hard",
            "Move the pointer and reset the index and the tracked files",
        ))
        .arg(flag(
            "force",
            "Skip confirmation and the checks for tracked edits and unpushed commits",
        ))
        .arg(flag(
            "dry-run",
            "Report what would be reset, and move nothing",
        ))
        .arg(flag("json", "Print each event as one line of JSON"))
}

#[derive(Debug)]
struct Params {
    /// The patterns as typed.
    typed: Vec<String>,
    patterns: Vec<Pattern>,
    r#ref: String,
    mode: ResetMode,
    force: bool,
    dry_run: bool,
    json: bool,
}

/// The parsed arguments: the ref split off the last token, then the shape of each pattern checked, then the
/// mode flags.
fn params(matches: &ArgMatches) -> Result<Params, Termination> {
    let refused = |error: CommandError| Termination::Command(Box::new(error));
    let tokens = arguments::repeated::<String>(matches, "tokens")?;
    let (typed, r#ref) =
        arguments::split_last(&tokens, "REF").map_err(|error| refused(error.into()))?;
    let patterns = targets::parse_all(typed).map_err(|error| refused(error.into()))?;
    let mode = match (
        matches.get_flag("soft"),
        matches.get_flag("mixed"),
        matches.get_flag("hard"),
    ) {
        (true, false, false) => ResetMode::Soft,
        (false, _, false) => ResetMode::Mixed,
        (false, false, true) => ResetMode::Hard,
        _ => return Err(refused(HistoryError::ResetModes.into())),
    };
    Ok(Params {
        typed: typed.iter().map(|&pattern| pattern.clone()).collect(),
        patterns,
        r#ref: r#ref.to_owned(),
        mode,
        force: matches.get_flag("force"),
        dry_run: matches.get_flag("dry-run"),
        json: matches.get_flag("json"),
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
    let mut ask = |targets: &[Selected]| {
        let mut out = out.borrow_mut();
        output::Results::new(&mut **out).line(&announced(targets))?;
        confirm::confirm(&mut **out, &mut *stdin, "Continue?")
    };
    // The text table needs every row before its first.
    let mut rows: Vec<RepoReset> = Vec::new();
    let mut sink = |event: &ResetEvent<'_>, diagnostics: &mut Diagnostics<'_>| {
        let mut out = out.borrow_mut();
        let mut results = output::Results::new(&mut **out);
        if params.json {
            for document in documents(event) {
                results.event(&document)?;
            }
            return Ok(());
        }
        match event {
            ResetEvent::Started { .. } => {}
            ResetEvent::Repo(row) => rows.push((*row).clone()),
            ResetEvent::Completed { .. } => {
                let text = text(&params, &rows, terminal);
                for line in &text.stdout {
                    results.line(line)?;
                }
                for line in &text.stderr {
                    diagnostics::notice(diagnostics.err, line);
                }
            }
        }
        Ok(())
    };
    let ran = reset::run(
        &ports,
        &mut diagnostics,
        cx.cwd,
        &params.patterns,
        &params.r#ref,
        params.mode,
        params.force,
        params.dry_run,
        &mut ask,
        &mut sink,
    );
    match ran {
        Ok(RunEnd::Completed { success: true }) => Termination::Success,
        Ok(RunEnd::Completed { success: false }) => Termination::Reported,
        Ok(RunEnd::Stopped(ending)) => ending,
        Err(ResetError::Config(error)) => Termination::Config(error),
        Err(ResetError::EnvName(error)) => {
            Termination::Command(Box::new(CommandError::EnvName(error)))
        }
        Err(ResetError::Selection(error)) => {
            Termination::Command(Box::new(CommandError::Selection(error)))
        }
        Err(ResetError::RefToken(error)) => {
            Termination::Command(Box::new(CommandError::RefToken(error)))
        }
        Err(ResetError::Repo(error)) => Termination::Repo(error),
        Err(ResetError::Internal(error)) => Termination::Internal(error),
    }
}

/// The line ahead of the question.
fn announced(targets: &[Selected]) -> String {
    let named: Vec<String> = targets
        .iter()
        .map(|target| format!("{}/{}", target.env, target.repo))
        .collect();
    format!(
        "This will hard-reset {} worktree(s): {}",
        targets.len(),
        named.join(", ")
    )
}

/// The `--json` lines of `event`.
fn documents(event: &ResetEvent<'_>) -> Vec<Value> {
    match event {
        ResetEvent::Started {
            r#ref,
            mode,
            dry_run,
            missing,
        } => {
            let mut documents = targets::target_missing_events(missing, &[]);
            documents.push(json!({
                "type": "reset_started",
                "ref": r#ref,
                "mode": mode.name(),
                "dry_run": dry_run,
            }));
            documents
        }
        ResetEvent::Repo(row) => vec![json!({
            "type": "repo_reset",
            "env": row.env,
            "repo": row.repo,
            "result": row.result.name(),
            "ref": row.r#ref,
            "previous": row.previous,
            "error": row.error,
        })],
        ResetEvent::Completed { success } => {
            vec![json!({"type": "reset_completed", "success": success})]
        }
    }
}

/// The text of a finished run, by the stream each line goes to.
#[derive(Debug, Default, PartialEq, Eq)]
struct Text {
    stdout: Vec<String>,
    stderr: Vec<String>,
}

/// The text of a run that reported `rows`: none says that nothing matched, and otherwise their table and the
/// previous commit of each moved worktree stand over what came of the run.
fn text(params: &Params, rows: &[RepoReset], terminal: bool) -> Text {
    let mut text = Text::default();
    if rows.is_empty() {
        let line = format!("No worktrees matched: {}", params.typed.join(" "));
        text.stdout.push(output::dim(&line, terminal));
        return text;
    }
    let label = |row: &RepoReset| format!("{}/{}", row.env, row.repo);
    let mut cells = vec![["WORKTREE", "RESULT", "REF"].map(str::to_owned).to_vec()];
    cells.extend(rows.iter().map(|row| {
        let r#ref = if row.r#ref.is_empty() {
            "—"
        } else {
            &row.r#ref
        };
        vec![label(row), row.result.name().to_owned(), r#ref.to_owned()]
    }));
    text.stdout
        .extend(output::table(&cells).lines().map(str::to_owned));
    text.stdout.extend(rows.iter().filter_map(|row| {
        let previous = row.previous.as_ref()?;
        Some(format!("{} previous: {previous}", label(row)))
    }));

    let with = |result: ResetResult| rows.iter().filter(move |row| row.result == result);
    let any = |result: ResetResult| with(result).next().is_some();
    if let Some(failed) = with(ResetResult::Failed).next() {
        let listed = |result: ResetResult| {
            let named: Vec<String> = with(result).map(label).collect();
            if named.is_empty() {
                "none".to_owned()
            } else {
                named.join(", ")
            }
        };
        text.stderr.push(format!(
            "stopped on {}: {}",
            label(failed),
            failed.error.as_deref().unwrap_or_default()
        ));
        text.stderr
            .push(format!("moved: {}", listed(ResetResult::Reset)));
        text.stderr.push(format!(
            "not attempted: {}",
            listed(ResetResult::Unattempted)
        ));
        return text;
    }
    let hint = if any(ResetResult::RefusedAmbiguousSha) {
        Some("target one worktree, or name a branch as refs/heads/<name>")
    } else if any(ResetResult::RefusedMissingRef) {
        Some("run `winter-workspace fetch`, then try again")
    } else if any(ResetResult::RefusedDirty) || any(ResetResult::RefusedAbandonment) {
        Some("pass `--force` to reset anyway and lose that work")
    } else {
        None
    };
    match hint {
        Some(hint) => text.stderr.push(format!("nothing was changed: {hint}")),
        None => {
            let verb = if params.dry_run {
                "would reset"
            } else {
                "✓ reset"
            };
            text.stdout.push(format!(
                "{verb} {} worktree(s) to {} ({})",
                rows.len(),
                params.r#ref,
                params.mode.name()
            ));
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arguments::SplitError;
    use crate::termination::SelectionError;

    fn read(arguments: &[&str]) -> Result<Params, Termination> {
        let matches = args(clap::Command::new("reset").no_binary_name(true))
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
    fn the_last_token_is_the_ref_and_the_mode_is_mixed_unless_one_is_given() {
        args(clap::Command::new("reset")).debug_assert();

        let params = read(&["alpha/*", "beta", "origin/{main}"]).expect("parameters");

        assert_eq!(params.typed, ["alpha/*", "beta"]);
        assert_eq!(params.patterns.len(), 2);
        assert_eq!(params.r#ref, "origin/{main}");
        assert_eq!(
            (params.mode, params.force, params.dry_run, params.json),
            (ResetMode::Mixed, false, false, false)
        );
    }

    #[test]
    fn each_option_sets_its_parameter() {
        for (flag, mode) in [
            ("--soft", ResetMode::Soft),
            ("--mixed", ResetMode::Mixed),
            ("--hard", ResetMode::Hard),
        ] {
            let params =
                read(&["alpha", flag, "main", "--force", "--dry-run", "--json"]).expect(flag);
            assert_eq!(params.mode, mode, "{flag}");
            assert_eq!(
                (params.force, params.dry_run, params.json),
                (true, true, true)
            );
        }
    }

    #[test]
    fn the_refusals_come_in_their_order() {
        assert!(matches!(
            refused(&["a/b/c", "--soft", "--hard"]),
            CommandError::Split(SplitError::TooFew { operand: "REF" })
        ));
        assert!(matches!(
            refused(&["a/b/c", "", "--soft", "--hard"]),
            CommandError::Split(SplitError::EmptyLast { operand: "REF" })
        ));
        assert!(matches!(
            refused(&["a/b/c", "main", "--soft", "--hard"]),
            CommandError::Selection(SelectionError::NotEnvRepo { .. })
        ));
        for flags in [
            &["--soft", "--mixed"][..],
            &["--soft", "--hard"],
            &["--mixed", "--hard"],
            &["--soft", "--mixed", "--hard"],
        ] {
            assert!(
                matches!(
                    refused(&[&["alpha", "main"], flags].concat()),
                    CommandError::History(HistoryError::ResetModes)
                ),
                "{flags:?}"
            );
        }
    }

    fn params_of(arguments: &[&str]) -> Params {
        read(arguments).expect("parameters")
    }

    fn row(repo: &str, result: ResetResult, r#ref: &str) -> RepoReset {
        RepoReset {
            env: "alpha".to_owned(),
            repo: repo.to_owned(),
            result,
            r#ref: r#ref.to_owned(),
            previous: None,
            error: None,
        }
    }

    #[test]
    fn no_row_says_that_the_typed_patterns_matched_nothing() {
        let text = text(&params_of(&["a*", "b/c", "main"]), &[], false);

        assert_eq!(text.stdout, ["No worktrees matched: a* b/c"]);
        assert!(text.stderr.is_empty());
    }

    #[test]
    fn a_complete_run_names_each_previous_commit_and_counts_what_moved() {
        let moved = RepoReset {
            previous: Some("0123".to_owned()),
            ..row("api", ResetResult::Reset, "origin/main")
        };
        let params = params_of(&["alpha", "origin/{main}", "--hard"]);

        let done = text(&params, &[moved], false);
        let planned = text(
            &params_of(&["alpha", "main", "--dry-run"]),
            &[row("api", ResetResult::Reset, "main")],
            false,
        );

        assert_eq!(
            done.stdout,
            [
                "WORKTREE   RESULT  REF",
                "alpha/api  reset   origin/main",
                "alpha/api previous: 0123",
                "✓ reset 1 worktree(s) to origin/{main} (hard)",
            ]
        );
        assert!(done.stderr.is_empty());
        assert_eq!(
            planned.stdout.last().map(String::as_str),
            Some("would reset 1 worktree(s) to main (mixed)")
        );
    }

    #[test]
    fn a_refused_run_gives_one_hint() {
        let params = params_of(&["alpha", "main"]);
        let hint = |results: &[ResetResult]| {
            let rows: Vec<RepoReset> = results
                .iter()
                .map(|&result| row("api", result, ""))
                .collect();
            let text = text(&params, &rows, false);
            assert!(text.stdout[1].ends_with('—'), "{:?}", text.stdout);
            text.stderr
        };

        assert_eq!(
            hint(&[ResetResult::RefusedAmbiguousSha]),
            ["nothing was changed: target one worktree, or name a branch as refs/heads/<name>"]
        );
        assert_eq!(
            hint(&[ResetResult::RefusedMissingRef, ResetResult::RefusedDirty]),
            ["nothing was changed: run `winter-workspace fetch`, then try again"]
        );
        for lost in [ResetResult::RefusedDirty, ResetResult::RefusedAbandonment] {
            assert_eq!(
                hint(&[lost]),
                ["nothing was changed: pass `--force` to reset anyway and lose that work"]
            );
        }
    }

    #[test]
    fn a_stopped_run_names_where_it_stopped_what_moved_and_what_was_not_attempted() {
        let failed = RepoReset {
            error: Some("git said no".to_owned()),
            ..row("web", ResetResult::Failed, "main")
        };
        let rows = [
            row("api", ResetResult::Reset, "main"),
            failed,
            row("docs", ResetResult::Unattempted, "main"),
        ];

        let text = text(&params_of(&["alpha", "main"]), &rows, false);

        assert_eq!(
            text.stderr,
            [
                "stopped on alpha/web: git said no",
                "moved: alpha/api",
                "not attempted: alpha/docs",
            ]
        );
        assert!(!text.stdout.iter().any(|line| line.contains("✓")));
    }
}
